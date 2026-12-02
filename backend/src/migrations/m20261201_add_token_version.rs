//! Migration — Add `token_version` and `is_active` to the users table.
//!
//! T-251 (S5 auth hardening, 2026-12-01): tokens must be revocable without
//! rotating the JWT signing secret. Every user row carries an integer
//! `token_version`; each token embeds it as the `tv` claim, and the auth
//! middleware rejects a token whose `tv` does not match the row. Logout,
//! password change, role change and deactivation all bump the counter, which
//! invalidates every previously issued token for that user.
//!
//! `is_active` lets an administrator disable an account: the middleware
//! rejects tokens belonging to inactive users regardless of `tv`.
//!
//! Existing rows default to version 0 / active, so tokens minted before this
//! migration (which carry no `tv` claim and therefore decode as `tv = 0`)
//! stay valid until the first revocation event.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Users {
    Table,
    TokenVersion,
    IsActive,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Users::Table)
                    .add_column(integer(Users::TokenVersion).not_null().default(0))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Users::Table)
                    .add_column(boolean(Users::IsActive).not_null().default(true))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Users::Table)
                    .drop_column(Users::IsActive)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Users::Table)
                    .drop_column(Users::TokenVersion)
                    .to_owned(),
            )
            .await
    }
}
