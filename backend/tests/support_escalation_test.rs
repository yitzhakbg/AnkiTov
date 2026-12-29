//! T-346 Slice 3 — support escalation tests (tickets + email).
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md` (Slices 4-5).
//!
//! Contract under test:
//! - `render_transcript` formats a customer-facing transcript with role
//!   labels (`CUSTOMER:` / `SUPPORT:`), retrieval confidence and sources.
//! - `build_email` produces a `multipart/mixed` message with the transcript
//!   as plain-text body AND as a `transcript-{ticket_id}.txt` attachment,
//!   with a reason-mapped subject line.
//! - `POST /api/v1/support/escalate` opens a ticket from a transcript
//!   (`reason = user_request`); unknown conversation → 404; anonymous → 401;
//!   blank conversation id → 400; the capture sink writes the transcript
//!   file before the HTTP response returns; a missing sink records the
//!   ticket as `failed` with a diagnostic error.
//! - The chat controller auto-escalates on the unsupported marker
//!   (`reason = unsupported`) and on low retrieval confidence
//!   (`reason = low_confidence`), persisting marker-stripped assistant text.
//!
//! Every test is `#[serial]` because sink/LLM env vars are process-global.
//! nextest runs each test in its own process; `cargo test` threads them.

use axum::http::StatusCode;
use backend::models::entities::{support_conversation, support_message, support_ticket, user};
use backend::services::support::escalation::{render_transcript, TranscriptTurn};
use backend::services::support::ticket::build_email;
use backend::services::support::ticket::TicketPayload;
use lettre::message::Mailbox;
use loco_rs::testing;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};
use serde_json::{json, Value};
use serial_test::serial;

const LLM_ENV: &str = "ANKITOV_SUPPORT_LLM";
const LLM_BASE_URL_ENV: &str = "ANKITOV_SUPPORT_LLM_BASE_URL";
const SINK_ENV: &str = "ANKITOV_SUPPORT_TICKET_SINK";
const CAPTURE_ENV: &str = "ANKITOV_SUPPORT_CAPTURE_DIR";
const SMTP_HOST_ENV: &str = "ANKITOV_SMTP_HOST";

// ── Helpers (mirrored from support_chat_test.rs) ──────────────────────────

fn set_llm(value: Option<&str>) {
    match value {
        Some(v) => std::env::set_var(LLM_ENV, v),
        None => std::env::remove_var(LLM_ENV),
    }
}

async fn seed_user(
    ctx: &loco_rs::app::AppContext,
    id: i64,
    role: &str,
    token_version: i64,
    is_active: bool,
) -> String {
    let now = chrono::Utc::now().timestamp();
    let email = format!("t346-{id}@test.edu");
    user::Entity::insert(user::ActiveModel {
        id: Set(id),
        username: Set(format!("t346-{id}")),
        email: Set(email.clone()),
        full_name: Set(Some(format!("{role} {id}"))),
        role: Set(role.to_string()),
        kiosk_level: Set(0),
        token_version: Set(token_version),
        is_active: Set(is_active),
        google_sub: Set(None),
        subsection_id: Set(None),
        password_hash: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    })
    .exec(&ctx.db)
    .await
    .unwrap();
    email
}

fn bearer_for(id: i64, role: &str, email: &str, tv: i64) -> String {
    let t = backend::services::auth::encode_token(id, role, email, tv, 86_400).unwrap();
    format!("Bearer {t}")
}

/// Parse an SSE body into `(event, data_json)` pairs. Keep-alive comment
/// lines (`: ...`) produce no `event:` line and are skipped.
fn parse_sse(body: &str) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for block in body.split("\n\n") {
        let mut event = String::new();
        let mut data = String::new();
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("event:") {
                event = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.trim());
            }
            // comment lines are ignored
        }
        if !event.is_empty() && !data.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(&data) {
                out.push((event, v));
            }
        }
    }
    out
}

/// Concatenate the visible text of all `delta` events.
fn visible_text(events: &[(String, Value)]) -> String {
    events
        .iter()
        .filter(|(e, _)| e == "delta")
        .filter_map(|(_, v)| v["text"].as_str().map(str::to_string))
        .collect()
}

/// Route ticket delivery to the capture sink (writes transcript files under
/// `dir` before the HTTP response returns).
fn set_capture_sink(dir: &std::path::Path) {
    std::env::set_var(SINK_ENV, "capture");
    std::env::set_var(CAPTURE_ENV, dir);
    std::env::remove_var(SMTP_HOST_ENV);
}

/// Leave NO sink configured → `NoSink` → delivery fails with a diagnostic.
fn set_no_sink() {
    std::env::remove_var(SINK_ENV);
    std::env::remove_var(CAPTURE_ENV);
    std::env::remove_var(SMTP_HOST_ENV);
}

/// Boot with the test LLM lane and no compat base URL.
fn test_lane() {
    set_llm(Some("test"));
    std::env::remove_var(LLM_BASE_URL_ENV);
}

// ── 1. render_transcript formats turns with roles, confidence, sources ────

#[test]
fn render_transcript_formats_turns() {
    let turns = vec![
        TranscriptTurn {
            role: "user".to_string(),
            content: "How do I install this?".to_string(),
            confidence: None,
            sources: vec![],
        },
        TranscriptTurn {
            role: "assistant".to_string(),
            content: "See the install guide.".to_string(),
            confidence: Some(0.87),
            sources: vec![(
                "Install guide".to_string(),
                "https://ankitov.com/support#install-selfhost".to_string(),
            )],
        },
    ];
    let t = render_transcript("conv-1", "stu@test.edu", &turns);
    for needle in [
        "Conversation: conv-1",
        "Customer: stu@test.edu",
        "--- transcript ---",
        "CUSTOMER:",
        "How do I install this?",
        "SUPPORT:",
        "See the install guide.",
        "(retrieval confidence: 0.87)",
        "- source: Install guide (https://ankitov.com/support#install-selfhost)",
    ] {
        assert!(t.contains(needle), "missing {needle:?} in:\n{t}");
    }
    assert!(
        t.find("CUSTOMER:").unwrap() < t.find("SUPPORT:").unwrap(),
        "customer turn must precede support turn"
    );
}

// ── 2. build_email: multipart/mixed + transcript body + attachment ────────

#[test]
fn build_email_multipart_with_transcript_attachment() {
    let from = "support@ankitov.com".parse::<Mailbox>().unwrap();
    let to = vec!["hello@ankitov.com".parse::<Mailbox>().unwrap()];
    let payload = TicketPayload {
        ticket_id: "t-123".to_string(),
        conversation_id: "conv-9".to_string(),
        user_email: "stu@test.edu".to_string(),
        reason: "user_request".to_string(),
        transcript: "line one\nline two\n".to_string(),
    };
    let msg = build_email(&from, &to, &payload).unwrap();
    let raw = msg.formatted();
    let mail = mailparse::parse_mail(&raw).unwrap();
    assert!(
        mail.ctype.mimetype.starts_with("multipart/mixed"),
        "expected multipart/mixed, got {}",
        mail.ctype.mimetype
    );
    let subject = mail
        .headers
        .iter()
        .find(|h| h.get_key().eq_ignore_ascii_case("subject"))
        .unwrap()
        .get_value();
    assert_eq!(subject, "[AnkiTov support] escalation requested — stu@test.edu");

    let subparts: Vec<&mailparse::ParsedMail<'_>> = mail.subparts.iter().collect();
    use mailparse::DispositionType;
    let named = subparts
        .iter()
        .find(|p| {
            let disp = p.get_content_disposition();
            disp.disposition == DispositionType::Attachment
                && disp.params.get("filename").map(String::as_str) == Some("transcript-t-123.txt")
        })
        .expect("attachment subpart named transcript-t-123.txt");
    assert_eq!(named.ctype.mimetype, "text/plain");
    assert_eq!(named.get_body().unwrap(), payload.transcript);

    let body = subparts
        .iter()
        .find(|p| p.get_content_disposition().disposition == DispositionType::Inline)
        .expect("plain-text body subpart");
    assert_eq!(body.ctype.mimetype, "text/plain");
    // Inline text parts keep MIME-canonical CRLF line endings; normalize before comparing.
    assert_eq!(body.get_body().unwrap().replace("\r\n", "\n"), payload.transcript);

    // Low-confidence reason maps to the alternate subject.
    let p2 = TicketPayload {
        reason: "low_confidence".to_string(),
        ..payload.clone()
    };
    let msg2 = build_email(&from, &to, &p2).unwrap();
    let raw2 = msg2.formatted();
    let mail2 = mailparse::parse_mail(&raw2).unwrap();
    let subject2 = mail2
        .headers
        .iter()
        .find(|h| h.get_key().eq_ignore_ascii_case("subject"))
        .unwrap()
        .get_value();
    assert_eq!(subject2, "[AnkiTov support] answer not grounded in docs — stu@test.edu");
}

// ── 3. escalate endpoint opens a ticket and the capture sink files it ─────

#[tokio::test]
#[serial]
async fn escalate_endpoint_opens_ticket_and_captures_file() {
    test_lane();
    let dir = tempfile::tempdir().unwrap();
    set_capture_sink(dir.path());

    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7201, "student", 1, true).await;
        let bearer = bearer_for(7201, "student", &email, 1);

        // Start a chat so a real conversation exists.
        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer.clone())
            .json(&json!({"message": "What is AnkiTov?"}))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::OK,
            "chat failed (body: {})",
            r.text()
        );
        let events = parse_sse(&r.text());
        let cid = events[0].1["conversation_id"].as_str().unwrap().to_string();

        // Escalate.
        let r = server
            .post("/api/v1/support/escalate")
            .add_header("Authorization", bearer)
            .json(&json!({"conversation_id": cid}))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::OK,
            "escalate failed (body: {})",
            r.text()
        );
        let body: Value = serde_json::from_str(&r.text()).unwrap();
        assert_eq!(body["emailed"], json!(true));
        let tid = body["ticket_id"].as_str().unwrap().to_string();

        // Ticket row: queued → delivered → sent.
        let ticket = support_ticket::Entity::find_by_id(tid.clone())
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("ticket row must exist");
        assert_eq!(ticket.reason, "user_request");
        assert_eq!(ticket.status, "sent");
        assert_eq!(ticket.conversation_id, cid);
        assert_eq!(ticket.user_id, 7201);
        assert_eq!(ticket.email, email);

        // Capture sink wrote the transcript file before responding.
        let path = dir.path().join(format!("transcript-{tid}.txt"));
        let file = std::fs::read_to_string(&path).expect("capture file must exist");
        assert!(file.contains("CUSTOMER:"));
        assert!(file.contains("What is AnkiTov?"));
        assert!(file.contains(&format!("Customer: {email}")));
        assert!(file.contains(&format!("Conversation: {cid}")));
    })
    .await;
}

// ── 4. escalating another user's conversation → 404 ──────────────────────

#[tokio::test]
#[serial]
async fn escalate_unknown_conversation_is_404() {
    test_lane();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email_a = seed_user(&ctx, 7202, "student", 1, true).await;
        let _email_b = seed_user(&ctx, 7203, "student", 2, true).await;

        // A conversation owned by user 7203 only.
        let now = chrono::Utc::now().timestamp();
        support_conversation::Entity::insert(support_conversation::ActiveModel {
            id: Set("t346-escalate-owned-by-b".to_string()),
            user_id: Set(7203),
            escalated: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
        })
        .exec(&ctx.db)
        .await
        .unwrap();

        let bearer = bearer_for(7202, "student", &email_a, 1);
        let r = server
            .post("/api/v1/support/escalate")
            .add_header("Authorization", bearer)
            .json(&json!({"conversation_id": "t346-escalate-owned-by-b"}))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::NOT_FOUND,
            "expected 404 (body: {})",
            r.text()
        );
        let body: Value = serde_json::from_str(&r.text()).unwrap();
        assert_eq!(body["error"], json!("conversation_not_found"));
    })
    .await;
}

// ── 5. anonymous escalate → 401 ──────────────────────────────────────────

#[tokio::test]
#[serial]
async fn escalate_anonymous_is_401() {
    test_lane();
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        let r = server
            .post("/api/v1/support/escalate")
            .json(&json!({"conversation_id": "any"}))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::UNAUTHORIZED,
            "expected 401 (body: {})",
            r.text()
        );
    })
    .await;
}

// ── 6. blank conversation id → 400 invalid_conversation ──────────────────

#[tokio::test]
#[serial]
async fn escalate_blank_conversation_is_400() {
    test_lane();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7204, "student", 1, true).await;
        let bearer = bearer_for(7204, "student", &email, 1);
        let r = server
            .post("/api/v1/support/escalate")
            .add_header("Authorization", bearer)
            .json(&json!({"conversation_id": "   "}))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::BAD_REQUEST,
            "expected 400 (body: {})",
            r.text()
        );
        let body: Value = serde_json::from_str(&r.text()).unwrap();
        assert_eq!(body["error"], json!("invalid_conversation"));
    })
    .await;
}

// ── 7. chat auto-escalates on the unsupported marker ─────────────────────

#[tokio::test]
#[serial]
async fn chat_unsupported_marker_auto_escalates() {
    test_lane();
    let dir = tempfile::tempdir().unwrap();
    set_capture_sink(dir.path());

    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7205, "student", 1, true).await;
        let bearer = bearer_for(7205, "student", &email, 1);

        // The test-lane trigger phrase makes the LLM embed the unsupported
        // marker mid-answer (split across 2 deltas); the stripper must hide
        // it from the visible stream while the controller escalates.
        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({"message": "Explain UNSUPPORTED-NOW please"}))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::OK,
            "chat failed (body: {})",
            r.text()
        );
        let events = parse_sse(&r.text());
        let cid = events[0].1["conversation_id"].as_str().unwrap().to_string();
        let done = events
            .iter()
            .find(|(e, _)| e == "done")
            .map(|(_, v)| v.clone())
            .expect("done event");
        assert_eq!(done["escalate"], json!(true));
        assert_eq!(done["reason"], json!("unsupported"));
        let tid = done["ticket_id"].as_str().unwrap();
        assert!(!tid.is_empty());

        let text = visible_text(&events);
        assert!(
            text.contains("Sure, let me look"),
            "expected the escalation preamble in {text:?}"
        );
        assert!(!text.contains("[[UNSUPPORTED]]"), "marker leaked: {text:?}");

        // Conversation flagged; ticket queued→sent via the capture sink.
        let conv = support_conversation::Entity::find_by_id(cid.clone())
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("conversation row");
        assert_eq!(conv.escalated, 1);
        let ticket = support_ticket::Entity::find()
            .filter(support_ticket::Column::ConversationId.eq(cid.clone()))
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("ticket row");
        assert_eq!(ticket.reason, "unsupported");
        assert_eq!(ticket.status, "sent");

        // The persisted assistant turn holds the STRIPPED answer.
        let assistant = support_message::Entity::find()
            .filter(support_message::Column::ConversationId.eq(cid.clone()))
            .filter(support_message::Column::Role.eq("assistant"))
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("assistant row");
        assert!(assistant.content.contains("Sure, let me look"));
        assert!(!assistant.content.contains("[[UNSUPPORTED]]"));

        let path = dir.path().join(format!("transcript-{tid}.txt"));
        assert!(path.exists(), "capture file must exist at {path:?}");
    })
    .await;
}

// ── 8. chat auto-escalates on low retrieval confidence ───────────────────

#[tokio::test]
#[serial]
async fn chat_low_confidence_auto_escalates() {
    test_lane();
    let dir = tempfile::tempdir().unwrap();
    set_capture_sink(dir.path());

    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7206, "student", 1, true).await;

        // Gibberish retrieves nothing → confidence 0.0 < CONFIDENCE_FLOOR.
        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer_for(7206, "student", &email, 1))
            .json(&json!({"message": "zzqq wwvv qqzz"}))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::OK,
            "chat failed (body: {})",
            r.text()
        );
        let events = parse_sse(&r.text());
        let cid = events[0].1["conversation_id"].as_str().unwrap().to_string();
        let done = events
            .iter()
            .find(|(e, _)| e == "done")
            .map(|(_, v)| v.clone())
            .expect("done event");
        assert_eq!(done["escalate"], json!(true));
        assert_eq!(done["reason"], json!("low_confidence"));

        let text = visible_text(&events);
        assert!(
            text.contains("test-lane answer; prompt-echo:"),
            "expected the echo answer in {text:?}"
        );

        let ticket = support_ticket::Entity::find()
            .filter(support_ticket::Column::ConversationId.eq(cid))
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("ticket row");
        assert_eq!(ticket.reason, "low_confidence");
        assert_eq!(ticket.status, "sent");
    })
    .await;
}

// ── 9. no sink configured → ticket recorded as failed ────────────────────

#[tokio::test]
#[serial]
async fn escalate_no_sink_records_failed_ticket() {
    set_no_sink();
    test_lane();

    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        // Safe to reuse 7201: config/test.yaml uses sqlite::memory:, so each
        // app boot gets a fresh database — no cross-test residue.
        let email = seed_user(&ctx, 7201, "student", 3, true).await;
        let bearer = bearer_for(7201, "student", &email, 3);

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer.clone())
            .json(&json!({"message": "What is FSRS?"}))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::OK,
            "chat failed (body: {})",
            r.text()
        );
        let events = parse_sse(&r.text());
        let cid = events[0].1["conversation_id"].as_str().unwrap().to_string();

        // With no sink the escalation still answers 200, but the ticket is
        // persisted as `failed` with the diagnostic delivery error.
        let r = server
            .post("/api/v1/support/escalate")
            .add_header("Authorization", bearer)
            .json(&json!({"conversation_id": cid}))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::OK,
            "escalate failed (body: {})",
            r.text()
        );
        let body: Value = serde_json::from_str(&r.text()).unwrap();
        assert_eq!(body["emailed"], json!(false));
        let tid = body["ticket_id"].as_str().unwrap().to_string();

        let ticket = support_ticket::Entity::find_by_id(tid)
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("ticket row must exist");
        assert_eq!(ticket.status, "failed");
        let err = ticket.error.expect("failed ticket must record an error");
        assert!(
            err.contains("no ticket sink configured"),
            "unexpected error text: {err}"
        );
    })
    .await;
}
