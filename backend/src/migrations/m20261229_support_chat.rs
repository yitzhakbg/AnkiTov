//! Migration — T-346 AI support chat MVP: conversation, message and ticket
//! tables.
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md` (Slice 1).
//!
//! * `support_conversations` — one row per support chat thread, owned by a
//!   registered user (`user_id`). `escalated` flips to 1 once a ticket was
//!   opened for the thread.
//! * `support_messages` — the full transcript, one row per turn. `confidence`
//!   and `sources` (JSON array of `{id,title,url}`) are recorded on assistant
//!   turns; `role` is `user` or `assistant`.
//! * `support_tickets` — escalation tickets. The transcript is stored with the
//!   ticket so a ticket is never lost even when email delivery fails; `status`
//!   moves `queued` → `sent` | `failed`.
//!
//! Purely additive — rollback cost is zero.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum SupportConversations {
    Table,
    Id,
    UserId,
    Escalated,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum SupportMessages {
    Table,
    Id,
    ConversationId,
    Role,
    Content,
    Confidence,
    Sources,
    CreatedAt,
}

#[derive(DeriveIden)]
enum SupportTickets {
    Table,
    Id,
    ConversationId,
    UserId,
    Email,
    Reason,
    Transcript,
    Status,
    CreatedAt,
    SentAt,
    Error,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(SupportConversations::Table)
                    .col(string(SupportConversations::Id).not_null().primary_key())
                    .col(big_integer(SupportConversations::UserId).not_null())
                    .col(
                        integer(SupportConversations::Escalated)
                            .not_null()
                            .default(0),
                    )
                    .col(big_integer(SupportConversations::CreatedAt).not_null())
                    .col(big_integer(SupportConversations::UpdatedAt).not_null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_support_conversations_user")
                    .table(SupportConversations::Table)
                    .col(SupportConversations::UserId)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(SupportMessages::Table)
                    .col(string(SupportMessages::Id).not_null().primary_key())
                    .col(string(SupportMessages::ConversationId).not_null())
                    .col(string(SupportMessages::Role).not_null())
                    .col(text(SupportMessages::Content).not_null())
                    .col(double_null(SupportMessages::Confidence))
                    .col(text_null(SupportMessages::Sources))
                    .col(big_integer(SupportMessages::CreatedAt).not_null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_support_messages_conversation")
                    .table(SupportMessages::Table)
                    .col(SupportMessages::ConversationId)
                    .col(SupportMessages::CreatedAt)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(SupportTickets::Table)
                    .col(string(SupportTickets::Id).not_null().primary_key())
                    .col(string(SupportTickets::ConversationId).not_null())
                    .col(big_integer(SupportTickets::UserId).not_null())
                    .col(string(SupportTickets::Email).not_null())
                    .col(string(SupportTickets::Reason).not_null())
                    .col(text(SupportTickets::Transcript).not_null())
                    .col(string(SupportTickets::Status).not_null())
                    .col(big_integer(SupportTickets::CreatedAt).not_null())
                    .col(big_integer_null(SupportTickets::SentAt))
                    .col(text_null(SupportTickets::Error))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_support_tickets_conversation")
                    .table(SupportTickets::Table)
                    .col(SupportTickets::ConversationId)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(SupportTickets::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(SupportMessages::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(SupportConversations::Table).to_owned())
            .await
    }
}
