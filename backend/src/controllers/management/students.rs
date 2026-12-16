//! Student import endpoint — scans AnkiPlayGround for student profiles.
//!
//! Each subdirectory in AnkiPlayGround (containing collection.anki2) is treated
//! as a student profile. The directory name becomes the student's display name
//! and a slug is generated as the student ID.

use axum::extract::Multipart;
use axum::extract::{Query, State};
use axum::Extension;
use axum::Json;
use loco_rs::{app::AppContext, prelude::*};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use utoipa::ToSchema;

use crate::middleware::auth::{ensure_role, AuthUser};
use crate::models::entities::{class_enrollment, user};
use crate::services;

const TAG: &str = "Management Console";

/// Payload for the seat kiosk-level endpoint.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetKioskLevelRequest {
    /// 0 = practice-only kiosk, 1 = guided, 2 = full Anki. Clamped.
    pub kiosk_level: i32,
}

/// Resolve the student-profiles root directory ("playground").
///
/// Order: explicit request value → `ANKITOV_PROFILES_ROOT` env var →
/// `AnkiPlayGround` relative to the server's working directory (portable
/// default for local `cargo run` and container deployments).
fn resolve_profiles_root(explicit: Option<String>) -> PathBuf {
    if let Some(p) = explicit {
        return PathBuf::from(p);
    }
    if let Ok(dir) = std::env::var("ANKITOV_PROFILES_ROOT") {
        return PathBuf::from(dir);
    }
    PathBuf::from("AnkiPlayGround")
}

/// Resolve the demo Anki collection used to bootstrap new student profiles.
///
/// Order: `ANKITOV_DEMO_COLLECTION` env var → the macOS Anki default
/// (`$HOME/Library/Application Support/Anki2/demo/collection.anki2`).
/// Returns `None` when no usable candidate exists; callers skip the copy.
fn resolve_demo_collection() -> Option<PathBuf> {
    let candidate = if let Ok(p) = std::env::var("ANKITOV_DEMO_COLLECTION") {
        Some(PathBuf::from(p))
    } else {
        std::env::var("HOME").ok().map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Anki2")
                .join("demo")
                .join("collection.anki2")
        })
    };
    candidate.filter(|p| p.is_file())
}

/// Clamp a caller-supplied explicit path to the student-profiles root.
///
/// `scan-playground` (`?path=`) and `create-profiles` (`base_path`) accept an
/// explicit location, but a management operator must not be able to point
/// them at arbitrary server filesystem locations (T-248 S2b): an explicit
/// value is resolved *relative to the profiles root* and must stay inside it.
/// Absolute paths and `..` traversal that escapes the root are rejected with
/// 400. Omitted values resolve to the root itself, and the clamp applies to
/// every role — a server-side directory-write primitive is not worth an
/// arbitrary-filesystem escape hatch, even for admins.
fn clamp_to_profiles_root(explicit: Option<String>) -> Result<PathBuf, Error> {
    let root = resolve_profiles_root(None);
    let Some(raw) = explicit else {
        return Ok(root);
    };

    let candidate = Path::new(raw.trim());
    if candidate.is_absolute() {
        return Err(Error::BadRequest(
            "path must be relative to the student-profiles root".to_string(),
        ));
    }

    let root_norm = lexical_normalize(&root);
    let joined = lexical_normalize(&root.join(candidate));
    if !joined.starts_with(&root_norm) {
        return Err(Error::BadRequest(
            "path escapes the student-profiles root".to_string(),
        ));
    }
    Ok(joined)
}

/// Lexically resolve `.` / `..` in a path without touching the disk, so
/// containment is decided on the canonical shape rather than trusting the
/// caller's spelling.
fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut out: Vec<Component> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // `..` at a filesystem root is a no-op.
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => out.push(comp),
            },
            other => out.push(other),
        }
    }
    out.iter().map(|c| c.as_os_str()).collect()
}

/// Query params for scan-playground endpoint.
#[derive(Debug, Deserialize)]
pub struct ScanQuery {
    pub path: Option<String>,
}

/// Response entry for a found student profile.
#[derive(Debug, Serialize, ToSchema)]
pub struct StudentProfileEntry {
    pub name: String,
    pub student_id: String,
    pub display_name: String,
    pub anki2_path: String,
    pub has_collection: bool,
}

/// Request to enroll imported students into a class.
#[derive(Debug, Deserialize, ToSchema)]
pub struct BulkEnrollRequest {
    pub class_id: String,
    pub student_ids: Vec<String>,
    pub display_names: Option<Vec<String>>,
}

/// Set a student's seat kiosk level (owner decision 2026-11-23).
///
/// The level is read by SeatManager at the student's NEXT seat start
/// (users.kiosk_level → ANKITOV_SEAT_KIOSK_LEVEL → kiosk.py). A running
/// seat keeps its current level until restarted.
#[utoipa::path(
    put,
    path = "/management/students/{id}/kiosk-level",
    request_body = SetKioskLevelRequest,
    params(("id" = i64, Path, description = "Student user id")),
    responses((status = 200, description = "Kiosk level updated")),
    tag = TAG
)]
pub async fn set_kiosk_level(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    axum::extract::Path(id): axum::extract::Path<i64>,
    Json(payload): Json<SetKioskLevelRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;
    let level = payload.kiosk_level.clamp(0, 2);

    // T-248 S2b: a teacher may only act on students reachable through an
    // active enrollment in one of their own classes; foreign and missing
    // ids both 404 (no existence oracle).
    crate::services::scope::require_student_visible(db, &user, id).await?;

    let mut active: user::ActiveModel = user::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?
        .ok_or(loco_rs::Error::NotFound)?
        .into();
    active.kiosk_level = sea_orm::ActiveValue::Set(level);
    active.updated_at = sea_orm::ActiveValue::Set(chrono::Utc::now().timestamp());
    user::Entity::update(active).exec(db).await.map_err(|e| {
        tracing::error!("Failed to set kiosk level for user {id}: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    format::json(serde_json::json!({ "status": "ok", "kiosk_level": level }))
}

/// Routes for student import.
pub fn routes() -> Routes {
    Routes::new()
        .add("/management/students/scan-playground", get(scan_playground))
        .add("/management/students/bulk-enroll", post(bulk_enroll))
        .add(
            "/management/students/create-profiles",
            post(create_profiles),
        )
        .add("/management/students/populate-decks", post(populate_decks))
        .add("/management/students/import-file", post(import_file))
        .add(
            "/management/students/{id}/kiosk-level",
            put(set_kiosk_level),
        )
}

/// Scan AnkiPlayGround directory and return all student profiles found.
#[utoipa::path(
    get,
    path = "/management/students/scan-playground",
    responses(
        (status = 200, description = "List of student profiles found", body = Vec<StudentProfileEntry>)
    ),
    tag = TAG
)]
pub async fn scan_playground(
    State(_ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Query(params): Query<ScanQuery>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    // T-248 S2b: `?path=` may not leave the student-profiles root.
    let dir = clamp_to_profiles_root(params.path)?;

    if !dir.exists() || !dir.is_dir() {
        return format::json(Vec::<StudentProfileEntry>::new());
    }

    let mut profiles = Vec::new();
    let skip = ["addons21", "logs", "User 1"];

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if skip.contains(&name.as_str()) || name.starts_with('.') || name == "README.txt" {
                continue;
            }
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }

            let student_id = name.to_lowercase().replace(' ', "-");
            let display_name = name
                .split('-')
                .map(|w| {
                    let mut c = w.chars();
                    match c.next() {
                        Some(f) => f.to_uppercase().to_string() + c.as_str(),
                        None => String::new(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            let collection_path = entry.path().join("collection.anki2");
            let has_collection = collection_path.exists();

            profiles.push(StudentProfileEntry {
                name: name.clone(),
                student_id,
                display_name: display_name.clone(),
                anki2_path: collection_path.to_string_lossy().to_string(),
                has_collection,
            });
        }
    }

    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    format::json(profiles)
}

/// Bulk-enroll students into a class.
#[utoipa::path(
    post,
    path = "/management/students/bulk-enroll",
    request_body = BulkEnrollRequest,
    responses(
        (status = 200, description = "Students enrolled")
    ),
    tag = TAG
)]
pub async fn bulk_enroll(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Json(payload): Json<BulkEnrollRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;
    let now = chrono::Utc::now().timestamp();
    let mut enrolled = 0;
    let mut skipped = 0;

    // T-248 S2b: enrolling writes into a class — owner or admin only
    // (foreign and missing class ids both 404).
    crate::services::scope::require_class_owner(db, &user, &payload.class_id).await?;

    // T-248 S2b: fail closed — every student key must resolve to a real
    // student (numeric id or username slug) BEFORE any enrollment row is
    // written, so a mixed batch is rejected whole: no partial state and no
    // per-key existence oracle. The stored key is the canonical numeric user
    // id, so roster rows stay consistent with the student-visibility guard.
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

    for (i, student) in resolved.into_iter().enumerate() {
        let display_name = payload
            .display_names
            .as_ref()
            .and_then(|names| names.get(i).cloned());
        // Try direct insert — if it fails due to unique constraint, skip
        let active_model = crate::models::entities::class_enrollment::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            class_id: sea_orm::ActiveValue::Set(payload.class_id.clone()),
            student_id: sea_orm::ActiveValue::Set(student.id.to_string()),
            enrolled_at: sea_orm::ActiveValue::Set(now),
            active: sea_orm::ActiveValue::Set(true),
            display_name: sea_orm::ActiveValue::Set(display_name),
            metadata_json: sea_orm::ActiveValue::Set(None),
        };

        match crate::models::entities::class_enrollment::Entity::insert(active_model)
            .exec(db)
            .await
        {
            Ok(_) => enrolled += 1,
            Err(e) => {
                tracing::warn!("Enroll skip for {}: {:?}", student.id, e);
                skipped += 1;
            }
        }
    }

    format::json(serde_json::json!({
        "enrolled": enrolled,
        "skipped": skipped,
        "total": payload.student_ids.len()
    }))
}

/// Request to create Anki profile directories.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateProfilesRequest {
    pub names: Vec<String>,
    pub base_path: Option<String>,
    pub copy_demo_collection: Option<bool>,
}

/// Request to bulk-populate decks into student profiles.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PopulateDecksRequest {
    pub class_id: String,
    pub deck_ids: Option<Vec<String>>,
}

/// Request to import students from file.
#[derive(Debug, Deserialize)]
pub struct ImportFileQuery {
    pub class_id: String,
    pub delimiter: Option<char>,
}

/// Response for file import endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImportFileResponse {
    pub enrolled: usize,
    pub skipped: usize,
    pub errors: Vec<ImportError>,
    #[schema(value_type = Vec<Object>)]
    pub students: Vec<serde_json::Value>,
}

/// Error during file import.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImportError {
    pub row: usize,
    pub reason: String,
}

/// Successfully imported student.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImportedStudent {
    pub student_id: String,
    pub display_name: String,
}

/// Create Anki profile directories for a list of student names.
#[utoipa::path(
    post,
    path = "/management/students/create-profiles",
    request_body = CreateProfilesRequest,
    responses((status = 200, description = "Profiles created")),
    tag = TAG
)]
pub async fn create_profiles(
    State(_ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Json(payload): Json<CreateProfilesRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    // T-248 S2b: `base_path` may not leave the student-profiles root (the
    // clamp applies to admins too — a server-side directory-creation
    // primitive is not worth an arbitrary-filesystem-write escape hatch).
    let base_path = clamp_to_profiles_root(payload.base_path)?;
    let base = Path::new(&base_path);
    let demo = resolve_demo_collection();
    let copy_demo = payload.copy_demo_collection.unwrap_or(true);

    let mut created = 0;
    let mut skipped = 0;
    let skip = ["addons21", "logs", "User 1"];
    let mut profiles = Vec::new();

    for name in &payload.names {
        let trimmed = name.trim();
        if trimmed.is_empty() || skip.contains(&trimmed) {
            skipped += 1;
            continue;
        }

        let dir = base.join(trimmed);
        let student_id = trimmed.to_lowercase().replace(' ', "-");
        let display_name = trimmed.to_string();

        if dir.exists() {
            skipped += 1;
            profiles.push(serde_json::json!({
                "name": trimmed, "student_id": student_id,
                "display_name": display_name, "status": "exists"
            }));
            continue;
        }

        match std::fs::create_dir_all(&dir) {
            Ok(_) => {
                // Optionally copy demo collection
                let dest = dir.join("collection.anki2");
                if copy_demo {
                    if let Some(demo) = demo.as_ref() {
                        if demo.exists() {
                            let _ = std::fs::copy(demo, &dest);
                        }
                    }
                }
                created += 1;
                profiles.push(serde_json::json!({
                    "name": trimmed, "student_id": student_id,
                    "display_name": display_name, "status": "created",
                    "anki2_path": dest.to_string_lossy()
                }));
            }
            Err(e) => {
                skipped += 1;
                tracing::warn!("Failed to create dir for {}: {:?}", trimmed, e);
                profiles.push(serde_json::json!({
                    "name": trimmed, "student_id": student_id,
                    "status": "error", "error": e.to_string()
                }));
            }
        }
    }

    format::json(serde_json::json!({
        "created": created, "skipped": skipped,
        "total": payload.names.len(), "profiles": profiles
    }))
}

/// Bulk-populate decks into all student profiles in a class.
#[utoipa::path(
    post,
    path = "/management/students/populate-decks",
    request_body = PopulateDecksRequest,
    responses((status = 200, description = "Decks populated")),
    tag = TAG
)]
pub async fn populate_decks(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Json(payload): Json<PopulateDecksRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    // T-248 S2b: populating decks writes into class profiles — owner or
    // admin only (foreign and missing class ids both 404).
    crate::services::scope::require_class_owner(db, &user, &payload.class_id).await?;

    // Get all enrolled students for this class
    let enrollments = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::ClassId.eq(&payload.class_id))
        .filter(class_enrollment::Column::Active.eq(true))
        .all(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    // Get deck info if specific decks requested
    let mut deck_paths = Vec::new();
    if let Some(ref deck_ids) = payload.deck_ids {
        for deck_id_str in deck_ids {
            if let Ok(deck_id) = deck_id_str.parse::<i32>() {
                // T-315 bug 2: scope the lookup to decks the caller owns
                // (admin: any). Foreign and missing ids both resolve to None
                // and are silently skipped — no foreign deck name leaks into
                // the response, and existence is not oracle-revealed.
                let deck = crate::services::scope::find_owned_deck(db, &user, deck_id).await?;
                if let Some(d) = deck {
                    deck_paths.push(d.name);
                }
            }
        }
    }

    let base = resolve_profiles_root(None);
    let demo = resolve_demo_collection();
    let mut populated = 0;

    for enrollment in &enrollments {
        let dir = base.join(&enrollment.student_id);
        if !dir.exists() {
            continue;
        }

        // For now, ensure collection.anki2 exists
        let coll = dir.join("collection.anki2");
        if !coll.exists() {
            // Copy demo collection as base
            if let Some(demo) = demo.as_ref() {
                if demo.exists() {
                    let _ = std::fs::copy(demo, &coll);
                    populated += 1;
                }
            }
        } else {
            populated += 1; // Already has collection
        }
    }

    format::json(serde_json::json!({
        "populated": populated,
        "total_students": enrollments.len(),
        "decks": deck_paths
    }))
}

/// Import students from uploaded CSV/TSV/XLSX file.
#[utoipa::path(
    post,
    path = "/management/students/import-file",
    responses(
        (status = 200, description = "Import results", body = ImportFileResponse),
        (status = 422, description = "Validation error"),
        (status = 404, description = "Class not found")
    ),
    tag = TAG
)]
pub async fn import_file(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    mut multipart: Multipart,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let db = &ctx.db;

    // Extract class_id from form field
    let mut class_id = None;
    let mut file_data = None;
    let mut file_name = String::from("import.csv");

    while let Some(field) = multipart.next_field().await.map_err(|e| {
        tracing::error!("Multipart error: {:?}", e);
        Error::InternalServerError
    })? {
        let name = field.name().unwrap_or("").to_string();
        if name == "class_id" {
            match field.text().await {
                Ok(text) => class_id = Some(text),
                Err(e) => {
                    tracing::error!("Failed to read class_id field: {:?}", e);
                    return Err(Error::BadRequest("Invalid class_id field".to_string()));
                }
            }
        } else if name == "file" {
            if let Some(fname) = field.file_name() {
                file_name = fname.to_string();
            }
            match field.bytes().await {
                Ok(bytes) => {
                    file_data = Some(bytes);
                }
                Err(e) => {
                    tracing::error!("Failed to read file field: {:?}", e);
                    return Err(Error::BadRequest("Invalid file field".to_string()));
                }
            }
        }
    }

    let class_id =
        class_id.ok_or_else(|| Error::BadRequest("Missing class_id parameter".to_string()))?;

    let file_data =
        file_data.ok_or_else(|| Error::BadRequest("Missing file upload".to_string()))?;

    // T-248 S2b: the import writes enrollments into the class — owner or
    // admin only; foreign and missing class ids both 404 (no existence
    // oracle). Ownership check replaces the old existence-only lookup.
    crate::services::scope::require_class_owner(db, &user, &class_id).await?;

    // Determine delimiter
    let delimiter = if file_name.ends_with(".tsv") {
        '\t'
    } else {
        ','
    };

    // Parse file
    let rows = services::student_import::parse_text_file(&file_data, delimiter)
        .map_err(Error::BadRequest)?;

    // Validate rows
    let (validated, validation_errors) = services::student_import::validate_rows(rows);

    // Import using existing bulk-enroll logic
    let mut enrolled = 0;
    let mut skipped = 0;
    let mut imported_students = Vec::new();

    for row in &validated {
        let active_model = crate::models::entities::class_enrollment::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            class_id: sea_orm::ActiveValue::Set(class_id.clone()),
            student_id: sea_orm::ActiveValue::Set(row.student_id.clone()),
            enrolled_at: sea_orm::ActiveValue::Set(chrono::Utc::now().timestamp()),
            active: sea_orm::ActiveValue::Set(true),
            display_name: sea_orm::ActiveValue::Set(Some(row.display_name.clone())),
            metadata_json: sea_orm::ActiveValue::Set(None),
        };

        match crate::models::entities::class_enrollment::Entity::insert(active_model)
            .exec(db)
            .await
        {
            Ok(_) => {
                enrolled += 1;

                // Best-effort: provision this student's Anki sync-server
                // credentials (unique profile name from display_name, password =
                // their numeric id) into the shared sync-users.env. A failure
                // here must NOT abort the import.
                if let Some((uid, fname)) = resolve_student_name(db, row.student_id.as_str()).await
                {
                    match services::sync_user::upsert_sync_user(db, uid, &fname).await {
                        Ok(profile) => {
                            imported_students.push(serde_json::json!({
                                "student_id": row.student_id,
                                "display_name": row.display_name,
                                "anki_profile": profile,
                            }));
                        }
                        Err(e) => {
                            tracing::warn!(
                                "sync-user provisioning failed for student {}: {:?}",
                                row.student_id,
                                e
                            );
                            imported_students.push(serde_json::json!({
                                "student_id": row.student_id,
                                "display_name": row.display_name,
                            }));
                        }
                    }
                } else {
                    imported_students.push(serde_json::json!({
                        "student_id": row.student_id,
                        "display_name": row.display_name,
                    }));
                }
            }
            Err(_) => {
                skipped += 1;
            }
        }
    }

    // Build error list
    let errors: Vec<ImportError> = validation_errors
        .iter()
        .map(|e| ImportError {
            row: e.row,
            reason: e.reason.clone(),
        })
        .collect();

    format::json(ImportFileResponse {
        enrolled,
        skipped,
        errors,
        students: imported_students,
    })
}

/// Resolve an imported `student_id` (a slug) to the student's numeric `users.id`
/// and their human-readable name.
///
/// The import file's `student_id` column is a machine-friendly slug (e.g.
/// `"fatima-al-rashid"`); the numeric id we need as the sync password lives on
/// the `users` row. We match the slug against `username` (the canonical slug
/// form); if the exact slug doesn't match, we normalize (hyphens/spaces) and
/// retry, then fall back to deriving a stable id from the slug hash so the
/// student is still provisioned even when slug forms differ.
///
/// Returns `(numeric_user_id, display_name)`, or `None` if no student can be
/// resolved.
async fn resolve_student_name(db: &sea_orm::DbConn, slug: &str) -> Option<(i64, String)> {
    let slug_norm = slug.to_lowercase();

    // 1) Exact username match.
    if let Ok(Some(u)) = user::Entity::find()
        .filter(user::Column::Username.eq(slug_norm.clone()))
        .one(db)
        .await
    {
        let name = u.full_name.clone().unwrap_or_else(|| u.username.clone());
        return Some((u.id, name));
    }

    // 2) Normalized match: convert the slug to a `first.last`-ish base and see
    //    if any username matches. (Best-effort; slugs are already unique.)
    let base = slug_norm
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .first()
        .map(|first| {
            let last = slug_norm
                .split(|c: char| !c.is_ascii_alphanumeric())
                .rfind(|p| !p.is_empty());
            match last {
                Some(l) if l != *first => format!("{}.{}", first, l),
                _ => first.to_string(),
            }
        });
    if let Some(base) = base {
        if let Ok(Some(u)) = user::Entity::find()
            .filter(user::Column::Username.eq(base))
            .one(db)
            .await
        {
            let name = u.full_name.clone().unwrap_or_else(|| u.username.clone());
            return Some((u.id, name));
        }
    }

    None
}
