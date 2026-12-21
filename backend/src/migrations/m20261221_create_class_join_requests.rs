//! Migration — T-326 `class_join_requests` table.
//!
//! One row per public join request submitted from the `/join/<class-code>`
//! page. A pending request is NOT an account: it holds only the proposed
//! display name, the optional school identifier, a device token (the polling
//! cookie) and a status. A `users` row and an active `class_enrollments` row
//! are created only when the request is approved (or immediately, in `open`
//! mode). Rejected/merged requests are kept for audit.
//!
//! Design record: `specs/design/2026-12-20-class-join-waiting-room.md`.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum ClassJoinRequests {
    Table,
    Id,
    ClassId,
    ProposedName,
    NormalizedName,
    Identifier,
    DeviceToken,
    Status,
    CreatedAt,
    DecidedAt,
    DecidedBy,
    StudentId,
    MetadataJson,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(ClassJoinRequests::Table)
                    .col(pk_auto(ClassJoinRequests::Id))
                    .col(string(ClassJoinRequests::ClassId).not_null())
                    .col(string(ClassJoinRequests::ProposedName).not_null())
                    .col(string(ClassJoinRequests::NormalizedName).not_null())
                    .col(string_null(ClassJoinRequests::Identifier))
                    .col(string_null(ClassJoinRequests::DeviceToken))
                    .col(
                        string(ClassJoinRequests::Status)
                            .not_null()
                            .default("pending"),
                    )
                    .col(big_integer(ClassJoinRequests::CreatedAt).not_null())
                    .col(big_integer_null(ClassJoinRequests::DecidedAt))
                    .col(big_integer_null(ClassJoinRequests::DecidedBy))
                    .col(string_null(ClassJoinRequests::StudentId))
                    .col(text_null(ClassJoinRequests::MetadataJson))
                    .to_owned(),
            )
            .await?;

        // Waiting Room list: pending requests for one class.
        manager
            .create_index(
                Index::create()
                    .name("idx-class-join-requests-class-status")
                    .table(ClassJoinRequests::Table)
                    .col(ClassJoinRequests::ClassId)
                    .col(ClassJoinRequests::Status)
                    .to_owned(),
            )
            .await?;

        // Status polling by device cookie (join page reload).
        manager
            .create_index(
                Index::create()
                    .name("idx-class-join-requests-device-token")
                    .table(ClassJoinRequests::Table)
                    .col(ClassJoinRequests::DeviceToken)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(ClassJoinRequests::Table)
                    .to_owned(),
            )
            .await
    }
}
