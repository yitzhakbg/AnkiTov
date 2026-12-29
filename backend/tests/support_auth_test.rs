//! T-346 Slice 1 — support chat auth gate + session probe.
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md` (Slice 1).
//!
//! Contract under test:
//! - `/api/v1/support/*` is session-gated for ANY active role (student,
//!   teacher, admin) — anonymous / invalid / expired / revoked / inactive
//!   callers get 401.
//! - Support paths are NOT management paths: a student is allowed on
//!   `/support/session` while still 403 on `/management/*`.
//! - Cookie-authenticated state-changing support requests inherit the
//!   existing same-origin CSRF check; bearer requests are exempt.
//! - `GET /support/session` is dark by default: `{"enabled":false}` when
//!   `ANKITOV_SUPPORT_LLM` is unset/blank; `{"enabled":true,"user":{...}}`
//!   when a lane is configured. Chat/escalate stubs answer 503 while dark.
//!
//! Every test is `#[serial]` because `ANKITOV_SUPPORT_LLM` is process-global.
//! nextest runs each test in its own process; `cargo test` threads them.

use axum::http::StatusCode;
use backend::models::entities::user;
use loco_rs::testing;
use sea_orm::{EntityTrait, Set};
use serde_json::{json, Value};
use serial_test::serial;

const LLM_ENV: &str = "ANKITOV_SUPPORT_LLM";

// ── Helpers ────────────────────────────────────────────────────────────────

fn set_llm(value: Option<&str>) {
    match value {
        Some(v) => std::env::set_var(LLM_ENV, v),
        None => std::env::remove_var(LLM_ENV),
    }
}

async fn seed_user(
    ctx: &loco_rs::app::AppContext,
    id: i64,
    role: &str,
    token_version: i64,
    is_active: bool,
) -> String {
    let now = chrono::Utc::now().timestamp();
    let email = format!("t346-{id}@test.edu");
    user::Entity::insert(user::ActiveModel {
        id: Set(id),
        username: Set(format!("t346-{id}")),
        email: Set(email.clone()),
        full_name: Set(Some(format!("{role} {id}"))),
        role: Set(role.to_string()),
        kiosk_level: Set(0),
        token_version: Set(token_version),
        is_active: Set(is_active),
        google_sub: Set(None),
        subsection_id: Set(None),
        password_hash: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    })
    .exec(&ctx.db)
    .await
    .unwrap();
    email
}

fn bearer_for(id: i64, role: &str, email: &str, tv: i64) -> String {
    let t = backend::services::auth::encode_token(id, role, email, tv, 86_400).unwrap();
    format!("Bearer {t}")
}

fn session_cookie_for(id: i64, role: &str, email: &str, tv: i64) -> String {
    let t = backend::services::auth::encode_token(id, role, email, tv, 86_400).unwrap();
    format!("{}={}", backend::services::auth::SESSION_COOKIE, t)
}

// ── 1. Anonymous callers are rejected on every support route ───────────────

#[tokio::test]
#[serial]
async fn anonymous_is_401_on_all_support_routes() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        let session = server.get("/api/v1/support/session").await;
        assert_eq!(
            session.status_code(),
            StatusCode::UNAUTHORIZED,
            "GET /support/session must 401 anonymous (body: {})",
            session.text()
        );

        let chat = server
            .post("/api/v1/support/chat")
            .json(&json!({ "message": "hi" }))
            .await;
        assert_eq!(
            chat.status_code(),
            StatusCode::UNAUTHORIZED,
            "POST /support/chat must 401 anonymous (body: {})",
            chat.text()
        );

        let escalate = server
            .post("/api/v1/support/escalate")
            .json(&json!({}))
            .await;
        assert_eq!(
            escalate.status_code(),
            StatusCode::UNAUTHORIZED,
            "POST /support/escalate must 401 anonymous (body: {})",
            escalate.text()
        );
    })
    .await;
}

// ── 2. Garbage / unknown-user tokens are rejected ──────────────────────────

#[tokio::test]
#[serial]
async fn invalid_or_unknown_user_token_is_401() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        // Token signed for a user that has no DB row.
        let ghost = bearer_for(9_901, "student", "ghost@test.edu", 0);
        let r = server
            .get("/api/v1/support/session")
            .add_header("Authorization", ghost)
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::UNAUTHORIZED,
            "token for a nonexistent user must 401 (body: {})",
            r.text()
        );

        // Garbage bearer.
        let r = server
            .get("/api/v1/support/session")
            .add_header("Authorization", "Bearer not-a-jwt")
            .await;
        assert_eq!(r.status_code(), StatusCode::UNAUTHORIZED);

        // Sanity: a real seeded user with the same helper succeeds, so the
        // 401s above are about the token, not a broken header.
        let email = seed_user(&ctx, 9_902, "student", 0, true).await;
        let r = server
            .get("/api/v1/support/session")
            .add_header("Authorization", bearer_for(9_902, "student", &email, 0))
            .await;
        assert_eq!(r.status_code(), StatusCode::OK, "body: {}", r.text());
    })
    .await;
}

// ── 3. Expired token is rejected ───────────────────────────────────────────

#[tokio::test]
#[serial]
async fn expired_token_is_401() {
    // A manually minted expired token only verifies against the dev secret.
    if !backend::services::auth::is_default_secret() {
        return;
    }
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 9_903, "student", 0, true).await;
        let now = chrono::Utc::now().timestamp();
        // Validation::default() allows 60s of leeway — expire well past it.
        let claims = backend::services::auth::Claims {
            sub: 9_903,
            role: "student".to_string(),
            email: email.clone(),
            exp: (now - 3_600) as usize,
            iat: (now - 7_200) as usize,
            tv: 0,
        };
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(
                backend::services::auth::DEV_SECRET.as_bytes(),
            ),
        )
        .unwrap();
        let r = server
            .get("/api/v1/support/session")
            .add_header("Authorization", format!("Bearer {token}"))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::UNAUTHORIZED,
            "an expired token must 401 (body: {})",
            r.text()
        );
    })
    .await;
}

// ── 4. token_version mismatch (logged-out / revoked token) is rejected ─────

#[tokio::test]
#[serial]
async fn token_version_mismatch_is_401() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        // DB row is at token_version 3; the token was minted at 0.
        let email = seed_user(&ctx, 9_904, "teacher", 3, true).await;
        let stale = bearer_for(9_904, "teacher", &email, 0);
        let r = server
            .get("/api/v1/support/session")
            .add_header("Authorization", stale)
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::UNAUTHORIZED,
            "a token whose tv differs from the DB row must 401 (body: {})",
            r.text()
        );

        // Current tv works.
        let fresh = bearer_for(9_904, "teacher", &email, 3);
        let r = server
            .get("/api/v1/support/session")
            .add_header("Authorization", fresh)
            .await;
        assert_eq!(r.status_code(), StatusCode::OK, "body: {}", r.text());
    })
    .await;
}

// ── 5. Inactive user is rejected even with a valid token ───────────────────

#[tokio::test]
#[serial]
async fn inactive_user_is_401() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 9_905, "student", 0, false).await;
        let r = server
            .get("/api/v1/support/session")
            .add_header("Authorization", bearer_for(9_905, "student", &email, 0))
            .await;
        assert_eq!(
            r.status_code(),
            StatusCode::UNAUTHORIZED,
            "an inactive user must 401 (body: {})",
            r.text()
        );
    })
    .await;
}

// ── 6. Dark by default: no LLM lane → enabled:false, chat/escalate 503 ─────

#[tokio::test]
#[serial]
async fn disabled_by_default_when_llm_unset() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 9_906, "student", 0, true).await;
        let auth = bearer_for(9_906, "student", &email, 0);

        for unset in [None, Some("   ")] {
            set_llm(unset);
            let r = server
                .get("/api/v1/support/session")
                .add_header("Authorization", auth.clone())
                .await;
            assert_eq!(r.status_code(), StatusCode::OK);
            assert_eq!(
                r.header("cache-control"),
                "no-store",
                "session probe must be uncacheable"
            );
            assert_eq!(r.json::<Value>(), json!({ "enabled": false }));
        }

        let chat = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", auth.clone())
            .json(&json!({ "message": "hi" }))
            .await;
        assert_eq!(chat.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(chat.json::<Value>(), json!({ "error": "support_disabled" }));

        let esc = server
            .post("/api/v1/support/escalate")
            .add_header("Authorization", auth)
            .json(&json!({ "conversation_id": "t346-dark-probe" }))
            .await;
        assert_eq!(esc.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(esc.json::<Value>(), json!({ "error": "support_disabled" }));
    })
    .await;
}

// ── 7. Enabled with the test lane: probe returns the user identity ─────────

#[tokio::test]
#[serial]
async fn enabled_with_test_lane_returns_user() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 9_907, "student", 0, true).await;
        let r = server
            .get("/api/v1/support/session")
            .add_header("Authorization", bearer_for(9_907, "student", &email, 0))
            .await;
        assert_eq!(r.status_code(), StatusCode::OK);
        assert_eq!(r.header("cache-control"), "no-store");
        assert_eq!(
            r.json::<Value>(),
            json!({
                "enabled": true,
                "user": { "id": 9_907, "email": email, "role": "student" }
            })
        );
    })
    .await;
}

// ── 8. Every active role may use the support surface ───────────────────────

#[tokio::test]
#[serial]
async fn all_active_roles_allowed_on_support_session() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        for (i, role) in ["student", "teacher", "admin"].iter().enumerate() {
            let id = 9_910 + i as i64;
            let email = seed_user(&ctx, id, role, 0, true).await;
            let r = server
                .get("/api/v1/support/session")
                .add_header("Authorization", bearer_for(id, role, &email, 0))
                .await;
            assert_eq!(
                r.status_code(),
                StatusCode::OK,
                "role {role} must be allowed on /support/session (body: {})",
                r.text()
            );
            let body = r.json::<Value>();
            assert_eq!(body["enabled"], json!(true));
            assert_eq!(body["user"]["role"], json!(role));
        }
    })
    .await;
}

// ── 9. Cookie session authenticates the support surface ────────────────────

#[tokio::test]
#[serial]
async fn cookie_session_authenticates_support_session() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 9_920, "teacher", 0, true).await;
        let r = server
            .get("/api/v1/support/session")
            .add_header("Cookie", session_cookie_for(9_920, "teacher", &email, 0))
            .await;
        assert_eq!(r.status_code(), StatusCode::OK, "body: {}", r.text());
        assert_eq!(
            r.json::<Value>(),
            json!({
                "enabled": true,
                "user": { "id": 9_920, "email": email, "role": "teacher" }
            })
        );

        // A garbage cookie is not a session.
        let bad = server
            .get("/api/v1/support/session")
            .add_header("Cookie", "ankitov_session=not-a-jwt")
            .await;
        assert_eq!(bad.status_code(), StatusCode::UNAUTHORIZED);
    })
    .await;
}

// ── 10. CSRF: cookie POSTs are same-origin only; bearer POSTs are exempt ──

#[tokio::test]
#[serial]
async fn support_cookie_post_cross_origin_403_same_origin_and_bearer_pass() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let email = seed_user(&ctx, 9_930, "student", 0, true).await;
        let cookie = session_cookie_for(9_930, "student", &email, 0);

        // Foreign Origin + cookie → 403 before the handler runs.
        let evil = server
            .post("/api/v1/support/chat")
            .add_header("Cookie", cookie.clone())
            .add_header("Origin", "https://evil.example")
            .json(&json!({ "message": "hi" }))
            .await;
        assert_eq!(
            evil.status_code(),
            StatusCode::FORBIDDEN,
            "cross-origin cookie POST must 403 (body: {})",
            evil.text()
        );

        // Same-origin control: passes CSRF and streams from the enabled lane.
        let same = server
            .post("/api/v1/support/chat")
            .add_header("Cookie", cookie)
            .add_header("Origin", "http://127.0.0.1")
            .json(&json!({ "message": "hi" }))
            .await;
        assert_eq!(
            same.status_code(),
            StatusCode::OK,
            "same-origin cookie POST must stream from the test lane (body: {})",
            same.text()
        );
        assert_eq!(
            same.header("content-type").to_str().unwrap_or_default(),
            "text/event-stream",
            "chat response must be an SSE stream"
        );

        // Bearer auth is CSRF-exempt even with a foreign Origin.
        let bearer = server
            .post("/api/v1/support/chat")
            .add_header("Authorization", bearer_for(9_930, "student", &email, 0))
            .add_header("Origin", "https://evil.example")
            .json(&json!({ "message": "hi" }))
            .await;
        assert_eq!(
            bearer.status_code(),
            StatusCode::OK,
            "bearer POST must not be CSRF-blocked (body: {})",
            bearer.text()
        );
    })
    .await;
}

// ── 11. Support is a session surface, not a management one ─────────────────

#[tokio::test]
#[serial]
async fn student_allowed_on_support_but_forbidden_on_management() {
    set_llm(Some("test"));
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        let s_email = seed_user(&ctx, 9_940, "student", 0, true).await;
        let s_auth = bearer_for(9_940, "student", &s_email, 0);

        let support = server
            .get("/api/v1/support/session")
            .add_header("Authorization", s_auth.clone())
            .await;
        assert_eq!(
            support.status_code(),
            StatusCode::OK,
            "a student must be allowed on /support/session (body: {})",
            support.text()
        );

        let mgmt = server
            .get("/api/v1/management/decks")
            .add_header("Authorization", s_auth)
            .await;
        assert_eq!(
            mgmt.status_code(),
            StatusCode::FORBIDDEN,
            "a student must still be 403 on /management/* (body: {})",
            mgmt.text()
        );

        // And the management surface still requires a session at all.
        let anon = server.get("/api/v1/management/decks").await;
        assert_eq!(anon.status_code(), StatusCode::UNAUTHORIZED);
    })
    .await;
}
