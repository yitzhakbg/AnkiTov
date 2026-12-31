//! Management Console controllers module.
//!
//! Exposes 10 sub-controllers:
//! - `decks` — Deck upload, distribution, and listing
//! - `stats` — Whole-class and subsection statistics
//! - `addons` — Addon upload, distribution, and configuration
//! - `sync` — Sync server control and user status
//! - `anki_ops` — Zone 1 + Zone 2 + Zone 3 Anki operations (no MCP server)
//! - `probe` — AnkiConnect health probe
//! - `tracks` — Track Library CRUD (Phase 2)
//! - `track_profiles` — Track Profile assignment (Phase 2)
//! - `capsule_sessions` — Capsule generation & listing (Phase 3)
//! - `compliance` — Weekly & per-student compliance tracking (Phase 4)

pub mod addons;
pub mod anki_ops;
pub mod ask;
pub mod capsule_sessions;
pub mod classes;
pub mod classroom;
pub mod compliance;
pub mod deck_library;
pub mod decks;
pub mod drill_links;
pub mod decisions;
pub mod jev;
pub mod join_requests;
pub mod probe;
pub mod producers;
pub mod profile_assignments;
pub mod seats;
pub mod settings;
pub mod stats;
pub mod students;
pub mod sync;
pub mod teachers;
pub mod track_profiles;
pub mod tracks;

use utoipa::OpenApi;

/// Tag used for OpenAPI documentation grouping.
const TAG: &str = "Management Console";

/// Aggregate OpenAPI spec for all management endpoints.
#[derive(OpenApi)]
#[openapi(
    paths(
        // Profile Assignments & Generation jobs
        ask::ask,
        // Jev Prompt Translator
        jev::human_to_jev,
        jev::jev_to_human,
        jev::evaluate,
        profile_assignments::list_assignments,
        profile_assignments::create_assignment,
        profile_assignments::delete_assignment,
        profile_assignments::generate_all_sessions,
        profile_assignments::latest_generation_job,
        // Decks
        decks::list_decks,
        decks::upload_deck,
        decks::import_deck_from_url,
        decks::get_deck,
        decks::delete_deck,
        decks::distribute_deck,
        decks::bind_deck_track,
        decks::unbind_deck_track,
        // Deck Library (one-click import)
        deck_library::list_available_decks,
        deck_library::import_available_deck,
        // Producers (P1: producer upload + verification)
        producers::create_producer,
        producers::list_producers,
        producers::list_producer_decks,
        producers::upload_producer_deck,
        // Classes
        classes::list,
        classes::create,
        classes::update,
        classes::delete_class,
        classes::list_students,
        classes::enroll_students,
        classes::provision_students,
        classroom::enable,
        classroom::disable,
        classroom::status,
        seats::list,
        seats::start,
        seats::stop,
        // Drill links (T-215 — First-60-Seconds front door)
        drill_links::create,
        drill_links::list,
        drill_links::revoke,
        classes::transfer_student,
        classes::generate_sessions,
        classes::lookup_by_code,
        classes::enroll_by_code,
        // Students (T-248 S2b — students/enrollments ownership scoping)
        students::scan_playground,
        students::bulk_enroll,
        students::create_profiles,
        students::populate_decks,
        students::import_file,
        students::set_kiosk_level,
        // Teachers (Prong 8 — teacher registration + first-login wizard)
        teachers::list,
        teachers::create,
        teachers::get_detail,
        teachers::resend,
        teachers::first_login_status,
        teachers::first_login,
        // Stats
        stats::stats,
        stats::exceptions,
        // Addons
        addons::list_addons,
        addons::install_addon,
        addons::distribute_addon,
        addons::get_addon_config,
        addons::update_addon_config,
        // Sync
        sync::status,
        sync::list_user_statuses,
        sync::user_status,
        sync::trigger_sync,
        sync::full_sync,
        // Anki operations (Zones 1 + 2 + 3)
        anki_ops::health_check,
        anki_ops::sync_collection,
        anki_ops::list_decks,
        anki_ops::deck_health,
        anki_ops::full_health_report,
        anki_ops::due_cards,
        anki_ops::collection_health,
        anki_ops::retention_curve_forensic,
        anki_ops::lapse_analysis,
        anki_ops::interval_degradation,
        anki_ops::create_backup,
        anki_ops::list_profiles,
        anki_ops::get_active_profile,
        anki_ops::switch_profile,
        anki_ops::practice_adherence,
        anki_ops::sporadic_index,
        anki_ops::gap_analysis,
        anki_ops::deck_suitability,
        // Interleaved Mastery Pipeline — Tracks
        tracks::list_tracks,
        tracks::create_track,
        tracks::get_track,
        tracks::update_track,
        tracks::delete_track,
        // Interleaved Mastery Pipeline — Track Profiles
        track_profiles::list_profiles,
        track_profiles::create_profile,
        track_profiles::get_profile,
        track_profiles::update_profile,
        track_profiles::delete_profile,
        track_profiles::assign_track,
        track_profiles::unassign_track,
        // Interleaved Mastery Pipeline — Capsule Sessions
        capsule_sessions::list_sessions,
        capsule_sessions::get_session,
        capsule_sessions::generate_session,
        // Interleaved Mastery Pipeline — Compliance (Phase 4)
        compliance::weekly_compliance,
        compliance::student_compliance,
        compliance::list_students,
        // Class join waiting room (T-326)
        join_requests::list_join_requests,
        join_requests::approve_join_request,
        join_requests::reject_join_request,
        join_requests::merge_join_request,
        join_requests::bulk_join_requests,
        join_requests::update_join_settings,
        join_requests::roster_csv,
        join_requests::rotate_join_code,
    ),
    components(
        schemas(
            crate::models::management::DeckInfo,
            crate::controllers::management::decks::ImportFromUrlRequest,
            crate::controllers::management::deck_library::AvailableDeck,
            crate::models::management::DeckDistributionResponse,
            crate::models::management::ClassOverviewStats,
            crate::models::management::DailyRetention,
            crate::models::management::RetentionException,
            crate::models::management::SubsectionStats,
            crate::models::management::AddonInfo,
            crate::models::management::SyncStatusResponse,
            crate::models::management::UserSyncStatus,
            crate::models::management::AnkiConnectHealth,
            crate::models::management::DeckListResponse,
            crate::models::management::DueCardsResponse,
            crate::models::management::DeckHealthReport,
            crate::models::management::CollectionHealthReport,
            crate::models::management::RetentionCurveResponse,
            crate::models::management::RetentionPoint,
            crate::models::management::LapseAnalysisResponse,
            crate::models::management::LapseStats,
            crate::models::management::IntervalDegradationResponse,
            crate::models::management::IntervalDist,
            crate::models::management::FullHealthReport,
            crate::models::management::LiveStats,
            crate::models::management::HealthWarning,
            crate::models::management::BackupResponse,
            crate::controllers::management::anki_ops::ProfileListResponse,
            crate::controllers::management::anki_ops::ProfileEntry,
            crate::controllers::management::anki_ops::SwitchProfileRequest,
            crate::models::management::ApiResponse,
            crate::models::management::DistributeDeckRequest,
            crate::models::management::DistributeAddonRequest,
            crate::models::management::ListDeckQuery,
            crate::models::management::StatsQuery,
            crate::models::management::SyncStatusQuery,
            crate::models::management::PracticeAdherenceResponse,
            crate::models::management::SporadicPracticeResponse,
            crate::models::management::GapAnalysisResponse,
            crate::models::management::GapEntryResponse,
            crate::models::management::DeckSuitabilityResponse,
            crate::models::management::SuitabilityIndicatorsResponse,
            // Interleaved Mastery Pipeline — Phase 2 schemas
            crate::models::management::TrackInfo,
            crate::models::management::CreateTrackRequest,
            crate::models::management::UpdateTrackRequest,
            crate::models::management::TrackProfileInfo,
            crate::models::management::TrackProfileDetail,
            crate::models::management::AssignedTrackEntry,
            crate::models::management::CreateTrackProfileRequest,
            crate::models::management::UpdateTrackProfileRequest,
            crate::models::management::AssignTrackRequest,
            crate::models::management::CapsuleSessionInfo,
            crate::models::management::CapsuleSessionQuery,
            crate::models::management::GenerateCapsuleRequest,
            // Interleaved Mastery Pipeline — Compliance (Phase 4) schemas
            crate::controllers::management::compliance::StudentComplianceRecord,
            crate::controllers::management::compliance::ComplianceQuery,
            crate::controllers::management::compliance::StudentSearchQuery,
            // Producers (P1: producer upload + verification)
            crate::controllers::management::producers::ProducerResponse,
            crate::controllers::management::producers::CreateProducerRequest,
            crate::controllers::management::producers::ProducerCatalogEntry,
            crate::controllers::management::producers::ProducerCatalogResponse,
            crate::controllers::management::producers::UploadProducerDeckResponse,
            crate::services::deck_verification::CardTypeCensus,
            crate::services::deck_verification::MediaIntegrity,
            // Jev Prompt Translator
            crate::controllers::management::jev::HumanToJevRequest,
            crate::controllers::management::jev::HumanToJevResponse,
            crate::controllers::management::jev::JevToHumanRequest,
            crate::controllers::management::jev::JevToHumanResponse,
            crate::controllers::management::jev::EvaluateRequest,
            // Class join waiting room (T-326)
            crate::controllers::management::join_requests::ApproveJoinRequest,
            crate::controllers::management::join_requests::RejectJoinRequest,
            crate::controllers::management::join_requests::MergeJoinRequest,
            crate::controllers::management::join_requests::BulkJoinRequest,
            crate::controllers::management::join_requests::JoinSettingsRequest,
        ),
    ),
    tags((name = TAG, description = "Management Console — deck, addon, sync, and Anki operations"))
)]
pub struct ManagementOpenApi;
