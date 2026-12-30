//! T-358 — pre-sales scope guardrail end-to-end test.
//!
//! Contract under test (against the `test` LLM lane): an out-of-pre-sales
//! question (existing-installation help, account/billing trouble,
//! troubleshooting, bug reports, feature requests) must yield the visible
//! `hello@ankitov.com` hand-off — not an invented answer, not a silent
//! escalation, not a ticket. The conversation stays non-escalated, so it
//! remains a legitimate cache source for future pre-sales turns.

use axum::http::StatusCode;
use backend::models::entities::{support_conversation, support_ticket, user};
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

// ── Out-of-scope question → hello@ hand-off, no ticket, no escalation ─────

#[tokio::test]
#[serial]
async fn out_of_scope_yields_hello_handoff() {
    set_llm(Some("test"));
    std::env::remove_var(LLM_BASE_URL_ENV);
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 7114, "student", 0, true).await;
        let bearer = bearer_for(7114, "student", &email, 0);

        // "OUT-OF-SCOPE-NOW" is the test lane's out-of-scope trigger: the
        // lane replies with the visible prefix + the [[OUT_OF_SCOPE]] marker
        // exactly as a scope-contracted prompt would.
        let r = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer)
            .json(&json!({ "message": "OUT-OF-SCOPE-NOW my installation is broken" }))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::OK,
            "out-of-scope must still 200 (body: {})",
            r.text()
        );

        let events = parse_sse(&r.text());
        let answer = visible_text(&events);
        assert!(
            answer.contains("hello@ankitov.com"),
            "out-of-scope must hand off to hello@ankitov.com: {answer}"
        );
        assert!(
            !answer.contains("test-lane answer"),
            "out-of-scope must not serve an invented answer: {answer}"
        );

        let done = events.last().expect("done event");
        assert_eq!(done.0, "done");
        assert_eq!(
            done.1["reason"], "out_of_scope",
            "done reason must name out_of_scope: {}",
            done.1
        );
        assert_eq!(
            done.1["escalate"], false,
            "out-of-scope must never escalate silently: {}",
            done.1
        );
        assert!(done.1["ticket_id"].is_null(), "done: {}", done.1);

        // The meta event carries the conversation id for the state checks.
        let meta = events
            .iter()
            .find(|(e, _)| e == "meta")
            .expect("meta event");
        let conversation_id = meta.1["conversation_id"].as_str().expect("conv id");

        // No ticket was opened for a scope hand-off.
        let tickets = support_ticket::Entity::find()
            .all(&ctx.db)
            .await
            .unwrap();
        assert!(
            tickets.is_empty(),
            "out-of-scope must not open a ticket: {tickets:?}"
        );

        // The conversation stays non-escalated — it remains a legitimate
        // cache source for future pre-sales turns.
        let conversation = support_conversation::Entity::find_by_id(conversation_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("conversation row");
        assert_eq!(
            conversation.escalated, 0,
            "out-of-scope conversation must stay cacheable"
        );
    })
    .await;
}
