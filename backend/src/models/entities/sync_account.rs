//! Sync account entity — one student's credential on the self-hosted Anki
//! sync server (T-327). See `services::sync_user` for the lifecycle.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "sync_accounts")]
pub struct Model {
    /// `users.id` of the student (one account per student).
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: i64,
    /// Sync-server username, `s<user_id>`. Generated once, never re-derived:
    /// the server keys the student's data folder by this name.
    #[sea_orm(unique)]
    pub username: String,
    /// PBKDF2-SHA256 PHC string of the generated password (never plaintext).
    pub password_phc: String,
    /// `hex(sha1("{username}:{password_phc}"))` — the session key the
    /// upstream server issues; seats use it instead of the password.
    pub hkey: String,
    /// Unix seconds (UTC).
    pub created_at: i64,
    /// Unix seconds (UTC) of the last password generation (= created_at at first).
    pub rotated_at: i64,
    /// Unix seconds (UTC) the current password was last shown to the student;
    /// NULL = never shown (the student must generate one on /continue).
    pub revealed_at: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
