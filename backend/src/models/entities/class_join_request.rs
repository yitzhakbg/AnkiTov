//! Class join request entity — one row per public `/join/<class-code>` submit.
//!
//! A `pending` request is NOT an account: no `users` row and no
//! `class_enrollments` row exists until a teacher approves it (or the class
//! is in `open` mode, which auto-approves at submit time). See
//! `specs/design/2026-12-20-class-join-waiting-room.md`.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "class_join_requests")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    /// FK to classes.id.
    pub class_id: String,
    /// Display name / ID exactly as the student typed it (trimmed, 1–80 chars).
    pub proposed_name: String,
    /// Lowercased, whitespace-collapsed key for duplicate + similar checks.
    pub normalized_name: String,
    /// Optional school identifier (required when `classes.require_identifier`).
    pub identifier: Option<String>,
    /// Opaque random token stored in the student's device cookie for polling.
    pub device_token: Option<String>,
    /// `pending` | `approved` | `rejected` | `merged`.
    pub status: String,
    /// Unix timestamp in seconds (UTC).
    pub created_at: i64,
    /// Unix timestamp in seconds (UTC); NULL while pending.
    pub decided_at: Option<i64>,
    /// users.id of the teacher/admin who decided; NULL for open-mode auto-approve.
    pub decided_by: Option<i64>,
    /// users.id of the created (approve) or existing (merge) student.
    pub student_id: Option<String>,
    /// JSON blob: reject reason, final display name, source hint, etc.
    pub metadata_json: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
