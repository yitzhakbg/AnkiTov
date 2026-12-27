//! T-345 S2 — Google OAuth controller surface tests.
//!
//! These verify the "dark until configured" contract: with no
//! `GOOGLE_CLIENT_ID`/`GOOGLE_CLIENT_SECRET` in the environment, the
//! `/api/v1/auth/google/config` and `/api/v1/auth/google/start` endpoints
//! answer 404 and no state cookie or redirect is emitted. (`callback`
//! needs a full AppContext + DB; its unconfigured branch is the same
//! `from_env_or_none` gate, covered here via start/config.)
//!
//! Env-var tests here are process-global; they run with the vars unset
//! (the normal test environment) and never mutate them.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use backend::controllers::google_auth;

fn get_req(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header("host", "127.0.0.1:5150")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn config_404_when_unconfigured() {
    // Guard: the test environment must not leak Google credentials in.
    assert!(
        std::env::var("GOOGLE_CLIENT_ID").is_err() || std::env::var("GOOGLE_CLIENT_SECRET").is_err(),
        "GOOGLE_* env vars must be unset for this test"
    );
    let resp = google_auth::config().await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn start_404_when_unconfigured() {
    let resp = google_auth::start(get_req("/api/v1/auth/google/start")).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(resp.headers().get("location").is_none());
    assert!(resp.headers().get("set-cookie").is_none());
}