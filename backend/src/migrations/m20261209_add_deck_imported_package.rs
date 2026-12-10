//! Migration — Add `imported_package` provenance to the decks table.
//!
//! T-248 S2d follow-up (deck-library cross-owner adoption): the collection is
//! shared (one Anki instance serves every teacher), so a package already
//! imported by another teacher is *adopted* — a caller-owned metadata row is
//! registered without re-running `importPackage`. On main that adoption
//! matched **any** row whose description mentioned the package name or whose
//! `name` equalled the expected deck title, then copied that row's
//! `card_count` / `file_size_bytes` / `checksum_sha256` into the new row.
//! Since `POST /management/probe/deck-insert` lets a caller choose those
//! fields, one teacher could plant a lookalike row and have their facts
//! inherited by another teacher's import.
//!
//! This column is the adoption marker: the deck-library import path writes the
//! package filename here and adoption keys on it **only**. It is never
//! accepted from a request payload, so it is trustworthy provenance.
//!
//! NULL for manual uploads, producer-verified decks, and rows created before
//! this migration — those fall through to the real `importPackage` path (Anki
//! merges by note GUID, so a re-import is harmless) instead of being adopted.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Decks {
    Table,
    ImportedPackage,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Decks::Table)
                    .add_column(string_null(Decks::ImportedPackage))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Decks::Table)
                    .drop_column(Decks::ImportedPackage)
                    .to_owned(),
            )
            .await
    }
}
