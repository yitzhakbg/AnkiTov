//! Migration — T-327 `sync_accounts` table.
//!
//! One row per student who may sync a collection against the self-hosted
//! Anki sync server. The backend is the only writer of the server's user list
//! (`sync-users.env`), which is regenerated from this table.
//!
//! The plaintext password is never stored: `password_phc` is the PBKDF2-SHA256
//! PHC string the upstream server verifies with `PASSWORDS_HASHED=1`, and
//! `hkey` is the session key the server derives from `username:password_phc`.
//!
//! Plan: `specs/plans/2026-12-21-classic-deck-sync.md` (Task 1).

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum SyncAccounts {
    Table,
    UserId,
    Username,
    PasswordPhc,
    Hkey,
    CreatedAt,
    RotatedAt,
    RevealedAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(SyncAccounts::Table)
                    .col(big_integer(SyncAccounts::UserId).not_null().primary_key())
                    .col(string(SyncAccounts::Username).not_null().unique_key())
                    .col(text(SyncAccounts::PasswordPhc).not_null())
                    .col(string(SyncAccounts::Hkey).not_null())
                    .col(big_integer(SyncAccounts::CreatedAt).not_null())
                    .col(big_integer(SyncAccounts::RotatedAt).not_null())
                    .col(big_integer_null(SyncAccounts::RevealedAt))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(SyncAccounts::Table).to_owned())
            .await
    }
}
