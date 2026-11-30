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
//!
//! # 404, never 403
//!
//! A teacher probing another teacher's class id gets `404 Not Found`, the
//! same response a nonexistent id produces. A `403` would act as an
//! existence oracle: it confirms the id is real but merely forbidden, which
//! is exactly what an attacker enumerating class ids wants to learn.

use sea_orm::{ColumnTrait, Condition, DatabaseConnection, EntityTrait};

use crate::middleware::auth::AuthUser;
use crate::models::entities::class;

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
