//! T-327 Task 4 — truthful, tenant-scoped `/management/sync/*`.
//!
//! Plan: `specs/plans/2026-12-21-classic-deck-sync.md` (Task 4).
//! nextest runs each test in its own process, so the per-test env overrides
//! (`ANKITOV_SYNC_*`) cannot leak between tests.

use backend::models::entities::{class_enrollment, user};
use backend::services::{settings, sync_user};
use loco_rs::testing;
use sea_orm::{EntityTrait, Set};
use serde_json::{json, Value};

const TEACHER_A: i64 = 701;
const TEACHER_B: i64 = 702;
const ADMIN: i64 = 703;
const STUDENT_A: i64 = 711;
const STUDENT_B: i64 = 712;

fn mint(id: i64, role: &str) -> String {
    let token = backend::services::auth::encode_token(
        id,
        role,
        &format!("t327-{role}-{id}@test.edu"),
        0,
        86400,
    )
    .unwrap();
    format!("Bearer {token}")
}

async fn seed_user(ctx: &loco_rs::app::AppContext, id: i64, role: &str) {
    let now = chrono::Utc::now().timestamp();
    user::Entity::insert(user::ActiveModel {
        id: Set(id),
        username: Set(format!("t327-{role}-{id}")),
        email: Set(format!("t327-{role}-{id}@test.edu")),
        full_name: Set(Some(format!("{role} {id}"))),
        role: Set(role.to_string()),
        kiosk_level: Set(0),
        token_version: Set(0),
        is_active: Set(true),
        google_sub: Set(None),
        subsection_id: Set(None),
        password_hash: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    })
    .exec(&ctx.db)
    .await
    .unwrap();
}

async fn enroll(ctx: &loco_rs::app::AppContext, class_id: &str, student: i64) {
    class_enrollment::Entity::insert(class_enrollment::ActiveModel {
        id: sea_orm::ActiveValue::NotSet,
        class_id: Set(class_id.to_string()),
        student_id: Set(student.to_string()),
        enrolled_at: Set(chrono::Utc::now().timestamp()),
        active: Set(true),
        display_name: Set(None),
        metadata_json: Set(None),
    })
    .exec(&ctx.db)
    .await
    .unwrap();
}

async fn create_class(server: &axum_test::TestServer, auth: &str, name: &str) -> String {
    let resp = server
        .post("/api/v1/management/classes")
        .add_header("Authorization", auth.to_string())
        .json(&json!({ "name": name, "subject_area": "t327" }))
        .await;
    assert_eq!(resp.status_code().as_u16(), 200, "{}", resp.text());
    resp.json::<Value>()["id"].as_str().unwrap().to_string()
}

/// Two teachers, one student each, both with sync accounts.
async fn seed_world(server: &axum_test::TestServer, ctx: &loco_rs::app::AppContext) {
    for (id, role) in [
        (TEACHER_A, "teacher"),
        (TEACHER_B, "teacher"),
        (ADMIN, "admin"),
        (STUDENT_A, "student"),
        (STUDENT_B, "student"),
    ] {
        seed_user(ctx, id, role).await;
    }
    let ca = create_class(server, &mint(TEACHER_A, "teacher"), "T327 A").await;
    let cb = create_class(server, &mint(TEACHER_B, "teacher"), "T327 B").await;
    enroll(ctx, &ca, STUDENT_A).await;
    enroll(ctx, &cb, STUDENT_B).await;
    sync_user::ensure_account(&ctx.db, STUDENT_A).await.unwrap();
    sync_user::ensure_account(&ctx.db, STUDENT_B).await.unwrap();
}

/// Temp users file + SYNC_BASE, and an internal URL nothing listens on.
fn isolate() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("ANKITOV_SYNC_USER_FILE", dir.path().join("sync-users.env"));
    std::env::set_var("ANKITOV_SYNC_BASE", dir.path().join("base"));
    std::env::set_var("ANKITOV_SYNC_INTERNAL_URL", "http://127.0.0.1:1/");
    dir
}

/// A one-shot-per-connection HTTP responder standing in for `/health`.
async fn fake_health_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            });
        }
    });
    format!("http://{addr}/")
}

#[tokio::test]
async fn status_unconfigured_when_no_sync_url() {
    let _dir = isolate();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&server, &ctx).await;
        let resp = server
            .get("/api/v1/management/sync/status")
            .add_header("Authorization", mint(ADMIN, "admin"))
            .await;
        assert_eq!(resp.status_code().as_u16(), 200);
        let body = resp.json::<Value>();
        assert_eq!(body["configured"], false);
        assert_eq!(body["status"], "unconfigured");
        assert_eq!(body["accounts"], 2);
        // The fake fields of the stub era are gone.
        assert!(body.get("server_version").is_none());
        assert!(body.get("last_full_sync").is_none());
    })
    .await;
}

#[tokio::test]
async fn status_unreachable_when_server_down() {
    let _dir = isolate();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&server, &ctx).await;
        settings::set(
            &ctx.db,
            settings::KEY_SYNC_URL,
            "https://sync.example.test/",
        )
        .await
        .unwrap();
        let body = server
            .get("/api/v1/management/sync/status")
            .add_header("Authorization", mint(TEACHER_A, "teacher"))
            .await
            .json::<Value>();
        assert_eq!(body["configured"], true);
        assert_eq!(body["reachable"], false);
        assert_eq!(body["status"], "unreachable");
        assert_eq!(body["accounts"], 1, "teacher A counts only A's student");
    })
    .await;
}

#[tokio::test]
async fn status_ok_when_server_answers_health() {
    let _dir = isolate();
    let url = fake_health_server().await;
    std::env::set_var("ANKITOV_SYNC_INTERNAL_URL", &url);
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&server, &ctx).await;
        settings::set(
            &ctx.db,
            settings::KEY_SYNC_URL,
            "https://sync.example.test/",
        )
        .await
        .unwrap();
        let body = server
            .get("/api/v1/management/sync/status")
            .add_header("Authorization", mint(ADMIN, "admin"))
            .await
            .json::<Value>();
        assert_eq!(body["reachable"], true, "{body}");
        assert_eq!(body["status"], "ok");
        assert_eq!(body["sync_url"], "https://sync.example.test/");
    })
    .await;
}

#[tokio::test]
async fn sync_users_scoped_per_teacher() {
    let _dir = isolate();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&server, &ctx).await;
        let a = mint(TEACHER_A, "teacher");

        let rows = server
            .get("/api/v1/management/sync/users")
            .add_header("Authorization", a.clone())
            .await
            .json::<Value>();
        let ids: Vec<&str> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["user_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [STUDENT_A.to_string()],
            "teacher A sees only A's student"
        );
        assert_eq!(rows[0]["username"], format!("s{STUDENT_A}"));

        for path in [
            format!("/api/v1/management/sync/users/{STUDENT_B}"),
            "/api/v1/management/sync/users/not-a-number".to_string(),
        ] {
            let resp = server
                .get(&path)
                .add_header("Authorization", a.clone())
                .await;
            assert_eq!(resp.status_code().as_u16(), 404, "{path}");
        }
        let resp = server
            .post(&format!(
                "/api/v1/management/sync/users/{STUDENT_B}/trigger"
            ))
            .add_header("Authorization", a.clone())
            .await;
        assert_eq!(resp.status_code().as_u16(), 404, "foreign trigger");

        let all = server
            .get("/api/v1/management/sync/users")
            .add_header("Authorization", mint(ADMIN, "admin"))
            .await
            .json::<Value>();
        assert_eq!(all.as_array().unwrap().len(), 2, "admin sees every student");

        let resp = server
            .get("/api/v1/management/sync/users")
            .add_header("Authorization", mint(STUDENT_A, "student"))
            .await;
        assert_eq!(
            resp.status_code().as_u16(),
            403,
            "students may not read sync status"
        );
    })
    .await;
}

#[tokio::test]
async fn last_sync_from_collection_mtime() {
    let dir = isolate();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&server, &ctx).await;
        let folder = dir.path().join("base").join(format!("s{STUDENT_A}"));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("collection.anki2"), b"x").unwrap();

        let admin = mint(ADMIN, "admin");
        let a = server
            .get(&format!("/api/v1/management/sync/users/{STUDENT_A}"))
            .add_header("Authorization", admin.clone())
            .await
            .json::<Value>();
        assert_eq!(a["status"], "ok");
        let t = a["last_sync"].as_i64().expect("last_sync set");
        assert!((chrono::Utc::now().timestamp() - t).abs() < 60);

        let b = server
            .get(&format!("/api/v1/management/sync/users/{STUDENT_B}"))
            .add_header("Authorization", admin.clone())
            .await
            .json::<Value>();
        assert_eq!(b["status"], "never");
        assert!(b["last_sync"].is_null());

        let never = server
            .get("/api/v1/management/sync/users?status=never")
            .add_header("Authorization", admin.clone())
            .await
            .json::<Value>();
        assert_eq!(never.as_array().unwrap().len(), 1);
        let bad = server
            .get("/api/v1/management/sync/users?status=bogus")
            .add_header("Authorization", admin.clone())
            .await;
        assert_eq!(bad.status_code().as_u16(), 400);

        let status = server
            .get("/api/v1/management/sync/status")
            .add_header("Authorization", admin)
            .await
            .json::<Value>();
        assert_eq!(status["synced_last_24h"], 1);
    })
    .await;
}

#[tokio::test]
async fn trigger_without_seat_is_409_and_full_is_admin_only() {
    let _dir = isolate();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_world(&server, &ctx).await;
        let resp = server
            .post(&format!(
                "/api/v1/management/sync/users/{STUDENT_A}/trigger"
            ))
            .add_header("Authorization", mint(TEACHER_A, "teacher"))
            .await;
        assert_eq!(resp.status_code().as_u16(), 409);
        assert_eq!(resp.json::<Value>()["status"], "no_live_seat");

        let resp = server
            .post("/api/v1/management/sync/full")
            .add_header("Authorization", mint(TEACHER_A, "teacher"))
            .await;
        assert_eq!(resp.status_code().as_u16(), 403, "full sync is admin only");

        let resp = server
            .post("/api/v1/management/sync/full")
            .add_header("Authorization", mint(ADMIN, "admin"))
            .await;
        assert_eq!(resp.status_code().as_u16(), 409);
    })
    .await;
}
