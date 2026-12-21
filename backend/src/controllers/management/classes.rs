//! Class management endpoints.
//!
//! Provides CRUD for classes (instructional groups) and enrollment management.
//! Classes are the primary organizational unit — decks, profiles, and capsules
//! can be distributed to classes rather than individual students.

use crate::middleware::auth::ensure_role;
use crate::middleware::auth::AuthUser;
use axum::extract::{Path, Query, State};
use axum::{Extension, Json};
use loco_rs::{app::AppContext, prelude::*};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::models::entities::{class, class_enrollment, user};

/// Characters used for class codes (no ambiguous 0/O, 1/I/L).
const CODE_CHARS: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LENGTH: usize = 6;

const TAG: &str = "Management Console";

// ── Request / Response types ──

/// Query params for class listing.
#[derive(Debug, Deserialize)]
pub struct ClassQuery {
    pub q: Option<String>,
}

/// Request body for creating a class.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateClassRequest {
    pub name: String,
    pub subject_area: Option<String>,
    /// Optional — defaults to the authenticated user (the teacher creating
    /// the class). The first-run wizard does not know its numeric id.
    #[serde(default)]
    pub teacher_id: Option<String>,
    pub period: Option<String>,
    pub academic_year: Option<String>,
}

/// Request body for provisioning student accounts for a class.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ProvisionStudentsRequest {
    /// Display names, one per student ("Maya Cohen", …).
    pub names: Vec<String>,
    /// Shared class password for every provisioned student. Defaults to the
    /// class code when omitted — one line to write on the whiteboard.
    #[serde(default)]
    pub password: Option<String>,
}

/// One provisioned student account (shown once — passwords are stored hashed).
#[derive(Debug, Serialize, ToSchema)]
pub struct ProvisionedStudent {
    pub name: String,
    /// What the student actually types to log in: their name-like id
    /// (the username), not the synthetic email (owner directive 2026-11-22).
    pub login: String,
    pub email: String,
    pub user_id: String,
    /// "created" or "exists" (re-provisioning is idempotent per name).
    pub status: String,
}

/// Best-effort LAN IP for building the student join URL (no packets sent —
/// a UDP connect only resolves the local address).
pub(crate) fn lan_ip() -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    let _ = socket.connect("8.8.8.8:80");
    socket.local_addr().ok().map(|a| a.ip().to_string())
}

/// Generate a random 6-character class code.
pub(crate) fn generate_class_code() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..CODE_LENGTH)
        .map(|_| {
            let idx = rng.gen_range(0..CODE_CHARS.len());
            CODE_CHARS[idx] as char
        })
        .collect()
}

/// Summary row returned in class list responses.
#[derive(Debug, Serialize, ToSchema)]
pub struct ClassSummary {
    pub id: String,
    pub name: String,
    pub class_code: Option<String>,
    /// T-326 join procedure mode: `approval` (default) | `open` | `closed`.
    pub join_mode: String,
    /// T-326: whether the public join page requires the school-ID field.
    pub require_identifier: bool,
    pub subject_area: Option<String>,
    pub teacher_id: String,
    pub period: Option<String>,
    pub academic_year: Option<String>,
    pub student_count: u64,
    pub created_at: i64,
}

/// Request body for enrolling students in a class.
#[derive(Debug, Deserialize, ToSchema)]
pub struct EnrollStudentsRequest {
    pub student_ids: Vec<String>,
}

/// Request body for generating sessions for a class.
#[derive(Debug, Deserialize, ToSchema)]
pub struct GenerateForClassRequest {
    pub track_profile_id: String,
    pub n_value: Option<i32>,
}

// ── Routes ──

/// Routes for class management.
pub fn routes() -> Routes {
    Routes::new()
        .prefix("/management/classes")
        .add("/", get(list))
        .add("/", post(create))
        .add("/{id}", put(update))
        .add("/{id}", delete(delete_class))
        .add("/{id}/students", get(list_students))
        .add("/{id}/students", post(enroll_students))
        .add("/{id}/students/{student_id}", delete(transfer_student))
        .add("/{id}/generate-sessions", post(generate_sessions))
        .add("/{id}/provision-students", post(provision_students))
        .add("/code/{code}", get(lookup_by_code))
        .add("/code/{code}/enroll", post(enroll_by_code))
}

// ── Handlers ──

/// List all classes with student counts.
#[utoipa::path(
    get,
    path = "/management/classes",
    responses(
        (status = 200, description = "List of classes", body = Vec<ClassSummary>)
    ),
    tag = TAG
)]
pub async fn list(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Query(params): Query<ClassQuery>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    // T-248: the class list is ownership-scoped — a teacher sees only their
    // own classes (empty list, never someone else's); admins see all.
    let mut find = class::Entity::find().filter(crate::services::scope::class_scope(&user));

    // Filter by search query if provided (LIKE match on name)
    if let Some(q) = &params.q {
        if !q.trim().is_empty() {
            find = find.filter(class::Column::Name.contains(q.trim()));
        }
    }

    let classes = find.all(db).await.map_err(|e| {
        tracing::error!("Failed to list classes: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    let mut summaries = Vec::new();
    for c in classes {
        let student_count = class_enrollment::Entity::find()
            .filter(class_enrollment::Column::ClassId.eq(&c.id))
            .filter(class_enrollment::Column::Active.eq(true))
            .count(db)
            .await
            .unwrap_or(0);

        summaries.push(ClassSummary {
            id: c.id,
            name: c.name,
            class_code: c.class_code,
            join_mode: c.join_mode,
            require_identifier: c.require_identifier,
            subject_area: c.subject_area,
            teacher_id: c.teacher_id,
            period: c.period,
            academic_year: c.academic_year,
            student_count,
            created_at: c.created_at,
        });
    }

    format::json(summaries)
}

/// Create a new class.
#[utoipa::path(
    post,
    path = "/management/classes",
    request_body = CreateClassRequest,
    responses(
        (status = 201, description = "Class created", body = ClassSummary)
    ),
    tag = TAG
)]
pub async fn create(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Json(payload): Json<CreateClassRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;
    let now = chrono::Utc::now().timestamp();

    let id = uuid::Uuid::new_v4().to_string();
    let class_code = generate_class_code();

    // Clone fields before moving into ActiveModel
    let name = payload.name.clone();
    // Ownership binding (T-248): the first-run wizard creates classes without
    // knowing its numeric teacher id, so admins may hand a class to any
    // teacher named in the payload (default: themselves); a teacher always
    // owns what they create — a teacher-supplied teacher_id is ignored.
    let teacher_id = if user.role.eq_ignore_ascii_case("admin") {
        payload.teacher_id.unwrap_or_else(|| user.id.to_string())
    } else {
        user.id.to_string()
    };
    let subject_area = payload.subject_area.clone();
    let period = payload.period.clone();
    let academic_year = payload.academic_year.clone();

    let active_model = class::ActiveModel {
        id: sea_orm::ActiveValue::Set(id.clone()),
        name: sea_orm::ActiveValue::Set(payload.name),
        class_code: sea_orm::ActiveValue::Set(Some(class_code.clone())),
        // T-326: new classes start in the waiting-room (approval) flow.
        join_mode: sea_orm::ActiveValue::Set("approval".to_string()),
        require_identifier: sea_orm::ActiveValue::Set(false),
        subject_area: sea_orm::ActiveValue::Set(payload.subject_area),
        teacher_id: sea_orm::ActiveValue::Set(teacher_id.clone()),
        period: sea_orm::ActiveValue::Set(payload.period),
        academic_year: sea_orm::ActiveValue::Set(payload.academic_year),
        created_at: sea_orm::ActiveValue::Set(now),
        updated_at: sea_orm::ActiveValue::Set(now),
        // Per-class seat idle override (durable-seat flow §3.1): left unset on
        // create so the manager default applies until a teacher sets one.
        idle_secs: sea_orm::ActiveValue::NotSet,
    };

    class::Entity::insert(active_model)
        .exec(db)
        .await
        .map_err(|e| {
            tracing::error!("Failed to create class: {:?}", e);
            loco_rs::Error::InternalServerError
        })?;

    let summary = ClassSummary {
        id,
        name,
        class_code: Some(class_code),
        join_mode: "approval".to_string(),
        require_identifier: false,
        subject_area,
        teacher_id,
        period,
        academic_year,
        student_count: 0,
        created_at: now,
    };

    format::json(summary)
}

/// Update class metadata.
#[utoipa::path(
    put,
    path = "/management/classes/{id}",
    request_body = CreateClassRequest,
    responses((status = 200, description = "Class updated")),
    tag = TAG
)]
pub async fn update(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
    Json(payload): Json<CreateClassRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;
    let now = chrono::Utc::now().timestamp();

    // T-248: acting on another teacher's class must be indistinguishable
    // from a missing class — both 404, never 403 (no existence oracle).
    let class_row = crate::services::scope::require_class_owner(db, &user, &id).await?;

    let mut active: class::ActiveModel = class_row.into();

    active.name = sea_orm::ActiveValue::Set(payload.name);
    active.subject_area = sea_orm::ActiveValue::Set(payload.subject_area);
    // teacher_id reassignment is admin-only (T-248): a teacher's own update
    // silently drops the field; all other fields still apply.
    if let Some(teacher) = payload.teacher_id {
        if user.role.eq_ignore_ascii_case("admin") {
            active.teacher_id = sea_orm::ActiveValue::Set(teacher);
        }
    }
    active.period = sea_orm::ActiveValue::Set(payload.period);
    active.academic_year = sea_orm::ActiveValue::Set(payload.academic_year);
    active.updated_at = sea_orm::ActiveValue::Set(now);

    class::Entity::update(active).exec(db).await.map_err(|e| {
        tracing::error!("Failed to update class: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    format::json(serde_json::json!({"status": "ok"}))
}

/// Hard-delete a class and all its enrollments (cascading).
#[utoipa::path(
    delete,
    path = "/management/classes/{id}",
    responses((status = 200, description = "Class deleted")),
    tag = TAG
)]
pub async fn delete_class(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    // T-248: only the owning teacher (or an admin) may delete; foreign and
    // missing ids both 404 (previously delete-by-id returned 200 even for a
    // nonexistent class).
    crate::services::scope::require_class_owner(db, &user, &id).await?;

    // Delete the class — enrollments cascade via FK ON DELETE CASCADE
    class::Entity::delete_by_id(&id)
        .exec(db)
        .await
        .map_err(|e| {
            tracing::error!("Failed to delete class {}: {:?}", id, e);
            loco_rs::Error::InternalServerError
        })?;

    format::json(serde_json::json!({"status": "deleted", "id": id}))
}

/// List enrolled students for a class.
#[utoipa::path(
    get,
    path = "/management/classes/{id}/students",
    responses((status = 200, description = "Student roster")),
    tag = TAG
)]
pub async fn list_students(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Path(id): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    // T-248: the roster is readable only by the owning teacher or an admin;
    // foreign and missing class ids both 404.
    crate::services::scope::require_class_owner(db, &user, &id).await?;

    let enrollments = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::ClassId.eq(&id))
        .filter(class_enrollment::Column::Active.eq(true))
        .all(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    let students: Vec<serde_json::Value> = enrollments
        .into_iter()
        .map(|e| {
            serde_json::json!({
                "student_id": e.student_id,
                "enrolled_at": e.enrolled_at,
                "active": e.active
            })
        })
        .collect();

    format::json(students)
}

/// Enroll students in a class.
#[utoipa::path(
    post,
    path = "/management/classes/{id}/students",
    request_body = EnrollStudentsRequest,
    responses((status = 200, description = "Students enrolled")),
    tag = TAG
)]
pub async fn enroll_students(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
    Json(payload): Json<EnrollStudentsRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;
    let now = chrono::Utc::now().timestamp();
    let mut count = 0;

    // T-248: enrolling writes into a class — owner or admin only.
    crate::services::scope::require_class_owner(db, &user, &id).await?;

    // T-248 S2b: fail closed — every student key must resolve to a real
    // student (numeric id or username slug) BEFORE any enrollment row is
    // written, so a batch containing an unknown or non-student key is
    // rejected whole (404) with no partial state. The stored key is the
    // canonical numeric user id, consistent with the student-visibility
    // guard used by the students routes.
    let mut resolved = Vec::with_capacity(payload.student_ids.len());
    for key in &payload.student_ids {
        let student = crate::services::scope::resolve_student_key(db, key).await?;
        // B-0060: enrollment takeover rule — a teacher may enroll only a
        // student already actively enrolled in one of their own classes, or
        // one not actively enrolled anywhere; a student held by another
        // teacher is 404 (same as unknown). Admins are unscoped.
        crate::services::scope::require_student_enrollable(db, &user, &student).await?;
        resolved.push(student);
    }

    for student in &resolved {
        let active_model = class_enrollment::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            class_id: sea_orm::ActiveValue::Set(id.clone()),
            student_id: sea_orm::ActiveValue::Set(student.id.to_string()),
            enrolled_at: sea_orm::ActiveValue::Set(now),
            active: sea_orm::ActiveValue::Set(true),
            display_name: sea_orm::ActiveValue::Set(None),
            metadata_json: sea_orm::ActiveValue::Set(None),
        };

        match class_enrollment::Entity::insert(active_model)
            .exec(db)
            .await
        {
            Ok(_) => count += 1,
            Err(e) => tracing::warn!("Failed to enroll student {}: {:?}", student.id, e),
        }
    }

    format::json(serde_json::json!({"enrolled": count, "total": payload.student_ids.len()}))
}

/// Provision student accounts for a class — the teacher's class setup does
/// it FOR them (owner directive 2026-11-18: students must never register
/// manually). For each name: create a student user (email
/// `<slug>@class.local`, shared class password — default: the class code)
/// and enroll it. Re-provisioning the same names is idempotent.
#[utoipa::path(
    post,
    path = "/management/classes/{id}/provision-students",
    request_body = ProvisionStudentsRequest,
    responses((status = 200, description = "Students provisioned and enrolled")),
    tag = TAG
)]
pub async fn provision_students(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
    Json(payload): Json<ProvisionStudentsRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    // T-248: provisioning creates users + enrollments inside a class — owner
    // or admin only; foreign and missing ids both 404.
    let cls = crate::services::scope::require_class_owner(db, &user, &id).await?;

    // Shared class password: teacher-supplied, else the class code (already
    // on the whiteboard-friendly CODE_CHARS alphabet).
    let password = payload
        .password
        .clone()
        .filter(|p| p.trim().len() >= 6)
        .unwrap_or_else(|| cls.class_code.clone().unwrap_or_default());
    if password.trim().is_empty() {
        return Err(loco_rs::Error::BadRequest(
            "no password available (class has no code and none was supplied)".into(),
        ));
    }
    let password_hash = crate::services::auth::hash_password(password.trim())
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    let now = chrono::Utc::now().timestamp();
    let mut roster: Vec<ProvisionedStudent> = Vec::new();

    for name in &payload.names {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Idempotency: a student user with this username already exists →
        // report "exists" and make sure the enrollment is in place.
        let existing = user::Entity::find()
            .filter(user::Column::Username.eq(trimmed))
            .filter(user::Column::Role.eq("student"))
            .one(db)
            .await
            .map_err(|_| loco_rs::Error::InternalServerError)?;

        let user_id = match existing {
            Some(u) => {
                let enrollment = class_enrollment::ActiveModel {
                    id: sea_orm::ActiveValue::NotSet,
                    class_id: sea_orm::ActiveValue::Set(id.clone()),
                    student_id: sea_orm::ActiveValue::Set(u.id.to_string()),
                    enrolled_at: sea_orm::ActiveValue::Set(now),
                    active: sea_orm::ActiveValue::Set(true),
                    display_name: sea_orm::ActiveValue::Set(Some(trimmed.to_string())),
                    metadata_json: sea_orm::ActiveValue::Set(None),
                };
                if let Err(e) = enrollment.insert(db).await {
                    tracing::warn!("provision re-enroll {} skipped: {:?}", trimmed, e);
                }
                roster.push(ProvisionedStudent {
                    name: trimmed.to_string(),
                    login: u.username.clone(),
                    email: u.email.clone(),
                    user_id: u.id.to_string(),
                    status: "exists".to_string(),
                });
                u.id
            }
            None => {
                // Fresh account: dedupe the email across the whole server.
                let slug = trimmed.to_lowercase().replace(' ', "-");
                let mut email = format!("{slug}@class.local");
                let mut n = 2;
                loop {
                    let taken = user::Entity::find()
                        .filter(user::Column::Email.eq(&email))
                        .one(db)
                        .await
                        .map_err(|_| loco_rs::Error::InternalServerError)?;
                    if taken.is_none() {
                        break;
                    }
                    email = format!("{slug}{n}@class.local");
                    n += 1;
                }

                let active = user::ActiveModel {
                    username: Set(trimmed.to_string()),
                    email: Set(email.clone()),
                    full_name: Set(Some(trimmed.to_string())),
                    role: Set("student".to_string()),
                    subsection_id: Set(None),
                    password_hash: Set(Some(password_hash.clone())),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                };
                let inserted = active.insert(db).await.map_err(|e| {
                    tracing::error!("provision student {trimmed} failed: {e:?}");
                    loco_rs::Error::InternalServerError
                })?;

                let enrollment = class_enrollment::ActiveModel {
                    id: sea_orm::ActiveValue::NotSet,
                    class_id: sea_orm::ActiveValue::Set(id.clone()),
                    student_id: sea_orm::ActiveValue::Set(inserted.id.to_string()),
                    enrolled_at: sea_orm::ActiveValue::Set(now),
                    active: sea_orm::ActiveValue::Set(true),
                    display_name: sea_orm::ActiveValue::Set(Some(trimmed.to_string())),
                    metadata_json: sea_orm::ActiveValue::Set(None),
                };
                if let Err(e) = enrollment.insert(db).await {
                    tracing::warn!("provision enrollment {} failed: {:?}", trimmed, e);
                }

                roster.push(ProvisionedStudent {
                    name: trimmed.to_string(),
                    login: trimmed.to_string(),
                    email,
                    user_id: inserted.id.to_string(),
                    status: "created".to_string(),
                });
                inserted.id
            }
        };
        // Best-effort (T-327): every provisioned student (new or existing) has
        // a sync-server account, so "Continue on your device" needs no
        // teacher step. Idempotent; never fails provisioning.
        if let Err(e) = crate::services::sync_user::ensure_account(db, user_id).await {
            tracing::warn!("provision: sync account for user {user_id} failed: {e}");
        }
    }

    format::json(serde_json::json!({
        "class_id": id,
        "class_code": cls.class_code,
        "password": password.trim(),
        "lan_ip": lan_ip(),
        "students": roster,
    }))
}

/// Transfer a student out of a class (soft-delete).
#[utoipa::path(
    delete,
    path = "/management/classes/{id}/students/{student_id}",
    responses((status = 200, description = "Student transferred out")),
    tag = TAG
)]
pub async fn transfer_student(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path((id, student_id)): Path<(String, String)>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    // T-248: transferring a student out of a class — owner or admin only.
    crate::services::scope::require_class_owner(db, &user, &id).await?;

    let enrollment = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::ClassId.eq(&id))
        .filter(class_enrollment::Column::StudentId.eq(&student_id))
        .filter(class_enrollment::Column::Active.eq(true))
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?
        .ok_or(loco_rs::Error::NotFound)?;

    let enrollment_id = enrollment.id;
    let mut active: class_enrollment::ActiveModel = enrollment.into();
    active.active = sea_orm::ActiveValue::Set(false);
    if let Err(e) = active.update(db).await {
        if e.to_string().contains("UNIQUE constraint failed") {
            // Unique constraint failed because a matching historical inactive record already exists!
            // We can safely hard-delete this duplicate active record instead.
            class_enrollment::Entity::delete_by_id(enrollment_id)
                .exec(db)
                .await
                .map_err(|delete_err| {
                    tracing::error!(
                        "Failed to fallback delete student enrollment: {:?}",
                        delete_err
                    );
                    loco_rs::Error::InternalServerError
                })?;
        } else {
            tracing::error!("Failed to transfer student: {:?}", e);
            return Err(loco_rs::Error::InternalServerError);
        }
    }

    format::json(serde_json::json!({"status": "transferred"}))
}

/// Generate study sessions for all students in a class.
#[utoipa::path(
    post,
    path = "/management/classes/{id}/generate-sessions",
    request_body = GenerateForClassRequest,
    responses((status = 200, description = "Batch generation started")),
    tag = TAG
)]
pub async fn generate_sessions(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
    Json(payload): Json<GenerateForClassRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    // T-248: generating sessions for a class's students — owner or admin only.
    crate::services::scope::require_class_owner(db, &user, &id).await?;

    // Get active student IDs for this class
    let enrollments = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::ClassId.eq(&id))
        .filter(class_enrollment::Column::Active.eq(true))
        .all(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    // For now, return the count — actual generation happens via the existing
    // generate_all_sessions endpoint in profile_assignments
    let student_count = enrollments.len();

    format::json(serde_json::json!({
        "status": "queued",
        "class_id": id,
        "student_count": student_count,
        "track_profile_id": payload.track_profile_id,
        "n_value": payload.n_value.unwrap_or(3)
    }))
}

// ── Class-code based endpoints ──

/// Lookup a class by its 6-character enrollment code.
///
/// Teacher/admin only (T-248): a teacher can look up their own classes by
/// code; a foreign teacher's code is indistinguishable from an unknown code
/// (404). Student self-service lookup moves out of the management prefix in
/// T-254.
#[utoipa::path(
    get,
    path = "/management/classes/code/{code}",
    responses(
        (status = 200, description = "Class found"),
        (status = 404, description = "Code not found")
    ),
    tag = TAG
)]
pub async fn lookup_by_code(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(code): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    let c = class::Entity::find()
        .filter(class::Column::ClassCode.eq(&code))
        // T-248: ownership-scoped — a foreign teacher's code returns no rows.
        .filter(crate::services::scope::class_scope(&user))
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?
        .ok_or(loco_rs::Error::NotFound)?;

    format::json(serde_json::json!({
        "id": c.id,
        "name": c.name,
        "class_code": c.class_code,
        "subject_area": c.subject_area,
        "teacher_id": c.teacher_id,
        "period": c.period,
        "academic_year": c.academic_year,
    }))
}

/// Self-enroll in a class using its 6-character code.
///
/// Requires a valid JWT in the Authorization header. The authenticated user
/// is enrolled in the class matching the given code: students join by code
/// (self-enrollment), teachers only enroll their own classes (T-248), admins
/// anywhere.
#[derive(Debug, Deserialize, ToSchema)]
pub struct EnrollByCodeRequest {
    /// Optional display name override.
    pub display_name: Option<String>,
}

#[utoipa::path(
    post,
    path = "/management/classes/code/{code}/enroll",
    request_body = EnrollByCodeRequest,
    responses(
        (status = 200, description = "Enrolled"),
        (status = 404, description = "Code not found"),
        (status = 409, description = "Already enrolled")
    ),
    tag = TAG
)]
pub async fn enroll_by_code(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(code): Path<String>,
    Json(payload): Json<EnrollByCodeRequest>,
) -> Result<Response> {
    // Student self-enrollment: any authenticated student may join a class by
    // code. (No teacher/admin gate — this endpoint enrolls the calling user's
    // own student profile, identified by the JWT's subject.)
    let db = &ctx.db;
    let now = chrono::Utc::now().timestamp();

    // Find class by code
    let class = class::Entity::find()
        .filter(class::Column::ClassCode.eq(&code))
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?
        .ok_or(loco_rs::Error::NotFound)?;

    // T-248 actor gate: admins enroll anywhere; teachers only into their own
    // class (foreign code = unknown code, 404); students self-enroll — the
    // whole point of an enrollment code. Students are currently 403'd off
    // /api/v1/management/* by middleware; T-254 relocates this route to the
    // student-authenticated surface, and this handler stays role-complete so
    // the move needs no logic change.
    match user.role.to_ascii_lowercase().as_str() {
        "admin" => {}
        "teacher" if class.teacher_id == user.id.to_string() => {}
        "student" => {}
        _ => return Err(loco_rs::Error::NotFound),
    }

    let student_id = user.id.to_string();

    // Check if already enrolled
    let existing = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::ClassId.eq(&class.id))
        .filter(class_enrollment::Column::StudentId.eq(&student_id))
        .filter(class_enrollment::Column::Active.eq(true))
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    if existing.is_some() {
        return Err(Error::BadRequest("already enrolled in this class".into()));
    }

    // Enroll
    let active_model = class_enrollment::ActiveModel {
        id: sea_orm::ActiveValue::NotSet,
        class_id: sea_orm::ActiveValue::Set(class.id.clone()),
        student_id: sea_orm::ActiveValue::Set(student_id),
        enrolled_at: sea_orm::ActiveValue::Set(now),
        active: sea_orm::ActiveValue::Set(true),
        display_name: sea_orm::ActiveValue::Set(payload.display_name),
        metadata_json: sea_orm::ActiveValue::Set(None),
    };

    class_enrollment::Entity::insert(active_model)
        .exec(db)
        .await
        .map_err(|e| {
            tracing::error!("Failed to enroll student: {:?}", e);
            loco_rs::Error::InternalServerError
        })?;

    format::json(serde_json::json!({
        "status": "enrolled",
        "class_id": class.id,
        "class_name": class.name,
        "student_id": user.id,
    }))
}
