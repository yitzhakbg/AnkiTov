//! Teacher Waiting Room for class joins (T-326).
//!
//! Students arrive through the shareable link a teacher posts in a group chat
//! (`GET /join/<class-code>` → `POST /api/v1/public/join/{code}`, handled by
//! `controllers::join`). A request is only a proposal until the teacher acts
//! on it here: approving mints exactly one student account + one active
//! enrollment, merging attaches the request to an EXISTING student, rejecting
//! closes it with an optional reason. Nothing in this controller ever deletes
//! a request row — `status` moves between `pending`, `approved`, `rejected`
//! and `merged`.
//!
//! Design: `specs/design/2026-12-20-class-join-waiting-room.md`.
//!
//! Every handler is scoped through [`scope::require_class_owner`], so a
//! teacher can only see or act on their own classes (admins: any class); a
//! foreign class answers the same 404 as a missing one.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use loco_rs::prelude::*;
use sea_orm::entity::prelude::EntityTrait;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, QueryFilter, QueryOrder, Set,
};

use crate::middleware::auth::{ensure_role, AuthUser};
use crate::models::entities::{class, class_enrollment, class_join_request, user};
use crate::services::{class_join, scope};

const TAG: &str = "Management Console";

/// Upper bound on ids accepted by one bulk action (keeps one request bounded).
const BULK_MAX_IDS: usize = 500;
/// Maximum stored length (chars) of a rejection reason.
const MAX_REASON_LEN: usize = 200;

// ── error helpers ───────────────────────────────────────────────────────────

/// 400 with the message in `description` (settings.rs pattern — loco's
/// `Error::BadRequest` renders a generic body and drops the message).
fn bad_request(msg: String) -> loco_rs::Error {
    loco_rs::Error::CustomError(
        StatusCode::BAD_REQUEST,
        loco_rs::controller::ErrorDetail {
            error: Some("bad_request".into()),
            description: Some(msg),
            errors: None,
        },
    )
}

/// 409 for acting on a request that is no longer `pending`.
fn conflict(msg: String) -> loco_rs::Error {
    loco_rs::Error::CustomError(
        StatusCode::CONFLICT,
        loco_rs::controller::ErrorDetail {
            error: Some("conflict".into()),
            description: Some(msg),
            errors: None,
        },
    )
}

// ── request payloads ────────────────────────────────────────────────────────

/// Optional body for approve — `display_name` lets the teacher correct the
/// student's proposed name before the account is created.
#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
pub struct ApproveJoinRequest {
    /// Corrected display name (1–80 chars). Omitted/blank → use the proposed
    /// name unchanged.
    #[serde(default)]
    pub display_name: Option<String>,
}

/// Optional body for reject — a short reason shown to the student on the
/// join page.
#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
pub struct RejectJoinRequest {
    /// Free-text reason (trimmed, max 200 chars stored). Blank → no reason.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Body for merge — an existing student (numeric id or username).
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct MergeJoinRequest {
    /// Existing student key: numeric user id, username, or email lookup key
    /// as accepted by `scope::resolve_student_key`.
    pub student_id: String,
}

/// Body for a bulk approve/reject action over selected request ids.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct BulkJoinRequest {
    /// Join-request ids (all must belong to the class in the path).
    pub ids: Vec<i32>,
    /// `approve` or `reject` (case-insensitive).
    pub action: String,
    /// Optional rejection reason applied to every rejected id (reject only).
    #[serde(default)]
    pub reason: Option<String>,
}

/// Body for updating a class's join settings.
#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
pub struct JoinSettingsRequest {
    /// `approval` (default), `open` (auto-approve), or `closed` (refuse).
    #[serde(default)]
    pub join_mode: Option<String>,
    /// When true, a request without an identifier is flagged `incomplete`.
    #[serde(default)]
    pub require_identifier: Option<bool>,
}

/// Query string for the Waiting Room list.
#[derive(Debug, Default, serde::Deserialize)]
pub struct JoinRequestsQuery {
    /// `pending` (default) | `approved` | `rejected` | `merged` | `all`.
    #[serde(default)]
    pub status: Option<String>,
}

// ── routes ──────────────────────────────────────────────────────────────────

/// Routes mounted under `/api/v1` by `app.rs`. Shares the
/// `/management/classes` prefix with `classes.rs`; the JWT middleware already
/// gates every `/management/*` path.
pub fn routes() -> Routes {
    Routes::new()
        .prefix("/management/classes")
        .add("/{id}/join-requests", get(list_join_requests))
        .add("/{id}/join-requests/bulk", post(bulk_join_requests))
        .add(
            "/{id}/join-requests/{rid}/approve",
            post(approve_join_request),
        )
        .add("/{id}/join-requests/{rid}/reject", post(reject_join_request))
        .add("/{id}/join-requests/{rid}/merge", post(merge_join_request))
        .patch("/{id}/join-settings", update_join_settings)
        .add("/{id}/roster.csv", get(roster_csv))
        .add("/{id}/join-code/rotate", post(rotate_join_code))
}

// ── helpers ─────────────────────────────────────────────────────────────────

/// Load one join request scoped to its class; a request from another class
/// answers `NotFound` (identical to a missing id — no cross-class oracle).
async fn load_request(
    db: &DatabaseConnection,
    class_id: &str,
    rid: i32,
) -> Result<class_join_request::Model, loco_rs::Error> {
    let req = class_join_request::Entity::find()
        .filter(class_join_request::Column::Id.eq(rid))
        .filter(class_join_request::Column::ClassId.eq(class_id))
        .one(db)
        .await?
        .ok_or(loco_rs::Error::NotFound)?;
    Ok(req)
}

/// Only `pending` requests can be decided; anything else is a 409.
fn ensure_pending(req: &class_join_request::Model) -> Result<(), loco_rs::Error> {
    if req.status != "pending" {
        return Err(conflict(format!(
            "join request {} is already {}",
            req.id, req.status
        )));
    }
    Ok(())
}

fn parse_metadata(raw: &Option<String>) -> serde_json::Value {
    raw.as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .unwrap_or(serde_json::Value::Null)
}

/// Mark a request rejected with an optional (truncated) reason.
async fn reject_row(
    db: &DatabaseConnection,
    req: &class_join_request::Model,
    reason: Option<&str>,
    decided_by: i64,
) -> Result<(), loco_rs::Error> {
    let cleaned: Option<String> = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(MAX_REASON_LEN).collect::<String>());
    let meta = serde_json::json!({ "reason": cleaned, "source": "waiting_room" });
    let mut active: class_join_request::ActiveModel = req.clone().into();
    active.status = Set("rejected".to_string());
    active.decided_at = Set(Some(chrono::Utc::now().timestamp()));
    active.decided_by = Set(Some(decided_by));
    active.metadata_json = Set(Some(meta.to_string()));
    active.update(db).await?;
    Ok(())
}

/// Display names of the class's actively enrolled students. Falls back to
/// the student's `full_name` (then username) when the enrollment row has no
/// `display_name` (rows created by paths other than the join/roster flow).
async fn active_enrollment_names(
    db: &DatabaseConnection,
    class_id: &str,
) -> Result<Vec<String>, loco_rs::Error> {
    let enrollments = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::ClassId.eq(class_id))
        .filter(class_enrollment::Column::Active.eq(true))
        .all(db)
        .await?;
    let ids: Vec<i64> = enrollments
        .iter()
        .filter_map(|e| e.student_id.parse::<i64>().ok())
        .collect();
    let users: HashMap<i64, user::Model> = if ids.is_empty() {
        HashMap::new()
    } else {
        user::Entity::find()
            .filter(user::Column::Id.is_in(ids))
            .all(db)
            .await?
            .into_iter()
            .map(|u| (u.id, u))
            .collect()
    };
    let mut names = Vec::with_capacity(enrollments.len());
    for e in &enrollments {
        if let Some(n) = e
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            names.push(n.to_string());
            continue;
        }
        let fallback = e
            .student_id
            .parse::<i64>()
            .ok()
            .and_then(|uid| users.get(&uid))
            .map(|u| match u.full_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(n) => n.to_string(),
                None => u.username.clone(),
            });
        if let Some(n) = fallback {
            names.push(n);
        }
    }
    Ok(names)
}

/// Neutralize spreadsheet formula injection and RFC-4180 quote one CSV field.
fn csv_field(value: &str) -> String {
    let guarded = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value.to_string()
    };
    if guarded.contains(',') || guarded.contains('"') || guarded.contains('\n') || guarded.contains('\r')
    {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

// ── handlers ────────────────────────────────────────────────────────────────

/// `GET /api/v1/management/classes/{id}/join-requests?status=pending`
///
/// Lists the class's join requests (default: pending, oldest first) with
/// per-status counts and, for pending rows, the Waiting-Room flags:
/// `duplicate` (normalized name already active or pending), `similar`
/// (edit-distance-near an existing name — OCR / typos), `incomplete`
/// (identifier missing while the class requires one).
#[utoipa::path(
    get,
    path = "/management/classes/{id}/join-requests",
    params(
        ("id" = String, Path, description = "Class id"),
        ("status" = Option<String>, Query, description = "pending (default) | approved | rejected | merged | all")
    ),
    responses((status = 200, description = "Join requests, counts and flags")),
    tag = TAG
)]
pub async fn list_join_requests(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
    Query(q): Query<JoinRequestsQuery>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let class_row = scope::require_class_owner(&ctx.db, &user, &id).await?;

    let filter = q
        .status
        .unwrap_or_else(|| "pending".to_string())
        .trim()
        .to_ascii_lowercase();
    if filter != "all" && !["pending", "approved", "rejected", "merged"].contains(&filter.as_str())
    {
        return Err(bad_request(format!(
            "status must be one of: pending, approved, rejected, merged, all (got `{filter}`)"
        )));
    }

    let rows = class_join_request::Entity::find()
        .filter(class_join_request::Column::ClassId.eq(&class_row.id))
        .order_by_asc(class_join_request::Column::CreatedAt)
        .order_by_asc(class_join_request::Column::Id)
        .all(&ctx.db)
        .await?;

    let mut pending = 0u64;
    let mut approved = 0u64;
    let mut rejected = 0u64;
    let mut merged = 0u64;
    for r in &rows {
        match r.status.as_str() {
            "pending" => pending += 1,
            "approved" => approved += 1,
            "rejected" => rejected += 1,
            "merged" => merged += 1,
            _ => {}
        }
    }

    let active_names = active_enrollment_names(&ctx.db, &class_row.id).await?;

    let mut items = Vec::new();
    for r in &rows {
        if filter != "all" && r.status != filter {
            continue;
        }
        let flags = if r.status == "pending" {
            // Similarity is checked against active enrollments plus the OTHER
            // still-pending proposals (never the request itself).
            let mut names = active_names.clone();
            for other in &rows {
                if other.id != r.id && other.status == "pending" {
                    let n = other.proposed_name.trim();
                    if !n.is_empty() {
                        names.push(n.to_string());
                    }
                }
            }
            class_join::compute_flags(r, &names, class_row.require_identifier)
        } else {
            class_join::JoinFlags::default()
        };
        items.push(serde_json::json!({
            "id": r.id,
            "proposed_name": r.proposed_name,
            "identifier": r.identifier,
            "status": r.status,
            "created_at": r.created_at,
            "decided_at": r.decided_at,
            "decided_by": r.decided_by,
            "student_id": r.student_id,
            "flags": {
                "duplicate": flags.duplicate,
                "similar": flags.similar,
                "incomplete": flags.incomplete,
            },
            "metadata": parse_metadata(&r.metadata_json),
        }));
    }

    format::json(serde_json::json!({
        "class_id": class_row.id,
        "class_name": class_row.name,
        "class_code": class_row.class_code,
        "join_mode": class_row.join_mode,
        "require_identifier": class_row.require_identifier,
        "counts": {
            "pending": pending,
            "approved": approved,
            "rejected": rejected,
            "merged": merged,
            "total": rows.len(),
        },
        "requests": items,
    }))
}

/// `POST /api/v1/management/classes/{id}/join-requests/{rid}/approve`
///
/// Approves a pending request: creates exactly one student account with a
/// system-generated login handle and a random one-time activation code, plus
/// one active enrollment. `display_name` (optional) overrides the proposed
/// name. The activation code is returned ONCE here and never stored in clear.
#[utoipa::path(
    post,
    path = "/management/classes/{id}/join-requests/{rid}/approve",
    request_body = ApproveJoinRequest,
    params(
        ("id" = String, Path, description = "Class id"),
        ("rid" = i32, Path, description = "Join request id")
    ),
    responses((status = 200, description = "Approved — student account + enrollment created")),
    tag = TAG
)]
pub async fn approve_join_request(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path((id, rid)): Path<(String, i32)>,
    Json(payload): Json<ApproveJoinRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let class_row = scope::require_class_owner(&ctx.db, &user, &id).await?;
    let req = load_request(&ctx.db, &class_row.id, rid).await?;
    ensure_pending(&req)?;

    match class_join::approve_pending(&ctx.db, &class_row, &req, payload.display_name, Some(user.id))
        .await
    {
        Ok(approved) => format::json(serde_json::json!({
            "status": "approved",
            "request_id": approved.request_id,
            "class_id": approved.class_id,
            "user_id": approved.user_id,
            "display_name": approved.display_name,
            "login": approved.login,
            "activation_code": approved.activation_code,
        })),
        Err(loco_rs::Error::BadRequest(msg)) => Err(bad_request(msg)),
        Err(other) => {
            tracing::error!(error = %other, request_id = rid, "approve join request failed");
            Err(loco_rs::Error::InternalServerError)
        }
    }
}

/// `POST /api/v1/management/classes/{id}/join-requests/{rid}/reject`
///
/// Rejects a pending request, optionally recording a short reason the student
/// sees on the join page.
#[utoipa::path(
    post,
    path = "/management/classes/{id}/join-requests/{rid}/reject",
    request_body = RejectJoinRequest,
    params(
        ("id" = String, Path, description = "Class id"),
        ("rid" = i32, Path, description = "Join request id")
    ),
    responses((status = 200, description = "Rejected")),
    tag = TAG
)]
pub async fn reject_join_request(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path((id, rid)): Path<(String, i32)>,
    Json(payload): Json<RejectJoinRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let class_row = scope::require_class_owner(&ctx.db, &user, &id).await?;
    let req = load_request(&ctx.db, &class_row.id, rid).await?;
    ensure_pending(&req)?;
    reject_row(&ctx.db, &req, payload.reason.as_deref(), user.id).await?;
    format::json(serde_json::json!({
        "status": "rejected",
        "request_id": rid,
    }))
}

/// `POST /api/v1/management/classes/{id}/join-requests/{rid}/merge`
///
/// Merges a pending request into an EXISTING student (no new account): the
/// student is enrolled in the class if not already actively enrolled, and the
/// request is closed as `merged` pointing at that student. `student_id` may
/// be a numeric user id or a username (`scope::resolve_student_key`); the
/// caller must be allowed to enroll that student
/// (`scope::require_student_enrollable`).
#[utoipa::path(
    post,
    path = "/management/classes/{id}/join-requests/{rid}/merge",
    request_body = MergeJoinRequest,
    params(
        ("id" = String, Path, description = "Class id"),
        ("rid" = i32, Path, description = "Join request id")
    ),
    responses((status = 200, description = "Merged into an existing student")),
    tag = TAG
)]
pub async fn merge_join_request(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path((id, rid)): Path<(String, i32)>,
    Json(payload): Json<MergeJoinRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let class_row = scope::require_class_owner(&ctx.db, &user, &id).await?;
    let req = load_request(&ctx.db, &class_row.id, rid).await?;
    ensure_pending(&req)?;

    let key = payload.student_id.trim().to_string();
    if key.is_empty() {
        return Err(bad_request("student_id must not be empty".to_string()));
    }
    let student = scope::resolve_student_key(&ctx.db, &key).await?;
    scope::require_student_enrollable(&ctx.db, &user, &student).await?;

    let student_id = student.id.to_string();
    let existing = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::ClassId.eq(&class_row.id))
        .filter(class_enrollment::Column::StudentId.eq(&student_id))
        .filter(class_enrollment::Column::Active.eq(true))
        .one(&ctx.db)
        .await?;

    let now = chrono::Utc::now().timestamp();
    let proposed = req.proposed_name.trim().to_string();
    let student_display = student
        .full_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| student.username.clone());

    let final_display = match &existing {
        Some(e) => e
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| student_display.clone()),
        None => {
            let meta = serde_json::json!({
                "identifier": req.identifier,
                "request_id": req.id,
                "source": "join_merge",
                "proposed_name": proposed,
            });
            class_enrollment::ActiveModel {
                id: sea_orm::ActiveValue::NotSet,
                class_id: Set(class_row.id.clone()),
                student_id: Set(student_id.clone()),
                enrolled_at: Set(now),
                active: Set(true),
                display_name: Set(Some(student_display.clone())),
                metadata_json: Set(Some(meta.to_string())),
            }
            .insert(&ctx.db)
            .await?;
            student_display.clone()
        }
    };

    let meta = serde_json::json!({
        "display_name": final_display,
        "login": student.username,
        "merged_into": key,
        "proposed_name": proposed,
    });
    let mut active: class_join_request::ActiveModel = req.clone().into();
    active.status = Set("merged".to_string());
    active.decided_at = Set(Some(now));
    active.decided_by = Set(Some(user.id));
    active.student_id = Set(Some(student_id.clone()));
    active.metadata_json = Set(Some(meta.to_string()));
    active.update(&ctx.db).await?;

    format::json(serde_json::json!({
        "status": "merged",
        "request_id": rid,
        "student_id": student_id,
        "user_id": student_id,
        "display_name": final_display,
        "login": student.username,
    }))
}

/// `POST /api/v1/management/classes/{id}/join-requests/bulk`
///
/// Applies `approve` or `reject` to a list of request ids. Per-item results
/// (`results[]` with `id`, `ok`, and either the approval payload / status or
/// an `error`) — a missing or already-decided id fails on its own without
/// aborting the rest of the batch.
#[utoipa::path(
    post,
    path = "/management/classes/{id}/join-requests/bulk",
    request_body = BulkJoinRequest,
    params(("id" = String, Path, description = "Class id")),
    responses((status = 200, description = "Per-item bulk results")),
    tag = TAG
)]
pub async fn bulk_join_requests(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
    Json(payload): Json<BulkJoinRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let class_row = scope::require_class_owner(&ctx.db, &user, &id).await?;

    let action = payload.action.trim().to_ascii_lowercase();
    if action != "approve" && action != "reject" {
        return Err(bad_request(
            "action must be `approve` or `reject`".to_string(),
        ));
    }
    if payload.ids.is_empty() {
        return Err(bad_request("ids must not be empty".to_string()));
    }
    if payload.ids.len() > BULK_MAX_IDS {
        return Err(bad_request(format!(
            "too many ids in one bulk call ({BULK_MAX_IDS} max)"
        )));
    }

    let mut seen: HashSet<i32> = HashSet::new();
    let mut results: Vec<serde_json::Value> = Vec::new();
    let mut succeeded: u64 = 0;
    let mut failed: u64 = 0;

    for rid in payload.ids {
        if !seen.insert(rid) {
            continue;
        }
        let req = match class_join_request::Entity::find()
            .filter(class_join_request::Column::Id.eq(rid))
            .filter(class_join_request::Column::ClassId.eq(&class_row.id))
            .one(&ctx.db)
            .await
        {
            Ok(Some(r)) => r,
            Ok(None) => {
                failed += 1;
                results.push(serde_json::json!({
                    "id": rid, "ok": false, "error": "not found"
                }));
                continue;
            }
            Err(e) => {
                tracing::error!(error = %e, request_id = rid, "bulk join request lookup failed");
                failed += 1;
                results.push(serde_json::json!({
                    "id": rid, "ok": false, "error": "internal error"
                }));
                continue;
            }
        };
        if req.status != "pending" {
            failed += 1;
            results.push(serde_json::json!({
                "id": rid, "ok": false, "error": format!("not pending (status: {})", req.status)
            }));
            continue;
        }

        if action == "approve" {
            match class_join::approve_pending(&ctx.db, &class_row, &req, None, Some(user.id)).await
            {
                Ok(a) => {
                    succeeded += 1;
                    results.push(serde_json::json!({
                        "id": rid,
                        "ok": true,
                        "status": "approved",
                        "request_id": a.request_id,
                        "user_id": a.user_id,
                        "display_name": a.display_name,
                        "login": a.login,
                        "activation_code": a.activation_code,
                    }));
                }
                Err(loco_rs::Error::BadRequest(msg)) => {
                    failed += 1;
                    results.push(serde_json::json!({
                        "id": rid, "ok": false, "error": msg
                    }));
                }
                Err(other) => {
                    tracing::error!(error = %other, request_id = rid, "bulk approve failed");
                    failed += 1;
                    results.push(serde_json::json!({
                        "id": rid, "ok": false, "error": "internal error"
                    }));
                }
            }
        } else {
            match reject_row(&ctx.db, &req, payload.reason.as_deref(), user.id).await {
                Ok(()) => {
                    succeeded += 1;
                    results.push(serde_json::json!({
                        "id": rid, "ok": true, "status": "rejected", "request_id": rid
                    }));
                }
                Err(e) => {
                    tracing::error!(error = %e, request_id = rid, "bulk reject failed");
                    failed += 1;
                    results.push(serde_json::json!({
                        "id": rid, "ok": false, "error": "internal error"
                    }));
                }
            }
        }
    }

    format::json(serde_json::json!({
        "action": action,
        "results": results,
        "succeeded": succeeded,
        "failed": failed,
    }))
}

/// `PATCH /api/v1/management/classes/{id}/join-settings`
///
/// Updates `join_mode` (`approval` | `open` | `closed`) and/or
/// `require_identifier`. At least one field is required; unknown modes are a
/// 400 naming the accepted values.
#[utoipa::path(
    patch,
    path = "/management/classes/{id}/join-settings",
    request_body = JoinSettingsRequest,
    params(("id" = String, Path, description = "Class id")),
    responses((status = 200, description = "Updated join settings")),
    tag = TAG
)]
pub async fn update_join_settings(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
    Json(payload): Json<JoinSettingsRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let class_row = scope::require_class_owner(&ctx.db, &user, &id).await?;

    if payload.join_mode.is_none() && payload.require_identifier.is_none() {
        return Err(bad_request(
            "provide join_mode and/or require_identifier".to_string(),
        ));
    }

    let mut active: class::ActiveModel = class_row.clone().into();
    if let Some(mode) = payload.join_mode {
        let m = mode.trim().to_ascii_lowercase();
        if !class_join::JOIN_MODES.contains(&m.as_str()) {
            return Err(bad_request(format!(
                "join_mode must be one of: {}",
                class_join::JOIN_MODES.join(", ")
            )));
        }
        active.join_mode = Set(m);
    }
    if let Some(req_id) = payload.require_identifier {
        active.require_identifier = Set(req_id);
    }
    active.updated_at = Set(chrono::Utc::now().timestamp());
    let updated = active.update(&ctx.db).await?;

    format::json(serde_json::json!({
        "id": updated.id,
        "name": updated.name,
        "class_code": updated.class_code,
        "join_mode": updated.join_mode,
        "require_identifier": updated.require_identifier,
    }))
}

/// `GET /api/v1/management/classes/{id}/roster.csv`
///
/// CSV of the class's actively enrolled students (the approved roster).
/// Columns: `display_name, login, school_id, enrolled_at` (ISO-8601 UTC).
/// Deliberately carries NO email or phone fields.
#[utoipa::path(
    get,
    path = "/management/classes/{id}/roster.csv",
    params(("id" = String, Path, description = "Class id")),
    responses((status = 200, description = "Approved roster CSV (text/csv)")),
    tag = TAG
)]
pub async fn roster_csv(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let class_row = scope::require_class_owner(&ctx.db, &user, &id).await?;

    let enrollments = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::ClassId.eq(&class_row.id))
        .filter(class_enrollment::Column::Active.eq(true))
        .order_by_asc(class_enrollment::Column::EnrolledAt)
        .order_by_asc(class_enrollment::Column::Id)
        .all(&ctx.db)
        .await?;

    let ids: Vec<i64> = enrollments
        .iter()
        .filter_map(|e| e.student_id.parse::<i64>().ok())
        .collect();
    let users: HashMap<i64, user::Model> = if ids.is_empty() {
        HashMap::new()
    } else {
        user::Entity::find()
            .filter(user::Column::Id.is_in(ids))
            .all(&ctx.db)
            .await?
            .into_iter()
            .map(|u| (u.id, u))
            .collect()
    };

    let mut csv = String::from("display_name,login,school_id,enrolled_at\n");
    for e in &enrollments {
        let u = e.student_id.parse::<i64>().ok().and_then(|uid| users.get(&uid));
        let display = e
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                u.and_then(|u| {
                    u.full_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
            })
            .unwrap_or_default();
        let login = u.map(|u| u.username.clone()).unwrap_or_default();
        let school_id = e
            .metadata_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|v| {
                v.get("identifier")
                    .and_then(|i| i.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let enrolled_at = chrono::DateTime::from_timestamp(e.enrolled_at, 0)
            .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_default();
        csv.push_str(&format!(
            "{},{},{},{}\n",
            csv_field(&display),
            csv_field(&login),
            csv_field(&school_id),
            csv_field(&enrolled_at)
        ));
    }

    let safe_id: String = class_row
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let safe_id = if safe_id.is_empty() {
        "class".to_string()
    } else {
        safe_id
    };

    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "text/csv; charset=utf-8".to_string(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"roster-{safe_id}.csv\""),
            ),
        ],
        csv,
    )
        .into_response())
}

/// `POST /api/v1/management/classes/{id}/join-code/rotate`
///
/// Issues a fresh class code, invalidating every previously shared
/// `/join/<old-code>` link (the old code no longer resolves). The new code is
/// unique across all classes.
#[utoipa::path(
    post,
    path = "/management/classes/{id}/join-code/rotate",
    params(("id" = String, Path, description = "Class id")),
    responses((status = 200, description = "New class code issued; old join links are dead")),
    tag = TAG
)]
pub async fn rotate_join_code(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let class_row = scope::require_class_owner(&ctx.db, &user, &id).await?;

    let mut candidate: Option<String> = None;
    for _ in 0..32 {
        let c = super::classes::generate_class_code();
        if class_row.class_code.as_deref() == Some(c.as_str()) {
            continue;
        }
        let taken = class::Entity::find()
            .filter(class::Column::ClassCode.eq(&c))
            .one(&ctx.db)
            .await?;
        if taken.is_none() {
            candidate = Some(c);
            break;
        }
    }
    let Some(code) = candidate else {
        return Err(bad_request(
            "could not allocate a unique class code, try again".to_string(),
        ));
    };

    let mut active: class::ActiveModel = class_row.clone().into();
    active.class_code = Set(Some(code));
    active.updated_at = Set(chrono::Utc::now().timestamp());
    let updated = active.update(&ctx.db).await?;

    format::json(serde_json::json!({
        "id": updated.id,
        "name": updated.name,
        "class_code": updated.class_code,
        "previous_code": class_row.class_code,
    }))
}
