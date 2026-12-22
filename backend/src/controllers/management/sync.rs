//! Sync server control endpoints (T-327 Task 4).
//!
//! Truthful status for the self-hosted Anki sync server (`ankitov-sync`):
//! health from the live server, per-student "last synced" from the server's
//! data folder, every read scoped to the caller's visible students
//! ([`services::scope::student_scope`]) — a teacher never sees another
//! school's (or another teacher's) students, and a foreign id is a 404.
//!
//! `trigger` syncs one student's live seat through its session driver
//! (`409 no_live_seat` when there is none); `full` (admin) syncs every live
//! seat that carries a sync account (plan Task 5).
//!
//! Plan: `specs/plans/2026-12-21-classic-deck-sync.md`.

use std::collections::HashMap;

use crate::middleware::auth::ensure_role;
use crate::middleware::auth::AuthUser;
use crate::models::entities::{sync_account, user};
use crate::models::management::{SyncStatusQuery, SyncStatusResponse, UserSyncStatus};
use crate::services::scope::{self, StudentScope};
use crate::services::seat_manager::{SeatError, SeatManager};
use crate::services::{settings, sync_status};
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use loco_rs::{app::AppContext, prelude::*};

const TAG: &str = "Management Console";

/// Routes for sync server control.
pub fn routes() -> Routes {
    Routes::new()
        .prefix("/management/sync")
        .add("/status", get(status))
        .add("/users", get(list_user_statuses))
        .add("/users/{user_id}", get(user_status))
        .add("/users/{user_id}/trigger", post(trigger_sync))
        .add("/full", post(full_sync))
}

fn json_status(code: StatusCode, body: serde_json::Value) -> Result<Response> {
    Ok((code, axum::Json(body)).into_response())
}

/// The configured public sync URL (`app_settings.sync_url`), if any.
async fn configured_sync_url(db: &DatabaseConnection) -> Result<Option<String>> {
    Ok(settings::get(db, settings::KEY_SYNC_URL)
        .await?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

/// Visible students (scoped) with their accounts, as status rows.
async fn visible_rows(db: &DatabaseConnection, caller: &AuthUser) -> Result<Vec<UserSyncStatus>> {
    let students: Vec<user::Model> = match scope::student_scope(db, caller).await? {
        StudentScope::All => {
            user::Entity::find()
                .filter(user::Column::Role.eq("student"))
                .order_by_asc(user::Column::Id)
                .all(db)
                .await?
        }
        StudentScope::Visible(students) => students,
    };
    if students.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = students.iter().map(|s| s.id).collect();
    let accounts: HashMap<i64, sync_account::Model> = sync_account::Entity::find()
        .filter(sync_account::Column::UserId.is_in(ids))
        .all(db)
        .await?
        .into_iter()
        .map(|a| (a.user_id, a))
        .collect();
    let now = chrono::Utc::now().timestamp();
    Ok(students
        .into_iter()
        .map(|s| {
            let username = accounts.get(&s.id).map(|a| a.username.clone());
            row_for(s, username, now)
        })
        .collect())
}

fn row_for(s: user::Model, username: Option<String>, now: i64) -> UserSyncStatus {
    let last_sync = username.as_deref().and_then(sync_status::last_sync_for);
    UserSyncStatus {
        user_id: s.id.to_string(),
        full_name: s.full_name,
        username,
        last_sync,
        status: sync_status::classify(last_sync, now).to_string(),
    }
}

/// Parse a path id; anything that is not a numeric user id is simply "not
/// found" (same answer as a foreign student — no oracle).
fn parse_student_id(raw: &str) -> Result<i64> {
    raw.trim().parse::<i64>().map_err(|_| Error::NotFound)
}

/// Overall sync server status.
#[utoipa::path(
    get,
    path = "/management/sync/status",
    responses(
        (status = 200, description = "Sync server status", body = SyncStatusResponse)
    ),
    tag = TAG
)]
pub async fn status(
    Extension(caller): Extension<AuthUser>,
    State(ctx): State<AppContext>,
) -> Result<Response> {
    ensure_role(&caller, &["teacher", "admin"])?;
    let sync_url = configured_sync_url(&ctx.db).await?;
    let health = sync_status::server_health(&sync_status::internal_url()).await;
    let rows = visible_rows(&ctx.db, &caller).await?;
    let now = chrono::Utc::now().timestamp();
    let accounts = rows.iter().filter(|r| r.username.is_some()).count() as u64;
    let synced_last_24h = rows
        .iter()
        .filter(|r| r.last_sync.is_some_and(|t| now - t <= 24 * 3600))
        .count() as u64;
    let status = match (sync_url.is_some(), health.reachable) {
        (false, _) => "unconfigured",
        (true, true) => "ok",
        (true, false) => "unreachable",
    };
    format::json(SyncStatusResponse {
        configured: sync_url.is_some(),
        sync_url,
        reachable: health.reachable,
        latency_ms: health.latency_ms,
        accounts,
        synced_last_24h,
        status: status.to_string(),
    })
}

/// Sync status for every student the caller may see.
#[utoipa::path(
    get,
    path = "/management/sync/users",
    params(
        ("status" = Option<String>, Query, description = "Filter: never | ok | stale")
    ),
    responses(
        (status = 200, description = "User sync statuses", body = Vec<UserSyncStatus>)
    ),
    tag = TAG
)]
pub async fn list_user_statuses(
    Extension(caller): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Query(params): Query<SyncStatusQuery>,
) -> Result<Response> {
    ensure_role(&caller, &["teacher", "admin"])?;
    let mut rows = visible_rows(&ctx.db, &caller).await?;
    if let Some(filter) = params.status.as_deref().filter(|f| !f.is_empty()) {
        if !["never", "ok", "stale"].contains(&filter) {
            return Err(Error::BadRequest(format!(
                "status must be one of: never, ok, stale (got `{filter}`)"
            )));
        }
        rows.retain(|r| r.status == filter);
    }
    format::json(rows)
}

/// Sync status for one student (404 if not visible to the caller).
#[utoipa::path(
    get,
    path = "/management/sync/users/{user_id}",
    params(
        ("user_id" = String, Path, description = "Student user id")
    ),
    responses(
        (status = 200, description = "User sync status", body = UserSyncStatus),
        (status = 404, description = "Not found or not visible")
    ),
    tag = TAG
)]
pub async fn user_status(
    Extension(caller): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(user_id): Path<String>,
) -> Result<Response> {
    ensure_role(&caller, &["teacher", "admin"])?;
    let id = parse_student_id(&user_id)?;
    scope::require_student_visible(&ctx.db, &caller, id).await?;
    let student = user::Entity::find_by_id(id)
        .one(&ctx.db)
        .await?
        .ok_or(Error::NotFound)?;
    let username = sync_account::Entity::find_by_id(id)
        .one(&ctx.db)
        .await?
        .map(|a| a.username);
    format::json(row_for(student, username, chrono::Utc::now().timestamp()))
}

/// Sync one student's live seat with the sync server.
#[utoipa::path(
    post,
    path = "/management/sync/users/{user_id}/trigger",
    params(
        ("user_id" = String, Path, description = "Student user id")
    ),
    responses(
        (status = 404, description = "Not found or not visible"),
        (status = 200, description = "Seat synced"),
        (status = 409, description = "No live seat, or the seat has no sync account"),
        (status = 502, description = "The seat could not sync")
    ),
    tag = TAG
)]
pub async fn trigger_sync(
    Extension(caller): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(user_id): Path<String>,
) -> Result<Response> {
    ensure_role(&caller, &["teacher", "admin"])?;
    let id = parse_student_id(&user_id)?;
    scope::require_student_visible(&ctx.db, &caller, id).await?;
    match SeatManager::global().sync_seat(&id.to_string()).await {
        Ok(outcome) if outcome.ok => json_status(
            StatusCode::OK,
            serde_json::json!({ "status": "synced", "result": outcome }),
        ),
        Ok(outcome) => json_status(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "status": "sync_failed", "result": outcome }),
        ),
        Err(SeatError::NotSyncable) => json_status(
            StatusCode::CONFLICT,
            serde_json::json!({ "status": "seat_has_no_sync_account" }),
        ),
        Err(_) => json_status(
            StatusCode::CONFLICT,
            serde_json::json!({ "status": "no_live_seat" }),
        ),
    }
}

/// Sync every live seat (admin only).
#[utoipa::path(
    post,
    path = "/management/sync/full",
    responses(
        (status = 403, description = "Admin only"),
        (status = 200, description = "Counts of synced / failed seats"),
        (status = 409, description = "No live seats to sync")
    ),
    tag = TAG
)]
pub async fn full_sync(
    Extension(caller): Extension<AuthUser>,
    State(_ctx): State<AppContext>,
) -> Result<Response> {
    ensure_role(&caller, &["admin"])?;
    let manager = SeatManager::global();
    let live: Vec<String> = manager
        .list()
        .into_iter()
        .filter(|s| s.sync && !s.preview)
        .map(|s| s.student_id)
        .collect();
    if live.is_empty() {
        return json_status(
            StatusCode::CONFLICT,
            serde_json::json!({ "status": "no_live_seat", "live_seats": 0 }),
        );
    }
    let (mut synced, mut failed) = (0u64, 0u64);
    for id in &live {
        match manager.sync_seat(id).await {
            Ok(o) if o.ok => synced += 1,
            _ => failed += 1,
        }
    }
    json_status(
        StatusCode::OK,
        serde_json::json!({ "status": "done", "live_seats": live.len(), "synced": synced, "failed": failed }),
    )
}
