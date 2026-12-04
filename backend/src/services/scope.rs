//! T-248 — per-teacher resource ownership scoping.
//!
//! Security primitive for the management controllers: every read and write on
//! a tenant resource (class, roster, deck, …) must be scoped to the calling
//! teacher's own rows. Admins are not scoped. Two shapes are provided:
//!
//! - [`class_scope`] — a SeaORM [`Condition`] for list queries, so a scoped
//!   list returns only the caller's rows (empty list for a foreign teacher,
//!   never someone else's data).
//! - [`require_class_owner`] — fetch-one guard for single-resource routes.
//! - [`require_student_visible`] — visibility guard for a student account: a
//!   teacher reaches a student only through an *active* enrollment in one of
//!   their own classes.
//! - [`resolve_student_key`] — resolves a student reference (numeric user id
//!   or username slug) to a real `role = student` row, for fail-closed bulk
//!   writes.
//! - [`require_student_enrollable`] — enrollment-takeover guard for the
//!   enrollment write paths: a teacher may enroll a student only if the
//!   student is already actively enrolled in one of the teacher's own
//!   classes or is not actively enrolled anywhere (admins unscoped).
//! - [`owned_scope`] / [`can_write_owned`] — the shared-library rule (S2e):
//!   tracks and track profiles are **globally readable** but only their owner
//!   (or an admin) may write them, and the per-owner tables (`profile_assignments`,
//!   `drill_links`, `generation_jobs`) list only the caller's rows.
//! - [`deck_scope`] / [`find_owned_deck`] — the deck counterparts (S2d); the
//!   deck routes use a `200 success:false` not-found body instead of `404`, so
//!   the guard yields `Option` and callers keep the byte-identical body.
//! - [`student_scope`] / [`StudentScope`] — the aggregate-read counterpart:
//!   the whole set of students the caller may aggregate over, for dashboard
//!   totals (stats, compliance, insights). A teacher's totals then cover only
//!   their own students, so a foreign student's activity can never move the
//!   numbers.
//!
//! # 404, never 403
//!
//! A teacher probing another teacher's class id gets `404 Not Found`, the
//! same response a nonexistent id produces. A `403` would act as an
//! existence oracle: it confirms the id is real but merely forbidden, which
//! is exactly what an attacker enumerating class ids wants to learn.
//!
//! The deck routes already answered a missing deck with the `ApiResponse`
//! house style (`200` + `{"success": false, "message": "Deck <id> not
//! found"}`), kept for the dashboard and existing tests. There the guard hides
//! a foreign deck behind the *byte-identical* body of a missing one: not only
//! the same status, but the same message. For a teacher, "not yours" and "does
//! not exist" are the same response; only an admin ever sees the difference.

use sea_orm::{ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter};

use crate::middleware::auth::AuthUser;
use crate::models::entities::{class, class_enrollment, deck, user};

/// Build the ownership filter for class-list queries.
///
/// - admin → match-all condition (sees every class);
/// - teacher → `teacher_id == user.id` (sees only their own classes).
///
/// Callers must have already gated the route to teacher/admin (middleware or
/// [`ensure_role`]); any other role reaching this function is a programming
/// error and is treated as least-privilege (no rows).
pub fn class_scope(user: &AuthUser) -> Condition {
    if user.role.eq_ignore_ascii_case("admin") {
        // Match-all: sea_orm's empty Condition is a no-op filter.
        Condition::all()
    } else {
        Condition::all().add(class::Column::TeacherId.eq(user.id.to_string()))
    }
}

/// Fetch a class the caller is allowed to act on, or fail as if it does not
/// exist.
///
/// - admin → any existing class;
/// - teacher → only classes where `teacher_id` equals the caller's id;
/// - missing id or foreign id → [`loco_rs::Error::NotFound`] (404; no
///   existence oracle — see module docs).
pub async fn require_class_owner(
    db: &DatabaseConnection,
    user: &AuthUser,
    class_id: &str,
) -> Result<class::Model, loco_rs::Error> {
    let found = class::Entity::find_by_id(class_id.to_string())
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    match found {
        Some(c) if user.role.eq_ignore_ascii_case("admin") => Ok(c),
        Some(c) if user.role.eq_ignore_ascii_case("teacher") => {
            if c.teacher_id == user.id.to_string() {
                Ok(c)
            } else {
                Err(loco_rs::Error::NotFound)
            }
        }
        // Students (and anything else) are least-privilege: 404, not 403.
        _ => Err(loco_rs::Error::NotFound),
    }
}

/// Guard: the caller may see or act on this student, or fail as if the
/// student does not exist.
///
/// - admin → any existing student account;
/// - teacher → the student must have an *active* enrollment
///   ([`class_enrollment`], `active = true`) in one of the teacher's own
///   classes (`class.teacher_id == user.id`) — a teacher reaches a student
///   only through a class they own;
/// - missing id, foreign student, or a non-student role →
///   [`loco_rs::Error::NotFound`] (404; no existence oracle).
pub async fn require_student_visible(
    db: &DatabaseConnection,
    user: &AuthUser,
    student_id: i64,
) -> Result<(), loco_rs::Error> {
    if user.role.eq_ignore_ascii_case("admin") {
        // Existence only, but only of a real student account.
        let found = user::Entity::find_by_id(student_id)
            .one(db)
            .await
            .map_err(|_| loco_rs::Error::InternalServerError)?;
        return match found {
            Some(u) if u.role.eq_ignore_ascii_case("student") => Ok(()),
            _ => Err(loco_rs::Error::NotFound),
        };
    }

    // Teacher: the student must be actively enrolled in one of *their* classes.
    let enrollments = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::StudentId.eq(student_id.to_string()))
        .filter(class_enrollment::Column::Active.eq(true))
        .all(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;
    if enrollments.is_empty() {
        return Err(loco_rs::Error::NotFound);
    }

    let class_ids: Vec<String> = enrollments.into_iter().map(|e| e.class_id).collect();
    let owned = class::Entity::find()
        .filter(class::Column::TeacherId.eq(user.id.to_string()))
        .filter(class::Column::Id.is_in(class_ids))
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    match owned {
        Some(_) => Ok(()),
        None => Err(loco_rs::Error::NotFound),
    }
}

/// Resolve a student reference that may be either a numeric user id
/// (`"311"`) or a username (`"t248-student-a"`) into a real
/// `role = student` user row.
///
/// Used by the bulk-enrollment write paths so a batch containing any
/// unknown or non-student key is rejected *before* any row is written
/// (fail closed — no partial state, no per-key enumeration signal).
/// Usernames are matched exactly first, then case-insensitively (they may
/// be stored raw, e.g. provisioned display names like "Fatima Al Rashid").
/// Anything unresolvable → [`loco_rs::Error::NotFound`].
pub async fn resolve_student_key(
    db: &DatabaseConnection,
    key: &str,
) -> Result<user::Model, loco_rs::Error> {
    let trimmed = key.trim();

    if let Ok(id) = trimmed.parse::<i64>() {
        // Numeric form: primary-key lookup.
        let found = user::Entity::find_by_id(id)
            .one(db)
            .await
            .map_err(|_| loco_rs::Error::InternalServerError)?;
        return student_row(found);
    }

    // Name form: exact username, then the lowercase normalization.
    let exact = user::Entity::find()
        .filter(user::Column::Username.eq(trimmed))
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;
    if exact.is_some() {
        return student_row(exact);
    }

    let lowered = user::Entity::find()
        .filter(user::Column::Username.eq(trimmed.to_lowercase()))
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;
    student_row(lowered)
}

/// Accept only a real `role = student` row; anything else is 404.
fn student_row(found: Option<user::Model>) -> Result<user::Model, loco_rs::Error> {
    match found {
        Some(u) if u.role.eq_ignore_ascii_case("student") => Ok(u),
        _ => Err(loco_rs::Error::NotFound),
    }
}

/// Guard: the caller may ENROLL this student into a class they own, or the
/// call fails as if the student did not exist.
///
/// Enrollment takeover rule (B-0060): a teacher may enroll a student only if
///
/// - the student is already *actively* enrolled in one of the teacher's own
///   classes (moving a student across the teacher's own classes is allowed), or
/// - the student has no active enrollment anywhere (a free agent — freshly
///   provisioned, imported, or transferred out).
///
/// A student actively enrolled only in ANOTHER teacher's class is
/// [`loco_rs::Error::NotFound`] — the same response as an unknown student, so
/// enrollment routes expose no "which teacher holds this student" oracle; such
/// students join through enroll-by-code or an admin instead. Inactive
/// (transferred-out) rows never bind a student to anyone. Admins are unscoped
/// (routes already gate non-admins to `teacher`; any other caller is treated
/// like a teacher, which is least-privilege here).
pub async fn require_student_enrollable(
    db: &DatabaseConnection,
    user: &AuthUser,
    student: &user::Model,
) -> Result<(), loco_rs::Error> {
    if user.role.eq_ignore_ascii_case("admin") {
        return Ok(());
    }

    let enrollments = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::StudentId.eq(student.id.to_string()))
        .filter(class_enrollment::Column::Active.eq(true))
        .all(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;
    if enrollments.is_empty() {
        // Rule (b): no active enrollment anywhere — a free agent.
        return Ok(());
    }

    let class_ids: Vec<String> = enrollments.into_iter().map(|e| e.class_id).collect();
    let owned = class::Entity::find()
        .filter(class::Column::TeacherId.eq(user.id.to_string()))
        .filter(class::Column::Id.is_in(class_ids))
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    match owned {
        // Rule (a): already actively enrolled in one of the caller's classes.
        Some(_) => Ok(()),
        None => Err(loco_rs::Error::NotFound),
    }
}

/// The set of students an aggregate read (stats, compliance, insights) may
/// cover — the list-shaped counterpart of [`require_student_visible`].
///
/// Aggregate routes answer "how are *my* students doing", so they need the
/// whole visible set rather than a per-id guard: filtering the aggregate by
/// [`StudentScope::ids`] makes a teacher's totals independent of every other
/// teacher's students (a foreign student's session cannot move the numbers),
/// while the totals themselves stay well-defined instead of becoming a
/// per-row 404 (there is no id to hide).
pub enum StudentScope {
    /// Admin: unscoped — every student in the school.
    All,
    /// Teacher: exactly the students actively enrolled in one of the caller's
    /// own classes. May be empty, which matches no rows.
    Visible(Vec<user::Model>),
}

impl StudentScope {
    /// Student ids as strings — the form stored in denormalized aggregate
    /// columns (`capsule_session.student_id`, `retention_exception.user_id`).
    ///
    /// `None` means "unscoped" (admin); callers then add no filter at all.
    pub fn ids(&self) -> Option<Vec<String>> {
        match self {
            Self::All => None,
            Self::Visible(students) => Some(students.iter().map(|s| s.id.to_string()).collect()),
        }
    }

    /// Student usernames, for aggregate inputs keyed by name rather than id
    /// (e.g. the profile-directory count behind `active_users`).
    ///
    /// `None` means "unscoped" (admin).
    pub fn usernames(&self) -> Option<Vec<String>> {
        match self {
            Self::All => None,
            Self::Visible(students) => Some(students.iter().map(|s| s.username.clone()).collect()),
        }
    }

    /// Ownership filter for a column holding the numeric student id as text.
    ///
    /// Returns `None` for an unscoped admin and `Some(condition)` otherwise.
    /// An empty visible set yields an always-false condition (`is_in` over an
    /// empty list renders as `1 = 2`), so a teacher with no students gets
    /// empty aggregates rather than the whole school.
    pub fn student_id_filter<C>(&self, column: C) -> Option<Condition>
    where
        C: ColumnTrait,
    {
        match self {
            Self::All => None,
            Self::Visible(students) => {
                let ids: Vec<String> = students.iter().map(|s| s.id.to_string()).collect();
                Some(Condition::all().add(column.is_in(ids)))
            }
        }
    }
}

/// The student set the caller may aggregate over.
///
/// - admin → [`StudentScope::All`];
/// - teacher → the `role = student` accounts with an *active* enrollment in a
///   class the caller owns (the same reachability rule as
///   [`require_student_visible`], widened from one id to the whole set);
/// - any other role → an empty [`StudentScope::Visible`] (least privilege;
///   routes gate teacher/admin long before this).
pub async fn student_scope(
    db: &DatabaseConnection,
    user: &AuthUser,
) -> Result<StudentScope, loco_rs::Error> {
    if user.role.eq_ignore_ascii_case("admin") {
        return Ok(StudentScope::All);
    }
    if !user.role.eq_ignore_ascii_case("teacher") {
        return Ok(StudentScope::Visible(Vec::new()));
    }

    // Classes the caller owns …
    let owned_classes = class::Entity::find()
        .filter(class::Column::TeacherId.eq(user.id.to_string()))
        .all(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;
    if owned_classes.is_empty() {
        return Ok(StudentScope::Visible(Vec::new()));
    }
    let owned_ids: Vec<String> = owned_classes.into_iter().map(|c| c.id).collect();

    // … the students actively enrolled in them …
    let enrollments = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::ClassId.is_in(owned_ids))
        .filter(class_enrollment::Column::Active.eq(true))
        .all(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    let mut student_ids: Vec<i64> = enrollments
        .iter()
        .filter_map(|e| e.student_id.trim().parse::<i64>().ok())
        .collect();
    student_ids.sort_unstable();
    student_ids.dedup();
    if student_ids.is_empty() {
        return Ok(StudentScope::Visible(Vec::new()));
    }

    // … resolved to real student accounts (a roster row pointing at a
    // deleted or non-student account contributes nothing).
    let mut students = user::Entity::find()
        .filter(user::Column::Id.is_in(student_ids))
        .all(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;
    students.retain(|u| u.role.eq_ignore_ascii_case("student"));
    students.sort_by_key(|u| u.id);

    Ok(StudentScope::Visible(students))
}

// ── decks (S2d) ─────────────────────────────────────────────────────────────
//
// Deck ownership is recorded in `decks.uploaded_by`: the owning user's
// numeric id as a decimal string (see the entity doc). The management deck
// routes use the `ApiResponse` house style — a missing resource is
// `200 {"success": false, "message": "Deck <id> not found"}` — so the
// ownership guard here returns `Option` rather than a `loco_rs::Error`: the
// handlers emit the *same* body for a foreign deck as for a nonexistent one,
// which is a strictly stronger anti-oracle property than `404` vs `403`
// (there is not even a status difference to compare).

/// Ownership filter for deck-list queries.
///
/// - admin → match-all condition (sees every deck);
/// - teacher → `uploaded_by == user.id` (sees only decks they uploaded).
///
/// Deck rows with no owner recorded (legacy rows written before the probe
/// handlers recorded the caller) are admin-only: returning them to everyone
/// would turn "ownerless" into "shared", which is a broader read than the
/// scoping contract allows.
pub fn deck_scope(user: &AuthUser) -> Condition {
    if user.role.eq_ignore_ascii_case("admin") {
        Condition::all()
    } else {
        Condition::all().add(deck::Column::UploadedBy.eq(owner_id(user)))
    }
}

/// The value stored in `decks.uploaded_by` for this caller.
pub fn owner_id(user: &AuthUser) -> String {
    user.id.to_string()
}

/// Fetch a deck the caller may read or act on.
///
/// - admin → any existing deck;
/// - teacher → only decks whose `uploaded_by` is the caller's id;
/// - missing id, foreign deck, or an ownerless (legacy) row → `None`.
///
/// Callers render `None` as the same `"Deck <id> not found"` body they use
/// for an unknown id — foreign and missing are indistinguishable (see the
/// module docs).
pub async fn find_owned_deck(
    db: &DatabaseConnection,
    user: &AuthUser,
    deck_id: i32,
) -> Result<Option<deck::Model>, loco_rs::Error> {
    let found = deck::Entity::find_by_id(deck_id)
        .one(db)
        .await
        .map_err(|_| loco_rs::Error::InternalServerError)?;

    match found {
        Some(d) if user.role.eq_ignore_ascii_case("admin") => Ok(Some(d)),
        Some(d) if d.uploaded_by == owner_id(user) => Ok(Some(d)),
        // Foreign deck, ownerless row, or a non-teacher/admin role reaching
        // past the middleware: indistinguishable from missing.
        _ => Ok(None),
    }
}

/// The shared-library write rule: read is global, write is owner-or-admin.
///
/// Used by the management library tables (`tracks`, `track_profiles`), which
/// every teacher may read (so a teacher can bind a shared track to their own
/// profile) but only the creating teacher — or an admin — may update or
/// delete. `created_by` is the numeric owner id ([`owner_id`]); `None` marks a
/// legacy row from before ownership existed, which is **admin-only**: turning
/// "ownerless" into "shared" would reopen the original hole.
pub fn can_write_owned(user: &AuthUser, created_by: Option<&str>) -> bool {
    if user.role.eq_ignore_ascii_case("admin") {
        return true;
    }
    created_by.is_some_and(|owner| owner == owner_id(user))
}

/// Ownership filter for per-owner list queries.
///
/// - admin → match-all condition (sees every row);
/// - teacher → `column == user.id` (sees only rows they created).
///
/// Rows with a `NULL` owner (legacy) match nobody but an admin, matching
/// [`can_write_owned`].
pub fn owned_scope<C: ColumnTrait>(user: &AuthUser, column: C) -> Condition {
    if user.role.eq_ignore_ascii_case("admin") {
        Condition::all()
    } else {
        Condition::all().add(column.eq(owner_id(user)))
    }
}
