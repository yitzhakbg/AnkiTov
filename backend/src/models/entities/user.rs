//! User entity — represents a student, teacher, or admin in the system.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "users")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub username: String,
    pub email: String,
    pub full_name: Option<String>,
    pub role: String,
    pub subsection_id: Option<String>,
    pub password_hash: Option<String>,
    /// Seat kiosk level (owner decision 2026-11-23): 0 = practice-only
    /// kiosk, 1 = guided, 2 = full Anki. SeatManager maps student → level
    /// at seat start; see `addons/ankitov_session_driver/kiosk.py`.
    pub kiosk_level: i32,
    /// Monotonic token generation counter (T-251). Tokens embed this as the
    /// `tv` claim; the auth middleware rejects a token whose `tv` differs
    /// from the row. Logout, password change, role change and deactivation
    /// bump it, invalidating every previously issued token for this user.
    pub token_version: i64,
    /// Whether the account may authenticate (T-251). Administrative
    /// deactivation sets this to false; the middleware then rejects any
    /// token presented for the account, regardless of `token_version`.
    pub is_active: bool,
    /// Verified Google account id (`sub` claim), T-345. `None` for
    /// password-only accounts. Unique per row; set on first Google sign-in
    /// (creating the row, or linking an existing row by verified email).
    pub google_sub: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
