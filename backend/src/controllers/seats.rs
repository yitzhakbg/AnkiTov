//! Student-facing seat endpoint — the durable entry (2026-12-09 durable-seat
//! flow, E2).
//!
//! `POST /api/v1/seats/start` is what a SIGNED-IN account calls to get into
//! its practice seat: it resolves the caller from the session JWT, applies
//! the caller's seat policy (kiosk level, telemetry email, per-class idle
//! override — see [`crate::services::seat_policy`]) and returns the live seat
//! URL + stream token. It is **idempotent** (E1): a page reload or a
//! double-click reports the SAME seat instead of spawning a second one, which
//! is what makes a seat outlive the click that created it.
//!
//! Design: `specs/design/2026-12-09-durable-seat-flow.md` §2 (durable flow)
//! and §6 E2. Non-goals kept: this is NOT the PWA (gated behind this
//! landing) and it does not touch the T-215 drill path.
//!
//! Auth: JWT-gated by `require_auth_for_seat_actions` in `app.rs`. The
//! management layer is path-scoped to `/api/v1/management` and does NOT
//! cover this prefix, so without that layer this route would be anonymous.
//! Any signed-in role may start its own seat — there is no path parameter, so
//! an account can never start another account's seat.
//!
//! Degradation mirrors `drill.rs` §3.5: capacity and spawn failures return a
//! uniform `503 {"status":"busy"}` (never an internal error dump, never a
//! slot oracle), and a concurrent start of the same account returns
//! `409 {"status":"starting"}` with a retry hint — the caller just retries
//! and gets the finished seat back.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use loco_rs::prelude::*;

use crate::middleware::auth::AuthUser;
use crate::services::seat_manager::{SeatError, SeatLaunch, SeatManager, SeatTier};

/// How long the client should wait before retrying a concurrent start
/// (staging a sandbox takes seconds, not minutes).
const STARTING_RETRY_MS: u64 = 1500;
/// How long the client should wait before retrying when no slot was free.
const BUSY_RETRY_SECS: u64 = 30;

/// POST /seats/start — start (or report) the CALLER's own seat.
#[utoipa::path(
    post,
    path = "/seats/start",
    responses(
        (status = 200, description = "Seat running (idempotent: an existing seat is reported, not restarted)"),
        (status = 401, description = "No valid session credential"),
        (status = 409, description = "A start for this account is already in flight — retry shortly"),
        (status = 503, description = "No free slot / spawn failure (uniform busy response)"),
    ),
    tag = "Seats"
)]
pub async fn start(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
) -> Response {
    // The caller IS the seat's student id — no path parameter, so this
    // endpoint cannot be pointed at someone else's seat.
    let student = user.id.to_string();

    // DB-free SeatManager (owner decision 2026-11-23): the controller
    // resolves kiosk level / email / per-class idle override and passes them
    // in. `resolve` is lenient — a failure degrades to the defaults.
    let profile = crate::services::seat_policy::resolve(&ctx.db, &student).await;
    let launch = SeatLaunch {
        tier: SeatTier::Full,
        kiosk_level: profile.kiosk_level,
        // Telemetry attribution: users.email, falling back to the session's
        // email so a seat is never attributed to "unknown".
        student_email: Some(profile.email.unwrap_or_else(|| user.email.clone())),
        idle_secs: profile.idle_secs,
        // T-327: the student's sync account when the school turned sync on
        // (the seat syncs at open and at session end).
        sync: crate::services::sync_user::seat_sync_for(&ctx.db, &student).await,
        // deck/packs unset → inherit the backend env, exactly like a
        // management-started seat. Per-student deck binding is the separate
        // profile_assignments workstream.
        ..SeatLaunch::default()
    };

    match SeatManager::global().start_seat(&student, &launch).await {
        Ok(info) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "status": "running",
                "seat": {
                    "seat_id": info.student_id,
                    "port": info.port,
                    // Trailing slash is required — a slashless /seat/<port>
                    // falls through Caddy to the backend 404.
                    "stream_url": info.stream_url(),
                    "stream_token": info.token,
                    "kiosk_level": info.kiosk_level,
                    "auth_user": "ubuntu",
                    "auth_password": info.password,
                }
            })),
        )
            .into_response(),
        Err(SeatError::Starting) => (
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({
                "status": "starting",
                "retry_after_ms": STARTING_RETRY_MS,
            })),
        )
            .into_response(),
        Err(e) => {
            // Capacity or spawn failure: uniform busy shape, no slot oracle
            // and no internal error detail on the wire (logged instead).
            tracing::warn!("student seat start failed for {}: {e}", user.id);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({
                    "status": "busy",
                    "retry_after_secs": BUSY_RETRY_SECS,
                })),
            )
                .into_response()
        }
    }
}

pub fn routes() -> Routes {
    Routes::new().prefix("/seats").add("/start", post(start))
}
