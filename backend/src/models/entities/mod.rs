//! Database entity definitions for AnkiTov Management Console.
//!
//! These entities map directly to SQLite tables managed by SeaORM.
//! All IDs use UUID v4 for globally unique identification.

pub mod addon;
pub mod addon_distribution;
pub mod app_setting;
pub mod audit_log;
pub mod capsule_session;
pub mod class;
pub mod class_enrollment;
pub mod class_join_request;
pub mod deck;
pub mod deck_distribution;
pub mod drill_link;
pub mod fsrs_memory_state;
pub mod generation_job;
pub mod producer;
pub mod producer_deck;
pub mod profile_assignment;
pub mod retention_exception;
pub mod retention_log;
pub mod schedule_override;
pub mod sync_account;
pub mod sync_status;
pub mod teacher_invite;
pub mod track;
pub mod track_profile;
pub mod track_profile_track;
pub mod user;

// Re-export commonly used types
pub use addon::Entity as Addon;
pub use addon_distribution::Entity as AddonDistribution;
pub use capsule_session::Entity as CapsuleSession;
pub use class::Entity as Class;
pub use class_enrollment::Entity as ClassEnrollment;
pub use class_join_request::Entity as ClassJoinRequest;
pub use deck::Entity as Deck;
pub use deck_distribution::Entity as DeckDistribution;
pub use drill_link::Entity as DrillLink;
pub use fsrs_memory_state::Entity as FsrsMemoryState;
pub use generation_job::Entity as GenerationJob;
pub use producer::Entity as Producer;
pub use producer_deck::Entity as ProducerDeck;
pub use profile_assignment::Entity as ProfileAssignment;
pub use retention_exception::Entity as RetentionException;
pub use retention_log::Entity as RetentionLog;
pub use schedule_override::Entity as ScheduleOverride;
pub use sync_account::Entity as SyncAccount;
pub mod support_conversation;
pub mod support_message;
pub mod support_ticket;
pub use support_conversation::Entity as SupportConversation;
pub use support_message::Entity as SupportMessage;
pub use support_ticket::Entity as SupportTicket;
pub use sync_status::Entity as SyncStatus;
pub use teacher_invite::Entity as TeacherInvite;
pub use track::Entity as Track;
pub use track_profile::Entity as TrackProfile;
pub use track_profile_track::Entity as TrackProfileTrack;
pub use user::Entity as User;
pub mod web_review_log;
