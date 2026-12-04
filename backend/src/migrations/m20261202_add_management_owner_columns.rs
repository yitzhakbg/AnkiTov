//! T-248 S2e: add an explicit owner column to the management library tables.
//!
//! `tracks`, `track_profiles`, `profile_assignments` and `generation_jobs` had no
//! ownership signal at all, so the routes that touch them could not distinguish the
//! teacher who created a row from any other authenticated teacher. The column is
//! additive and nullable: legacy rows stay readable (owner-less), but only an admin
//! may write them — turning NULL into "shared" would leave the original hole open.
//!
//! `created_by` stores the numeric user id as a decimal string, matching
//! `decks.uploaded_by` and `classes.teacher_id` (`scope::owner_id`).
//!
//! Atomicity: `sea-orm-migration` runs each migration outside a transaction, and the
//! SQLite branch below drops a table before recreating it. A failure between the drop
//! and the rename therefore left a real database half-migrated (table gone, migration
//! unrecorded, boot dead). The SQLite branch now runs the whole migration — column
//! adds, table rebuild and index swap — inside one explicit transaction on one pinned
//! connection, so it is all-or-nothing. Pinning also matters because the pooled
//! connection that runs `DROP TABLE` is not guaranteed to be the one that runs the
//! following `ALTER TABLE ... RENAME`; a second connection with a stale schema
//! snapshot rejects the rename with "there is already another table or index with
//! this name".

use sea_orm::{ConnectionTrait, DbBackend, TransactionTrait};
use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Tracks {
    Table,
    CreatedBy,
}

#[derive(DeriveIden)]
enum TrackProfiles {
    Table,
    CreatedBy,
}

#[derive(DeriveIden)]
enum ProfileAssignments {
    Table,
    TargetType,
    TargetId,
    CreatedBy,
}

#[derive(DeriveIden)]
enum GenerationJobs {
    Table,
    CreatedBy,
}

/// Every statement the SQLite rebuild needs, in order. Kept as raw SQL because it
/// must all run on one pinned connection inside one transaction (see the module doc);
/// the statements are byte-identical to what `SchemaManager` emits for the other
/// backends.
const SQLITE_STATEMENTS: &[&str] = &[
    r#"ALTER TABLE "tracks" ADD COLUMN "created_by" varchar NULL"#,
    r#"ALTER TABLE "track_profiles" ADD COLUMN "created_by" varchar NULL"#,
    r#"ALTER TABLE "profile_assignments" ADD COLUMN "created_by" varchar NULL"#,
    r#"ALTER TABLE "generation_jobs" ADD COLUMN "created_by" varchar NULL"#,
    // Clear the scratch table a previous, interrupted attempt may have left behind.
    r#"DROP TABLE IF EXISTS "profile_assignments_s2e""#,
    r#"CREATE TABLE "profile_assignments_s2e" (
            "id" integer NOT NULL PRIMARY KEY AUTOINCREMENT,
            "target_type" varchar(255) NOT NULL,
            "target_id" varchar(255) NOT NULL,
            "track_profile_id" varchar(255) NOT NULL,
            "priority" integer NOT NULL DEFAULT 1,
            "assigned_by" varchar(255) NOT NULL,
            "assigned_at" bigint NOT NULL,
            "created_by" varchar(255)
        )"#,
    r#"INSERT INTO "profile_assignments_s2e"
             ("id", "target_type", "target_id", "track_profile_id", "priority",
              "assigned_by", "assigned_at", "created_by")
           SELECT "id", "target_type", "target_id", "track_profile_id", "priority",
                  "assigned_by", "assigned_at", "created_by"
             FROM "profile_assignments""#,
    r#"DROP TABLE "profile_assignments""#,
    r#"ALTER TABLE "profile_assignments_s2e" RENAME TO "profile_assignments""#,
    r#"CREATE UNIQUE INDEX "idx-profile-assignment-target-owner"
             ON "profile_assignments" ("target_type", "target_id", "created_by")"#,
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.get_database_backend() == DbBackend::Sqlite {
            return sqlite_up(manager).await;
        }
        add_owner_columns(manager).await?;
        // The original global uniqueness on (target_type, target_id) meant a
        // second teacher's override could only be expressed by *overwriting*
        // the first teacher's row — and once the upsert lookup is owner-scoped
        // it would instead fail with a unique violation (a 500 that also
        // confirms the target exists). Uniqueness is now per owner: one
        // override per target per teacher.
        owner_scoped_target_index(manager).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Restoring the global index requires that no two owners hold an
        // override for the same target; a rollback after per-owner rows exist
        // is expected to be deduped first.
        manager
            .drop_index(
                Index::drop()
                    .name("idx-profile-assignment-target-owner")
                    .table(ProfileAssignments::Table)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .unique()
                    .name("idx-profile-assignment-target")
                    .table(ProfileAssignments::Table)
                    .col(ProfileAssignments::TargetType)
                    .col(ProfileAssignments::TargetId)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(GenerationJobs::Table)
                    .drop_column(GenerationJobs::CreatedBy)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(ProfileAssignments::Table)
                    .drop_column(ProfileAssignments::CreatedBy)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(TrackProfiles::Table)
                    .drop_column(TrackProfiles::CreatedBy)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Tracks::Table)
                    .drop_column(Tracks::CreatedBy)
                    .to_owned(),
            )
            .await
    }
}

/// Add the nullable `created_by` owner column to every management library table.
async fn add_owner_columns(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .alter_table(
            Table::alter()
                .table(Tracks::Table)
                .add_column(string_null(Tracks::CreatedBy))
                .to_owned(),
        )
        .await?;
    manager
        .alter_table(
            Table::alter()
                .table(TrackProfiles::Table)
                .add_column(string_null(TrackProfiles::CreatedBy))
                .to_owned(),
        )
        .await?;
    manager
        .alter_table(
            Table::alter()
                .table(ProfileAssignments::Table)
                .add_column(string_null(ProfileAssignments::CreatedBy))
                .to_owned(),
        )
        .await?;
    manager
        .alter_table(
            Table::alter()
                .table(GenerationJobs::Table)
                .add_column(string_null(GenerationJobs::CreatedBy))
                .to_owned(),
        )
        .await
}

/// Non-SQLite: swap the named global unique target index for the owner-scoped one.
async fn owner_scoped_target_index(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_index(
            Index::drop()
                .name("idx-profile-assignment-target")
                .table(ProfileAssignments::Table)
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .unique()
                .name("idx-profile-assignment-target-owner")
                .table(ProfileAssignments::Table)
                .col(ProfileAssignments::TargetType)
                .col(ProfileAssignments::TargetId)
                .col(ProfileAssignments::CreatedBy)
                .to_owned(),
        )
        .await
}

/// SQLite: run the whole migration in one transaction on one pinned connection.
///
/// SQLite cannot drop a table-level `UNIQUE` constraint by name — `create_table`
/// emits it inline, so its backing index is a `sqlite_autoindex_*` with no stable
/// name. The table is therefore rebuilt with the same rows and ids, and the
/// owner-scoped uniqueness is expressed as a standalone (droppable) index.
async fn sqlite_up(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let txn = manager.get_connection().begin().await?;
    for statement in SQLITE_STATEMENTS {
        txn.execute_unprepared(statement).await?;
    }
    txn.commit().await
}
