//! Seat policy resolution — the DB → [`SeatLaunch`] bridge.
//!
//! [`crate::services::seat_manager::SeatManager`] stays DB-free (owner
//! decision 2026-11-23: the manager receives policy, it does not look it
//! up). Controllers call [`resolve`] with a student id and get everything a
//! launch needs:
//!
//! * `users.kiosk_level` — which kiosk the seat boots into,
//! * `users.email` — telemetry attribution,
//! * the student's **active class** `classes.idle_secs` — the per-class idle
//!   override added by the 2026-12-09 durable-seat flow (§3.1).
//!
//! Every lookup is best-effort: an unknown/unparseable student, a student
//! with no enrollment, or a DB hiccup yields the defaults rather than an
//! error — a seat with default policy is always better than no seat.

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};

use crate::models::entities::{class, class_enrollment, user};

/// Policy fields resolved from the database for one student's seat.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StudentSeatProfile {
    /// `users.kiosk_level`, clamped to the supported 0..=2 range.
    pub kiosk_level: i32,
    /// `users.email` — feeds telemetry attribution.
    pub email: Option<String>,
    /// `classes.idle_secs` of the student's active class. `None` = no
    /// per-class override (the manager default applies). Zero/negative
    /// column values are treated as "no override" too: a zero budget would
    /// reap the seat on the next tick.
    pub idle_secs: Option<u64>,
}

/// Resolve the seat policy for `student` (a users.id rendered as a string,
/// the same id the seats API takes). Never fails.
pub async fn resolve(db: &DatabaseConnection, student: &str) -> StudentSeatProfile {
    let Ok(id) = student.parse::<i64>() else {
        return StudentSeatProfile::default();
    };
    let Some(row) = user::Entity::find_by_id(id).one(db).await.ok().flatten() else {
        return StudentSeatProfile::default();
    };
    StudentSeatProfile {
        kiosk_level: row.kiosk_level.clamp(0, 2),
        email: Some(row.email),
        idle_secs: active_class_idle_secs(db, student).await,
    }
}

/// `classes.idle_secs` of the student's ACTIVE class, if any.
///
/// A student can only be actively enrolled in one class in practice; if
/// several active rows exist (data drift), the first row wins rather than
/// failing the seat — policy, not identity, is what is being resolved here.
async fn active_class_idle_secs(db: &DatabaseConnection, student: &str) -> Option<u64> {
    let enrollment = class_enrollment::Entity::find()
        .filter(class_enrollment::Column::StudentId.eq(student))
        .filter(class_enrollment::Column::Active.eq(true))
        .one(db)
        .await
        .ok()
        .flatten()?;
    let class = class::Entity::find_by_id(enrollment.class_id)
        .one(db)
        .await
        .ok()
        .flatten()?;
    class
        .idle_secs
        .and_then(|secs| u64::try_from(secs).ok())
        .filter(|secs| *secs > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_no_override_profile() {
        let p = StudentSeatProfile::default();
        assert_eq!(p.kiosk_level, 0);
        assert_eq!(p.email, None);
        assert_eq!(p.idle_secs, None);
    }
}
