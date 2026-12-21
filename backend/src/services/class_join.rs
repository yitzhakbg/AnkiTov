//! Class join waiting-room core logic (T-326).
//!
//! One place owns the join-request rules shared by the public join endpoint
//! (`controllers/join.rs`) and the teacher Waiting Room
//! (`controllers/management/join_requests.rs`):
//!
//! - name normalization + duplicate / OCR-similar / incomplete flags
//! - the bounded "pending" queue constants (rate limit, per-class cap)
//! - [`approve_pending`] — turning an approved request into exactly ONE
//!   student account + ONE active enrollment, with a system-generated login
//!   handle and a random one-time activation code (the display name is a
//!   label, never a credential).
//!
//! Design: `specs/design/2026-12-20-class-join-waiting-room.md`.

use rand::Rng;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    Set,
};
use serde::Serialize;

use crate::models::entities::{class, class_enrollment, class_join_request, user};

/// Maximum pending join requests a single class may hold at once.
pub const PENDING_CAP: u64 = 200;
/// Submission throttle window (per client IP).
pub const RATE_WINDOW_SECS: u64 = 60;
/// Maximum join submissions per client IP per [`RATE_WINDOW_SECS`].
pub const RATE_MAX_HITS: u32 = 10;
/// Maximum length (chars) of a proposed display name / ID.
pub const MAX_NAME_LEN: usize = 80;
/// Maximum length (chars) of the optional school identifier.
pub const MAX_IDENTIFIER_LEN: usize = 80;
/// Accepted values for `classes.join_mode`.
pub const JOIN_MODES: &[&str] = &["approval", "open", "closed"];
/// Default join mode for newly created (and pre-existing) classes.
pub const DEFAULT_JOIN_MODE: &str = "approval";
/// Cookie carrying the opaque per-device token that lets a student poll the
/// status of their own request (never grants access to anything else).
pub const DEVICE_COOKIE: &str = "ankitov_join_device";

/// Unambiguous alphabet for generated handles / activation codes.
const CODE_CHARS: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// Waiting-room flags attached to each join request (spec decision 5).
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct JoinFlags {
    /// Same normalized ID as an active student or another pending request.
    pub duplicate: bool,
    /// Spelling close to an existing student (case/space/OCR-like confusion).
    pub similar: bool,
    /// `classes.require_identifier` is on but no identifier was supplied.
    pub incomplete: bool,
}

impl JoinFlags {
    /// True when any flag is set (the Waiting Room badges the row).
    pub fn any(&self) -> bool {
        self.duplicate || self.similar || self.incomplete
    }
}

/// The result of activating a pending join request.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovedStudent {
    pub request_id: i32,
    pub class_id: String,
    pub user_id: String,
    pub display_name: String,
    /// System-generated login handle (never the typed display name).
    pub login: String,
    /// Random one-time activation code (shown once to the teacher).
    pub activation_code: String,
}

/// Normalize a proposed display name / ID for duplicate detection:
/// trim, collapse internal whitespace, lowercase.
pub fn normalize_name(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Build a join-request lookup key collapsing both whitespace and common
/// OCR / keyboard confusions (`0`↔`o`, `1`/`i`↔`l`, `5`↔`s`, `3`↔`e`,
/// `rn`↔`m`).
fn loose_key(normalized: &str) -> String {
    let replaced: String = normalized
        .replace("rn", "m")
        .chars()
        .map(|c| match c {
            '0' => 'o',
            '1' => 'l',
            'i' => 'l',
            '5' => 's',
            '3' => 'e',
            _ => c,
        })
        .collect();
    replaced.split_whitespace().collect::<Vec<_>>().join("")
}

/// Levenshtein edit distance over Unicode scalar values.
fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Whether `a` and `b` look like two spellings of the same student name but
/// are not identical after normalization (identical names are `duplicate`,
/// not `similar`).
pub fn names_are_similar(a: &str, b: &str) -> bool {
    let na = normalize_name(a);
    let nb = normalize_name(b);
    if na.is_empty() || nb.is_empty() || na == nb {
        return false;
    }
    let la = loose_key(&na);
    let lb = loose_key(&nb);
    if la == lb {
        return true;
    }
    let len_a = la.chars().count();
    let len_b = lb.chars().count();
    let max_len = len_a.max(len_b);
    let min_len = len_a.min(len_b);
    // Short IDs tolerate one edit; longer names tolerate two.
    let threshold = if max_len <= 4 { 1 } else { 2 };
    if levenshtein(&la, &lb) <= threshold {
        return true;
    }
    // Containment: "sara" vs "sara ahmed" (only for non-trivial lengths so a
    // two-letter prefix does not flag every name).
    min_len >= 4 && (la.contains(&lb) || lb.contains(&la))
}

/// Compute the Waiting Room flags for one request.
///
/// `existing_names` is every other name in the class: display names of
/// active enrollments plus the proposed names of OTHER pending requests (the
/// caller must exclude the request being inspected).
pub fn compute_flags(
    req: &class_join_request::Model,
    existing_names: &[String],
    require_identifier: bool,
) -> JoinFlags {
    let duplicate = existing_names
        .iter()
        .any(|n| normalize_name(n) == req.normalized_name);
    let similar = !duplicate
        && existing_names
            .iter()
            .any(|n| names_are_similar(&req.proposed_name, n));
    let incomplete = require_identifier
        && req
            .identifier
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);
    JoinFlags {
        duplicate,
        similar,
        incomplete,
    }
}

/// Generate an opaque device token (lowercase hex, 32 chars).
pub fn generate_device_token() -> String {
    let mut rng = rand::thread_rng();
    (0..32)
        .map(|_| {
            let v: u8 = rng.gen_range(0..16);
            std::char::from_digit(v as u32, 16).unwrap_or('0')
        })
        .collect()
}

/// Generate a random code from the unambiguous alphabet (no 0/O/1/I/L).
pub fn random_code(len: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| {
            let idx = rng.gen_range(0..CODE_CHARS.len());
            CODE_CHARS[idx] as char
        })
        .collect()
}

/// One-time activation code shown to the teacher after approval, e.g.
/// `K7RM-4QXA`.
pub fn generate_activation_code() -> String {
    format!("{}-{}", random_code(4), random_code(4))
}

/// Count pending join requests for a class.
pub async fn pending_count(db: &DatabaseConnection, class_id: &str) -> Result<u64, loco_rs::Error> {
    class_join_request::Entity::find()
        .filter(class_join_request::Column::ClassId.eq(class_id))
        .filter(class_join_request::Column::Status.eq("pending"))
        .count(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)
}

/// Unique system login handle: `stu-xxxxxx`, checked against `users.username`.
async fn unique_login_handle(db: &DatabaseConnection) -> Result<String, loco_rs::Error> {
    for _ in 0..16 {
        let candidate = format!("stu-{}", random_code(6).to_lowercase());
        let taken = user::Entity::find()
            .filter(user::Column::Username.eq(&candidate))
            .one(db)
            .await
            .map_err(|_| loco_rs::Error::InternalServerError)?;
        if taken.is_none() {
            return Ok(candidate);
        }
    }
    Err(loco_rs::Error::InternalServerError)
}

/// Activate a pending join request (spec decision 6): creates exactly ONE
/// student account and ONE active enrollment for the class, marks the request
/// `approved`, and returns the generated login + one-time activation code.
///
/// The account's username is a system-generated `stu-*` handle; the
/// approved display name is stored as the enrollment's `display_name` (an
/// editable label, never a credential). The activation code is hashed into
/// `users.password_hash` and never persisted in clear.
pub async fn approve_pending(
    db: &DatabaseConnection,
    class_row: &class::Model,
    req: &class_join_request::Model,
    display_name_override: Option<String>,
    decided_by: Option<i64>,
) -> Result<ApprovedStudent, loco_rs::Error> {
    let display_name = display_name_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| req.proposed_name.trim().to_string());
    if display_name.is_empty() || display_name.chars().count() > MAX_NAME_LEN {
        return Err(loco_rs::Error::BadRequest(format!(
            "display name must be 1-{MAX_NAME_LEN} characters"
        )));
    }

    let login = unique_login_handle(db).await?;
    let activation_code = generate_activation_code();
    let password_hash = crate::services::auth::hash_password_async(activation_code.clone())
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    let now = chrono::Utc::now().timestamp();

    let active = user::ActiveModel {
        username: Set(login.clone()),
        email: Set(format!("{login}@class.local")),
        full_name: Set(Some(display_name.clone())),
        role: Set("student".to_string()),
        subsection_id: Set(None),
        password_hash: Set(Some(password_hash)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let inserted = active.insert(db).await.map_err(|e| {
        tracing::error!("join approve: student insert failed: {e:?}");
        loco_rs::Error::InternalServerError
    })?;

    let metadata = serde_json::json!({
        "identifier": req.identifier,
        "request_id": req.id,
        "source": "join_request",
        "proposed_name": req.proposed_name,
    })
    .to_string();
    let enrollment = class_enrollment::ActiveModel {
        id: sea_orm::ActiveValue::NotSet,
        class_id: Set(class_row.id.clone()),
        student_id: Set(inserted.id.to_string()),
        enrolled_at: Set(now),
        active: Set(true),
        display_name: Set(Some(display_name.clone())),
        metadata_json: Set(Some(metadata)),
    };
    enrollment.insert(db).await.map_err(|e| {
        tracing::error!("join approve: enrollment insert failed: {e:?}");
        loco_rs::Error::InternalServerError
    })?;

    let req_meta = serde_json::json!({
        "display_name": display_name,
        "login": login,
        "source": "join_request",
    })
    .to_string();
    let mut req_active: class_join_request::ActiveModel = req.clone().into();
    req_active.status = Set("approved".to_string());
    req_active.decided_at = Set(Some(now));
    req_active.decided_by = Set(decided_by);
    req_active.student_id = Set(Some(inserted.id.to_string()));
    req_active.metadata_json = Set(Some(req_meta));
    req_active.update(db).await.map_err(|e| {
        tracing::error!("join approve: request update failed: {e:?}");
        loco_rs::Error::InternalServerError
    })?;

    // Best-effort (T-327): the new student gets a sync-server account so
    // "Continue on your device" works without a teacher step. Never fails
    // the approval.
    if let Err(e) = crate::services::sync_user::ensure_account(db, inserted.id).await {
        tracing::warn!(
            "join approve: sync account for user {} failed: {e}",
            inserted.id
        );
    }

    Ok(ApprovedStudent {
        request_id: req.id,
        class_id: class_row.id.clone(),
        user_id: inserted.id.to_string(),
        display_name,
        login,
        activation_code,
    })
}
