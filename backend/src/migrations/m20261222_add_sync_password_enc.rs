//! Migration — T-327 re-viewable sync password (`sync_accounts.password_enc`).
//!
//! Adds one nullable TEXT column holding the AES-256-GCM ciphertext of the
//! student's current sync password (`v1:<hex(nonce||ct+tag)>`, AAD bound to
//! `user_id`; key in a 0600 file outside the database). NULL for accounts
//! whose password was never shown (the student makes one on `/continue`) and
//! for accounts created before this column existed — `/continue` treats both
//! as "no password yet".
//!
//! Purely additive: existing rows keep working; `down` drops the column.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum SyncAccounts {
    Table,
    PasswordEnc,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(SyncAccounts::Table)
                    .add_column(text_null(SyncAccounts::PasswordEnc))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(SyncAccounts::Table)
                    .drop_column(SyncAccounts::PasswordEnc)
                    .to_owned(),
            )
            .await
    }
}
