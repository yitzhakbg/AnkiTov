//! Seat management endpoints — start/stop/list real-Anki Selkies seats.
//!
//! Product Law (2026-11-18): student practice = real Anki streamed via
//! Selkies. These endpoints are the teacher/admin control surface over the
//! [`crate::services::seat_manager::SeatManager`]. The student-facing flow
//! (click "Practice" → get the stream URL) rides on the same manager.

use axum::Extension;
use loco_rs::prelude::*;

use crate::middleware::auth::ensure_role;
use crate::middleware::auth::AuthUser;
use crate::services::seat_manager::{SeatLaunch, SeatManager};

fn seat_json(info: &crate::services::seat_manager::SeatInfo) -> serde_json::Value {
    serde_json::json!({
        "student_id": info.student_id,
        "port": info.port,
        "pid": info.pid,
        "gpu": info.gpu,
        "stream_url": info.stream_url(),
        "uptime_secs": info.started_at.elapsed().as_secs(),
        // Kiosk level this seat runs at (users.kiosk_level at start).
        "kiosk_level": info.kiosk_level,
        // Selkies basic auth — the browser prompts for these (user is fixed).
        "auth_user": "ubuntu",
        "auth_password": info.password,
        // Proxy-level stream auth (owner decision 2026-11-23): append
        // ?seat_token=<stream_token> to stream_url — the authz endpoint
        // exchanges it for a scoped cookie on first load.
        "stream_token": info.token,
    })
}

/// POST /management/seats/{student}/start — spawn (or report) a student seat.
#[utoipa::path(
    post,
    path = "/management/seats/{student}/start",
    params(("student" = String, Path, description = "Student id")),
    responses((status = 200, description = "Seat running")),
    tag = "Management Console"
)]
pub async fn start(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    axum::extract::Path(student): axum::extract::Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    // Per-student seat profile (owner decision 2026-11-23): kiosk level
    // lives on users.kiosk_level; the email feeds telemetry attribution.
    // 2026-12-09 durable-seat flow: the student's class may carry its own
    // idle override (classes.idle_secs). SeatManager itself stays DB-free —
    // the controller resolves and passes.
    let profile = crate::services::seat_policy::resolve(&ctx.db, &student).await;
    let launch = SeatLaunch {
        kiosk_level: profile.kiosk_level,
        student_email: profile.email,
        idle_secs: profile.idle_secs,
        // T-327: the student's sync account when the school turned sync on.
        sync: crate::services::sync_user::seat_sync_for(&ctx.db, &student).await,
        // deck/packs unset → inherit the backend env (pre-T-215 behavior).
        ..SeatLaunch::default()
    };
    // Idempotent (E1): a live seat is RETURNED by start_seat, not an error,
    // so "start" on an already-running student reports the same seat.
    match SeatManager::global().start_seat(&student, &launch).await {
        Ok(info) => {
            format::json(serde_json::json!({ "status": "running", "seat": seat_json(&info) }))
        }
        Err(e) => Err(loco_rs::Error::BadRequest(e.to_string())),
    }
}

/// DELETE /management/seats/{student} — stop a student's seat.
#[utoipa::path(
    delete,
    path = "/management/seats/{student}",
    params(("student" = String, Path, description = "Student id")),
    responses((status = 200, description = "Seat stopped")),
    tag = "Management Console"
)]
pub async fn stop(
    Extension(user): Extension<AuthUser>,
    axum::extract::Path(student): axum::extract::Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    // T-327: a seat with a sync account pushes the session to the sync
    // server before it dies, so the student's progress survives the seat.
    match SeatManager::global().sync_then_stop(&student).await {
        Ok(stopped) => format::json(serde_json::json!({ "status": "stopped", "stopped": stopped })),
        Err(e) => Err(loco_rs::Error::BadRequest(e.to_string())),
    }
}

/// GET /management/seats — list live seats.
#[utoipa::path(
    get,
    path = "/management/seats",
    responses((status = 200, description = "Live seats")),
    tag = "Management Console"
)]
pub async fn list(Extension(user): Extension<AuthUser>) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let seats: Vec<serde_json::Value> =
        SeatManager::global().list().iter().map(seat_json).collect();
    format::json(serde_json::json!({ "seats": seats, "count": seats.len() }))
}

pub fn routes() -> Routes {
    Routes::new()
        .prefix("/management/seats")
        .add("/", get(list))
        .add("/{student}/start", post(start))
        .add("/{student}", delete(stop))
}
