//! Support ticket entity — an escalation from the support chat (T-346).
//! Written `queued` before any delivery attempt, then updated to `sent` or
//! `failed`, so a ticket is never lost when email delivery fails.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "support_tickets")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    pub conversation_id: String,
    /// `users.id` of the requesting customer.
    pub user_id: i64,
    /// Customer email at escalation time.
    pub email: String,
    /// `user_request` | `low_confidence`.
    pub reason: String,
    /// Full transcript (both sides, sources, confidence) as plain text.
    pub transcript: String,
    /// `queued` | `sent` | `failed`.
    pub status: String,
    /// Unix seconds (UTC).
    pub created_at: i64,
    /// Unix seconds (UTC) when the email was accepted by SMTP; NULL otherwise.
    pub sent_at: Option<i64>,
    /// Delivery error text when `status = 'failed'`.
    pub error: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
