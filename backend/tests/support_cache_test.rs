//! T-358 — conversation-answer cache end-to-end tests.
//!
//! Contract under test (against the `test` LLM lane):
//! - A prior non-escalated Q&A in the same account is served from cache on a
//!   repeated question: the visible answer is the cached text (NOT the LLM
//!   lane's `test-lane answer` signature) and the `done` event carries
//!   `cached: true` + `cached_from` (the prior conversation id).
//! - An unrelated question misses the cache and falls through to the live
//!   path (the LLM lane answers, no `cached` provenance).
//! - A prior conversation that escalated (`escalated = 1`) is never a cache
//!   source: the identical question goes to the LLM lane.
//!
//! Every test is `#[serial]` because `ANKITOV_SUPPORT_LLM` is process-global.
//! nextest runs each test in its own process; `cargo test` threads them.

use axum::http::StatusCode;
use backend::models::entities::{support_conversation, support_message, user};
use loco_rs::testing;
use sea_orm::{EntityTrait, Set};
use serde_json::{json, Value};
use serial_test::serial;

const LLM_ENV: &str = "ANKITOV_SUPPORT_LLM";
const LLM_BASE_URL_ENV: &str = "ANKITOV_SUPPORT_LLM_BASE_URL";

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
    let email = format!("t358-{id}@test.edu");
    user::Entity::insert(user::ActiveModel {
        id: Set(id),
        username: Set(format!("t358-{id}")),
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

/// Seed one prior conversation (`escalated` chosen by the caller) with one
/// user turn and one grounded assistant turn (with a sources payload, as the
/// live path persists them).
async fn seed_prior_qa(
    ctx: &loco_rs::app::AppContext,
    user_id: i64,
    conversation_id: &str,
    escalated: i32,
    question: &str,
    answer: &str,
) {
    let now = chrono::Utc::now().timestamp();
    support_conversation::Entity::insert(support_conversation::ActiveModel {
        id: Set(conversation_id.to_string()),
        user_id: Set(user_id),
        escalated: Set(escalated),
        created_at: Set(now),
        updated_at: Set(now),
    })
    .exec(&ctx.db)
    .await
    .unwrap();
    support_message::Entity::insert(support_message::ActiveModel {
        id: Set(format!("{conversation_id}-u")),
        conversation_id: Set(conversation_id.to_string()),
        role: Set("user".to_string()),
        content: Set(question.to_string()),
        confidence: Set(None),
        sources: Set(None),
        created_at: Set(now),
    })
    .exec(&ctx.db)
    .await
    .unwrap();
    support_message::Entity::insert(support_message::ActiveModel {
        id: Set(format!("{conversation_id}-a")),
        conversation_id: Set(conversation_id.to_string()),
        role: Set("assistant".to_string()),
        content: Set(answer.to_string()),
        confidence: Set(Some(0.9)),
        sources: Set(Some(
            r#"[{"id":"faq-1","title":"FSRS FAQ","url":"https://ankitov.com/support#fsrs"}]"#
                .to_string(),
        )),
        created_at: Set(now + 1),
    })
    .exec(&ctx.db)
    .await
    .unwrap();
}

// ── 1. Cache hit: repeated question, zero LLM lane work ───────────────────

#[tokio::test]
#[serial]
async fn cache_hit_serves_without_llm() {
    set_llm(Some("test"));
    std::env::remove_var(LLM_BASE_URL_ENV);
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7111, "student", 0, true).await;
        let bearer = bearer_for(7111, "student", &email, 0);

        seed_prior_qa(
            &ctx,
            7111,
            "t358-conv-prior",
            0,
            "What is FSRS?",
            "FSRS is a modern spaced-repetition scheduling algorithm; AnkiTov uses it for every student deck.",
        )
        .await;

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "What is FSRS?" }))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::OK,
            "cache hit must still 200 (body: {})",
            r.text()
        );

        let events = parse_sse(&r.text());
        let answer = visible_text(&events);
        assert!(
            !answer.contains("test-lane answer"),
            "cache hit must not invoke the LLM lane: {answer}"
        );
        assert!(
            answer.contains("FSRS is a modern spaced-repetition"),
            "cache hit must serve the cached answer: {answer}"
        );

        let done = events.last().expect("done event");
        assert_eq!(done.0, "done");
        assert_eq!(done.1["cached"], true, "done: {}", done.1);
        assert_eq!(done.1["cached_from"], "t358-conv-prior");
        assert_eq!(done.1["escalate"], false);
        assert!(done.1["ticket_id"].is_null());
        // Exact normalized match → the exact-match score, not an LLM estimate.
        assert_eq!(done.1["confidence"].as_f64().unwrap(), 0.95);
    })
    .await;
}

// ── 2. Cache miss: unrelated question falls through to the live path ──────

#[tokio::test]
#[serial]
async fn cache_miss_falls_through() {
    set_llm(Some("test"));
    std::env::remove_var(LLM_BASE_URL_ENV);
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7112, "student", 0, true).await;
        let bearer = bearer_for(7112, "student", &email, 0);

        seed_prior_qa(
            &ctx,
            7112,
            "t358-conv-miss",
            0,
            "What is FSRS?",
            "FSRS is a modern spaced-repetition scheduling algorithm.",
        )
        .await;

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "How do I install AnkiTov on my own server?" }))
            .await;
        assert_eq!(r.status_code(), StatusCode::OK);

        let events = parse_sse(&r.text());
        let answer = visible_text(&events);
        assert!(
            answer.contains("test-lane answer"),
            "cache miss must fall through to the live path: {answer}"
        );
        let done = events.last().expect("done event");
        assert_eq!(done.0, "done");
        assert!(
            done.1["cached"].is_null(),
            "live path must not carry cached provenance: {}",
            done.1
        );
    })
    .await;
}

// ── 3. Escalated conversations are never cache sources ────────────────────

#[tokio::test]
#[serial]
async fn escalated_conversation_excluded() {
    set_llm(Some("test"));
    std::env::remove_var(LLM_BASE_URL_ENV);
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7113, "student", 0, true).await;
        let bearer = bearer_for(7113, "student", &email, 0);

        seed_prior_qa(
            &ctx,
            7113,
            "t358-conv-escalated",
            1,
            "What is FSRS?",
            "FSRS is a modern spaced-repetition scheduling algorithm.",
        )
        .await;

        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "What is FSRS?" }))
            .await;
        assert_eq!(r.status_code(), StatusCode::OK);

        let events = parse_sse(&r.text());
        let answer = visible_text(&events);
        assert!(
            answer.contains("test-lane answer"),
            "escalated history must not be a cache source: {answer}"
        );
        let done = events.last().expect("done event");
        assert!(
            done.1["cached"].is_null(),
            "escalated exclusion must not mark cached: {}",
            done.1
        );
    })
    .await;
}
