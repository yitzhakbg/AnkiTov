//! Escalation from the support chat to a human (T-346 slice 4).
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md` §"Slice 4".
//!
//! Two ways a conversation reaches a human:
//! 1. the student presses "Contact a human" → `POST /api/v1/support/escalate`
//!    (reason `user_request`);
//! 2. automatic: the model emitted [`UNSUPPORTED_MARKER`] (its answer said the
//!    docs do not cover the question) or the retrieval confidence fell below
//!    the floor → the controller escalates after persisting the answer
//!    (reason `low_confidence` / `unsupported`).
//!
//! Both paths funnel into [`open_ticket`]: persist the
//! `support_tickets` row as `queued`, hand the transcript to the
//! [`ticket::TicketSink`], then flip the row to `sent` / `failed`. The API
//! answers `200 {"ticket_id", "emailed"}` either way — delivery failure is
//! recorded, never surfaced as an HTTP error.

use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set,
};
use serde::Serialize;
use uuid::Uuid;

use crate::models::entities::{support_message, support_ticket};
use crate::services::support::ticket::{self, TicketPayload};

/// Marker the model emits when its answer is not grounded in the retrieved
/// documentation. Stripped from client-visible stream deltas by
/// [`MarkerStripper`]; its presence in the accumulated answer triggers
/// auto-escalation.
pub const UNSUPPORTED_MARKER: &str = "[[UNSUPPORTED]]";

/// One transcript line handed to the sink.
#[derive(Debug, Clone)]
pub struct TranscriptTurn {
    /// `"user"` or `"assistant"` (DB `support_message.role`).
    pub role: String,
    /// Message body.
    pub content: String,
    /// Retrieval confidence of assistant turns, when recorded.
    pub confidence: Option<f64>,
    /// `(title, url)` citation pairs parsed from the message's sources JSON.
    pub sources: Vec<(String, String)>,
}

/// The ticket row that was opened, with delivery status.
#[derive(Debug, Serialize)]
pub struct EscalationOutcome {
    /// `support_tickets.id`.
    pub ticket_id: String,
    /// Whether the sink accepted the delivery.
    pub emailed: bool,
}

/// Error the escalation boundary itself can fail with (persisting the ticket
/// row). Delivery failures are *not* errors here — they are recorded on the
/// row and reported as `emailed: false`.
#[derive(Debug, thiserror::Error)]
pub enum EscalationError {
    /// The `support_tickets` row could not be written/updated.
    #[error("ticket persistence failed: {0}")]
    Db(#[from] sea_orm::DbErr),
    /// The DB round-trip (spawn_blocking) failed.
    #[error("ticket persistence task failed: {0}")]
    Join(String),
}

/// Render the full transcript as plain text for the ticket email/attachment.
pub fn render_transcript(conversation_id: &str, email: &str, turns: &[TranscriptTurn]) -> String {
    let mut out = String::new();
    out.push_str(&format!("Conversation: {conversation_id}\n"));
    out.push_str(&format!("Customer: {email}\n"));
    out.push_str("\n--- transcript ---\n");
    for turn in turns {
        let role = match turn.role.as_str() {
            "assistant" => "SUPPORT",
            _ => "CUSTOMER",
        };
        out.push_str(&format!("\n{role}:\n{}\n", turn.content));
        if let Some(c) = turn.confidence {
            out.push_str(&format!("(retrieval confidence: {c:.2})\n"));
        }
        for (title, url) in &turn.sources {
            out.push_str(&format!("- source: {title} ({url})\n"));
        }
    }
    out
}

/// Persist a `queued` ticket, attempt delivery, record the outcome.
///
/// Delivery failures leave the row in `failed` and return
/// `emailed: false` — the caller still answers `200`.
pub async fn open_ticket(
    db: &DatabaseConnection,
    conversation_id: &str,
    user_id: i64,
    email: &str,
    reason: &str,
    transcript: String,
) -> Result<EscalationOutcome, EscalationError> {
    let ticket_id = Uuid::new_v4().to_string();
    let now = chrono::Utc::now().timestamp();
    let row = support_ticket::ActiveModel {
        id: Set(ticket_id.clone()),
        conversation_id: Set(conversation_id.to_string()),
        user_id: Set(user_id),
        email: Set(email.to_string()),
        reason: Set(reason.to_string()),
        transcript: Set(transcript.clone()),
        status: Set("queued".to_string()),
        created_at: Set(now),
        sent_at: Set(None),
        error: Set(None),
    };
    row.insert(db).await?;

    let payload = TicketPayload {
        ticket_id: ticket_id.clone(),
        conversation_id: conversation_id.to_string(),
        user_email: email.to_string(),
        reason: reason.to_string(),
        transcript,
    };
    // Delivery failure is recorded on the row, never surfaced as an error —
    // the ticket still exists for a human to act on.
    let delivery = ticket::ticket_sink().deliver(&payload).await;
    let emailed = delivery.is_ok();

    let mut update = support_ticket::ActiveModel {
        id: Set(ticket_id.clone()),
        ..Default::default()
    };
    match delivery {
        Ok(()) => {
            update.status = Set("sent".to_string());
            update.sent_at = Set(Some(chrono::Utc::now().timestamp()));
        }
        Err(err) => {
            update.status = Set("failed".to_string());
            update.error = Set(Some(err));
        }
    }
    update.update(db).await?;

    Ok(EscalationOutcome {
        ticket_id,
        emailed,
    })
}

/// A conversation's messages as transcript turns (oldest first).
pub async fn load_transcript(
    db: &DatabaseConnection,
    conversation_id: &str,
) -> Result<Vec<TranscriptTurn>, sea_orm::DbErr> {
    let rows = support_message::Entity::find()
        .filter(support_message::Column::ConversationId.eq(conversation_id))
        .order_by_asc(support_message::Column::CreatedAt)
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|m| TranscriptTurn {
            role: m.role,
            content: m.content,
            confidence: m.confidence,
            sources: parse_sources(m.sources),
        })
        .collect())
}

/// Parse the `sources` JSON stored on an assistant message
/// (`[{"title": .., "url": ..}]`); unparseable/empty → no sources.
fn parse_sources(sources: Option<String>) -> Vec<(String, String)> {
    let Some(raw) = sources else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<serde_json::Value>>(&raw)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| {
            let title = v.get("title").and_then(|t| t.as_str())?;
            let url = v.get("url").and_then(|u| u.as_str())?;
            Some((title.to_string(), url.to_string()))
        })
        .collect()
}

/// Every marker the stripper removes from the client stream: the
/// auto-escalation marker [`UNSUPPORTED_MARKER`] and the pre-sales
/// out-of-scope marker ([`prompt::OUT_OF_SCOPE_MARKER`]) — see
/// `prompt.rs` for why the latter must never escalate.
const MARKERS: &[&str] = &[
    UNSUPPORTED_MARKER,
    crate::services::support::prompt::OUT_OF_SCOPE_MARKER,
];

/// Longest marker length; a plain function because iterator combinators are
/// not const-evaluable on this toolchain.
fn max_marker_len() -> usize {
    MARKERS.iter().map(|m| m.len()).max().unwrap_or(0)
}

/// Earliest complete marker in `text` as `(position, marker_len)`;
/// on a shared position the longer marker wins.
fn find_marker(text: &str) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for marker in MARKERS {
        if let Some(pos) = text.find(marker) {
            let better = match best {
                None => true,
                Some((bpos, blen)) => pos < bpos || (pos == bpos && marker.len() > blen),
            };
            if better {
                best = Some((pos, marker.len()));
            }
        }
    }
    best
}

/// Incremental removal of every marker in [`MARKERS`] from a stream of
/// deltas.
///
/// A marker may arrive split across deltas (the test lane splits them
/// deliberately), so the stripper holds back a trailing prefix that *could*
/// still be the start of any marker and only emits bytes it knows cannot
/// complete one. At end-of-stream call [`MarkerStripper::finish`] to flush
/// the held tail.
#[derive(Default)]
pub struct MarkerStripper {
    /// Un-emitted bytes, ending in a possible marker prefix (or nothing).
    pending: String,
}

impl MarkerStripper {
    /// New stripper.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one delta; returns the text that is safe to emit to the client.
    pub fn feed(&mut self, delta: &str) -> String {
        self.pending.push_str(delta);
        let mut out = String::new();
        // Complete markers: drop them, keep scanning.
        while let Some((pos, mlen)) = find_marker(&self.pending) {
            out.push_str(&self.pending[..pos]);
            self.pending.drain(..pos + mlen);
        }
        // Hold back the longest suffix that could still complete any marker.
        let len = self.pending.len();
        for keep in (1..max_marker_len()).rev() {
            if keep > len || !self.pending.is_char_boundary(len - keep) {
                continue;
            }
            if MARKERS
                .iter()
                .any(|m| m.starts_with(&self.pending[len - keep..]))
            {
                out.push_str(&self.pending[..len - keep]);
                self.pending.drain(..len - keep);
                return out;
            }
        }
        out.push_str(&std::mem::take(&mut self.pending));
        out
    }

    /// Flush held-back bytes at end of stream.
    pub fn finish(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_plain_text_through() {
        let mut s = MarkerStripper::new();
        assert_eq!(s.feed("hello "), "hello ");
        assert_eq!(s.feed("world"), "world");
        assert_eq!(s.finish(), "");
    }

    #[test]
    fn strips_whole_marker_in_one_delta() {
        let mut s = MarkerStripper::new();
        assert_eq!(s.feed(&format!("a{UNSUPPORTED_MARKER}b")), "ab");
    }

    #[test]
    fn strips_marker_split_across_deltas() {
        let mut s = MarkerStripper::new();
        let m = UNSUPPORTED_MARKER;
        let mid = m.len() / 2;
        let mut out = s.feed(&format!("x{}", &m[..mid]));
        out.push_str(&s.feed(&format!("{}y", &m[mid..])));
        out.push_str(&s.finish());
        assert_eq!(out, "xy");
    }

    #[test]
    fn holds_back_partial_prefix_then_releases() {
        let m = UNSUPPORTED_MARKER;
        let mut s = MarkerStripper::new();
        // A marker-prefix tail could still complete — must be held, not
        // emitted early.
        assert_eq!(s.feed(&m[..m.len() - 3]), "");
        // ... but it never completes: the tail flushes on finish().
        let out = s.feed("more");
        assert_eq!(format!("{out}{}", s.finish()), format!("{}more", &m[..m.len() - 3]));
    }

    #[test]
    fn strips_out_of_scope_marker() {
        use crate::services::support::prompt::OUT_OF_SCOPE_MARKER;
        let mut s = MarkerStripper::new();
        let m = OUT_OF_SCOPE_MARKER;
        let mid = m.len() / 2;
        let mut out = s.feed(&format!("x{}", &m[..mid]));
        out.push_str(&s.feed(&format!("{}y", &m[mid..])));
        out.push_str(&s.finish());
        assert_eq!(out, "xy");
    }

    #[test]
    fn holds_back_prefix_shared_by_both() {
        let mut s = MarkerStripper::new();
        // "[[" is a prefix of both markers — must be held, not emitted.
        assert_eq!(s.feed("[["), "");
        // The held prefix cannot complete either marker: the tail flushes
        // on finish().
        let out = s.feed("more");
        assert_eq!(format!("{out}{}", s.finish()), "[[more");
    }

    #[test]
    fn releases_non_marker_bracket_seq() {
        let mut s = MarkerStripper::new();
        // "[[X" cannot complete either marker — it must be released at once.
        assert_eq!(s.feed("[[X"), "[[X");
        assert_eq!(s.finish(), "");
    }
}
