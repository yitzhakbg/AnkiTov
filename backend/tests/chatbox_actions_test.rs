//! Chatbox End-to-End Actions Test Harness
//!
//! Tests real lifecycle workflows:
//! 1. Creating classes & enrolling students
//! 2. Uploading decks & creating distributions
//! 3. Creating tracks & track profiles (custom sets for students)
//! 4. Entering plain-language queries into the /management/ask chatbox
//! 5. Verifying structured responses reflect database state dynamically
//!
//! Run with: `cargo nextest run -p backend --test chatbox_actions_test`

use backend::models::entities;

mod auth_seed;
use loco_rs::testing;
use sea_orm::{entity::prelude::*, ActiveValue};
use serde_json::{json, Value};
use serial_test::serial;

fn json_body(text: &str) -> Value {
    match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => panic!("invalid JSON: {e}\nbody: {text:?}"),
    }
}

/// Mint a valid `teacher` JWT for the chatbox action tests. The management
/// endpoints are auth-gated (Phase 0), so every management request in this
/// harness must carry a valid teacher/admin bearer token.
fn teacher_token() -> String {
    backend::services::auth::encode_token(999, "teacher", "teacher-morris@example.edu", 0, 86400)
        .expect("minting teacher token for chatbox actions test must succeed")
}

fn multipart_upload_body(filename: &str, data: &[u8]) -> (String, Vec<u8>) {
    let boundary = "ankitov-test-bnd-999";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. CLASS CREATION & ENROLLMENT HARNESS
// ─────────────────────────────────────────────────────────────────────────────

#[serial]
#[tokio::test]
async fn test_create_class_and_enroll_students() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        auth_seed::seed_all(&ctx, &[(999, "teacher-morris@example.edu", "teacher")]).await;
        // Step 0: Seed the three student users the class will enroll.
        // T-248 S2b made enrollment fail closed: every roster key must
        // resolve to a real `role = student` user, so the old ghost
        // usernames ("student-alex", …) now 404 — seed real rows instead.
        for (sid, uname) in [
            (981, "student-alex"),
            (982, "student-maya"),
            (983, "student-sam"),
        ] {
            let student = entities::user::ActiveModel {
                id: ActiveValue::Set(sid),
                username: ActiveValue::Set(uname.to_string()),
                email: ActiveValue::Set(format!("{uname}@class.local")),
                full_name: ActiveValue::Set(Some(uname.to_string())),
                role: ActiveValue::Set("student".to_string()),
                kiosk_level: ActiveValue::Set(0),
                token_version: ActiveValue::Set(0),
                is_active: ActiveValue::Set(true),
                google_sub: ActiveValue::Set(None),
                subsection_id: ActiveValue::Set(None),
                password_hash: ActiveValue::Set(None),
                created_at: ActiveValue::Set(chrono::Utc::now().timestamp()),
                updated_at: ActiveValue::Set(chrono::Utc::now().timestamp()),
            };
            student
                .insert(&ctx.db)
                .await
                .expect("seeding student user for chatbox actions test");
        }

        // Step 1: Create a Class via POST /api/v1/management/classes
        let create_resp = server
            .post("/api/v1/management/classes")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({
                "name": "Period 1 — 7th Grade Algebra",
                "subject_area": "math",
                "teacher_id": "teacher-morris",
                "period": "1",
                "academic_year": "2026-2027"
            }))
            .await;
        assert_eq!(create_resp.status_code(), 200);
        let class_data = json_body(&create_resp.text());
        let class_id = class_data["id"].as_str().unwrap();
        let class_code = class_data["class_code"].as_str().unwrap();
        assert_eq!(class_code.len(), 6);

        // Step 2: Lookup class by public code
        let lookup_resp = server
            .get(&format!("/api/v1/management/classes/code/{class_code}"))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .await;
        assert_eq!(lookup_resp.status_code(), 200);
        let looked_up = json_body(&lookup_resp.text());
        assert_eq!(looked_up["name"], "Period 1 — 7th Grade Algebra");

        // Step 3: Enroll students into this class
        let enroll_resp = server
            .post(&format!("/api/v1/management/classes/{class_id}/students"))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({
                "student_ids": ["student-alex", "student-maya", "student-sam"]
            }))
            .await;
        assert_eq!(enroll_resp.status_code(), 200);
        let enroll_res = json_body(&enroll_resp.text());
        assert_eq!(enroll_res["enrolled"], 3);

        // Step 4: List students in the class
        let list_resp = server
            .get(&format!("/api/v1/management/classes/{class_id}/students"))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .await;
        assert_eq!(list_resp.status_code(), 200);
        let students_list = json_body(&list_resp.text());
        let students_arr = students_list.as_array().unwrap();
        assert_eq!(students_arr.len(), 3);

        // Step 5: Transfer out one student. The roster key is the
        // canonical numeric user id (T-248 S2b resolved the ghost
        // username "student-sam" to user 983 at enrollment time).
        let transfer_resp = server
            .delete(&format!(
                "/api/v1/management/classes/{class_id}/students/983"
            ))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .await;
        assert_eq!(transfer_resp.status_code(), 200);

        // Step 6: Verify roster has 2 active students left
        let list_resp2 = server
            .get(&format!("/api/v1/management/classes/{class_id}/students"))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .await;
        let students_arr2 = json_body(&list_resp2.text());
        assert_eq!(students_arr2.as_array().unwrap().len(), 2);
    })
    .await;
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. DECK UPLOAD & DISTRIBUTION HARNESS
// ─────────────────────────────────────────────────────────────────────────────

/// Minimal AnkiConnect wiremock for upload seeding: deckNames before
/// (single shot, mounted first) → importPackage → findCards → deckNames
/// after (unlimited). Mirrors the helper in management_decks_test.rs —
/// upload now routes through Zone 2 (AnkiConnect), so seeding uploads need
/// a mock. ANKICONNECT_PORT is process-global: safe under nextest's
/// one-process-per-test isolation only.
async fn start_anki_mock(new_deck: String) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"action": "deckNames"}),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"result": ["Default"], "error": null})),
    )
    .up_to_n_times(1)
    .mount(&server)
    .await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"action": "importPackage"}),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"result": true, "error": null})),
    )
    .mount(&server)
    .await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"action": "findCards"}),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"result": [201, 202], "error": null})),
    )
    .mount(&server)
    .await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"action": "deckNames"}),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"result": ["Default", new_deck], "error": null})),
    )
    .mount(&server)
    .await;
    server
}

fn set_anki_port(server: &wiremock::MockServer) {
    let uri = server.uri();
    let port: u16 = uri.rsplit(':').next().unwrap().parse().expect("mock port");
    std::env::set_var("ANKICONNECT_PORT", port.to_string());
}

/// Redirect persisted uploads to a unique temp dir (see
/// management_decks_test.rs::set_unique_upload_dir).
fn set_unique_upload_dir() {
    let dir = std::env::temp_dir().join(format!(
        "ankitov-chatbox-upload-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::env::set_var("ANKITOV_UPLOAD_DIR", dir);
}

#[serial]
#[tokio::test]
async fn test_upload_deck_and_distribute() {
    let mock = start_anki_mock("Biology-Grade7-Photosynthesis".to_string()).await;
    set_anki_port(&mock);
    set_unique_upload_dir();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        auth_seed::seed_all(&ctx, &[(999, "teacher-morris@example.edu", "teacher")]).await;
        // Step 1: Upload a Deck package (.apkg)
        let dummy_apkg_bytes: Vec<u8> = (0u8..32).cycle().take(1024).collect();
        let (content_type, body_bytes) =
            multipart_upload_body("Biology-Grade7-Photosynthesis.apkg", &dummy_apkg_bytes);

        let upload_resp = server
            .post("/api/v1/management/decks")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .content_type(&content_type)
            .bytes(axum::body::Bytes::from(body_bytes))
            .await;
        assert_eq!(upload_resp.status_code(), 200);
        let deck_info = json_body(&upload_resp.text());
        let deck_id = deck_info["id"].as_str().unwrap();
        assert_eq!(deck_info["name"], "Biology-Grade7-Photosynthesis");

        // Step 2: Distribute to a Class target. T-248 S2d follow-up: the
        // *recipient* is authorized too, so create a class this teacher owns
        // (a random UUID is now refused as not-found).
        let class_resp = server
            .post("/api/v1/management/classes")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({
                "name": "Chatbox Distribute Class",
                "subject_area": "chatbox"
            }))
            .await;
        assert_eq!(class_resp.status_code(), 200);
        let class_body = json_body(&class_resp.text());
        let target_id = class_body["id"]
            .as_str()
            .expect("class id in create response")
            .to_string();
        let dist_resp = server
            .post(&format!("/api/v1/management/decks/{deck_id}/distribute"))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({
                "target_type": "class",
                "target_id": target_id
            }))
            .await;
        assert_eq!(dist_resp.status_code(), 200);
        let dist_info = json_body(&dist_resp.text());
        assert_eq!(dist_info["status"], "distributed");
        assert_eq!(dist_info["target_type"], "class");
        assert_eq!(dist_info["target_id"], target_id.as_str());

        // Step 3: Deletion should be blocked while active distributions exist
        let del_resp = server
            .delete(&format!("/api/v1/management/decks/{deck_id}"))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .await;
        let del_info = json_body(&del_resp.text());
        assert_eq!(del_info["success"], false);
        assert!(del_info["message"]
            .as_str()
            .unwrap()
            .contains("active distributions"));
    })
    .await;
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. CUSTOM TRACK SETS & REMEDIATION CAPSULE HARNESS
// ─────────────────────────────────────────────────────────────────────────────

#[serial]
#[tokio::test]
async fn test_create_custom_sets_and_profiles() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        auth_seed::seed_all(&ctx, &[(999, "teacher-morris@example.edu", "teacher")]).await;
        // Step 1: Create 2 individual curriculum tracks
        let track1_resp = server
            .post("/api/v1/management/tracks")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({
                "name": "Fractions & Decimals",
                "description": "7th Grade arithmetic foundation",
                "subject_area": "math",
                "tag": "math::fractions",
                "target_retention": 0.80,
                "n_value": 3
            }))
            .await;
        assert_eq!(track1_resp.status_code(), 200);
        let t1_id = json_body(&track1_resp.text())["id"]
            .as_str()
            .unwrap()
            .to_string();

        let track2_resp = server
            .post("/api/v1/management/tracks")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({
                "name": "Linear Equations",
                "description": "Pre-Algebra equations",
                "subject_area": "math",
                "tag": "math::equations",
                "target_retention": 0.85,
                "n_value": 3
            }))
            .await;
        assert_eq!(track2_resp.status_code(), 200);
        let t2_id = json_body(&track2_resp.text())["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Step 2: Create a composite Track Profile (Remediation Capsule Set)
        let profile_resp = server
            .post("/api/v1/management/track-profiles")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({
                "name": "Middle School Math Recovery Set",
                "description": "Blended remediation profile",
                "target_retention": 0.82,
                "n_value": 4,
                "session_duration_minutes": 15
            }))
            .await;
        assert_eq!(profile_resp.status_code(), 200);
        let profile_id = json_body(&profile_resp.text())["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Step 3: Assign both tracks to the profile
        let a1 = server
            .post(&format!(
                "/api/v1/management/track-profiles/{profile_id}/tracks"
            ))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"track_id": t1_id, "sort_order": 1}))
            .await;
        assert_eq!(a1.status_code(), 200);

        let a2 = server
            .post(&format!(
                "/api/v1/management/track-profiles/{profile_id}/tracks"
            ))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"track_id": t2_id, "sort_order": 2}))
            .await;
        assert_eq!(a2.status_code(), 200);

        // Step 4: Verify profile detail contains 2 tracks
        let prof_detail = server
            .get(&format!("/api/v1/management/track-profiles/{profile_id}"))
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .await;
        let pjson = json_body(&prof_detail.text());
        assert_eq!(pjson["tracks"].as_array().unwrap().len(), 2);
        assert_eq!(pjson["n_value"], 4);

        // Step 5: Assign profile directly to a student
        let pa_resp = server
            .post("/api/v1/management/profile-assignments")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({
                "target_type": "student",
                "target_id": "student-maya-101",
                "track_profile_id": profile_id,
                "assigned_by": "instructor-jones"
            }))
            .await;
        assert_eq!(pa_resp.status_code(), 200);
        let pa_data = json_body(&pa_resp.text());
        assert_eq!(pa_data["target_id"], "student-maya-101");
        assert_eq!(pa_data["track_profile_id"], profile_id);

        let _ = ctx;
    })
    .await;
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. CHAT BOX QUERIES & ACTION-DRIVEN RESPONSES
// ─────────────────────────────────────────────────────────────────────────────

#[serial]
#[tokio::test]
async fn test_chatbox_queries_with_actions() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        auth_seed::seed_all(&ctx, &[(999, "teacher-morris@example.edu", "teacher")]).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // T-248 S2f: /management/ask is scoped to the caller's own students,
        // so the chatbox world has to be a real one — a class owned by teacher
        // 999 with the three profiled students actively enrolled. Retention
        // and sync rows below key on the numeric user id, which is what
        // `StudentScope::student_id_filter` matches against.
        for (sid, uname) in [
            (981, "student-alex"),
            (982, "student-dave"),
            (983, "student-charlie"),
        ] {
            entities::user::ActiveModel {
                id: ActiveValue::Set(sid),
                username: ActiveValue::Set(uname.to_string()),
                email: ActiveValue::Set(format!("{uname}@chatbox.local")),
                full_name: ActiveValue::Set(Some(uname.to_string())),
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
            id: ActiveValue::Set("class-chatbox-t248".to_string()),
            name: ActiveValue::Set("T248 Chatbox Class".to_string()),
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
        for sid in ["981", "982", "983"] {
            entities::class_enrollment::ActiveModel {
                class_id: ActiveValue::Set("class-chatbox-t248".to_string()),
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

        // Seed students with varying retention exceptions
        let exc1 = entities::retention_exception::ActiveModel {
            id: ActiveValue::Set("exc-alex-math".to_string()),
            user_id: ActiveValue::Set("981".to_string()),
            deck_id: ActiveValue::Set("7th Grade Math".to_string()),
            exception_type: ActiveValue::Set("retention_drop".to_string()),
            retention_rate: ActiveValue::Set(0.35), // danger
            threshold: ActiveValue::Set(0.60),
            detected_at: ActiveValue::Set(now - 86400 * 2),
            resolved_at: ActiveValue::Set(None),
        };
        exc1.insert(&ctx.db).await.unwrap();

        let exc2 = entities::retention_exception::ActiveModel {
            id: ActiveValue::Set("exc-dave-bio".to_string()),
            user_id: ActiveValue::Set("982".to_string()),
            deck_id: ActiveValue::Set("Biology 101".to_string()),
            exception_type: ActiveValue::Set("retention_drop".to_string()),
            retention_rate: ActiveValue::Set(0.55), // warn
            threshold: ActiveValue::Set(0.70),
            detected_at: ActiveValue::Set(now - 86400 * 4),
            resolved_at: ActiveValue::Set(None),
        };
        exc2.insert(&ctx.db).await.unwrap();

        // Seed sync status for missed practice queries
        let sync1 = entities::sync_status::ActiveModel {
            id: ActiveValue::Set("sync-charlie".to_string()),
            user_id: ActiveValue::Set("983".to_string()),
            status: ActiveValue::Set("idle".to_string()),
            last_sync: ActiveValue::Set(Some(now - 86400 * 5)), // 5 days ago
            pending_changes: ActiveValue::Set(0),
            error_message: ActiveValue::Set(None),
        };
        sync1.insert(&ctx.db).await.unwrap();

        // ── Query 1: "Which students are struggling?" ──
        let ask1 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "which students are having trouble?"}))
            .await;
        assert_eq!(ask1.status_code(), 200);
        let ans1 = json_body(&ask1.text());
        assert_eq!(ans1["intent"], "struggling_students");
        let rows1 = ans1["rows"].as_array().unwrap();
        assert_eq!(rows1.len(), 2);
        assert_eq!(rows1[0]["label"], "Student 981");
        assert_eq!(rows1[0]["status"], "danger"); // 35% < 40%

        // ── Query 2: "Who is struggling with math?" (subject filtered) ──
        let ask2 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "who is struggling with math?"}))
            .await;
        assert_eq!(ask2.status_code(), 200);
        let ans2 = json_body(&ask2.text());
        assert_eq!(ans2["intent"], "struggling_students");
        let rows2 = ans2["rows"].as_array().unwrap();
        assert_eq!(rows2.len(), 1);
        assert_eq!(rows2[0]["label"], "Student 981");

        // ── Query 3: "Who missed practice in the past 3 days?" ──
        let ask3 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "who missed practice in the past 3 days?"}))
            .await;
        assert_eq!(ask3.status_code(), 200);
        let ans3 = json_body(&ask3.text());
        assert_eq!(ans3["intent"], "missed_practice");
        let rows3 = ans3["rows"].as_array().unwrap();
        assert!(!rows3.is_empty());
        assert_eq!(rows3[0]["label"], "Student 983");

        // ── Query 4: "How are my decks doing?" (Deck health summary) ──
        let ask4 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "how are my decks doing?"}))
            .await;
        assert_eq!(ask4.status_code(), 200);
        let ans4 = json_body(&ask4.text());
        assert_eq!(ans4["intent"], "deck_health");
        let rows4 = ans4["rows"].as_array().unwrap();
        assert_eq!(rows4.len(), 2); // 7th Grade Math + Biology 101

        // ── Query 5: "Show me recent exceptions" ──
        let ask5 = server
            .post("/api/v1/management/ask")
            .add_header("Authorization", format!("Bearer {}", teacher_token()))
            .json(&json!({"query": "show me recent alerts and exceptions"}))
            .await;
        assert_eq!(ask5.status_code(), 200);
        let ans5 = json_body(&ask5.text());
        assert_eq!(ans5["intent"], "recent_exceptions");
        let rows5 = ans5["rows"].as_array().unwrap();
        assert_eq!(rows5.len(), 2);
    })
    .await;
}
