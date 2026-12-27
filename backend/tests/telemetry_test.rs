//! Telemetry ingestion integration tests.
//!
//! Tests the card-answer → audit log pipeline using Loco's test helper
//! (in-memory SQLite, no HTTP server needed).

use loco_rs::testing;

mod auth_seed;
use serde_json::{json, Value};

fn json_body(text: &str) -> Value {
    match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => panic!("invalid JSON: {e}\nbody: {text:?}"),
    }
}

/// Mint a valid `teacher` JWT for the telemetry compliance harness (auth-gated).
fn teacher_token() -> String {
    backend::services::auth::encode_token(999, "teacher", "teacher-morris@example.edu", 0, 86400)
        .expect("mint teacher token")
}

/// Seed a student account reachable by the harness teacher (user id 999):
/// the student row, one class owned by that teacher, and an active enrollment.
///
/// T-248 S2c: `/management/compliance/student/{key}` is `404` for any student
/// the caller cannot reach, so this test needs a real visible student.
async fn seed_visible_student(ctx: &loco_rs::app::AppContext, id: i64, username: &str) {
    use backend::models::entities::{class, class_enrollment, user};
    use sea_orm::{ActiveValue, EntityTrait};

    let now = chrono::Utc::now().timestamp();
    let class_id = format!("tel-class-{id}");

    user::Entity::insert(user::ActiveModel {
        id: ActiveValue::Set(id),
        username: ActiveValue::Set(username.to_string()),
        email: ActiveValue::Set(format!("{username}@test.edu")),
        full_name: ActiveValue::Set(Some(username.to_string())),
        role: ActiveValue::Set("student".to_string()),
        kiosk_level: ActiveValue::Set(0),
        token_version: ActiveValue::Set(0),
        is_active: ActiveValue::Set(true),
        google_sub: ActiveValue::Set(None),
        subsection_id: ActiveValue::Set(None),
        password_hash: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
    })
    .exec(&ctx.db)
    .await
    .expect("inserting the seeded student must succeed");

    class::Entity::insert(class::ActiveModel {
        id: ActiveValue::Set(class_id.clone()),
        name: ActiveValue::Set(format!("Telemetry Harness Class {id}")),
        subject_area: ActiveValue::Set(Some("telemetry".to_string())),
        teacher_id: ActiveValue::Set("999".to_string()),
        period: ActiveValue::Set(None),
        academic_year: ActiveValue::Set(None),
        class_code: ActiveValue::Set(None),
        join_mode: ActiveValue::Set("approval".to_string()),
        require_identifier: ActiveValue::Set(false),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        idle_secs: ActiveValue::NotSet,
    })
    .exec(&ctx.db)
    .await
    .expect("inserting the seeded class must succeed");

    class_enrollment::Entity::insert(class_enrollment::ActiveModel {
        id: ActiveValue::NotSet,
        class_id: ActiveValue::Set(class_id),
        student_id: ActiveValue::Set(id.to_string()),
        enrolled_at: ActiveValue::Set(now),
        active: ActiveValue::Set(true),
        display_name: ActiveValue::Set(Some(username.to_string())),
        metadata_json: ActiveValue::Set(None),
    })
    .exec(&ctx.db)
    .await
    .expect("inserting the seeded enrollment must succeed");
}

/// Ingest a card-answer event without a session context.
#[tokio::test]
async fn ingest_card_answer_writes_audit_log() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        auth_seed::seed_all(&ctx, &[(999, "teacher-morris@example.edu", "teacher")]).await;
        let resp = server
            .post("/api/v1/telemetry/card-answer")
            .json(&json!({
                "student_id": "1",
                "card_id": 1001,
                "deck_name": "Test Deck",
                "ease": 3,
                "time_ms": 4521,
                "session_uuid": null
            }))
            .await;

        let body = json_body(&resp.text());
        assert_eq!(resp.status_code(), 200);
        assert_eq!(body["status"], "ingested");

        // Verify audit log recorded the event
        use backend::models::entities::audit_log;
        use sea_orm::EntityTrait;

        let logs = audit_log::Entity::find()
            .all(&ctx.db)
            .await
            .expect("find audit logs");

        let card_answers = logs
            .iter()
            .filter(|l| l.event_type == "card_answer")
            .count();
        assert!(
            card_answers >= 1,
            "expected at least 1 card_answer event, got {card_answers} (total logs: {})",
            logs.len()
        );
    })
    .await;
}

/// Ingest multiple card-answer events and verify they're all recorded.
#[tokio::test]
async fn ingest_multiple_events_all_logged() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        auth_seed::seed_all(&ctx, &[(999, "teacher-morris@example.edu", "teacher")]).await;
        for i in 0..5 {
            let resp = server
                .post("/api/v1/telemetry/card-answer")
                .json(&json!({
                    "student_id": "1",
                    "card_id": 1000 + i,
                    "deck_name": "Test Deck",
                    "ease": 3,
                    "time_ms": 3000,
                    "session_uuid": null
                }))
                .await;
            assert_eq!(resp.status_code(), 200, "event {} failed", i);
        }

        use backend::models::entities::audit_log;
        use sea_orm::EntityTrait;

        let logs = audit_log::Entity::find()
            .all(&ctx.db)
            .await
            .expect("find audit logs");

        let card_answers = logs
            .iter()
            .filter(|l| l.event_type == "card_answer")
            .count();
        assert_eq!(
            card_answers, 5,
            "expected 5 card_answer events, got {card_answers}"
        );
    })
    .await;
}

/// Verify the compliance endpoint returns valid structure with seed data.
#[tokio::test]
async fn compliance_weekly_returns_structure() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        auth_seed::seed_all(&ctx, &[(999, "teacher-morris@example.edu", "teacher")]).await;
        let resp = server
            .get("/api/v1/management/compliance/weekly?session_week=2026-W32")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .await;

        assert_eq!(resp.status_code(), 200);
        let body = json_body(&resp.text());
        assert_eq!(body["week"], "2026-W32");
        assert!(body["records"].as_array().is_some());
    })
    .await;
}

/// Verify student compliance endpoint works for a student the teacher owns.
#[tokio::test]
async fn student_compliance_works() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        auth_seed::seed_all(&ctx, &[(999, "teacher-morris@example.edu", "teacher")]).await;
        seed_visible_student(&ctx, 9992, "tel-student-1").await;

        let resp = server
            .get("/api/v1/management/compliance/student/tel-student-1")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .await;

        assert_eq!(
            resp.status_code(),
            200,
            "visible student must resolve: {}",
            resp.text()
        );
        let body = json_body(&resp.text());
        assert!(body.is_array());
    })
    .await;
}
