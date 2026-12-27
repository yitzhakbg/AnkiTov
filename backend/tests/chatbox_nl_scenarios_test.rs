//! Plain language teacher scenario tests for the AnkiTov Chatbox.
//!
//! Tests real-world conversational phrasing, questions about student
//! performance, classroom decks, practice gaps, and unhandled requests.
//!
//! Run with: `cargo nextest run -p backend --test chatbox_nl_scenarios_test`

use backend::models::entities;

mod auth_seed;
use loco_rs::testing;
use sea_orm::{entity::prelude::*, ActiveValue};
use serde_json::{json, Value};

fn json_body(text: &str) -> Value {
    match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => panic!("invalid JSON: {e}\nbody: {text:?}"),
    }
}

/// Mint a valid `teacher` JWT for the NL scenarios harness (management auth-gated).
fn teacher_token() -> String {
    backend::services::auth::encode_token(999, "teacher", "teacher-morris@school.edu", 0, 86400)
        .expect("mint teacher token")
}
#[tokio::test]
async fn test_teacher_plain_language_scenarios() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        auth_seed::seed_all(&ctx, &[(999, "teacher-morris@school.edu", "teacher")]).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // T-248 S2f: /management/ask only sees a teacher's own students, so
        // the scenario world needs a class owned by teacher 999 with every
        // profiled student actively enrolled. Retention/sync rows are keyed by
        // the numeric user id, as they are in production.
        let roster: [(i64, &str); 7] = [
            (991, "Maya Chen"),
            (992, "Ben Carter"),
            (993, "Zoe Okafor"),
            (994, "Alon Harish"),
            (995, "Amir Hassan"),
            (996, "Diego Ramirez"),
            (997, "Ella Johansson"),
        ];
        for (sid, name) in roster {
            entities::user::ActiveModel {
                id: ActiveValue::Set(sid),
                username: ActiveValue::Set(format!("nl-student-{sid}")),
                email: ActiveValue::Set(format!("nl-student-{sid}@school.local")),
                full_name: ActiveValue::Set(Some(name.to_string())),
                role: ActiveValue::Set("student".to_string()),
                kiosk_level: ActiveValue::Set(0),
                token_version: ActiveValue::Set(0),
                is_active: ActiveValue::Set(true),
                google_sub: ActiveValue::Set(None),
                subsection_id: ActiveValue::Set(None),
                password_hash: ActiveValue::Set(None),
                created_at: ActiveValue::Set(now),
                updated_at: ActiveValue::Set(now),
            }
            .insert(&ctx.db)
            .await
            .unwrap();
        }
        entities::class::ActiveModel {
            id: ActiveValue::Set("class-nl-t248".to_string()),
            name: ActiveValue::Set("T248 NL Scenarios".to_string()),
            subject_area: ActiveValue::Set(None),
            teacher_id: ActiveValue::Set("999".to_string()),
            period: ActiveValue::Set(None),
            academic_year: ActiveValue::Set(None),
            class_code: ActiveValue::Set(None),
            join_mode: ActiveValue::Set("approval".to_string()),
            require_identifier: ActiveValue::Set(false),
            created_at: ActiveValue::Set(now),
            updated_at: ActiveValue::Set(now),
            idle_secs: ActiveValue::NotSet,
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        for (sid, _) in roster {
            entities::class_enrollment::ActiveModel {
                class_id: ActiveValue::Set("class-nl-t248".to_string()),
                student_id: ActiveValue::Set(sid.to_string()),
                enrolled_at: ActiveValue::Set(now),
                active: ActiveValue::Set(true),
                display_name: ActiveValue::Set(None),
                metadata_json: ActiveValue::Set(None),
                ..Default::default()
            }
            .insert(&ctx.db)
            .await
            .unwrap();
        }

        // Populate realistic test data
        // 1. Retention exceptions
        let excs = [
            ("991", "7th Grade Science", 0.32, 0.60, now - 86400),
            ("992", "Geometry Essentials", 0.52, 0.75, now - 86400 * 3),
            ("993", "Spanish Vocabulary", 0.38, 0.60, now - 86400 * 5),
            ("994", "7th Grade Science", 0.45, 0.60, now - 86400 * 2),
        ];

        for (i, (user, deck, rate, thresh, ts)) in excs.iter().enumerate() {
            let exc = entities::retention_exception::ActiveModel {
                id: ActiveValue::Set(format!("nl-exc-{i}")),
                user_id: ActiveValue::Set((*user).to_string()),
                deck_id: ActiveValue::Set((*deck).to_string()),
                exception_type: ActiveValue::Set("retention_drop".to_string()),
                retention_rate: ActiveValue::Set(*rate),
                threshold: ActiveValue::Set(*thresh),
                detected_at: ActiveValue::Set(*ts),
                resolved_at: ActiveValue::Set(None),
            };
            exc.insert(&ctx.db).await.unwrap();
        }

        // 2. Sync statuses
        let syncs = [
            ("995", Some(now - 86400 * 4)), // missed 4 days
            ("996", None),                  // never synced
            ("997", Some(now - 3600)),      // synced 1 hour ago
        ];

        for (i, (user, last_sync)) in syncs.iter().enumerate() {
            let sync = entities::sync_status::ActiveModel {
                id: ActiveValue::Set(format!("nl-sync-{i}")),
                user_id: ActiveValue::Set((*user).to_string()),
                status: ActiveValue::Set(if last_sync.is_some() {
                    "active".into()
                } else {
                    "idle".into()
                }),
                last_sync: ActiveValue::Set(*last_sync),
                pending_changes: ActiveValue::Set(0),
                error_message: ActiveValue::Set(None),
            };
            sync.insert(&ctx.db).await.unwrap();
        }

        // Scenario 1: Teacher asks who is failing science
        let resp1 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "which students are failing science?"}))
            .await;
        assert_eq!(resp1.status_code(), 200);
        let j1 = json_body(&resp1.text());
        assert_eq!(j1["intent"], "struggling_students");
        assert_eq!(j1["rows"].as_array().unwrap().len(), 2); // Maya & Alon

        // Scenario 2: Teacher asks about practice decline over past two weeks
        let resp2 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "did anyone's retention decline over the past two weeks?"}))
            .await;
        assert_eq!(resp2.status_code(), 200);
        let j2 = json_body(&resp2.text());
        assert_eq!(j2["intent"], "retention_drop");
        assert_eq!(j2["rows"].as_array().unwrap().len(), 4);

        // Scenario 2b: the exact harness probe phrasing (scripts/harness2/run.py
        // run_ask). Regression pin: bare "practice" in keyword_fallback's
        // missed_words used to hijack this into missed_practice before
        // drop_words was checked (found 2026-10-13 when the double-harness gate
        // first ran with ANKITOV_NLU_PROVIDER=test).
        let resp2b = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "has practice dropped off recently?"}))
            .await;
        assert_eq!(resp2b.status_code(), 200);
        let j2b = json_body(&resp2b.text());
        assert_eq!(j2b["intent"], "retention_drop");

        // Scenario 3: Teacher asks who hasn't practiced
        let resp3 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "who hasn't practiced for two consecutive days?"}))
            .await;
        assert_eq!(resp3.status_code(), 200);
        let j3 = json_body(&resp3.text());
        assert_eq!(j3["intent"], "missed_practice");
        let rows3 = j3["rows"].as_array().unwrap();
        assert_eq!(rows3.len(), 2); // Amir (4 days) and Diego (never synced)

        // Scenario 4: Teacher asks how decks are holding up
        let resp4 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "what is the overall health status of our decks?"}))
            .await;
        assert_eq!(resp4.status_code(), 200);
        let j4 = json_body(&resp4.text());
        assert_eq!(j4["intent"], "deck_health");
        let rows4 = j4["rows"].as_array().unwrap();
        assert_eq!(rows4.len(), 3); // 7th Grade Science, Geometry Essentials, Spanish Vocabulary

        // Scenario 5: Off-topic / unsupported teacher request
        let resp5 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "can you order pizza for the class party?"}))
            .await;
        assert_eq!(resp5.status_code(), 200);
        let j5 = json_body(&resp5.text());
        assert_eq!(j5["intent"], "unknown");
        assert!(j5["summary"].as_str().unwrap().contains("I'm not sure"));
        // Off-topic queries should still be helpful: offer concrete examples
        // the assistant *can* answer, and never a bare "Sorry, I could not answer that."
        assert!(j5["summary"].as_str().unwrap().contains("I'm best at"));
        assert!(!j5["summary"].as_str().unwrap().contains("could not answer"));
    })
    .await;
}
