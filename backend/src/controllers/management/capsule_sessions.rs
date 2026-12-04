//! Capsule Session controller — listing, inspection, generation, delivery.
//!
//! Capsule sessions are **generated server-side** by the Capsule Generation Service
//! (Phase 3). This controller provides:
//! - **POST /management/capsule-sessions/generate** — trigger capsule generation
//! - **GET /management/capsule-sessions** — list sessions with filters
//! - **GET /management/capsule-sessions/{session_id}** — inspect a single session
//! - **POST /management/capsule-sessions/{session_id}/deliver** — hand a
//!   pending capsule to the AnkiTov Session Driver addon
//!
//! # Tenant scoping (T-248 S2g, card B-0077)
//!
//! `capsule_session` carries no owner column, so the owning tenant is derived
//! from its `student_id` (a decimal `users.id` in text form). Every route runs
//! through [`crate::services::scope`]:
//!
//! - list → [`scope::student_scope`]: a teacher sees only sessions of students
//!   actively enrolled in one of their own classes; an admin sees all.
//! - get → a session of a student the caller cannot see answers the *same*
//!   `200 {"success": false, "message": "Capsule session <id> not found"}` as a
//!   missing session (no existence oracle).
//! - deliver → a foreign session answers `404`, byte-identical to a missing one.
//! - generate → the student reference is resolved and visibility-checked, and
//!   the collection path is **derived from the student record** rather than
//!   trusted from the request body.
//!
//! `404, never 403`: a teacher probing another teacher's session id learns
//! nothing a nonexistent id would not tell them.

use crate::middleware::auth::ensure_role;
use crate::middleware::auth::AuthUser;
use crate::models::entities::capsule_session as cs_entity;
use crate::models::entities::track_profile as tp_entity;
use crate::models::management::{
    ApiResponse, CapsuleSessionInfo, CapsuleSessionQuery, GenerateCapsuleRequest,
};
use crate::services::capsule_delivery::CapsuleDelivery;
use crate::services::capsule_generator::{self, GenerateRequest};
use crate::services::scope;
use axum::extract::{Extension, Json, Path, Query, State};
use loco_rs::{app::AppContext, prelude::*};
use sea_orm::{
    ActiveModelTrait, ActiveValue, DatabaseConnection, EntityTrait, PaginatorTrait, QueryOrder,
};

const TAG: &str = "Management Console";

/// Fallback playground sandbox when `ANKIPLAYGROUND_PATH` is unset — the same
/// fallback the batch generator uses (`profile_assignments.rs`).
const DEFAULT_PLAYGROUND_DIR: &str = "/Volumes/YBG1TB4Mac/AnkiTov/AnkiPlayGround";

pub fn routes() -> Routes {
    Routes::new()
        .prefix("/management/capsule-sessions")
        .add("/generate", post(generate_session))
        .add("/", get(list_sessions))
        .add("/{session_id}", get(get_session))
        .add("/{session_id}/deliver", post(deliver_session))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn entity_to_info(s: &cs_entity::Model) -> CapsuleSessionInfo {
    CapsuleSessionInfo {
        id: s.id.clone(),
        student_id: s.student_id.clone(),
        track_profile_id: s.track_profile_id.clone(),
        n_value: s.n_value,
        session_duration_minutes: s.session_duration_minutes,
        card_ids: s.card_ids.clone(),
        status: s.status.clone(),
        session_week: s.session_week.clone(),
        cards_completed: s.cards_completed,
        cards_total: s.cards_total,
        created_at: s.created_at,
        completed_at: s.completed_at,
    }
}

/// Can the caller see this capsule session?
///
/// Admin → yes (an admin reads every row, including legacy ones whose
/// `student_id` is not a numeric user id). Otherwise the session's
/// `student_id` must resolve to a student the caller reaches through an
/// active enrollment in one of their own classes.
///
/// A non-numeric `student_id` is never visible to a non-admin (fail closed:
/// there is no tenant to prove ownership against).
async fn session_visible(
    db: &DatabaseConnection,
    user: &AuthUser,
    session: &cs_entity::Model,
) -> Result<bool, loco_rs::Error> {
    if user.role.eq_ignore_ascii_case("admin") {
        return Ok(true);
    }

    let Ok(student_id) = session.student_id.trim().parse::<i64>() else {
        return Ok(false);
    };

    match scope::require_student_visible(db, user, student_id).await {
        Ok(()) => Ok(true),
        Err(loco_rs::Error::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The student's collection path inside the playground sandbox.
///
/// Mirrors the batch generator (`capsule_generator_job`): the directory is the
/// student's `full_name` (falling back to `username`), *never* a
/// caller-supplied path.
fn derive_collection_path(student: &crate::models::entities::user::Model) -> String {
    let playground_dir =
        std::env::var("ANKIPLAYGROUND_PATH").unwrap_or_else(|_| DEFAULT_PLAYGROUND_DIR.to_string());
    let dir_name = student
        .full_name
        .clone()
        .unwrap_or_else(|| student.username.clone());
    format!("{}/{}/collection.anki2", playground_dir, dir_name)
}

/// The house-style not-found body shared by the `200 + success:false` routes.
fn session_not_found(session_id: &str) -> Result<Response> {
    format::json(ApiResponse {
        success: false,
        message: format!("Capsule session {} not found", session_id),
    })
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// List capsule sessions with optional filters (student, status, week, pagination).
///
/// The list is always narrowed to the caller's student set first; the query
/// parameters can only narrow it further, never widen it.
#[utoipa::path(
    get,
    path = "/management/capsule-sessions",
    params(
        ("student_id" = Option<String>, Query, description = "Filter by student"),
        ("status" = Option<String>, Query, description = "Filter: pending | in_progress | completed | expired"),
        ("session_week" = Option<String>, Query, description = "ISO week (e.g., 2026-W27)"),
        ("page" = Option<u32>, Query, description = "Page number"),
        ("per_page" = Option<u32>, Query, description = "Items per page")
    ),
    responses(
        (status = 200, description = "Paginated list of capsule sessions", body = Vec<CapsuleSessionInfo>)
    ),
    tag = TAG
)]
pub async fn list_sessions(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Query(params): Query<CapsuleSessionQuery>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    tracing::info!(
        "Listing capsule sessions — caller={}, student={:?}, status={:?}, week={:?}",
        user.id,
        params.student_id,
        params.status,
        params.session_week
    );

    let visible = scope::student_scope(&ctx.db, &user).await?;

    let mut query = cs_entity::Entity::find();

    // Tenant filter first: a caller-supplied `student_id` narrows, never widens.
    if let Some(condition) = visible.student_id_filter(cs_entity::Column::StudentId) {
        query = query.filter(condition);
    }

    if let Some(ref sid) = params.student_id {
        query = query.filter(cs_entity::Column::StudentId.eq(sid.clone()));
    }
    if let Some(ref status) = params.status {
        query = query.filter(cs_entity::Column::Status.eq(status.clone()));
    }
    if let Some(ref week) = params.session_week {
        query = query.filter(cs_entity::Column::SessionWeek.eq(week.clone()));
    }

    query = query.order_by_desc(cs_entity::Column::CreatedAt);

    let page = params.page.max(1);
    let per_page = params.per_page.max(1);

    let paginator = query.paginate(&ctx.db, per_page as u64);
    let sessions = paginator
        .fetch_page(page.saturating_sub(1) as u64)
        .await
        .map_err(|e| {
            tracing::error!("list_sessions DB error: {:?}", e);
            loco_rs::Error::InternalServerError
        })?;

    let infos: Vec<CapsuleSessionInfo> = sessions.iter().map(entity_to_info).collect();
    format::json(infos)
}

/// Get a single capsule session by ID.
///
/// A session belonging to a student the caller cannot see answers exactly the
/// body a missing session answers.
#[utoipa::path(
    get,
    path = "/management/capsule-sessions/{session_id}",
    params(("session_id" = String, Path, description = "Session ID (UUID)")),
    responses(
        (status = 200, description = "Capsule session details", body = CapsuleSessionInfo),
        (status = 404, description = "Session not found")
    ),
    tag = TAG
)]
pub async fn get_session(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(session_id): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    tracing::info!(
        "Fetching capsule session: {session_id} (caller {})",
        user.id
    );

    let session = cs_entity::Entity::find_by_id(&session_id)
        .one(&ctx.db)
        .await
        .map_err(|e| {
            tracing::error!("get_session DB error: {:?}", e);
            loco_rs::Error::InternalServerError
        })?;

    match session {
        Some(s) if session_visible(&ctx.db, &user, &s).await? => format::json(entity_to_info(&s)),
        _ => session_not_found(&session_id),
    }
}

/// Generate a new remediation capsule for a student.
///
/// This triggers the full Interleaved Mastery Pipeline:
/// resolve profile → query due cards → FSRS sort → slice → persist.
///
/// The student must be visible to the caller, and the collection path is
/// derived from the student record — a caller-supplied `anki2_path` is
/// ignored.
#[utoipa::path(
    post,
    path = "/management/capsule-sessions/generate",
    request_body = GenerateCapsuleRequest,
    responses(
        (status = 201, description = "Capsule generated successfully"),
        (status = 404, description = "No profile or no due cards"),
        (status = 429, description = "Rate limited (already generated recently)")
    ),
    tag = TAG
)]
pub async fn generate_session(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Json(payload): Json<GenerateCapsuleRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    tracing::info!(
        "Generating capsule for student {} (week: {}, caller: {})",
        payload.student_id,
        payload.session_week,
        user.id
    );

    // 1. Resolve the student reference (numeric id or username) to a real
    //    student account. Unknown and non-student keys are the same refusal.
    let student = match scope::resolve_student_key(&ctx.db, &payload.student_id).await {
        Ok(student) => student,
        Err(loco_rs::Error::NotFound) => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Student {} not found", payload.student_id),
            })
        }
        Err(e) => return Err(e),
    };

    // 2. A teacher may generate only for their own students; a foreign student
    //    answers the same body as an unknown one.
    match scope::require_student_visible(&ctx.db, &user, student.id).await {
        Ok(()) => {}
        Err(loco_rs::Error::NotFound) => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Student {} not found", payload.student_id),
            })
        }
        Err(e) => return Err(e),
    }

    // 3. Canonicalize the id and derive the collection path from the student
    //    record — never from the request.
    let request = GenerateRequest {
        student_id: student.id.to_string(),
        anki2_path: derive_collection_path(&student),
        track_profile_id: payload.track_profile_id,
        session_week: payload.session_week,
        n_value: payload.n_value,
        session_duration_minutes: payload.session_duration_minutes,
    };

    match capsule_generator::generate_capsule(&ctx.db, request).await {
        Ok(response) => {
            tracing::info!(
                "Capsule generated: session={}, cards={}",
                response.session_id,
                response.capsule_size
            );
            format::json(response)
        }
        Err(e) => {
            tracing::error!("Capsule generation failed: {:?}", e);
            let message = match &e {
                capsule_generator::GeneratorError::NoProfileForStudent(id) => {
                    format!("No track profile assigned for student {}", id)
                }
                capsule_generator::GeneratorError::NoDueCards => {
                    "No due cards found for the assigned tracks".to_string()
                }
                capsule_generator::GeneratorError::RateLimited(id) => {
                    format!("Student {} already had a session generated this week", id)
                }
                // The FSRS sort error carries the absolute server-side path in
                // its Display; answer a path-free message instead (AUD-S2E-8
                // family — no filesystem disclosure to the caller).
                capsule_generator::GeneratorError::FsrsSort(_) => {
                    "Unable to read the student's Anki collection".to_string()
                }
                // `TriageError::Sort` wraps the same FSRS error, so the same
                // disclosure risk applies one layer up.
                capsule_generator::GeneratorError::Triage(_) => {
                    "Unable to schedule the capsule for this student".to_string()
                }
                _ => format!("Capsule generation failed: {}", e),
            };
            format::json(ApiResponse {
                success: false,
                message,
            })
        }
    }
}

/// Deliver a generated capsule to the AnkiTov Session Driver addon.
///
/// Takes an existing capsule session (status: pending), sends the card IDs
/// to the addon's `/session` endpoint, and updates the session status to
/// `in_progress`.
///
/// The addon will create a filtered deck, tag the capsule cards, and open
/// Anki's reviewer so the student can begin their interleaved session.
///
/// A session belonging to a student the caller cannot see is `404`, exactly
/// like a missing one, and is checked *before* the status so a foreign
/// session's state is never disclosed.
#[utoipa::path(
    post,
    path = "/management/capsule-sessions/{session_id}/deliver",
    params(("session_id" = String, Path, description = "Session ID (UUID)")),
    responses(
        (status = 200, description = "Capsule delivered to addon"),
        (status = 404, description = "Session not found"),
        (status = 409, description = "Session already delivered"),
        (status = 502, description = "Addon unreachable")
    ),
    tag = TAG
)]
pub async fn deliver_session(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(session_id): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    // Find the capsule session, or fail exactly as if it did not exist.
    let session = cs_entity::Entity::find_by_id(&session_id)
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?
        .ok_or(loco_rs::Error::NotFound)?;

    // Tenant gate before any state inspection: a foreign session must be
    // indistinguishable from a missing one.
    if !session_visible(db, &user, &session).await? {
        return Err(loco_rs::Error::NotFound);
    }

    // Only "pending" sessions can be delivered
    if session.status != "pending" {
        return format::json(ApiResponse {
            success: false,
            message: format!(
                "session {} is already {} — cannot deliver",
                session_id, session.status
            ),
        });
    }

    // Parse card IDs from JSON
    let card_ids: Vec<i64> = serde_json::from_str(&session.card_ids).map_err(|e| {
        tracing::error!("Failed to parse card_ids for session {}: {}", session_id, e);
        loco_rs::Error::InternalServerError
    })?;

    // Resolve track profile name for the addon
    let profile_name = tp_entity::Entity::find_by_id(&session.track_profile_id)
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?
        .map(|p| p.name)
        .unwrap_or_else(|| "Unknown".to_string());

    let capsule_size = card_ids.len();

    // Deliver to the student's own addon endpoint (T-182 per-student registry;
    // falls back to the legacy single co-located addon when no registry is set)
    let delivery = CapsuleDelivery::for_student(&profile_name);
    match delivery
        .start_session(&session_id, &card_ids, capsule_size, &profile_name)
        .await
    {
        Ok(response) => {
            tracing::info!(
                "Capsule delivered: session={}, status={}, cards={}",
                session_id,
                response.status,
                capsule_size
            );

            // Update session status to in_progress
            let mut active: cs_entity::ActiveModel = session.into();
            active.status = ActiveValue::Set("in_progress".to_string());
            active
                .update(db)
                .await
                .map_err(|_| loco_rs::Error::InternalServerError)?;

            format::json(serde_json::json!({
                "status": "delivered",
                "session_id": session_id,
                "addon_response": response,
                "capsule_size": capsule_size,
            }))
        }
        Err(e) => {
            tracing::error!("Delivery failed for session {}: {}", session_id, e);
            format::json(ApiResponse {
                success: false,
                message: format!("Addon delivery failed: {}", e),
            })
        }
    }
}
