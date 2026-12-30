//! Registered-customer AI support chat (T-346).
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md`.
//!
//! - `GET /api/v1/support/session` — probe the widget calls on load. The
//!   widget only renders on `200 {"enabled": true, ...}`; an anonymous caller
//!   gets `401` from the session gate, so the widget is dark for visitors.
//! - `POST /api/v1/support/chat` — streaming RAG answer over Server-Sent
//!   Events. The customer's message is persisted before streaming; the
//!   assistant answer is persisted after the stream ends (partially on
//!   upstream failure). Grounding failure (`[[UNSUPPORTED]]` marker or a
//!   retrieval confidence below [`CONFIDENCE_FLOOR`]) automatically opens a
//!   support ticket with the full transcript.
//! - `POST /api/v1/support/escalate` — open a support ticket (email with the
//!   full transcript attached) at the customer's explicit request.
//!
//! Every route under `/api/v1/support` is session-gated (Bearer or the
//! HttpOnly cookie, with the cookie's CSRF origin check) with **no** role
//! gate — see `middleware::auth::is_support_path`. Support paths are
//! deliberately outside `/management` so students (registered customers)
//! can reach them.

use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Extension, Json, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use loco_rs::prelude::*;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};

use crate::middleware::auth::AuthUser;
use crate::models::entities::support_conversation as conv_entity;
use crate::models::entities::support_message as msg_entity;
use crate::services::rate_limit;
use crate::services::support::{self, cache, escalation, kb, llm, prompt};
use crate::services::support::kb::Retriever;

/// API routes (mounted under `/api/v1`).
pub fn routes() -> Routes {
    Routes::new()
        .add("/support/session", get(support_session))
        .add("/support/chat", post(support_chat))
        .add("/support/escalate", post(support_escalate))
}

fn json_no_store(code: StatusCode, body: serde_json::Value) -> Response {
    (
        code,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        axum::Json(body),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Request bodies
// ---------------------------------------------------------------------------

/// `POST /api/v1/support/chat` request body.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct SupportChatRequest {
    /// Existing conversation to continue. Omitted (or empty) starts a new
    /// conversation; a non-empty id must belong to the caller.
    #[serde(default)]
    pub conversation_id: Option<String>,
    /// The customer's message (trimmed; max [`MAX_MESSAGE_CHARS`] chars).
    pub message: String,
}

/// `POST /api/v1/support/escalate` request body.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct SupportEscalateRequest {
    /// The conversation whose transcript ships with the ticket. Must belong
    /// to the caller.
    pub conversation_id: String,
}

// ---------------------------------------------------------------------------
// Tuning constants
// ---------------------------------------------------------------------------

/// Retrieval confidence below which an answer is treated as ungrounded and
/// the turn auto-escalates to a human.
///
/// The BM25 retriever normalizes scores to `raw / (raw + 2.5)`. One weak
/// lexical match lands around 0.038; a real topical match clears 0.2. Below
/// 0.05 means retrieval effectively found nothing, so the answer is almost
/// certainly not grounded in the docs.
pub const CONFIDENCE_FLOOR: f64 = 0.05;

/// Maximum accepted customer message length (chars, post-trim).
const MAX_MESSAGE_CHARS: usize = 2_000;
/// Chat rate limit: 20 questions per 5 minutes per user.
const CHAT_LIMIT: u32 = 20;
const CHAT_WINDOW: Duration = Duration::from_secs(300);
/// Escalation rate limit: 5 tickets per hour per user.
const ESCALATE_LIMIT: u32 = 5;
const ESCALATE_WINDOW: Duration = Duration::from_secs(3600);
/// Prior turns replayed to the model as conversation context.
const HISTORY_TURNS: u64 = 12;
/// Total characters of replayed history (newest turns win).
const HISTORY_CHAR_BUDGET: usize = 4_000;

// ---------------------------------------------------------------------------
// Session probe
// ---------------------------------------------------------------------------

/// `GET /api/v1/support/session` — is the support chat enabled for this
/// caller? `enabled: false` when no LLM lane is configured (dark default);
/// `enabled: true` plus the caller's non-sensitive identity when it is.
#[utoipa::path(
    get,
    path = "/support/session",
    responses(
        (status = 200, description = "Support availability and caller identity"),
        (status = 401, description = "No valid session credential"),
    ),
    tag = "Support"
)]
pub async fn support_session(Extension(user): Extension<AuthUser>) -> Response {
    if !support::enabled() {
        return json_no_store(StatusCode::OK, serde_json::json!({ "enabled": false }));
    }
    json_no_store(
        StatusCode::OK,
        serde_json::json!({
            "enabled": true,
            "user": { "id": user.id, "email": user.email, "role": user.role },
        }),
    )
}

// ---------------------------------------------------------------------------
// Streaming chat
// ---------------------------------------------------------------------------

/// `POST /api/v1/support/chat` — streaming RAG answer (SSE).
///
/// Event sequence: `meta` (conversation + prospective assistant message id),
/// zero or more `delta` (`text`), then exactly one of `done` (with
/// confidence, sources and escalation outcome) or `error` (upstream LLM
/// failure; any partial answer is persisted first).
#[utoipa::path(
    post,
    path = "/support/chat",
    responses(
        (status = 200, description = "SSE stream: meta/delta/done or meta/delta/error events", content_type = "text/event-stream"),
        (status = 400, description = "Missing, empty or oversized message"),
        (status = 401, description = "No valid session credential"),
        (status = 404, description = "Unknown conversation_id"),
        (status = 429, description = "Rate limited (20 questions / 5 min)"),
        (status = 500, description = "Storage failure"),
        (status = 502, description = "Upstream LLM could not be started"),
        (status = 503, description = "Support disabled or retrieval not configured"),
    ),
    tag = "Support"
)]
pub async fn support_chat(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Json(body): Json<SupportChatRequest>,
) -> Response {
    if !support::enabled() {
        return json_no_store(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "support_disabled" }),
        );
    }

    let message = body.message.trim();
    if message.is_empty() || message.chars().count() > MAX_MESSAGE_CHARS {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "invalid_message" }),
        );
    }

    match rate_limit::hit(&format!("support-chat-{}", user.id), CHAT_LIMIT, CHAT_WINDOW) {
        rate_limit::Decision::Limited { retry_after_secs } => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [
                    (header::CACHE_CONTROL, "no-store".to_string()),
                    (header::PRAGMA, "no-cache".to_string()),
                    (header::RETRY_AFTER, retry_after_secs.to_string()),
                ],
                axum::Json(serde_json::json!({
                    "error": "rate_limited",
                    "retry_after_secs": retry_after_secs,
                })),
            )
                .into_response();
        }
        rate_limit::Decision::Allowed => {}
    }

    // Fail fast on missing configuration before any DB mutation.
    let Some(lane) = support::llm_lane() else {
        return json_no_store(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "support_disabled" }),
        );
    };
    let Some(llm_impl) = llm::llm_for_lane(&lane) else {
        return json_no_store(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "support_disabled" }),
        );
    };
    let Some(retriever) = kb::Bm25Retriever::builtin() else {
        return json_no_store(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "retrieval_unavailable" }),
        );
    };

    // Resolve or create the conversation.
    let now = chrono::Utc::now().timestamp();
    let conversation_id = match body.conversation_id.as_deref().map(str::trim) {
        Some(id) if !id.is_empty() => {
            match conv_entity::Entity::find_by_id(id.to_string())
                .one(&ctx.db)
                .await
            {
                Ok(Some(model)) if model.user_id == user.id => model.id,
                Ok(_) => {
                    return json_no_store(
                        StatusCode::NOT_FOUND,
                        serde_json::json!({ "error": "conversation_not_found" }),
                    );
                }
                Err(_) => {
                    return json_no_store(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        serde_json::json!({ "error": "storage_failed" }),
                    );
                }
            }
        }
        _ => {
            let id = uuid::Uuid::new_v4().to_string();
            let row = conv_entity::ActiveModel {
                id: Set(id.clone()),
                user_id: Set(user.id),
                escalated: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
            };
            if row.insert(&ctx.db).await.is_err() {
                return json_no_store(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "error": "storage_failed" }),
                );
            }
            id
        }
    };

    // Conversation-answer cache (T-358): a prior grounded answer to the same
    // question in this account's non-escalated history is served directly —
    // no retrieval, no LLM lane call, provenance marked on the done event.
    // Misses fall through to the live path untouched.
    if let Some(hit) = cache::lookup(&ctx.db, user.id, message).await {
        return serve_cached_answer(&ctx, &user, conversation_id, message, hit).await;
    }

    // Retrieval + prompt assembly.
    let hits = retriever.retrieve(message, kb::DEFAULT_TOP_K);
    let mut excerpts: Vec<(String, String)> = Vec::with_capacity(hits.len());
    for hit in &hits {
        if let Some(chunk) = retriever.chunk(&hit.id) {
            excerpts.push((chunk.title.clone(), chunk.text.clone()));
        }
    }
    let confidence = hits.first().map(|h| h.score).unwrap_or(0.0);
    let sources: Vec<(String, String)> = hits
        .iter()
        .map(|h| (h.title.clone(), h.url.clone()))
        .collect();
    let system = prompt::build_system_prompt(message, &excerpts);
    let mut turns = history_turns(&ctx.db, &conversation_id).await;

    // The customer's question is on record before anything streams.
    let user_message_id = uuid::Uuid::new_v4().to_string();
    if persist_message(
        &ctx.db,
        &user_message_id,
        &conversation_id,
        "user",
        message,
        None,
        None,
        now,
    )
    .await
    .is_err()
    {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": "storage_failed" }),
        );
    }

    // The current question is the final turn of the LLM request (history was
    // snapshotted before the insert, so it is not duplicated).
    turns.push(llm::ChatTurn {
        role: "user",
        content: message.to_string(),
    });

    // Hand the stream to a driver task; axum streams whatever it sends.
    let assistant_message_id = uuid::Uuid::new_v4().to_string();
    let stream = match llm_impl.start(&system, &turns).await {
        Ok(stream) => stream,
        Err(msg) => {
            tracing::warn!("support chat LLM start failed (lane {lane}): {msg}");
            return json_no_store(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({ "error": "llm_unavailable" }),
            );
        }
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(16);
    let driver_ctx = ChatDriverContext {
        db: ctx.db.clone(),
        conversation_id,
        message_id: assistant_message_id,
        user_id: user.id,
        email: user.email.clone(),
        confidence,
        sources,
    };
    tokio::spawn(chat_driver(driver_ctx, stream, tx));

    let event_stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Sse::new(event_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Everything the cached-answer SSE driver task needs.
struct CachedAnswerContext {
    db: sea_orm::DatabaseConnection,
    conversation_id: String,
    message_id: String,
    user_id: i64,
    answer: String,
    sources: Vec<(String, String)>,
    /// Conversation the answer originally came from (provenance).
    cached_from: String,
    score: f64,
}

/// Serve a cache hit as an SSE stream. Mirrors the live path's contract —
/// the customer's question is persisted before streaming, the answer is
/// persisted as this conversation's assistant turn afterwards — but with
/// zero retrieval and zero LLM lane work, and no escalation logic (cached
/// hits come from conversations that provably never escalated).
async fn serve_cached_answer(
    ctx: &AppContext,
    user: &AuthUser,
    conversation_id: String,
    message: &str,
    hit: cache::CacheHit,
) -> Response {
    let now = chrono::Utc::now().timestamp();
    let user_message_id = uuid::Uuid::new_v4().to_string();
    if persist_message(
        &ctx.db,
        &user_message_id,
        &conversation_id,
        "user",
        message,
        None,
        None,
        now,
    )
    .await
    .is_err()
    {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": "storage_failed" }),
        );
    }

    let assistant_message_id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(16);
    tokio::spawn(cached_answer_driver(
        CachedAnswerContext {
            db: ctx.db.clone(),
            conversation_id,
            message_id: assistant_message_id,
            user_id: user.id,
            answer: hit.answer,
            sources: hit.sources,
            cached_from: hit.conversation_id,
            score: hit.score,
        },
        tx,
    ));

    let event_stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Sse::new(event_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Stream a cached answer: meta → delta chunks → done with `cached`
/// provenance. The answer is persisted as an assistant turn so this
/// conversation can itself become a future cache candidate.
async fn cached_answer_driver(
    ctx: CachedAnswerContext,
    tx: tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
) {
    let CachedAnswerContext {
        db,
        conversation_id,
        message_id,
        user_id: _,
        answer,
        sources,
        cached_from,
        score,
    } = ctx;

    let _ = tx
        .send(Ok(Event::default().event("meta").data(
            serde_json::json!({
                "conversation_id": conversation_id,
                "message_id": message_id,
            })
            .to_string(),
        )))
        .await;

    for chunk in chunk_text(&answer) {
        let _ = tx
            .send(Ok(Event::default().event("delta").data(
                serde_json::json!({ "text": chunk }).to_string(),
            )))
            .await;
    }

    let now = chrono::Utc::now().timestamp();
    if let Err(e) = persist_message(
        &db,
        &message_id,
        &conversation_id,
        "assistant",
        &answer,
        Some(score),
        Some(sources_payload(&sources)),
        now,
    )
    .await
    {
        tracing::warn!("support chat cache: assistant persist failed: {e:?}");
    }
    if let Err(e) = bump_conversation(&db, &conversation_id, 0, now).await {
        tracing::warn!("support chat cache: conversation update failed: {e}");
    }

    let sources_json: Vec<serde_json::Value> = sources
        .iter()
        .map(|(title, url)| serde_json::json!({ "title": title, "url": url }))
        .collect();
    let _ = tx
        .send(Ok(Event::default().event("done").data(
            serde_json::json!({
                "conversation_id": conversation_id,
                "message_id": message_id,
                "confidence": score,
                "sources": sources_json,
                "escalate": false,
                "reason": serde_json::Value::Null,
                "ticket_id": serde_json::Value::Null,
                "cached": true,
                "cached_from": cached_from,
            })
            .to_string(),
        )))
        .await;
}

/// Split text into ~[`MAX_CACHE_CHUNK`]-char chunks at whitespace boundaries
/// so cached-answer deltas mimic live streaming.
fn chunk_text(text: &str) -> Vec<String> {
    const MAX_CACHE_CHUNK: usize = 240;
    let mut chunks = Vec::new();
    let mut cur = String::new();
    for word in text.split_inclusive(char::is_whitespace) {
        if !cur.is_empty() && cur.chars().count() + word.chars().count() > MAX_CACHE_CHUNK {
            chunks.push(std::mem::take(&mut cur));
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// Everything the SSE driver task needs after the handler returns.
struct ChatDriverContext {
    db: sea_orm::DatabaseConnection,
    conversation_id: String,
    message_id: String,
    user_id: i64,
    email: String,
    confidence: f64,
    sources: Vec<(String, String)>,
}

/// Drive one chat answer end-to-end: relay deltas to the client, persist the
/// final (or partial) answer, open an escalation ticket when the turn is not
/// grounded, and hand out-of-scope questions to email with a visible
/// hello@ankitov.com reply (never an escalation). Sends `error` instead of
/// `done` on upstream failure.
async fn chat_driver(
    ctx: ChatDriverContext,
    mut stream: llm::LlmStream,
    tx: tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
) {
    let ChatDriverContext {
        db,
        conversation_id,
        message_id,
        user_id,
        email,
        confidence,
        sources,
    } = ctx;

    let _ = tx
        .send(Ok(Event::default().event("meta").data(
            serde_json::json!({
                "conversation_id": conversation_id,
                "message_id": message_id,
            })
            .to_string(),
        )))
        .await;

    let mut stripper = escalation::MarkerStripper::new();
    let mut visible = String::new();
    let mut raw = String::new();
    let mut llm_error: Option<String> = None;

    while let Some(ev) = stream.next().await {
        match ev {
            llm::LlmEvent::Delta(chunk) => {
                raw.push_str(&chunk);
                let shown = stripper.feed(&chunk);
                if !shown.is_empty() {
                    visible.push_str(&shown);
                    let _ = tx
                        .send(Ok(Event::default().event("delta").data(
                            serde_json::json!({ "text": shown }).to_string(),
                        )))
                        .await;
                }
            }
            llm::LlmEvent::Error(msg) => {
                llm_error = Some(msg);
                break;
            }
        }
    }

    let tail = stripper.finish();
    if !tail.is_empty() {
        visible.push_str(&tail);
        let _ = tx
            .send(Ok(Event::default().event("delta").data(
                serde_json::json!({ "text": tail }).to_string(),
            )))
            .await;
    }

    if let Some(msg) = llm_error {
        // Keep whatever the model managed to say before it died.
        if !visible.is_empty() {
            let now = chrono::Utc::now().timestamp();
            if let Err(e) = persist_message(
                &db,
                &message_id,
                &conversation_id,
                "assistant",
                &visible,
                Some(confidence),
                Some(sources_payload(&sources)),
                now,
            )
            .await
            {
                tracing::warn!("support chat: partial answer persist failed: {e}");
            }
        }
        let _ = tx
            .send(Ok(Event::default().event("error").data(
                serde_json::json!({ "code": "llm_error", "message": msg }).to_string(),
            )))
            .await;
        return;
    }

    // Success: decide grounding, persist, escalate when needed.
    // Out-of-scope (pre-sales scope contract) is checked first and is never
    // an escalation: the customer gets a concrete hand-off to email, no
    // ticket is opened, and the conversation stays cacheable (escalated
    // stays 0).
    let out_of_scope = raw.contains(prompt::OUT_OF_SCOPE_MARKER);
    let escalate_reason: Option<&'static str> = if out_of_scope {
        None
    } else if raw.contains(escalation::UNSUPPORTED_MARKER) {
        Some("unsupported")
    } else if confidence < CONFIDENCE_FLOOR {
        Some("low_confidence")
    } else {
        None
    };

    if out_of_scope {
        // The hand-off is one extra delta in the same stream, then part of
        // the persisted answer so it stays in the transcript.
        let _ = tx
            .send(Ok(Event::default().event("delta").data(
                serde_json::json!({ "text": prompt::OUT_OF_SCOPE_REPLY }).to_string(),
            )))
            .await;
        visible.push_str("\n\n");
        visible.push_str(prompt::OUT_OF_SCOPE_REPLY);
    }

    if !visible.is_empty() {
        let now = chrono::Utc::now().timestamp();
        if let Err(e) = persist_message(
            &db,
            &message_id,
            &conversation_id,
            "assistant",
            &visible,
            Some(confidence),
            Some(sources_payload(&sources)),
            now,
        )
        .await
        {
            tracing::warn!("support chat: answer persist failed: {e}");
        }
    }

    let mut ticket_id: Option<String> = None;
    if let Some(reason) = escalate_reason {
        match escalation::load_transcript(&db, &conversation_id).await {
            Ok(turns) => {
                let transcript = escalation::render_transcript(&conversation_id, &email, &turns);
                match escalation::open_ticket(
                    &db,
                    &conversation_id,
                    user_id,
                    &email,
                    reason,
                    transcript,
                )
                .await
                {
                    Ok(outcome) => ticket_id = Some(outcome.ticket_id),
                    Err(e) => {
                        tracing::warn!("support chat: auto-escalation failed: {e:?}");
                    }
                }
            }
            Err(e) => {
                tracing::warn!("support chat: transcript load failed: {e}");
            }
        }
    }

    // The conversation carries the escalation state either way.
    let escalated = i32::from(escalate_reason.is_some());
    let now = chrono::Utc::now().timestamp();
    if let Err(e) = bump_conversation(&db, &conversation_id, escalated, now).await {
        tracing::warn!("support chat: conversation update failed: {e}");
    }

    // The done event's reason names why the turn needed a human: for an
    // out-of-scope turn that is the scope hand-off itself, not an escalation.
    let done_reason: Option<&'static str> = if out_of_scope {
        Some("out_of_scope")
    } else {
        escalate_reason
    };

    let sources_json: Vec<serde_json::Value> = sources
        .iter()
        .map(|(title, url)| serde_json::json!({ "title": title, "url": url }))
        .collect();
    let _ = tx
        .send(Ok(Event::default().event("done").data(
            serde_json::json!({
                "conversation_id": conversation_id,
                "message_id": message_id,
                "confidence": confidence,
                "sources": sources_json,
                "escalate": escalate_reason.is_some(),
                "reason": done_reason,
                "ticket_id": ticket_id,
            })
            .to_string(),
        )))
        .await;
}

fn sources_payload(sources: &[(String, String)]) -> String {
    let payload: Vec<serde_json::Value> = sources
        .iter()
        .map(|(title, url)| serde_json::json!({ "title": title, "url": url }))
        .collect();
    serde_json::to_string(&payload).unwrap_or_else(|_| "[]".to_string())
}

// ---------------------------------------------------------------------------
// Explicit escalation
// ---------------------------------------------------------------------------

/// `POST /api/v1/support/escalate` — open a support ticket for an existing
/// conversation at the customer's request. Delivery failures never fail the
/// request: the ticket is recorded either way and `emailed` reports what
/// happened.
#[utoipa::path(
    post,
    path = "/support/escalate",
    responses(
        (status = 200, description = "Ticket recorded (emailed may be false on delivery failure)"),
        (status = 400, description = "Missing conversation_id"),
        (status = 401, description = "No valid session credential"),
        (status = 404, description = "Unknown conversation_id"),
        (status = 429, description = "Rate limited (5 tickets / hour)"),
        (status = 500, description = "Ticket recording failed"),
        (status = 503, description = "Support disabled"),
    ),
    tag = "Support"
)]
pub async fn support_escalate(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Json(body): Json<SupportEscalateRequest>,
) -> Response {
    if !support::enabled() {
        return json_no_store(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "support_disabled" }),
        );
    }

    let conversation_id = body.conversation_id.trim().to_string();
    if conversation_id.is_empty() {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "invalid_conversation" }),
        );
    }

    match rate_limit::hit(
        &format!("support-escalate-{}", user.id),
        ESCALATE_LIMIT,
        ESCALATE_WINDOW,
    ) {
        rate_limit::Decision::Limited { retry_after_secs } => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [
                    (header::CACHE_CONTROL, "no-store".to_string()),
                    (header::PRAGMA, "no-cache".to_string()),
                    (header::RETRY_AFTER, retry_after_secs.to_string()),
                ],
                axum::Json(serde_json::json!({
                    "error": "rate_limited",
                    "retry_after_secs": retry_after_secs,
                })),
            )
                .into_response();
        }
        rate_limit::Decision::Allowed => {}
    }

    match conv_entity::Entity::find_by_id(conversation_id.clone())
        .one(&ctx.db)
        .await
    {
        Ok(Some(model)) if model.user_id == user.id => {}
        Ok(_) => {
            return json_no_store(
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": "conversation_not_found" }),
            );
        }
        Err(_) => {
            return json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": "storage_failed" }),
            );
        }
    }

    let turns = match escalation::load_transcript(&ctx.db, &conversation_id).await {
        Ok(turns) => turns,
        Err(_) => {
            return json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": "storage_failed" }),
            );
        }
    };
    let transcript = escalation::render_transcript(&conversation_id, &user.email, &turns);

    match escalation::open_ticket(
        &ctx.db,
        &conversation_id,
        user.id,
        &user.email,
        "user_request",
        transcript,
    )
    .await
    {
        Ok(outcome) => json_no_store(
            StatusCode::OK,
            serde_json::json!({
                "ticket_id": outcome.ticket_id,
                "emailed": outcome.emailed,
            }),
        ),
        Err(_) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": "ticket_failed" }),
        ),
    }
}

// ---------------------------------------------------------------------------
// Persistence helpers
// ---------------------------------------------------------------------------

/// Replay up to [`HISTORY_TURNS`] prior turns (newest win, capped at
/// [`HISTORY_CHAR_BUDGET`] chars) in chronological order. Best-effort: a
/// storage error yields no history rather than failing the turn.
async fn history_turns(db: &sea_orm::DatabaseConnection, conversation_id: &str) -> Vec<llm::ChatTurn> {
    let Ok(rows) = msg_entity::Entity::find()
        .filter(msg_entity::Column::ConversationId.eq(conversation_id))
        .order_by_desc(msg_entity::Column::CreatedAt)
        .limit(HISTORY_TURNS)
        .all(db)
        .await
    else {
        return Vec::new();
    };

    let mut budget = HISTORY_CHAR_BUDGET;
    let mut turns: Vec<llm::ChatTurn> = Vec::new();
    for row in rows.iter() {
        // rows are newest-first; walk them newest-first and reverse at the end.
        let role: llm::Role = if row.role == "assistant" { "assistant" } else { "user" };
        let n = row.content.chars().count();
        if n > budget {
            if turns.is_empty() {
                // The newest message alone exceeds the budget: truncate it.
                let content: String = row.content.chars().take(budget).collect();
                turns.push(llm::ChatTurn { role, content });
            }
            break;
        }
        budget -= n;
        turns.push(llm::ChatTurn {
            role,
            content: row.content.clone(),
        });
    }
    turns.reverse();
    turns
}

async fn persist_message(
    db: &sea_orm::DatabaseConnection,
    id: &str,
    conversation_id: &str,
    role: &str,
    content: &str,
    confidence: Option<f64>,
    sources: Option<String>,
    now: i64,
) -> Result<(), DbErr> {
    let row = msg_entity::ActiveModel {
        id: Set(id.to_string()),
        conversation_id: Set(conversation_id.to_string()),
        role: Set(role.to_string()),
        content: Set(content.to_string()),
        confidence: Set(confidence),
        sources: Set(sources),
        created_at: Set(now),
    };
    row.insert(db).await.map(|_| ())
}

/// Bump `updated_at`, optionally marking the conversation escalated. Only
/// the touched columns are written.
async fn bump_conversation(
    db: &sea_orm::DatabaseConnection,
    conversation_id: &str,
    escalated: i32,
    now: i64,
) -> Result<(), DbErr> {
    let update = conv_entity::ActiveModel {
        id: Set(conversation_id.to_string()),
        escalated: Set(escalated),
        updated_at: Set(now),
        ..Default::default()
    };
    update.update(db).await.map(|_| ())
}
