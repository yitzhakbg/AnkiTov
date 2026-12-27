//! T-327 Task 3 — "Continue on your device": `/continue` + `/api/v1/me/sync*`.
//!
//! Plan: `specs/plans/2026-12-21-classic-deck-sync.md` (Task 3).
//! nextest runs each test in its own process, so `ANKITOV_SYNC_USER_FILE` /
//! `ANKITOV_SYNC_ENC_KEY_FILE` cannot leak between tests.

use serial_test::serial;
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
}

/// Points the sync env at a fresh temp dir and resets the student's rotate
/// limiter. Both are PROCESS-global, so every test in this file is
/// `#[serial]`: in parallel, one test's env swap made another write its
/// users file into a dropped temp dir (500 / NotFound), and serially the
/// shared limiter leaked rotations from test to test (429).
fn users_file() -> (tempfile::TempDir, std::path::PathBuf) {
    backend::services::rate_limit::clear(&format!("me-sync-rotate:{STUDENT}"));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync-users.env");
    std::env::set_var("ANKITOV_SYNC_USER_FILE", &path);
    std::env::set_var("ANKITOV_SYNC_BASE", dir.path().join("base"));
    std::env::remove_var("ANKITOV_SYNC_ENC_KEY");
    std::env::set_var(
        "ANKITOV_SYNC_ENC_KEY_FILE",
        dir.path().join("password-enc.key"),
    );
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
#[serial]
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
        assert_eq!(
            server
                .get("/api/v1/me/sync/password")
                .await
                .status_code()
                .as_u16(),
            401
        );
    })
    .await;
}

#[tokio::test]
#[serial]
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
        let r = server
            .get("/api/v1/me/sync/password")
            .add_header("Authorization", bearer(TEACHER, "teacher"))
            .await;
        assert_eq!(r.status_code().as_u16(), 403);
    })
    .await;
}

#[tokio::test]
#[serial]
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
            .add_header("Authorization", auth.clone())
            .await;
        assert_eq!(r.status_code().as_u16(), 409);
        let r = server
            .get("/api/v1/me/sync/password")
            .add_header("Authorization", auth)
            .await;
        assert_eq!(r.status_code().as_u16(), 409);
        assert_eq!(r.json::<Value>()["status"], "sync_not_configured");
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
#[serial]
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
#[serial]
async fn rotate_returns_password_and_reveal_returns_the_same_one() {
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
        assert_eq!(password.len(), 19, "xxxx-xxxx-xxxx-xxxx");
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
        // Re-viewable: encrypted at rest, bound to the student, never plaintext.
        let enc = row
            .password_enc
            .as_deref()
            .expect("rotation stores the encrypted password");
        assert!(enc.starts_with("v1:"));
        assert!(!enc.contains(&password));
        assert_eq!(
            backend::services::sync_user::decrypt_password(STUDENT, enc).unwrap(),
            password
        );

        let after = server
            .get("/api/v1/me/sync")
            .add_header("Authorization", auth.clone())
            .await
            .json::<Value>();
        assert_eq!(after["password_set"], true);
        assert!(
            !after.to_string().contains(&password),
            "the status endpoint never carries the password"
        );

        // GET /me/sync/password shows the same password again, twice, no-store.
        for i in 0..2 {
            let r = server
                .get("/api/v1/me/sync/password")
                .add_header("Authorization", auth.clone())
                .await;
            assert_eq!(r.status_code().as_u16(), 200, "reveal {i}");
            assert_eq!(r.header("cache-control"), "no-store");
            let b = r.json::<Value>();
            assert_eq!(b["password"], password.as_str());
            assert_eq!(b["username"], format!("s{STUDENT}"));
            assert_eq!(b["sync_url"], "https://sync.example.test/");
        }
        // Revealing does not rotate: hkey and users file are untouched.
        let row_after = sync_account::Entity::find_by_id(STUDENT)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_after.hkey, row.hkey);
        assert_eq!(row_after.password_phc, row.password_phc);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), file);
    })
    .await;
}

#[tokio::test]
#[serial]
async fn reveal_before_any_password_is_conflict() {
    let _f = users_file();
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed(&ctx).await;
        enable_sync(&ctx).await;
        let auth = bearer(STUDENT, "student");
        // First visit lazily creates the account; its initial hash is for a
        // password nobody has seen, so nothing is revealable yet.
        let r = server
            .get("/api/v1/me/sync")
            .add_header("Authorization", auth.clone())
            .await;
        assert_eq!(r.json::<Value>()["password_set"], false);
        let r = server
            .get("/api/v1/me/sync/password")
            .add_header("Authorization", auth.clone())
            .await;
        assert_eq!(r.status_code().as_u16(), 409);
        assert_eq!(r.header("cache-control"), "no-store");
        let body = r.json::<Value>();
        assert_eq!(body["status"], "no_password");
        assert!(body.get("password").is_none());
        let row = sync_account::Entity::find_by_id(STUDENT)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert!(row.password_enc.is_none());
        // Making a password on /continue makes it revealable.
        let r = server
            .post("/api/v1/me/sync/password")
            .add_header("Authorization", auth.clone())
            .await;
        assert_eq!(r.status_code().as_u16(), 200);
        let r = server
            .get("/api/v1/me/sync/password")
            .add_header("Authorization", auth)
            .await;
        assert_eq!(r.status_code().as_u16(), 200);
    })
    .await;
}

#[tokio::test]
#[serial]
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
        // T-327 rule: never send a student to AnkiWeb (no URL, no add-on
        // code, no "AnkiWeb account"). The ONE exception (owner trial
        // 2026-12-22) is quoting the clients' own mislabelled UI against a
        // custom server: AnkiDroid's "Log in to AnkiWeb" login and its
        // "AnkiWeb" first-sync option, and Anki desktop 26.9.2's
        // "Download from AnkiWeb?" / "Upload to AnkiWeb" prompts. Only these
        // exact quoted labels may appear, and they must be present.
        const LABELS: [&str; 5] = [
            "“Log in to AnkiWeb”",
            "“Download from AnkiWeb?”",
            "“Download from AnkiWeb”",
            "“Upload to AnkiWeb”",
            "“AnkiWeb”",
        ];
        let js_lower = js.to_ascii_lowercase();
        assert!(!js_lower.contains("ankiweb.net"), "no AnkiWeb URL");
        for label in LABELS {
            assert!(js.contains(label), "steps warn about the {label} label");
        }
        let stripped = LABELS
            .iter()
            .fold(js.clone(), |acc, l| acc.replace(l, ""))
            .to_ascii_lowercase();
        for text in [&lower, &stripped] {
            assert!(
                !text.contains("ankiweb"),
                "AnkiWeb only as a quoted AnkiDroid label (T-327 rule)"
            );
        }
    })
    .await;
}

#[tokio::test]
#[serial]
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
#[serial]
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
