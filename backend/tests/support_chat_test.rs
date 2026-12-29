//! T-346 Slice 3 — streaming support chat end-to-end tests.
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md` (Slice 3).
//!
//! Contract under test (against the `test` LLM lane):
//! - `POST /api/v1/support/chat` streams `text/event-stream` frames:
//!   `meta` (conversation/message ids) → `delta`* (visible text) → `done`
//!   (conversation/message ids, confidence, sources, escalate, ticket_id).
//! - Retrieval sources ride the `done` event and persist on the assistant
//!   row; the current user message persists BEFORE the stream starts.
//! - Conversation ownership: another user's `conversation_id` → 404.
//! - Input validation: empty / >2000-char messages → 400 `invalid_message`.
//! - Rate limit: 20 chats / 300 s per user → 429 with `retry-after`.
//! - Dark lane → 503 `support_disabled`; upstream failure → 502
//!   `llm_unavailable` with the user message still persisted.
//!
//! Every test is `#[serial]` because `ANKITOV_SUPPORT_LLM` is process-global.
//! nextest runs each test in its own process; `cargo test` threads them.

use axum::http::StatusCode;
use backend::models::entities::{support_conversation, support_message, user};
use loco_rs::testing;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use serde_json::{json, Value};
use serial_test::serial;

const LLM_ENV: &str = "ANKITOV_SUPPORT_LLM";
const LLM_BASE_URL_ENV: &str = "ANKITOV_SUPPORT_LLM_BASE_URL";

// ── Helpers (mirrored from support_auth_test.rs) ──────────────────────────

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

// ── 1. Happy stream: meta → delta* → done ─────────────────────────────────

#[tokio::test]
#[serial]
async fn chat_streams_meta_deltas_and_done() {
    set_llm(Some("test"));
    std::env::remove_var(LLM_BASE_URL_ENV);
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7101, "student", 0, true).await;
        let bearer = bearer_for(7101, "student", &email, 0);

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "What is FSRS?" }))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::OK,
            "chat must 200 with the test lane (body: {})",
            r.text()
        );
        let ct_hv = r.header("content-type");
        let ct = ct_hv.to_str().unwrap_or_default();
        assert!(
            ct.contains("text/event-stream"),
            "chat must stream SSE, got content-type {ct:?}"
        );

        let events = parse_sse(&r.text());
        assert_eq!(events.first().map(|(e, _)| e.as_str()), Some("meta"));
        let meta = &events[0].1;
        assert!(meta["conversation_id"].is_string(), "meta.conversation_id: {meta}");
        assert!(meta["message_id"].is_string(), "meta.message_id: {meta}");

        let deltas: Vec<&(String, Value)> =
            events.iter().filter(|(e, _)| e == "delta").collect();
        assert_eq!(deltas.len(), 2, "test lane splits the answer into 2 deltas");

        let answer = visible_text(&events);
        assert!(
            answer.contains("test-lane answer; prompt-echo:"),
            "answer must carry the test-lane marker: {answer}"
        );
        assert!(
            answer.contains("user said: What is FSRS?"),
            "answer must echo the user turn: {answer}"
        );

        let done = events.last().expect("done event");
        assert_eq!(done.0, "done", "last event must be done");
        assert_eq!(done.1["conversation_id"], meta["conversation_id"]);
        assert_eq!(done.1["message_id"], meta["message_id"]);
        assert_eq!(done.1["escalate"], false, "grounded answer must not escalate");
        assert!(done.1["ticket_id"].is_null());
        assert!(done.1["confidence"].is_number());
        assert!(done.1["sources"].is_array());
    })
    .await;
}

// ── 2. RAG: sources ride the done event ───────────────────────────────────

#[tokio::test]
#[serial]
async fn chat_rag_sources_from_kb() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7102, "student", 0, true).await;
        let bearer = bearer_for(7102, "student", &email, 0);

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "How do I install AnkiTov on my own server?" }))
            .await;
        assert_eq!(r.status_code(), StatusCode::OK);

        let events = parse_sse(&r.text());
        let done = events.last().expect("done event");
        assert_eq!(done.0, "done");
        let sources = done.1["sources"].as_array().expect("sources array");
        assert!(
            sources.iter().any(|s| {
                s["url"] == "https://ankitov.com/support#install-selfhost"
                    && s["title"] == "How do I install AnkiTov on my own server?"
            }),
            "done.sources must cite the self-host FAQ entry, got: {sources:?}"
        );
        assert_eq!(done.1["escalate"], false);
        assert!(done.1["ticket_id"].is_null());

        // No ticket may exist for a grounded answer.
        let tickets = backend::models::entities::support_ticket::Entity::find()
            .all(&ctx.db)
            .await
            .unwrap();
        assert!(
            tickets.is_empty(),
            "grounded answer must not open tickets, got: {tickets:?}"
        );
    })
    .await;
}

// ── 3. Persistence: conversation + user + assistant rows ──────────────────

#[tokio::test]
#[serial]
async fn chat_persists_user_and_assistant_messages() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7103, "student", 0, true).await;
        let bearer = bearer_for(7103, "student", &email, 0);

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "What is spaced repetition?" }))
            .await;
        assert_eq!(r.status_code(), StatusCode::OK);
        let events = parse_sse(&r.text());
        let cid = events[0].1["conversation_id"].as_str().unwrap().to_string();
        let answer = visible_text(&events);
        assert!(!answer.is_empty());

        let conv = support_conversation::Entity::find_by_id(cid.clone())
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("conversation row persisted");
        assert_eq!(conv.user_id, 7103);
        assert_eq!(conv.escalated, 0);

        let rows = support_message::Entity::find()
            .filter(support_message::Column::ConversationId.eq(cid.clone()))
            .order_by_asc(support_message::Column::CreatedAt)
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "user + assistant rows, got: {rows:?}");

        let user_row = &rows[0];
        assert_eq!(user_row.role, "user");
        assert_eq!(user_row.content, "What is spaced repetition?");
        assert!(user_row.confidence.is_none(), "user rows carry no confidence");
        assert!(user_row.sources.is_none(), "user rows carry no sources");

        let assistant_row = &rows[1];
        assert_eq!(assistant_row.role, "assistant");
        assert_eq!(assistant_row.content, answer, "assistant row stores visible text");
        let conf = assistant_row.confidence.expect("assistant rows carry confidence");
        assert!((0.0..=1.0).contains(&conf), "confidence in [0,1], got {conf}");

        let sources_json = assistant_row.sources.clone().expect("assistant rows carry sources");
        let parsed: Value = serde_json::from_str(&sources_json)
            .expect("sources column is a JSON array string");
        assert!(parsed.is_array());
        for entry in parsed.as_array().unwrap() {
            assert!(entry["title"].is_string(), "source entry shape: {entry}");
            assert!(entry["url"].is_string(), "source entry shape: {entry}");
        }
    })
    .await;
}

// ── 4. Follow-up in the same conversation carries history ─────────────────

#[tokio::test]
#[serial]
async fn chat_follow_up_carries_history() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7104, "student", 0, true).await;
        let bearer = bearer_for(7104, "student", &email, 0);

        let r1 = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer.clone())
            .json(&json!({ "message": "First message alpha" }))
            .await;
        assert_eq!(r1.status_code(), StatusCode::OK);
        let events1 = parse_sse(&r1.text());
        let cid = events1[0].1["conversation_id"].as_str().unwrap().to_string();

        let r2 = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "conversation_id": cid, "message": "Second message beta" }))
            .await;
        assert_eq!(r2.status_code(), StatusCode::OK);
        let events2 = parse_sse(&r2.text());
        assert_eq!(
            events2[0].1["conversation_id"].as_str().unwrap(),
            cid,
            "follow-up stays in the same conversation"
        );
        let answer2 = visible_text(&events2);
        assert!(
            answer2.contains("user said: First message alpha"),
            "the LLM turns must include the first user message: {answer2}"
        );
        // The current question is the final turn of the LLM request (the
        // unsupported-marker trigger reads the LAST user turn), so it echoes
        // after the earlier history.
        assert!(
            answer2.contains("|| Second message beta"),
            "the LLM turns must end with the current user message: {answer2}"
        );
    })
    .await;
}

// ── 5. Another user's conversation_id → 404 ───────────────────────────────

#[tokio::test]
#[serial]
async fn chat_unknown_conversation_is_404() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email_a = seed_user(&ctx, 7105, "student", 0, true).await;
        let bearer_a = bearer_for(7105, "student", &email_a, 0);
        let email_b = seed_user(&ctx, 7106, "student", 0, true).await;

        // A conversation row owned by user B.
        let now = chrono::Utc::now().timestamp();
        let foreign_cid = "t346-conv-owned-by-b";
        support_conversation::Entity::insert(support_conversation::ActiveModel {
            id: Set(foreign_cid.to_string()),
            user_id: Set(7106),
            escalated: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
        })
        .exec(&ctx.db)
        .await
        .unwrap();

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer_a)
            .json(&json!({ "conversation_id": foreign_cid, "message": "hi" }))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::NOT_FOUND,
            "another user's conversation must 404 (body: {})",
            r.text()
        );
        let body: Value = serde_json::from_str(&r.text()).unwrap();
        assert_eq!(body["error"], "conversation_not_found");
        let _ = email_b;
    })
    .await;
}

// ── 6. Input validation: empty and oversized messages ─────────────────────

#[tokio::test]
#[serial]
async fn chat_rejects_empty_and_oversized_messages() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7107, "student", 0, true).await;
        let bearer = bearer_for(7107, "student", &email, 0);

        for bad in ["", "   "] {
            let r = server
                .post("/api/v1/support/chat")
                .add_header("Authorization", bearer.clone())
                .json(&json!({ "message": bad }))
                .await;
            assert_eq!(r.status_code(), StatusCode::BAD_REQUEST, "empty {bad:?}");
            let body: Value = serde_json::from_str(&r.text()).unwrap();
            assert_eq!(body["error"], "invalid_message");
        }

        // 2001 chars exceeds MAX_MESSAGE_CHARS (2000, counted in chars()).
        let oversized = "a".repeat(2001);
        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": oversized }))
            .await;
        assert_eq!(r.status_code(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_str(&r.text()).unwrap();
        assert_eq!(body["error"], "invalid_message");
    })
    .await;
}

// ── 7. Rate limit: 20 chats / 300 s per user ──────────────────────────────

#[tokio::test]
#[serial]
async fn chat_rate_limited_after_twenty_posts() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7199, "student", 0, true).await;
        let bearer = bearer_for(7199, "student", &email, 0);

        for i in 0..21 {
            let r = server
                .post("/api/v1/support/chat")
                .add_header("Authorization", bearer.clone())
                .json(&json!({ "message": format!("question number {i}") }))
                .await;
            if i < 20 {
                assert_eq!(
                    r.status_code(),
                    StatusCode::OK,
                    "chat {i} must pass the limit (body: {})",
                    r.text()
                );
            } else {
                assert_eq!(r.status_code(), StatusCode::TOO_MANY_REQUESTS);
                let ra_hv = r.header("retry-after");
                let retry_after = ra_hv.to_str().unwrap_or_default();
                assert!(
                    !retry_after.is_empty(),
                    "429 must carry a retry-after header"
                );
                let body: Value = serde_json::from_str(&r.text()).unwrap();
                assert_eq!(body["error"], "rate_limited");
                assert!(body["retry_after_secs"].is_number());
            }
        }
    })
    .await;
}

// ── 8. Dark lane → 503 support_disabled ───────────────────────────────────

#[tokio::test]
#[serial]
async fn chat_disabled_lane_is_503() {
    set_llm(None);
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7108, "student", 0, true).await;
        let bearer = bearer_for(7108, "student", &email, 0);

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "hello" }))
            .await;
        assert_eq!(r.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = serde_json::from_str(&r.text()).unwrap();
        assert_eq!(body["error"], "support_disabled");
    })
    .await;
}

// ── 9. Upstream failure → 502, user message still persisted ───────────────

#[tokio::test]
#[serial]
async fn chat_upstream_failure_is_502_but_user_message_persisted() {
    set_llm(Some("openai_compat"));
    // A base URL whose TCP connect is refused immediately (port 9 discard).
    std::env::set_var(LLM_BASE_URL_ENV, "http://127.0.0.1:9");
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7109, "student", 0, true).await;
        let bearer = bearer_for(7109, "student", &email, 0);

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "unreachable upstream question" }))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::BAD_GATEWAY,
            "dead upstream must 502 (body: {})",
            r.text()
        );
        let body: Value = serde_json::from_str(&r.text()).unwrap();
        assert_eq!(body["error"], "llm_unavailable");

        // The user message was persisted BEFORE the upstream call.
        let convs = support_conversation::Entity::find()
            .filter(support_conversation::Column::UserId.eq(7109))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(convs.len(), 1, "conversation persisted before the stream");
        let cid = convs[0].id.clone();
        let rows = support_message::Entity::find()
            .filter(support_message::Column::ConversationId.eq(cid))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "only the user row exists after a 502");
        assert_eq!(rows[0].role, "user");
        assert_eq!(rows[0].content, "unreachable upstream question");

        std::env::remove_var(LLM_BASE_URL_ENV);
    })
    .await;
}

// ── 10. Live-lane smoke (manual: #[ignore], needs a real endpoint) ────────

#[tokio::test]
#[ignore = "live-lane smoke: run with ANKITOV_SUPPORT_LLM_BASE_URL/_MODEL/_API_KEY set"]
#[serial]
async fn support_live_lane_smoke() {
    let base = std::env::var("ANKITOV_SUPPORT_LLM_BASE_URL").unwrap_or_default();
    if base.trim().is_empty() {
        eprintln!("support_live_lane_smoke: no ANKITOV_SUPPORT_LLM_BASE_URL, skipping");
        return;
    }
    set_llm(Some("openai_compat"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7110, "student", 0, true).await;
        let bearer = bearer_for(7110, "student", &email, 0);
        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "How do I install AnkiTov on my own server?" }))
            .await;
        assert_eq!(r.status_code(), StatusCode::OK, "body: {}", r.text());
        let events = parse_sse(&r.text());
        let answer = visible_text(&events);
        eprintln!("live answer: {answer}");
        assert!(!answer.is_empty(), "live lane produced no visible text");
    })
    .await;
}
