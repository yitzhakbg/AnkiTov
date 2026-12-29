//! Registered-customer AI support chat (T-346).
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md`.
//!
//! - `GET /api/v1/support/session` — probe the widget calls on load. The
//!   widget only renders on `200 {"enabled": true, ...}`; an anonymous caller
//!   gets `401` from the session gate, so the widget is dark for visitors.
//! - `POST /api/v1/support/chat` — streaming RAG answer (SSE); Slice 3.
//! - `POST /api/v1/support/escalate` — open a support ticket (email with the
//!   full transcript attached); Slice 4.
//!
//! Every route under `/api/v1/support` is session-gated (Bearer or the
//! HttpOnly cookie, with the cookie's CSRF origin check) with **no** role
//! gate — see `middleware::auth::is_support_path`. Support paths are
//! deliberately outside `/management` so students (registered customers)
//! can reach them.

use axum::extract::Extension;
use axum::http::{header, StatusCode};
use loco_rs::prelude::*;

use crate::middleware::auth::AuthUser;
use crate::services::support;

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

/// `GET /api/v1/support/session` — is the support chat enabled for this
/// caller? `enabled: false` when no LLM lane is configured (dark default);
/// `enabled: true` plus the caller's non-sensitive identity when it is.
async fn support_session(Extension(user): Extension<AuthUser>) -> Response {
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

/// `POST /api/v1/support/chat` — implemented in Slice 3.
async fn support_chat() -> Response {
    if !support::enabled() {
        return json_no_store(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "support_disabled" }),
        );
    }
    json_no_store(
        StatusCode::NOT_IMPLEMENTED,
        serde_json::json!({ "error": "not_implemented" }),
    )
}

/// `POST /api/v1/support/escalate` — implemented in Slice 4.
async fn support_escalate() -> Response {
    if !support::enabled() {
        return json_no_store(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "support_disabled" }),
        );
    }
    json_no_store(
        StatusCode::NOT_IMPLEMENTED,
        serde_json::json!({ "error": "not_implemented" }),
    )
}
