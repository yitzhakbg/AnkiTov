//! Support conversation entity — one support chat thread owned by a
//! registered user (T-346). See `services::support`.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "support_conversations")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    /// `users.id` of the registered customer who owns the thread.
    pub user_id: i64,
    /// 1 once a support ticket was opened for this thread.
    pub escalated: i32,
    /// Unix seconds (UTC).
    pub created_at: i64,
    /// Unix seconds (UTC) of the last turn.
    pub updated_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
