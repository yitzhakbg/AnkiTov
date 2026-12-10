//! Migration — Add nullable `idle_secs` to classes.
//!
//! Per-class seat idle override (owner decision 2026-12-09, durable-seat
//! flow §3.1): the full-tier seat idle default rises to 900 s, and a class
//! may shorten or lengthen that for its own students (e.g. a 20-minute
//! independent-practice block vs a 5-minute warm-up).
//!
//! NULL keeps today's behavior exactly: no override, the manager default
//! (`ANKITOV_SEAT_IDLE_SECS`, 900 s) applies. Nothing is backfilled, so the
//! migration is additive and safe on every existing class.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Classes {
    Table,
    IdleSecs,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Classes::Table)
                    .add_column(integer_null(Classes::IdleSecs))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Classes::Table)
                    .drop_column(Classes::IdleSecs)
                    .to_owned(),
            )
            .await
    }
}
