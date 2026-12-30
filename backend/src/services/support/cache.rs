//! Conversation-answer cache for the support chat (T-358).
//!
//! When a registered customer asks a question they have already asked and
//! had grounded-answered in the same account, serve the persisted answer
//! straight from `support_messages` instead of invoking the LLM lane: a
//! retrieval-first MVP that costs zero tokens on repeats.
//!
//! Design constraints (from the T-358 directive):
//! - Retrieval-first, BM25-lite, no new embeddings infrastructure — the
//!   scorer reuses [`crate::services::support::kb`] tokenisation so both
//!   sides of the match are comparable.
//! - Only grounded history is cached: candidates come from conversations
//!   with `escalated == 0` ([`crate::services::support::escalation`]
//!   `bump_conversation` marks the whole conversation escalated on any
//!   escalation, including explicit user requests, so `escalated == 0`
//!   proves every turn in it was grounded).
//! - Confidence scoring mirrors the KB curve (`raw / (raw + SATURATION)`)
//!   with equal term weights — tiny candidate pools make IDF meaningless,
//!   and a 1-candidate exact repeat must still clear the floor. An exact
//!   normalised repeat short-circuits to [`EXACT_MATCH_SCORE`].
//!
//! The caller contract: a cache hit serves the persisted answer marked as
//! cached (provenance via `cached_from`), and misses fall through to the
//! normal LLM path untouched. Cache hits never bypass the escalation
//! contract — escalated conversations are excluded upstream by the query.

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

use crate::models::entities::support_conversation as conv_entity;
use crate::models::entities::support_message as msg_entity;
use crate::services::support::kb;

/// Smallest score the cache will serve (same scale as KB confidence).
pub const CACHE_MATCH_FLOOR: f64 = 0.5;

/// Score assigned to an exact normalised-question repeat.
pub const EXACT_MATCH_SCORE: f64 = 0.95;

/// Term-frequency saturation `k1` (mirrors [`kb`] BM25-lite).
const K1: f64 = 1.2;
/// Length-normalisation strength `b`.
const B: f64 = 0.75;
/// Half-saturation point of the confidence curve (mirrors [`kb`]).
const SATURATION: f64 = 2.5;

/// Newest conversations (per user) eligible as cache sources.
const MAX_CANDIDATE_CONVERSATIONS: u64 = 100;

/// One cached question→answer pair.
pub struct CacheHit {
    /// Conversation the answer came from (provenance, surfaced as
    /// `cached_from` in the SSE `done` event).
    pub conversation_id: String,
    /// The persisted assistant answer text.
    pub answer: String,
    /// Sources recorded with the original answer (`[(title, url)]`).
    pub sources: Vec<(String, String)>,
    /// Match confidence on the KB scale (`[0, 1)`).
    pub score: f64,
}

/// Look for a prior grounded answer to `question` for `user_id`.
///
/// Returns the best candidate at or above [`CACHE_MATCH_FLOOR`], or `None`
/// (no history, DB error, nothing matches). Ties go to the newest
/// conversation.
pub async fn lookup(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
    question: &str,
) -> Option<CacheHit> {
    // 1. The user's newest non-escalated conversations.
    let conversations = conv_entity::Entity::find()
        .filter(conv_entity::Column::UserId.eq(user_id))
        .filter(conv_entity::Column::Escalated.eq(0))
        .order_by_desc(conv_entity::Column::UpdatedAt)
        .limit(MAX_CANDIDATE_CONVERSATIONS)
        .all(db)
        .await
        .ok()?;
    if conversations.is_empty() {
        return None;
    }
    let conv_ids: Vec<String> = conversations.into_iter().map(|c| c.id).collect();

    // 2. Their messages, paired user→assistant per conversation.
    let messages = msg_entity::Entity::find()
        .filter(
            msg_entity::Column::ConversationId
                .is_in(conv_ids.clone()),
        )
        .all(db)
        .await
        .ok()?;

    let mut by_conv: std::collections::HashMap<&str, Vec<&msg_entity::Model>> =
        std::collections::HashMap::new();
    for msg in &messages {
        by_conv.entry(msg.conversation_id.as_str()).or_default().push(msg);
    }
    for turns in by_conv.values_mut() {
        turns.sort_by_key(|m| m.created_at);
    }

    // 3. Score each user→assistant pair; best score wins, newest on ties
    // (newest conversations are already first in `conv_ids` order, so a
    // strict-greater replacement keeps the newest at equal scores).
    let query_tokens = kb::tokenize(question);
    let query_key = query_tokens.join(" ");
    let mut best: Option<CacheHit> = None;
    for conv_id in &conv_ids {
        let Some(turns) = by_conv.get(conv_id.as_str()) else { continue };
        let mut i = 0;
        while i < turns.len() {
            if turns[i].role != "user" {
                i += 1;
                continue;
            }
            // The grounded assistant reply directly after the user turn.
            let answer = turns[i + 1..]
                .iter()
                .take_while(|m| m.role != "user")
                .find(|m| m.role == "assistant");
            i += 1;
            let Some(answer) = answer else { continue };
            let score = score_match(&query_key, &query_tokens, &turns[i - 1].content);
            if score < CACHE_MATCH_FLOOR {
                continue;
            }
            let replace = match &best {
                Some(cur) => score > cur.score,
                None => true,
            };
            if replace {
                best = Some(CacheHit {
                    conversation_id: conv_id.clone(),
                    answer: answer.content.clone(),
                    sources: answer
                        .sources
                        .as_deref()
                        .map(parse_sources)
                        .unwrap_or_default(),
                    score,
                });
            }
        }
    }
    best
}

/// Score one cached question against the query.
///
/// Exact normalised-token repeats short-circuit to [`EXACT_MATCH_SCORE`];
/// otherwise a BM25-lite sum over the query tokens the document actually
/// contains, normalised on the KB confidence scale.
fn score_match(query_key: &str, query_tokens: &[String], candidate: &str) -> f64 {
    if query_tokens.is_empty() || candidate.trim().is_empty() {
        return 0.0;
    }
    let doc_tokens = kb::tokenize(candidate);
    if doc_tokens.join(" ") == query_key {
        return EXACT_MATCH_SCORE;
    }
    let doc_len = doc_tokens.len();
    if doc_len == 0 {
        return 0.0;
    }
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for tok in &doc_tokens {
        *counts.entry(tok.as_str()).or_insert(0) += 1;
    }
    // Average document length across the tiny candidate pool is meaningless;
    // normalise against the query length, the stable reference the match
    // scales with.
    let avg_len = query_tokens.len().max(1) as f64;
    let mut raw = 0.0;
    for q in query_tokens {
        let tf = *counts.get(q.as_str()).unwrap_or(&0);
        if tf == 0 {
            continue;
        }
        let d = doc_len as f64;
        raw += (tf as f64) * (K1 + 1.0)
            / (tf as f64 + K1 * (1.0 - B + B * d / avg_len));
    }
    raw / (raw + SATURATION)
}

/// Parse the persisted sources JSON (`[{"title":…,"url":…}]`); tolerant of
/// anything unparsable (returns an empty list).
pub fn parse_sources(json: &str) -> Vec<(String, String)> {
    #[derive(serde::Deserialize)]
    struct Entry {
        title: String,
        url: String,
    }
    serde_json::from_str::<Vec<Entry>>(json)
        .map(|entries| {
            entries
                .into_iter()
                .map(|e| (e.title, e.url))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_repeat_scores_exact_match() {
        let q = kb::tokenize("How do I install AnkiTov on my own server?");
        let q_key = q.join(" ");
        let score = score_match(
            &q_key,
            &q,
            "How do I install AnkiTov on my own servers?",
        );
        assert_eq!(score, EXACT_MATCH_SCORE);
        assert!(score >= CACHE_MATCH_FLOOR);
    }

    #[test]
    fn unrelated_question_scores_zero() {
        let q = kb::tokenize("How do I install AnkiTov on my own server?");
        let q_key = q.join(" ");
        let score = score_match(
            &q_key,
            &q,
            "What is the weather like in Berlin today?",
        );
        assert_eq!(score, 0.0);
        assert!(score < CACHE_MATCH_FLOOR);
    }

    #[test]
    fn empty_query_or_doc_scores_zero() {
        let q = kb::tokenize("");
        let q_key = q.join(" ");
        assert_eq!(score_match(&q_key, &q, "Anything at all"), 0.0);
        let q2 = kb::tokenize("Install AnkiTov");
        let q2_key = q2.join(" ");
        assert_eq!(score_match(&q2_key, &q2, "  "), 0.0);
    }

    #[test]
    fn overlapping_question_clears_floor() {
        let q = kb::tokenize("How do I install AnkiTov on Hetzner?");
        let q_key = q.join(" ");
        let score = score_match(
            &q_key,
            &q,
            "Can I install AnkiTov on a Hetzner VPS?",
        );
        assert!(score >= CACHE_MATCH_FLOOR, "score {score}");
    }

    #[test]
    fn weak_overlap_stays_below_floor() {
        let q = kb::tokenize("How do I install AnkiTov on Hetzner?");
        let q_key = q.join(" ");
        let score = score_match(
            &q_key,
            &q,
            "Pricing plans for the commercial tier of AnkiTov costs",
        );
        assert!(score < CACHE_MATCH_FLOOR, "score {score}");
    }

    #[test]
    fn parse_sources_roundtrip() {
        let src = r#"[{"title":"Install — AnkiTov docs","url":"https://ankitov.com/support"}]"#;
        let parsed = parse_sources(src);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "Install — AnkiTov docs");
        assert_eq!(parsed[0].1, "https://ankitov.com/support");
    }

    #[test]
    fn parse_sources_tolerant_of_garbage() {
        assert!(parse_sources("not json").is_empty());
        assert!(parse_sources("[]").is_empty());
    }
}
