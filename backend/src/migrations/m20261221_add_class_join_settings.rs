//! Migration — T-326 class join settings (`join_mode`, `require_identifier`).
//!
//! Adds the two per-class columns that drive the WhatsApp waiting-room join
//! flow (`specs/design/2026-12-20-class-join-waiting-room.md`):
//!
//! - `classes.join_mode` — `approval` (default for every existing and new
//!   class) | `open` | `closed`.
//! - `classes.require_identifier` — when true the public join page requires
//!   the optional school-ID field.
//!
//! Purely additive: existing rows pick up the defaults; `down` drops both.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Classes {
    Table,
    JoinMode,
    RequireIdentifier,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Classes::Table)
                    .add_column(
                        string(Classes::JoinMode)
                            .not_null()
                            .default("approval"),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Classes::Table)
                    .add_column(
                        boolean(Classes::RequireIdentifier)
                            .not_null()
                            .default(false),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Classes::Table)
                    .drop_column(Classes::RequireIdentifier)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Classes::Table)
                    .drop_column(Classes::JoinMode)
                    .to_owned(),
            )
            .await
    }
}
