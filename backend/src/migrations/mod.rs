//! Loco database migrator — registers all migration files.
//!
//! Loco requires a top-level `Migrator` struct that implements `MigratorTrait`.
//! Unlike sea-orm's own CLI tool, Loco does NOT use `#[derive(DeriveMigrations)]`.

pub use sea_orm_migration::prelude::*;

mod m20250625_create_management_tables;
pub use m20250625_create_management_tables::Migration as CreateManagementTables;

mod m20250707_create_interleaved_mastery_tables;
pub use m20250707_create_interleaved_mastery_tables::Migration as CreateInterleavedMasteryTables;

mod m20250707_add_session_duration_and_audit_log;
pub use m20250707_add_session_duration_and_audit_log::Migration as AddSessionDurationAndAuditLog;

mod m20250710_create_profile_assignment_and_generation_jobs;
pub use m20250710_create_profile_assignment_and_generation_jobs::Migration as CreateProfileAssignmentAndGenerationJobs;

mod m20260714_create_classes;
pub use m20260714_create_classes::Migration as CreateClasses;
mod m20260714_add_display_name;
pub use m20260714_add_display_name::Migration as AddDisplayName;

mod m20260807_add_password_hash;
pub use m20260807_add_password_hash::Migration as AddPasswordHash;

mod m20260807_add_class_code;
pub use m20260807_add_class_code::Migration as AddClassCode;

mod m20260831_create_producer_tables;
pub use m20260831_create_producer_tables::Migration as CreateProducerTables;

mod m20260903_add_deck_track_id;
pub use m20260903_add_deck_track_id::Migration as AddDeckTrackId;

mod m20260923_create_teacher_invites;
pub use m20260923_create_teacher_invites::Migration as CreateTeacherInvites;

mod m20261014_create_fsrs_memory_states;
pub use m20261014_create_fsrs_memory_states::Migration as CreateFsrsMemoryStates;

mod m20261015_create_app_settings;
mod m20261030_create_web_review_log;
mod m20261115_create_schedule_overrides;
mod m20261123_add_kiosk_level;
mod m20261124_create_drill_links;
mod m20261126_add_deck_package_file;
mod m20261201_add_token_version;
mod m20261202_add_management_owner_columns;
mod m20261209_add_class_idle_secs;
mod m20261209_add_deck_imported_package;
mod m20261221_add_class_join_settings;
mod m20261221_create_class_join_requests;
mod m20261221_create_sync_accounts;
mod m20261222_add_sync_password_enc;
mod m20261227_add_google_sub;
mod m20261229_support_chat;
pub use m20261015_create_app_settings::Migration as CreateAppSettings;
pub use m20261115_create_schedule_overrides::Migration as CreateScheduleOverrides;
pub use m20261124_create_drill_links::Migration as CreateDrillLinks;
/// The Loco application migrator — lists all database migrations in time order.
pub struct Migrator;
#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(CreateManagementTables),
            Box::new(CreateInterleavedMasteryTables),
            Box::new(AddSessionDurationAndAuditLog),
            Box::new(CreateProfileAssignmentAndGenerationJobs),
            Box::new(CreateClasses),
            Box::new(AddDisplayName),
            Box::new(AddPasswordHash),
            Box::new(AddClassCode),
            Box::new(CreateProducerTables),
            Box::new(AddDeckTrackId),
            Box::new(CreateTeacherInvites),
            Box::new(CreateFsrsMemoryStates),
            Box::new(CreateAppSettings),
            Box::new(m20261030_create_web_review_log::Migration),
            Box::new(CreateScheduleOverrides),
            Box::new(m20261123_add_kiosk_level::Migration),
            Box::new(CreateDrillLinks),
            Box::new(m20261126_add_deck_package_file::Migration),
            Box::new(m20261201_add_token_version::Migration),
            Box::new(m20261202_add_management_owner_columns::Migration),
            Box::new(m20261209_add_class_idle_secs::Migration),
            Box::new(m20261209_add_deck_imported_package::Migration),
            Box::new(m20261221_add_class_join_settings::Migration),
            Box::new(m20261221_create_class_join_requests::Migration),
            Box::new(m20261221_create_sync_accounts::Migration),
            Box::new(m20261222_add_sync_password_enc::Migration),
            Box::new(m20261227_add_google_sub::Migration),
            Box::new(m20261229_support_chat::Migration),
        ]
    }
}
