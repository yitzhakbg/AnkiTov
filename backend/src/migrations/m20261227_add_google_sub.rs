//! Migration — Add `google_sub` to the users table (T-345).
//!
//! Google OAuth2 "Sign in with Google" stores the verified Google account
//! id (`sub` claim) here so a returning Google user resolves to the same
//! row without relying on email. Nullable: every account created by
//! password registration keeps `NULL`. Unique index enforces one AnkiTov
//! account per Google identity; SQLite allows multiple NULLs in a unique
//! index, so password-only rows are unaffected.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Users {
    Table,
    GoogleSub,
}

const INDEX_NAME: &str = "idx-users-google-sub";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Users::Table)
                    .add_column(string_null(Users::GoogleSub))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .unique()
                    .name(INDEX_NAME)
                    .table(Users::Table)
                    .col(Users::GoogleSub)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name(INDEX_NAME)
                    .table(Users::Table)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Users::Table)
                    .drop_column(Users::GoogleSub)
                    .to_owned(),
            )
            .await
    }
}