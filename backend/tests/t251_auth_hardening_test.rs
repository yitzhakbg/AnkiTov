//! T-251 (SECURITY S5) — auth hardening integration tests.
//!
//! White-box, in-process (Harness 1): boots the Loco app against the
//! in-memory SQLite test DB (`config/test.yaml` → `sqlite::memory:` with
//! `auto_migrate`) and drives the real Axum router through
//! `loco_rs::testing` (axum-test).
//!
//! Unlike `harness_auth_test` — which hand-mints JWTs for ids that have no DB
//! row — every test here seeds a **real `users` row** with a real bcrypt
//! password and logs in through `POST /api/v1/auth/login`. That is the point
//! of S5: the middleware must resolve the user (and its role and
//! `token_version`) from the database, so a token for a nonexistent user must
//! not authenticate anything.
//!
//! Covered contract:
//!
//! 1. `management_without_token_is_401` — missing token on the management
//!    prefix is **401** (unauthenticated), not 403.
//! 2. `login_rate_limited_after_n_failures` — per-account sliding window:
//!    repeated bad passwords end in **429** with a `Retry-After` header.
//! 3. `logout_revokes_token` — `POST /auth/logout` bumps `token_version`, so
//!    the token that was just used is dead (**401** on reuse).
//! 4. `role_demotion_takes_effect_immediately` — the role is read from the DB
//!    on every request: demoting a teacher to student makes the *existing*
//!    token a **403** on management immediately.
//! 5. `bcrypt_does_not_block_runtime` — bcrypt runs on `spawn_blocking`: 16
//!    concurrent logins must not stall `/api/v1/health` (< 200 ms).
//! 6. `session_cookie_is_httponly_samesite_strict` — login sets an
//!    `ankitov_session` cookie with `HttpOnly`, `SameSite=Strict`, `Path=/`
//!    (and no `Secure` on plain-http localhost), while still returning the
//!    JSON token for non-browser callers.
//! 7. `cross_origin_cookie_post_rejected` — a cookie-authenticated
//!    state-changing request with a foreign `Origin` is **403**; the
//!    same-origin control succeeds.
//!
//! Run with: `cargo nextest run -p backend --test t251_auth_hardening_test`

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use loco_rs::testing;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use serde_json::{json, Value};

use backend::models::entities::user;

/// Shared plaintext for every seeded account in this file.
const PASSWORD: &str = "Correct-Horse-Battery-9";

// ── Helpers ────────────────────────────────────────────────────────────────

/// Insert a real `users` row. `password` is hashed with the production bcrypt
/// helper, so `POST /auth/login` exercises the real verify path.
///
/// `..Default::default()` is deliberate: it keeps the helper compiling across
/// the `token_version` migration landing in this same card (the new column has
/// a DB default of `0`).
async fn seed_user(
    ctx: &loco_rs::app::AppContext,
    id: i64,
    username: &str,
    role: &str,
    password: Option<&str>,
) -> i64 {
    let now = chrono::Utc::now().timestamp();
    let password_hash = password.map(|p| {
        backend::services::auth::hash_password(p).expect("seeding a user must be able to hash")
    });
    let u = user::ActiveModel {
        id: Set(id),
        username: Set(username.to_string()),
        email: Set(format!("{username}@test.edu")),
        full_name: Set(Some(format!("{username} Name"))),
        role: Set(role.to_string()),
        password_hash: Set(password_hash),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    user::Entity::insert(u)
        .exec(&ctx.db)
        .await
        .expect("inserting a seeded user must succeed");
    id
}

fn js(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("invalid JSON: {e}\nbody: {text:?}"))
}

/// Log in with an explicit identifier (email or username) and password.
async fn login(
    server: &axum_test::TestServer,
    identifier: &str,
    password: &str,
) -> axum_test::TestResponse {
    server
        .post("/api/v1/auth/login")
        .json(&json!({ "email": identifier, "password": password }))
        .await
}

/// Log in and return the bearer token from the JSON body.
async fn login_token(server: &axum_test::TestServer, identifier: &str) -> String {
    let resp = login(server, identifier, PASSWORD).await;
    assert_eq!(
        resp.status_code(),
        StatusCode::OK,
        "login for {identifier} must succeed, got {} (body: {})",
        resp.status_code(),
        resp.text()
    );
    js(&resp.text())
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("login response must carry a token: {}", resp.text()))
        .to_string()
}

// ── 1. Unauthenticated management is 401, not 403 ──────────────────────────

#[tokio::test]
async fn management_without_token_is_401() {
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        let resp = server.get("/api/v1/management/decks").await;
        assert_eq!(
            resp.status_code(),
            StatusCode::UNAUTHORIZED,
            "a request with no token is *unauthenticated* (401), got {} (body: {})",
            resp.status_code(),
            resp.text()
        );
    })
    .await;
}

// ── 2. Login rate limiting ─────────────────────────────────────────────────

#[tokio::test]
async fn login_rate_limited_after_n_failures() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        // A unique identifier per run keeps the per-account bucket isolated
        // from every other test in the process.
        let username = format!("rl-{}", uuid::Uuid::new_v4());
        seed_user(&ctx, 3101, &username, "student", Some(PASSWORD)).await;
        let email = format!("{username}@test.edu");

        let mut tripped_at: Option<usize> = None;
        for attempt in 0..12 {
            let resp = login(&server, &email, "definitely-not-the-password").await;
            match resp.status_code() {
                StatusCode::UNAUTHORIZED => {
                    assert!(
                        tripped_at.is_none(),
                        "attempt {attempt} returned 401 after the limiter had already tripped \
                         — the window must not let requests back through"
                    );
                }
                StatusCode::TOO_MANY_REQUESTS => {
                    let retry_after = resp.header("retry-after");
                    let secs: u64 = retry_after
                        .to_str()
                        .expect("Retry-After must be ASCII")
                        .parse()
                        .expect("Retry-After must be an integer number of seconds");
                    assert!(
                        (1..=60).contains(&secs),
                        "Retry-After must name the remaining seconds in the window, got {secs}"
                    );
                    tripped_at = Some(attempt);
                    break;
                }
                other => panic!(
                    "attempt {attempt}: unexpected status {other} (body: {})",
                    resp.text()
                ),
            }
        }

        let tripped_at = tripped_at.expect(
            "12 consecutive failed logins must trip the per-account rate limit (429); \
             the endpoint is currently unbounded",
        );
        // 10 failures per 60 s ⇒ the 11th attempt (index 10) must be the first
        // rejection. Allow a tighter window so a future policy change does not
        // silently make the limiter useless, but never fewer than 5 attempts.
        assert!(
            (5..=10).contains(&tripped_at),
            "the limiter tripped at attempt index {tripped_at}; expected between 5 and 10 \
             (policy: 10 failures / 60 s, so index 10)"
        );
    })
    .await;
}

// ── 3. Logout revokes the token ────────────────────────────────────────────

#[tokio::test]
async fn logout_revokes_token() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, 3201, "logout-teacher", "teacher", Some(PASSWORD)).await;
        let token = login_token(&server, "logout-teacher@test.edu").await;

        let before = server
            .get("/api/v1/management/decks")
            .add_header("Authorization", format!("Bearer {token}"))
            .await;
        assert_eq!(
            before.status_code(),
            StatusCode::OK,
            "a fresh teacher token must read management/decks, got {} (body: {})",
            before.status_code(),
            before.text()
        );

        let out = server
            .post("/api/v1/auth/logout")
            .add_header("Authorization", format!("Bearer {token}"))
            .await;
        assert_eq!(
            out.status_code(),
            StatusCode::OK,
            "logout must acknowledge, got {} (body: {})",
            out.status_code(),
            out.text()
        );

        let after = server
            .get("/api/v1/management/decks")
            .add_header("Authorization", format!("Bearer {token}"))
            .await;
        assert_eq!(
            after.status_code(),
            StatusCode::UNAUTHORIZED,
            "the token used to log out must be revoked by the server (token_version bump), \
             got {} (body: {})",
            after.status_code(),
            after.text()
        );
    })
    .await;
}

// ── 4. Role comes from the DB, not the token ───────────────────────────────

#[tokio::test]
async fn role_demotion_takes_effect_immediately() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, 3301, "demote-me", "teacher", Some(PASSWORD)).await;
        let token = login_token(&server, "demote-me@test.edu").await;

        let before = server
            .get("/api/v1/management/decks")
            .add_header("Authorization", format!("Bearer {token}"))
            .await;
        assert_eq!(
            before.status_code(),
            StatusCode::OK,
            "teacher must read management/decks, got {} (body: {})",
            before.status_code(),
            before.text()
        );

        // Demote straight in the DB — there is no role-change HTTP endpoint
        // yet, so this is the only way to express the demotion.
        let row = user::Entity::find_by_id(3301i64)
            .one(&ctx.db)
            .await
            .expect("lookup must succeed")
            .expect("seeded user must exist");
        let mut active: user::ActiveModel = row.into();
        active.role = Set("student".to_string());
        active
            .update(&ctx.db)
            .await
            .expect("demoting the seeded user must succeed");

        let after = server
            .get("/api/v1/management/decks")
            .add_header("Authorization", format!("Bearer {token}"))
            .await;
        assert_eq!(
            after.status_code(),
            StatusCode::FORBIDDEN,
            "after demotion the *same* token must be forbidden (the role is loaded from the \
             DB per request, not trusted from the JWT), got {} (body: {})",
            after.status_code(),
            after.text()
        );
    })
    .await;
}

// ── 5. bcrypt must not block the async runtime ─────────────────────────────

#[tokio::test]
async fn bcrypt_does_not_block_runtime() {
    // `#[tokio::test]` is a *current-thread* runtime: any handler that runs
    // bcrypt inline stalls every other task (including the axum-test listener
    // and `/health`). That is exactly the property under test.
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, 3401, "bcrypt-load", "student", Some(PASSWORD)).await;
        let server = Arc::new(server);

        // axum-test's request future is not `Send`, so these cannot go through
        // `tokio::spawn`; a `LocalSet` + `spawn_local` gives the same
        // concurrency on the current-thread runtime.
        let local = tokio::task::LocalSet::new();
        let (login_results, elapsed, health_status, health_body) = local
            .run_until(async move {
                let mut logins = Vec::new();
                for _ in 0..16 {
                    let s = Arc::clone(&server);
                    logins.push(tokio::task::spawn_local(async move {
                        s.post("/api/v1/auth/login")
                            .json(&json!({
                                "email": "bcrypt-load@test.edu",
                                "password": PASSWORD,
                            }))
                            .await
                    }));
                }

                // Give the login handlers a moment to reach the password check.
                tokio::time::sleep(Duration::from_millis(100)).await;

                let started = Instant::now();
                let health = server.get("/api/v1/health").await;
                let elapsed = started.elapsed();

                // Join inside the LocalSet: the tasks only make progress while
                // it is being driven.
                let mut results = Vec::with_capacity(logins.len());
                for (i, handle) in logins.into_iter().enumerate() {
                    let resp = handle
                        .await
                        .unwrap_or_else(|e| panic!("login task {i} panicked: {e}"));
                    results.push((resp.status_code(), resp.text()));
                }

                (results, elapsed, health.status_code(), health.text())
            })
            .await;

        assert_eq!(
            health_status,
            StatusCode::OK,
            "/health must answer while 16 logins are in flight, got {health_status} (body: {health_body})"
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "/health took {elapsed:?} while 16 logins were hashing — bcrypt is running on the \
             async runtime; it must be wrapped in tokio::task::spawn_blocking"
        );

        for (i, (status, body)) in login_results.into_iter().enumerate() {
            assert_eq!(
                status,
                StatusCode::OK,
                "concurrent login {i} must succeed, got {status} (body: {body})"
            );
        }
    })
    .await;
}

// ── 6. The session cookie contract ─────────────────────────────────────────

#[tokio::test]
async fn session_cookie_is_httponly_samesite_strict() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, 3501, "cookie-teacher", "teacher", Some(PASSWORD)).await;

        let resp = login(&server, "cookie-teacher@test.edu", PASSWORD).await;
        assert_eq!(
            resp.status_code(),
            StatusCode::OK,
            "login must succeed, got {} (body: {})",
            resp.status_code(),
            resp.text()
        );

        let set_cookie = resp
            .header("set-cookie")
            .to_str()
            .expect("Set-Cookie must be ASCII")
            .to_string();
        let lower = set_cookie.to_ascii_lowercase();

        assert!(
            lower.starts_with("ankitov_session="),
            "the session cookie must be named `ankitov_session`, got: {set_cookie}"
        );
        assert!(
            lower.contains("httponly"),
            "the session cookie must be HttpOnly (unreadable from JS), got: {set_cookie}"
        );
        assert!(
            lower.contains("samesite=strict"),
            "the session cookie must be SameSite=Strict (CSRF baseline), got: {set_cookie}"
        );
        assert!(
            lower.contains("path=/"),
            "the session cookie must be scoped to Path=/, got: {set_cookie}"
        );
        assert!(
            !lower.contains("secure"),
            "over plain-http 127.0.0.1 dev the cookie must NOT carry Secure (it would be \
             dropped), got: {set_cookie}"
        );

        // The JSON token must survive for non-browser callers (harness2,
        // session-driver, seat launcher, packaging smoke tests).
        let body = js(&resp.text());
        let token = body
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            !token.is_empty(),
            "login must keep returning a Bearer token for non-browser callers: {body}"
        );
    })
    .await;
}

// ── 7. Cross-origin cookie POSTs are rejected (CSRF) ───────────────────────

#[tokio::test]
async fn cross_origin_cookie_post_rejected() {
    let config = loco_rs::testing::request::RequestConfigBuilder::new()
        .save_cookies(true)
        .build();

    testing::request::request_with_config::<backend::App, _, _>(config, |server, ctx| async move {
        seed_user(&ctx, 3601, "csrf-admin", "admin", Some(PASSWORD)).await;

        // Browser-style login: the cookie lands in the jar.
        let resp = login(&server, "csrf-admin@test.edu", PASSWORD).await;
        assert_eq!(resp.status_code(), StatusCode::OK, "login must succeed");

        // Attacker page: the cookie rides along, the Origin does not match.
        let evil = server
            .post("/api/v1/management/classes")
            .add_header("Origin", "https://evil.example")
            .json(&json!({ "name": "CSRF attempt" }))
            .await;
        assert_eq!(
            evil.status_code(),
            StatusCode::FORBIDDEN,
            "a cookie-authenticated POST from a foreign Origin must be rejected with 403, \
             got {} (body: {})",
            evil.status_code(),
            evil.text()
        );

        // Control: the real dashboard on the same host (hostname-only match, so
        // the test does not have to know the ephemeral port).
        let same_origin = server
            .post("/api/v1/management/classes")
            .add_header("Origin", "http://127.0.0.1")
            .json(&json!({ "name": "Same-origin class" }))
            .await;
        assert!(
            same_origin.status_code().is_success(),
            "a same-origin cookie POST must succeed (proves the cookie authenticates the \
             request at all), got {} (body: {})",
            same_origin.status_code(),
            same_origin.text()
        );
    })
    .await;
}
