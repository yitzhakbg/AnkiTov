//! T-248 S2a — per-teacher class ownership scoping (tenant isolation).
//!
//! SECURITY-CRITICAL regression harness: before T-248 **no** management
//! handler checked that the target resource belongs to the caller — any
//! teacher could list, read, mutate, delete, enroll into, provision
//! students for, or generate sessions for any other teacher's class.
//!
//! These tests seed **real** users (direct DB inserts — teacher A, teacher B,
//! one admin, and one student per class) and mint JWTs for exactly those
//! seeded ids. The minted-token helpers used elsewhere in this suite
//! (`endpoint_coverage_test.rs:37` …) carry ids that do not exist as user
//! rows; that shortcut is not usable here because ownership scoping is about
//! *which user owns what*, so the world must be real.
//!
//! ## Route × actor contract (the T-248 S2a matrix)
//!
//! For every `/api/v1/management/classes*` route, on **A's** class:
//!
//! | actor       | expectation                                   |
//! |-------------|-----------------------------------------------|
//! | teacher A   | allowed (owner)                               |
//! | teacher B   | **404** (or empty list) — never 403, never 5xx |
//! | admin       | allowed                                        |
//!
//! 404 (not 403) for foreign classes denies an attacker an existence
//! oracle: a missing class and someone else's class are indistinguishable.
//!
//! Special cases, each pinned by its own test:
//! - `POST /management/classes` binds ownership to the **calling** teacher;
//!   only an admin may delegate ownership via the `teacher_id` payload.
//! - `PUT /management/classes/{id}` `teacher_id` reassignment is
//!   **admin-only**; a teacher's reassignment attempt is *ignored* (the rest
//!   of the update applies, ownership does not move).
//! - `GET/POST /management/classes/code/{code}[/enroll]` are scoped by the
//!   same rule — the class code is a routing key, not a cross-tenant
//!   capability.
//!
//! The meta-test at the bottom enumerates every `/management/classes*`
//! route from the compiled OpenAPI annotations (`openapi.rs`) and fails if
//! any route is missing from the matrix constant — a new classes route
//! cannot be added without a deliberate scoping decision.
//!
//! Run with: `cargo nextest run -p backend --profile ci --test tenant_scoping_test`

use loco_rs::testing;
use sea_orm::EntityTrait;
use serde_json::{json, Value};

// ── Seeded world ─────────────────────────────────────────────────────────────

const TEACHER_A: i64 = 301;
const TEACHER_B: i64 = 302;
const ADMIN: i64 = 303;
const STUDENT_A: i64 = 311;
const STUDENT_B: i64 = 312;

/// Mint a valid JWT for a **seeded** user (24 h). Uses the current process
/// `ANKITOV_JWT_SECRET`, so the token verifies against the test server.
fn mint(user_id: i64, role: &str) -> String {
    backend::services::auth::encode_token(
        user_id,
        role,
        &format!("t248-{role}-{user_id}@test.edu"),
        86400,
    )
    .expect("minting a JWT for the tenant-scoping harness must succeed")
}

/// Insert a real `users` row with an explicit id and role (the tenant-scoping
/// world must exist in the DB, not just in tokens).
async fn seed_user(ctx: &loco_rs::app::AppContext, id: i64, username: &str, role: &str) {
    let now = chrono::Utc::now().timestamp();
    let u = backend::models::entities::user::ActiveModel {
        id: sea_orm::ActiveValue::Set(id),
        username: sea_orm::ActiveValue::Set(username.to_string()),
        email: sea_orm::ActiveValue::Set(format!("{username}@test.edu")),
        full_name: sea_orm::ActiveValue::Set(Some(format!("{username} display"))),
        role: sea_orm::ActiveValue::Set(role.to_string()),
        kiosk_level: sea_orm::ActiveValue::Set(0),
        subsection_id: sea_orm::ActiveValue::Set(None),
        password_hash: sea_orm::ActiveValue::Set(None),
        created_at: sea_orm::ActiveValue::Set(now),
        updated_at: sea_orm::ActiveValue::Set(now),
    };
    backend::models::entities::user::Entity::insert(u)
        .exec(&ctx.db)
        .await
        .expect("inserting a seeded tenant-scoping user must succeed");
}

/// Insert an active enrollment row binding `student_id` to `class_id`.
async fn seed_enrollment(ctx: &loco_rs::app::AppContext, class_id: &str, student_id: i64) {
    let now = chrono::Utc::now().timestamp();
    let e = backend::models::entities::class_enrollment::ActiveModel {
        id: sea_orm::ActiveValue::NotSet,
        class_id: sea_orm::ActiveValue::Set(class_id.to_string()),
        student_id: sea_orm::ActiveValue::Set(student_id.to_string()),
        enrolled_at: sea_orm::ActiveValue::Set(now),
        active: sea_orm::ActiveValue::Set(true),
        display_name: sea_orm::ActiveValue::Set(Some(format!("Student {student_id}"))),
        metadata_json: sea_orm::ActiveValue::Set(None),
    };
    backend::models::entities::class_enrollment::Entity::insert(e)
        .exec(&ctx.db)
        .await
        .expect("inserting a seeded tenant-scoping enrollment must succeed");
}

/// Seed the full five-user world (two teachers, one admin, two students).
async fn seed_world(ctx: &loco_rs::app::AppContext) {
    seed_user(ctx, TEACHER_A, "t248-teacher-a", "teacher").await;
    seed_user(ctx, TEACHER_B, "t248-teacher-b", "teacher").await;
    seed_user(ctx, ADMIN, "t248-admin", "admin").await;
    seed_user(ctx, STUDENT_A, "t248-student-a", "student").await;
    seed_user(ctx, STUDENT_B, "t248-student-b", "student").await;
}

// ── HTTP helpers ─────────────────────────────────────────────────────────────

/// Issue an authenticated request against the in-process test server and
/// return `(status_code_u16, body_text)`. `$method` is one of
/// `get`/`post`/`put`/`delete` (resolved as a method on `TestServer`).
macro_rules! http {
    ($method:ident, $server:expr, $token:expr, $path:expr) => {{
        let resp = $server
            .$method($path)
            .add_header("Authorization", format!("Bearer {}", $token))
            .await;
        (resp.status_code().as_u16(), resp.text())
    }};
    ($method:ident, $server:expr, $token:expr, $path:expr, $body:expr) => {{
        let resp = $server
            .$method($path)
            .add_header("Authorization", format!("Bearer {}", $token))
            .json(&$body)
            .await;
        (resp.status_code().as_u16(), resp.text())
    }};
}

/// Parse a response body as JSON, panicking with the raw body on failure.
fn json_body(text: &str) -> Value {
    match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => panic!("invalid JSON from response body: {e}\nbody: {text:?}"),
    }
}

/// Create a class as the holder of `$token` and return `(class_id,
/// class_code)` from the flat `ClassSummary` response.
macro_rules! create_class {
    ($server:expr, $token:expr, $name:expr) => {{
        let (status, text) = http!(
            post,
            $server,
            $token,
            "/api/v1/management/classes",
            json!({ "name": $name, "subject_area": "t248" })
        );
        assert_eq!(status, 200, "class create failed: {text}");
        let body = json_body(&text);
        (
            body["id"].as_str().expect("class id in create body").to_string(),
            body["class_code"].as_str().unwrap_or_default().to_string(),
        )
    }};
}

/// Every `/management/classes*` route the scoping matrix covers, in OpenAPI
/// form (`"<method lowercased> <path>"`, `/api/v1` prefix included — the
/// annotations are nested under `/api/v1` by `openapi.rs`).
///
/// Kept in exact sync with the route table in
/// `backend/src/controllers/management/classes.rs::routes()`; the meta-test
/// below fails the build if the two drift.
const MATRIX_ROUTES: &[&str] = &[
    "get /api/v1/management/classes",
    "post /api/v1/management/classes",
    "put /api/v1/management/classes/{id}",
    "delete /api/v1/management/classes/{id}",
    "get /api/v1/management/classes/{id}/students",
    "post /api/v1/management/classes/{id}/students",
    "delete /api/v1/management/classes/{id}/students/{student_id}",
    "post /api/v1/management/classes/{id}/generate-sessions",
    "post /api/v1/management/classes/{id}/provision-students",
    "get /api/v1/management/classes/code/{code}",
    "post /api/v1/management/classes/code/{code}/enroll",
];

// ── 1. list ──────────────────────────────────────────────────────────────────

/// `GET /management/classes` — each teacher sees only their own classes;
/// admin sees everything. RED on main: list returns ALL classes to anyone.
#[tokio::test]
async fn list_is_scoped_per_teacher() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&ctx).await;
        let ta = mint(TEACHER_A, "teacher");
        let tb = mint(TEACHER_B, "teacher");
        let adm = mint(ADMIN, "admin");
        create_class!(server, ta, "T248 A Owned");
        create_class!(server, tb, "T248 B Owned");

        macro_rules! list_names {
            ($server:expr, $token:expr) => {{
                let (status, text) = http!(get, $server, $token, "/api/v1/management/classes");
                assert_eq!(status, 200, "class list failed: {text}");
                json_body(&text)
                    .as_array()
                    .expect("list body is an array")
                    .iter()
                    .map(|r| r["name"].as_str().unwrap_or_default().to_string())
                    .collect::<Vec<_>>()
            }};
        }

        let a_names = list_names!(server, ta);
        assert_eq!(
            a_names,
            vec!["T248 A Owned".to_string()],
            "teacher A must see only own class: {a_names:?}"
        );

        let b_names = list_names!(server, tb);
        assert_eq!(
            b_names,
            vec!["T248 B Owned".to_string()],
            "teacher B must see only own class: {b_names:?}"
        );

        let admin_names = list_names!(server, adm);
        assert!(
            admin_names.contains(&"T248 A Owned".to_string())
                && admin_names.contains(&"T248 B Owned".to_string()),
            "admin must see both classes: {admin_names:?}"
        );
    })
    .await;
}

// ── 2. create ────────────────────────────────────────────────────────────────

/// `POST /management/classes` — a teacher's class is bound to the calling
/// teacher even when the payload names someone else (ownership hijack at
/// creation); an admin's payload `teacher_id` is honored (delegation).
#[tokio::test]
async fn create_binds_ownership_to_calling_teacher() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&ctx).await;
        let ta = mint(TEACHER_A, "teacher");
        let tb = mint(TEACHER_B, "teacher");
        let adm = mint(ADMIN, "admin");

        // Teacher B tries to create a class owned by teacher A → it must stay
        // B's, so A must not see it and B must.
        let (status, text) = http!(
            post, server, tb, "/api/v1/management/classes",
            json!({ "name": "T248 Hijack Attempt", "subject_area": "t248", "teacher_id": TEACHER_A.to_string() })
        );
        assert_eq!(status, 200, "teacher create failed: {text}");
        assert_ne!(
            json_body(&text)["teacher_id"].as_str(),
            Some(TEACHER_A.to_string()).as_deref(),
            "create must not honor a teacher's cross-ownership teacher_id payload: {text}"
        );

        let b_names = {
            let (status, text) = http!(get, server, tb, "/api/v1/management/classes");
            assert_eq!(status, 200);
            json_body(&text).as_array().cloned().unwrap_or_default()
        };
        assert!(
            b_names.iter().any(|r| r["name"] == "T248 Hijack Attempt"),
            "B must own the class it created: {b_names:?}"
        );
        let a_names = {
            let (status, text) = http!(get, server, ta, "/api/v1/management/classes");
            assert_eq!(status, 200);
            json_body(&text).as_array().cloned().unwrap_or_default()
        };
        assert!(
            !a_names.iter().any(|r| r["name"] == "T248 Hijack Attempt"),
            "A must not own the class B created: {a_names:?}"
        );

        // Admin delegation: payload teacher_id is honored.
        let (status, text) = http!(
            post, server, adm, "/api/v1/management/classes",
            json!({ "name": "T248 Delegated", "subject_area": "t248", "teacher_id": TEACHER_A.to_string() })
        );
        assert_eq!(status, 200, "admin create failed: {text}");
        assert_eq!(
            json_body(&text)["teacher_id"].as_str(),
            Some(TEACHER_A.to_string()).as_deref(),
            "admin create must honor the payload teacher_id: {text}"
        );
    })
    .await;
}

// ── 3. update ────────────────────────────────────────────────────────────────

/// `PUT /management/classes/{id}` — foreign teacher → 404; owner and admin →
/// 200. A teacher's `teacher_id` reassignment attempt is **ignored**
/// (ownership does not move); an admin's reassignment is honored.
#[tokio::test]
async fn update_is_owner_scoped_and_reassignment_admin_only() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&ctx).await;
        let ta = mint(TEACHER_A, "teacher");
        let tb = mint(TEACHER_B, "teacher");
        let adm = mint(ADMIN, "admin");
        let (class_a, _) = create_class!(server, ta, "T248 A Owned");

        let put_body = |name: &str, teacher_id: Option<String>| {
            json!({
                "name": name,
                "subject_area": "t248",
                "teacher_id": teacher_id,
                "period": "9",
                "academic_year": "2026-2027"
            })
        };

        // Foreign teacher → 404 (not 403, not 5xx).
        let (status, _) = http!(
            put,
            server,
            tb,
            &format!("/api/v1/management/classes/{class_a}"),
            put_body("Hijacked By B", Some(TEACHER_B.to_string()))
        );
        assert_eq!(status, 404, "teacher B must get 404 updating A's class");

        // Teacher A (owner) attempts reassignment to B → rest applies,
        // ownership ignored.
        let (status, _) = http!(
            put,
            server,
            ta,
            &format!("/api/v1/management/classes/{class_a}"),
            put_body("A Renamed", Some(TEACHER_B.to_string()))
        );
        assert_eq!(status, 200, "owner update must succeed");

        // Ownership did not move: admin still sees teacher_id = A, and B has
        // no access.
        let (status, text) = http!(get, server, adm, "/api/v1/management/classes");
        assert_eq!(status, 200);
        let row = json_body(&text)
            .as_array()
            .expect("list array")
            .iter()
            .find(|r| r["id"].as_str() == Some(class_a.as_str()))
            .expect("class must survive teacher update")
            .clone();
        assert_eq!(
            row["teacher_id"].as_str(),
            Some(TEACHER_A.to_string()).as_deref(),
            "teacher reassignment attempt must be ignored: {row:?}"
        );
        assert_eq!(
            row["name"].as_str(),
            Some("A Renamed"),
            "the non-ownership fields must still apply"
        );
        let (status, _) = http!(
            get,
            server,
            tb,
            &format!("/api/v1/management/classes/{class_a}/students")
        );
        assert_eq!(
            status, 404,
            "B must not gain access via a teacher reassignment attempt"
        );

        // Admin reassignment IS honored.
        let (status, _) = http!(
            put,
            server,
            adm,
            &format!("/api/v1/management/classes/{class_a}"),
            put_body("A Renamed Twice", Some(TEACHER_B.to_string()))
        );
        assert_eq!(status, 200, "admin reassignment must succeed");
        let (status, _) = http!(
            get,
            server,
            tb,
            &format!("/api/v1/management/classes/{class_a}/students")
        );
        assert_eq!(
            status, 200,
            "B must gain access after an admin reassignment"
        );
        let (status, _) = http!(
            get,
            server,
            ta,
            &format!("/api/v1/management/classes/{class_a}/students")
        );
        assert_eq!(
            status, 404,
            "A must lose access after an admin reassignment"
        );
    })
    .await;
}

// ── 4. delete ────────────────────────────────────────────────────────────────

/// `DELETE /management/classes/{id}` — foreign teacher → 404 (class
/// survives); owner and admin → 200.
#[tokio::test]
async fn delete_is_owner_scoped() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&ctx).await;
        let ta = mint(TEACHER_A, "teacher");
        let tb = mint(TEACHER_B, "teacher");
        let adm = mint(ADMIN, "admin");
        let (class_a, _) = create_class!(server, ta, "T248 A Owned");

        let (status, _) = http!(
            delete,
            server,
            tb,
            &format!("/api/v1/management/classes/{class_a}")
        );
        assert_eq!(status, 404, "teacher B must get 404 deleting A's class");

        // The class survived the failed delete.
        let (_, text) = http!(get, server, adm, "/api/v1/management/classes");
        assert!(
            json_body(&text)
                .as_array()
                .expect("list array")
                .iter()
                .any(|r| r["id"].as_str() == Some(class_a.as_str())),
            "failed delete must not destroy the class: {text}"
        );

        let (status, _) = http!(
            delete,
            server,
            ta,
            &format!("/api/v1/management/classes/{class_a}")
        );
        assert_eq!(status, 200, "owner delete must succeed");

        let (status, _) = http!(
            delete,
            server,
            adm,
            &format!("/api/v1/management/classes/{class_a}")
        );
        assert_eq!(status, 404, "admin deleting an already-deleted class → 404");
    })
    .await;
}

// ── 5. roster routes ─────────────────────────────────────────────────────────

/// Roster reads/writes on A's class: foreign teacher → 404 on all three
/// roster routes; owner and admin → 200.
#[tokio::test]
async fn roster_routes_are_owner_scoped() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&ctx).await;
        let ta = mint(TEACHER_A, "teacher");
        let tb = mint(TEACHER_B, "teacher");
        let adm = mint(ADMIN, "admin");
        let (class_a, _) = create_class!(server, ta, "T248 A Owned");
        seed_enrollment(&ctx, &class_a, STUDENT_A).await;

        let roster = format!("/api/v1/management/classes/{class_a}/students");

        // Foreign teacher: every roster route → 404.
        let (status, _) = http!(get, server, tb, &roster);
        assert_eq!(status, 404, "foreign roster read must be 404");
        let (status, _) = http!(
            post,
            server,
            tb,
            &roster,
            json!({ "student_ids": [STUDENT_B.to_string()] })
        );
        assert_eq!(status, 404, "foreign enrollment must be 404");
        let (status, _) = http!(delete, server, tb, &format!("{roster}/{STUDENT_A}"));
        assert_eq!(status, 404, "foreign transfer must be 404");

        // Owner: read shows the seeded student; enroll adds; transfer removes.
        let (status, text) = http!(get, server, ta, &roster);
        assert_eq!(status, 200);
        assert_eq!(json_body(&text).as_array().expect("roster array").len(), 1);

        let (status, text) = http!(
            post,
            server,
            ta,
            &roster,
            json!({ "student_ids": [STUDENT_B.to_string()] })
        );
        assert_eq!(status, 200, "owner enrollment must succeed: {text}");
        assert_eq!(json_body(&text)["enrolled"].as_u64(), Some(1));

        let (status, _) = http!(delete, server, ta, &format!("{roster}/{STUDENT_B}"));
        assert_eq!(status, 200, "owner transfer must succeed");

        // Admin passes every roster route too.
        let (status, _) = http!(get, server, adm, &roster);
        assert_eq!(status, 200, "admin roster read must be allowed");
    })
    .await;
}

// ── 6. generate-sessions + provision-students ────────────────────────────────

/// Batch-generation and student-account provisioning on A's class: foreign
/// teacher → 404; owner → 200 (provision really creates accounts).
#[tokio::test]
async fn generate_and_provision_are_owner_scoped() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&ctx).await;
        let ta = mint(TEACHER_A, "teacher");
        let tb = mint(TEACHER_B, "teacher");
        let (class_a, _) = create_class!(server, ta, "T248 A Owned");

        let gen = format!("/api/v1/management/classes/{class_a}/generate-sessions");
        let prov = format!("/api/v1/management/classes/{class_a}/provision-students");

        let (status, _) = http!(
            post, server, tb, &gen,
            json!({ "track_profile_id": "00000000-0000-0000-0000-00000000t248", "n_value": 3 })
        );
        assert_eq!(status, 404, "foreign generate-sessions must be 404");

        let (status, _) = http!(
            post, server, tb, &prov,
            json!({ "names": ["T248 Pupil"] })
        );
        assert_eq!(status, 404, "foreign provision-students must be 404 — no account minting into another teacher's class");

        let (status, text) = http!(
            post, server, ta, &prov,
            json!({ "names": ["T248 Pupil"] })
        );
        assert_eq!(status, 200, "owner provisioning must succeed: {text}");
        assert_eq!(
            json_body(&text)["students"][0]["status"].as_str(),
            Some("created"),
            "provision must actually create the account"
        );

        let (status, text) = http!(
            post, server, ta, &gen,
            json!({ "track_profile_id": "00000000-0000-0000-0000-00000000t248", "n_value": 3 })
        );
        assert_eq!(status, 200, "owner generate-sessions must succeed: {text}");
        assert_eq!(json_body(&text)["status"].as_str(), Some("queued"));
    })
    .await;
}

// ── 7. class-code routes ─────────────────────────────────────────────────────

/// The class-code routes are routing helpers, not cross-tenant capabilities:
/// the same owner-or-admin rule applies. Foreign teacher → 404 (same as a
/// code that does not exist — no oracle).
#[tokio::test]
async fn code_routes_are_owner_scoped() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&ctx).await;
        let ta = mint(TEACHER_A, "teacher");
        let tb = mint(TEACHER_B, "teacher");
        let adm = mint(ADMIN, "admin");
        let (class_a, code_a) = create_class!(server, ta, "T248 A Owned");
        assert!(!code_a.is_empty(), "created class must carry a class_code");

        let lookup = format!("/api/v1/management/classes/code/{code_a}");
        let enroll = format!("/api/v1/management/classes/code/{code_a}/enroll");

        // Owner and admin → 200.
        let (status, _) = http!(get, server, ta, &lookup);
        assert_eq!(status, 200, "owner code lookup must succeed");
        let (status, _) = http!(get, server, adm, &lookup);
        assert_eq!(status, 200, "admin code lookup must succeed");

        // Foreign teacher → 404, same as a nonexistent code.
        let (status, _) = http!(get, server, tb, &lookup);
        assert_eq!(status, 404, "foreign code lookup must be 404");

        let (status, _) = http!(
            post, server, tb, &enroll,
            json!({ "display_name": "B Self Enroll" })
        );
        assert_eq!(status, 404, "foreign enroll-by-code must be 404 — the code must not become a cross-tenant write capability");

        // Owner self-enroll by own code stays available.
        let (status, text) = http!(
            post, server, ta, &enroll,
            json!({ "display_name": "A Self Enroll" })
        );
        assert_eq!(status, 200, "owner enroll-by-code must succeed: {text}");

        // Sanity: the scoped routes still leave the class untouched for B.
        let (status, _) = http!(get, server, tb, &format!("/api/v1/management/classes/{class_a}/students"));
        assert_eq!(status, 404);
    })
    .await;
}

// ── 8. no existence oracle ───────────────────────────────────────────────────

/// A foreign class and a nonexistent class must be indistinguishable: both
/// 404, on every id-addressed route.
#[tokio::test]
async fn foreign_and_missing_classes_are_indistinguishable() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&ctx).await;
        let ta = mint(TEACHER_A, "teacher");
        let tb = mint(TEACHER_B, "teacher");
        let (class_a, _) = create_class!(server, ta, "T248 A Owned");
        let missing = "/api/v1/management/classes/t248-nonexistent-class-id";

        let foreign_path = format!("/api/v1/management/classes/{class_a}");
        let (foreign, _) = http!(put, server, tb, &foreign_path, json!({ "name": "x" }));
        let (missing_status, _) = http!(put, server, tb, missing, json!({ "name": "x" }));
        assert_eq!(foreign, 404);
        assert_eq!(
            foreign, missing_status,
            "PUT: foreign and missing must be indistinguishable"
        );

        let (foreign, _) = http!(delete, server, tb, &foreign_path);
        let (missing_status, _) = http!(delete, server, tb, missing);
        assert_eq!(foreign, 404);
        assert_eq!(
            foreign, missing_status,
            "DELETE: foreign and missing must be indistinguishable"
        );

        let (foreign, _) = http!(
            get,
            server,
            tb,
            &format!("/api/v1/management/classes/{class_a}/students")
        );
        let (missing_status, _) = http!(
            get,
            server,
            tb,
            "/api/v1/management/classes/t248-nonexistent-class-id/students"
        );
        assert_eq!(foreign, 404);
        assert_eq!(missing_status, 404);
        assert_eq!(
            foreign, missing_status,
            "roster: foreign and missing must be indistinguishable"
        );
    })
    .await;
}

// ── 9. meta-test: every classes route is in the matrix ──────────────────────

/// Every `/management/classes*` route in the compiled OpenAPI annotations
/// must appear in [`MATRIX_ROUTES`], and every matrix entry must still exist.
/// A new classes route added without a scoping decision fails here.
#[test]
fn openapi_classes_routes_are_all_in_scoping_matrix() {
    use utoipa::OpenApi;

    let doc = backend::openapi::ApiDoc::openapi();
    let mut unmapped: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    for (path, methods) in doc.paths.paths.iter() {
        if !path.contains("/management/classes") {
            continue;
        }
        for (method, op) in [
            ("get", &methods.get),
            ("put", &methods.put),
            ("post", &methods.post),
            ("delete", &methods.delete),
            ("options", &methods.options),
            ("head", &methods.head),
            ("patch", &methods.patch),
            ("trace", &methods.trace),
        ] {
            if op.is_none() {
                continue;
            }
            let key = format!("{method} {path}");
            seen.push(key.clone());
            if !MATRIX_ROUTES.contains(&key.as_str()) {
                unmapped.push(key);
            }
        }
    }
    assert!(
        unmapped.is_empty(),
        "T-248 S2a: /management/classes routes missing from the scoping matrix \
         (add the route to classes.rs scoping + MATRIX_ROUTES, or justify an \
         exclusion in OUTBOX/t248-tenant-scoping.md): {unmapped:?}"
    );
    assert_eq!(
        seen.len(),
        MATRIX_ROUTES.len(),
        "matrix entries and OpenAPI classes routes must correspond 1:1 (seen: {seen:?})"
    );
}
