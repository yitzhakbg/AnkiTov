//! Support message entity — one turn in a support conversation (T-346).
//! `role` is `user` or `assistant`; `confidence` and `sources` (JSON array of
//! `{id,title,url}`) are recorded on assistant turns.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "support_messages")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    pub conversation_id: String,
    /// `user` | `assistant`.
    pub role: String,
    pub content: String,
    /// Retrieval confidence 0..1 on assistant turns; NULL on user turns.
    pub confidence: Option<f64>,
    /// JSON array of cited `{id,title,url}` on assistant turns.
    pub sources: Option<String>,
    /// Unix seconds (UTC).
    pub created_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
