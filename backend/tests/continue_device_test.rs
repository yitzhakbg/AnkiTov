//! T-327 Task 3 — "Continue on your device": `/continue` + `/api/v1/me/sync*`.
//!
//! Plan: `specs/plans/2026-12-21-classic-deck-sync.md` (Task 3).
//! nextest runs each test in its own process, so `ANKITOV_SYNC_USER_FILE`
//! cannot leak between tests.

use backend::models::entities::{sync_account, user};
use backend::services::settings;
use loco_rs::testing;
use pbkdf2::password_hash::{PasswordHash, PasswordVerifier};
use pbkdf2::Pbkdf2;
use sea_orm::{EntityTrait, Set};
use serde_json::Value;

const STUDENT: i64 = 811;
const TEACHER: i64 = 812;

fn bearer(id: i64, role: &str) -> String {
    let t =
        backend::services::auth::encode_token(id, role, &format!("t327c-{id}@test.edu"), 0, 86400)
            .unwrap();
    format!("Bearer {t}")
}

async fn seed(ctx: &loco_rs::app::AppContext) {
    let now = chrono::Utc::now().timestamp();
    for (id, role) in [(STUDENT, "student"), (TEACHER, "teacher")] {
        user::Entity::insert(user::ActiveModel {
            id: Set(id),
            username: Set(format!("t327c-{id}")),
            email: Set(format!("t327c-{id}@test.edu")),
            full_name: Set(Some(format!("{role} {id}"))),
            role: Set(role.to_string()),
            kiosk_level: Set(0),
            token_version: Set(0),
            is_active: Set(true),
            subsection_id: Set(None),
            password_hash: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        })
        .exec(&ctx.db)
        .await
        .unwrap();
    }
}

fn users_file() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync-users.env");
    std::env::set_var("ANKITOV_SYNC_USER_FILE", &path);
    std::env::set_var("ANKITOV_SYNC_BASE", dir.path().join("base"));
    (dir, path)
}

async fn enable_sync(ctx: &loco_rs::app::AppContext) {
    settings::set(
        &ctx.db,
        settings::KEY_SYNC_URL,
        "https://sync.example.test/",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn me_sync_requires_session() {
    let _f = users_file();
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        assert_eq!(
            server.get("/api/v1/me/sync").await.status_code().as_u16(),
            401
        );
        assert_eq!(
            server
                .post("/api/v1/me/sync/password")
                .await
                .status_code()
                .as_u16(),
            401
        );
    })
    .await;
}

#[tokio::test]
async fn me_sync_is_for_students_only() {
    let _f = users_file();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed(&ctx).await;
        enable_sync(&ctx).await;
        let r = server
            .get("/api/v1/me/sync")
            .add_header("Authorization", bearer(TEACHER, "teacher"))
            .await;
        assert_eq!(r.status_code().as_u16(), 403);
        let r = server
            .post("/api/v1/me/sync/password")
            .add_header("Authorization", bearer(TEACHER, "teacher"))
            .await;
        assert_eq!(r.status_code().as_u16(), 403);
    })
    .await;
}

#[tokio::test]
async fn me_sync_disabled_without_sync_url() {
    let _f = users_file();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed(&ctx).await;
        let auth = bearer(STUDENT, "student");
        let body = server
            .get("/api/v1/me/sync")
            .add_header("Authorization", auth.clone())
            .await
            .json::<Value>();
        assert_eq!(body, serde_json::json!({ "enabled": false }));
        let r = server
            .post("/api/v1/me/sync/password")
            .add_header("Authorization", auth)
            .await;
        assert_eq!(r.status_code().as_u16(), 409);
        assert!(
            sync_account::Entity::find_by_id(STUDENT)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none(),
            "no account is minted while sync is off"
        );
    })
    .await;
}

#[tokio::test]
async fn me_sync_returns_url_and_username_not_password() {
    let _f = users_file();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed(&ctx).await;
        enable_sync(&ctx).await;
        let r = server
            .get("/api/v1/me/sync")
            .add_header("Authorization", bearer(STUDENT, "student"))
            .await;
        assert_eq!(r.status_code().as_u16(), 200);
        assert_eq!(r.header("cache-control"), "no-store");
        let body = r.json::<Value>();
        assert_eq!(body["enabled"], true);
        assert_eq!(body["sync_url"], "https://sync.example.test/");
        assert_eq!(body["username"], format!("s{STUDENT}"));
        assert_eq!(body["password_set"], false);
        assert!(body["last_sync"].is_null());
        assert!(
            body.get("password").is_none(),
            "GET never returns a password"
        );
        assert!(
            body.get("password_phc").is_none() && body.get("hkey").is_none(),
            "no hash material either"
        );
        // Lazily created for a student enrolled before T-327.
        assert!(sync_account::Entity::find_by_id(STUDENT)
            .one(&ctx.db)
            .await
            .unwrap()
            .is_some());
    })
    .await;
}

#[tokio::test]
async fn rotate_returns_password_once_and_no_store() {
    let (_d, path) = users_file();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed(&ctx).await;
        enable_sync(&ctx).await;
        let auth = bearer(STUDENT, "student");
        let before = server
            .get("/api/v1/me/sync")
            .add_header("Authorization", auth.clone())
            .await;
        assert_eq!(before.status_code().as_u16(), 200);
        let hkey_before = sync_account::Entity::find_by_id(STUDENT)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
            .hkey;

        let r = server
            .post("/api/v1/me/sync/password")
            .add_header("Authorization", auth.clone())
            .await;
        assert_eq!(r.status_code().as_u16(), 200);
        assert_eq!(r.header("cache-control"), "no-store");
        let body = r.json::<Value>();
        let password = body["password"].as_str().unwrap().to_string();
        assert_eq!(password.len(), 19);
        assert_eq!(body["username"], format!("s{STUDENT}"));

        let row = sync_account::Entity::find_by_id(STUDENT)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(row.hkey, hkey_before, "rotation changes the hkey");
        let phc = PasswordHash::new(&row.password_phc).unwrap();
        assert!(Pbkdf2.verify_password(password.as_bytes(), &phc).is_ok());
        let file = std::fs::read_to_string(&path).unwrap();
        assert!(
            file.contains(&row.password_phc),
            "users file carries the new hash"
        );
        assert!(!file.contains(&password));

        let after = server
            .get("/api/v1/me/sync")
            .add_header("Authorization", auth)
            .await
            .json::<Value>();
        assert_eq!(after["password_set"], true);
        assert!(!after.to_string().contains(&password), "never shown again");
    })
    .await;
}

#[tokio::test]
async fn continue_page_is_csp_clean_and_ankiweb_free() {
    let _f = users_file();
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        let page = server.get("/continue").await;
        assert_eq!(page.status_code().as_u16(), 200);
        let html = page.text();
        assert!(html.contains(r#"<script src="/continue/continue.js"></script>"#));
        assert_eq!(
            html.matches("<script").count(),
            1,
            "exactly one script tag, and it is external"
        );
        let lower = html.to_ascii_lowercase();
        for attr in [
            " onclick=",
            " onload=",
            " onsubmit=",
            " onerror=",
            " oninput=",
        ] {
            assert!(!lower.contains(attr), "inline handler {attr}");
        }
        assert!(html.contains(r#"<html lang="en" dir="ltr">"#));

        let js = server.get("/continue/continue.js").await;
        assert_eq!(js.status_code().as_u16(), 200);
        let js = js.text();
        assert!(
            !js.contains("innerHTML"),
            "copy is written with textContent only"
        );
        for text in [&lower, &js.to_ascii_lowercase()] {
            assert!(
                !text.contains("ankiweb"),
                "no AnkiWeb anywhere (T-327 rule)"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn continue_page_rtl_for_he() {
    let _f = users_file();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        settings::set(&ctx.db, settings::KEY_LOCALE, "he")
            .await
            .unwrap();
        let html = server.get("/continue").await.text();
        assert!(
            html.contains(r#"<html lang="he" dir="rtl">"#),
            "{}",
            &html[..200]
        );
    })
    .await;
}

#[tokio::test]
async fn rotate_is_rate_limited_per_student() {
    let _f = users_file();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed(&ctx).await;
        enable_sync(&ctx).await;
        let auth = bearer(STUDENT, "student");
        for i in 0..backend::controllers::continue_device::ROTATE_LIMIT {
            let r = server
                .post("/api/v1/me/sync/password")
                .add_header("Authorization", auth.clone())
                .await;
            assert_eq!(r.status_code().as_u16(), 200, "rotation {i}");
        }
        let r = server
            .post("/api/v1/me/sync/password")
            .add_header("Authorization", auth)
            .await;
        assert_eq!(
            r.status_code().as_u16(),
            429,
            "each rotation restarts the server"
        );
        assert!(r.maybe_header("retry-after").is_some());
        assert!(r.json::<Value>().get("password").is_none());
    })
    .await;
}
