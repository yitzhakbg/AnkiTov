//! Google OAuth2 "Sign in with Google" controller (T-345, slices S2).
//!
//! ## Endpoints
//!
//! | Method | Path | Auth | Description |
//! |--------|------|------|-------------|
//! | GET | `/api/v1/auth/google/config` | No | `{enabled, default_role}` — frontend button gate |
//! | GET | `/api/v1/auth/google/start` | No | 302 to Google's consent page (PKCE S256) |
//! | GET | `/api/v1/auth/google/callback` | No | Code exchange → id_token verify → session |
//!
//! Every endpoint answers `404` when `GOOGLE_CLIENT_ID`/`GOOGLE_CLIENT_SECRET`
//! are unset (the feature is dark until the operator configures it).
//!
//! ## Account resolution (owner ruling 2026-12-27)
//!
//! 1. `users.google_sub` matches → sign in that row.
//! 2. Otherwise the verified Google email matches an existing account →
//!    link `google_sub` onto it and sign in.
//! 3. Otherwise create a new account with role `GOOGLE_OAUTH_DEFAULT_ROLE`
//!    (default `student`, clamped to `student|teacher|admin`), username from
//!    the email local part (de-duplicated), no password hash.
//!
//! `email_verified` must be true — an unverified Google email is refused
//! outright (no account creation, no linking).

use axum::http::{header, StatusCode};
use axum::{extract::State, routing::get};
use loco_rs::prelude::*;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};

use crate::controllers::auth::{client_ip, cookie_is_secure, rate_key_ip, rate_limited_response};
use crate::models::entities::user;
use crate::services::{auth, audit_logger, oauth_google, rate_limit};

/// Tag used for OpenAPI documentation grouping.
const TAG: &str = "Auth";

/// Callback attempts allowed per client IP inside the shared auth window.
/// Generous: one legitimate sign-in is one callback; this only stops spray.
const CALLBACK_IP_LIMIT: u32 = 30;
/// Start attempts allowed per client IP inside the shared auth window.
const START_IP_LIMIT: u32 = 60;
/// Sliding window shared with the auth controller's limiters.
const RATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `404` — the feature is not configured (absent env vars).
fn not_configured() -> axum::http::Response<axum::body::Body> {
    let body = serde_json::json!({ "error": "google sign-in is not configured" }).to_string();
    axum::http::Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| axum::http::Response::new(axum::body::Body::empty()))
}

/// JSON error response.
fn error_response(status: StatusCode, message: &str) -> axum::http::Response<axum::body::Body> {
    let body = serde_json::json!({ "error": message }).to_string();
    axum::http::Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| axum::http::Response::new(axum::body::Body::empty()))
}

/// `302` redirect with optional `Set-Cookie` headers, clearing the state
/// cookie where asked.
fn redirect_response(
    location: &str,
    cookies: Vec<String>,
) -> axum::http::Response<axum::body::Body> {
    let mut builder = axum::http::Response::builder().status(StatusCode::FOUND);
    for cookie in cookies {
        builder = builder.header(header::SET_COOKIE, cookie);
    }
    builder
        .header(header::LOCATION, location)
        .body(axum::body::Body::empty())
        .unwrap_or_else(|_| axum::http::Response::new(axum::body::Body::empty()))
}

/// Read one cookie value out of a `Cookie` header.
fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

/// The absolute callback URL for this deployment.
///
/// `ANKITOV_PUBLIC_URL` when set (production behind the reverse proxy), else
/// rebuilt from the request's `Host` + scheme — loopback hosts get plain
/// http (matching the `cookie_is_secure` rule), everything else https.
fn callback_url(req: &axum::extract::Request) -> String {
    if let Ok(base) = std::env::var("ANKITOV_PUBLIC_URL") {
        let base = base.trim().trim_end_matches('/');
        if !base.is_empty() {
            return format!("{base}/api/v1/auth/google/callback");
        }
    }
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1:5150")
        .to_string();
    let scheme = if auth::is_loopback_host(&host) {
        "http"
    } else {
        "https"
    };
    format!("{scheme}://{host}/api/v1/auth/google/callback")
}

/// A username candidate from the email local part, sanitised to the same
/// charset the class-login ids use (`[a-z0-9._-]`), de-duplicated against
/// the users table with a numeric suffix.
async fn unique_username(db: &sea_orm::DatabaseConnection, email: &str) -> String {
    let local: String = email
        .split('@')
        .next()
        .unwrap_or("user")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let local = if local.is_empty() {
        "user".to_string()
    } else {
        local
    };
    let mut candidate = local.clone();
    let mut suffix = 1u32;
    loop {
        let taken = user::Entity::find()
            .filter(user::Column::Username.eq(&candidate))
            .one(db)
            .await
            .unwrap_or(None);
        if taken.is_none() {
            return candidate;
        }
        candidate = format!("{local}{suffix}");
        suffix += 1;
        if suffix > 1000 {
            // Pathological collision: fall back to a random-ish tail.
            candidate = format!("{local}-{}", uuid::Uuid::new_v4().simple());
            return candidate;
        }
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /api/v1/auth/google/config` — frontend gate.
///
/// Returns `{"enabled": bool, "default_role": "..."}`; the dashboard shows
/// the "Sign in with Google" button only when `enabled` is true.
#[utoipa::path(
    get,
    path = "/auth/google/config",
    responses(
        (status = 200, description = "Feature flag for the Google sign-in button"),
        (status = 404, description = "Google sign-in is not configured")
    ),
    tag = TAG
)]
pub async fn config() -> axum::http::Response<axum::body::Body> {
    let Some(cfg) = oauth_google::GoogleOAuthConfig::from_env_or_none() else {
        return not_configured();
    };
    let body = serde_json::json!({
        "enabled": true,
        "default_role": cfg.default_role,
    })
    .to_string();
    axum::http::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| axum::http::Response::new(axum::body::Body::empty()))
}

/// `GET /api/v1/auth/google/start` — bounce the browser to Google.
///
/// Generates a fresh `(state, code_verifier, nonce)`, stores them in an
/// HMAC-signed HttpOnly cookie, and 302s to Google's authorize endpoint
/// with the S256 challenge.
#[utoipa::path(
    get,
    path = "/auth/google/start",
    responses(
        (status = 302, description = "Redirect to accounts.google.com"),
        (status = 404, description = "Google sign-in is not configured"),
        (status = 429, description = "Rate limited")
    ),
    tag = TAG
)]
pub async fn start(req: axum::extract::Request) -> axum::http::Response<axum::body::Body> {
    let Some(cfg) = oauth_google::GoogleOAuthConfig::from_env_or_none() else {
        return not_configured();
    };
    let ip = client_ip(&req);
    let ip_key = rate_key_ip("google_oauth_start", &ip);
    if let Some(retry_after) = rate_limit::peek(&ip_key, START_IP_LIMIT, RATE_WINDOW) {
        return rate_limited_response(retry_after);
    }
    rate_limit::record(&ip_key, START_IP_LIMIT, RATE_WINDOW);

    let (state, nonce) = oauth_google::generate_state_and_nonce();
    let verifier = oauth_google::generate_code_verifier();
    let challenge = oauth_google::code_challenge_s256(&verifier);
    let cookie_payload = oauth_google::sign_state_cookie(&cfg.client_secret, &state, &verifier, &nonce);
    let redirect_uri = callback_url(&req);
    let url = oauth_google::authorize_url(&cfg, &redirect_uri, &state, &nonce, &challenge);

    let secure = cookie_is_secure(req.headers());
    let cookie = format!(
        "{}={cookie_payload}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        oauth_google::STATE_COOKIE_NAME,
        oauth_google::STATE_COOKIE_MAX_AGE_SECS
    );
    let mut builder = axum::http::Response::builder().status(StatusCode::FOUND);
    if secure {
        builder = builder.header(header::SET_COOKIE, format!("{cookie}; Secure"));
    } else {
        builder = builder.header(header::SET_COOKIE, cookie);
    }
    builder
        .header(header::LOCATION, url)
        .body(axum::body::Body::empty())
        .unwrap_or_else(|_| axum::http::Response::new(axum::body::Body::empty()))
}

/// `GET /api/v1/auth/google/callback` — finish the sign-in.
///
/// Verifies the state cookie, exchanges the code, verifies the id_token
/// (RS256 via JWKS, nonce, expiry), resolves the account (sub → email link
/// → create with the configured default role), then mints the same JWT +
/// session cookie the password login uses and 302s to the dashboard.
#[utoipa::path(
    get,
    path = "/auth/google/callback",
    responses(
        (status = 302, description = "Signed in — session cookie set, redirect to dashboard"),
        (status = 400, description = "Missing/denied/unverified code or state"),
        (status = 404, description = "Google sign-in is not configured"),
        (status = 429, description = "Rate limited"),
        (status = 502, description = "Google token/JWKS endpoint failure")
    ),
    tag = TAG
)]
pub async fn callback(
    State(ctx): State<AppContext>,
    req: axum::extract::Request,
) -> axum::http::Response<axum::body::Body> {
    let Some(cfg) = oauth_google::GoogleOAuthConfig::from_env_or_none() else {
        return not_configured();
    };
    let db = &ctx.db;
    let ip = client_ip(&req);
    let secure = cookie_is_secure(req.headers());

    let ip_key = rate_key_ip("google_oauth_callback", &ip);
    if let Some(retry_after) = rate_limit::peek(&ip_key, CALLBACK_IP_LIMIT, RATE_WINDOW) {
        return rate_limited_response(retry_after);
    }
    rate_limit::record(&ip_key, CALLBACK_IP_LIMIT, RATE_WINDOW);

    // Parse query: code, state, error.
    let query: std::collections::HashMap<String, String> = req
        .uri()
        .query()
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_string(), percent_decode(v)))
        .collect();

    if let Some(err) = query.get("error") {
        tracing::info!("google oauth: user denied or error at Google: {err}");
        return redirect_response("/", vec![clear_state_cookie(secure)]);
    }
    let Some(code) = query.get("code") else {
        return error_response(StatusCode::BAD_REQUEST, "missing code");
    };
    let Some(state) = query.get("state") else {
        return error_response(StatusCode::BAD_REQUEST, "missing state");
    };

    // State cookie: HMAC-signed, carries state ‖ verifier ‖ nonce.
    let Some(cookie_val) = cookie_value(req.headers(), oauth_google::STATE_COOKIE_NAME) else {
        return error_response(StatusCode::BAD_REQUEST, "missing state cookie");
    };
    let Some((cookie_state, verifier, nonce)) =
        oauth_google::verify_state_cookie(&cfg.client_secret, &cookie_val)
    else {
        return error_response(StatusCode::BAD_REQUEST, "invalid state cookie");
    };
    if !secure_eq(&cookie_state, state) {
        return error_response(StatusCode::BAD_REQUEST, "state mismatch");
    }

    // Exchange the code for tokens.
    let redirect_uri = callback_url(&req);
    let client = reqwest::Client::new();
    let tokens = match oauth_google::exchange_code(&client, &cfg, code, &verifier, &redirect_uri)
        .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("google oauth: code exchange failed: {e}");
            return error_response(StatusCode::BAD_GATEWAY, "google token exchange failed");
        }
    };
    let Some(id_token) = tokens.id_token else {
        return error_response(StatusCode::BAD_GATEWAY, "google returned no id_token");
    };

    // Verify: kid → JWKS → RS256 + nonce + expiry.
    let header_seg = match oauth_google::jwt_header_segment(&id_token) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!("google oauth: id_token header unreadable: {e}");
            return error_response(StatusCode::BAD_REQUEST, "malformed id_token");
        }
    };
    let kid = header_seg.get("kid").and_then(|v| v.as_str()).unwrap_or("");
    let jwk = match oauth_google::fetch_jwks_key(&client, kid).await {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!("google oauth: JWKS fetch failed: {e}");
            return error_response(StatusCode::BAD_GATEWAY, "google JWKS fetch failed");
        }
    };
    let claims = match oauth_google::verify_id_token(&id_token, &jwk, &cfg.client_id, &nonce) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("google oauth: id_token verification failed: {e}");
            return error_response(StatusCode::BAD_REQUEST, "id_token verification failed");
        }
    };
    if !claims.email_verified {
        tracing::warn!(
            "google oauth: refusing unverified email (sub={})",
            claims.sub
        );
        return error_response(
            StatusCode::BAD_REQUEST,
            "google account email is not verified",
        );
    }

    // Account resolution.
    let email = claims.email.trim().to_ascii_lowercase();
    let now = chrono::Utc::now().timestamp();

    // 1. Existing Google identity.
    let mut row = match user::Entity::find()
        .filter(user::Column::GoogleSub.eq(&claims.sub))
        .one(db)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("google oauth: sub lookup failed: {e:?}");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };

    // 2. Link by verified email.
    if row.is_none() {
        if let Some(existing) = match user::Entity::find()
            .filter(user::Column::Email.eq(&email))
            .one(db)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("google oauth: email lookup failed: {e:?}");
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        } {
            let mut active = existing.into_active_model();
            active.google_sub = Set(Some(claims.sub.clone()));
            active.updated_at = Set(now);
            match active.update(db).await {
                Ok(updated) => row = Some(updated),
                Err(e) => {
                    // Most likely the unique index: another row already owns
                    // this sub (concurrent link). Refuse rather than guess.
                    tracing::error!("google oauth: email link failed: {e:?}");
                    return error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "could not link google account",
                    );
                }
            }
            audit_logger::log_event(
                db,
                "google_oauth_link",
                &serde_json::json!({ "user_id": row.as_ref().map(|r| r.id), "email": email }).to_string(),
                &row.as_ref().map(|r| r.id.to_string()).unwrap_or_default(),
                None,
            )
            .await;
        }
    }

    // 3. Create with the configured default role.
    let row = match row {
        Some(r) => r,
        None => {
            let username = unique_username(db, &email).await;
            let full_name = claims.name.clone().filter(|s| !s.trim().is_empty());
            let inserted = user::ActiveModel {
                username: Set(username),
                email: Set(email.clone()),
                full_name: Set(full_name),
                role: Set(cfg.default_role.clone()),
                subsection_id: Set(None),
                password_hash: Set(None),
                google_sub: Set(Some(claims.sub.clone())),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db)
            .await;
        let inserted = match inserted {
            Ok(u) => u,
            Err(e) => {
                tracing::error!("google oauth: user insert failed: {e:?}");
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        };
            audit_logger::log_event(
                db,
                "google_oauth_create",
                &serde_json::json!({
                    "user_id": inserted.id,
                    "email": email,
                    "role": cfg.default_role,
                })
                .to_string(),
                &inserted.id.to_string(),
                None,
            )
            .await;
            inserted
        }
    };

    if !row.is_active {
        return error_response(StatusCode::FORBIDDEN, "account is deactivated");
    }

    let token = match auth::encode_token(
        row.id,
        &row.role,
        &row.email,
        row.token_version,
        auth::SESSION_TTL_SECS,
    ) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("google oauth: token mint failed: {e:?}");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };

    audit_logger::log_event(
        db,
        "google_oauth_login",
        &serde_json::json!({ "user_id": row.id, "email": row.email }).to_string(),
        &row.id.to_string(),
        None,
    )
    .await;

    tracing::info!(user_id = row.id, "google oauth: sign-in complete");

    let cookies = vec![auth::session_cookie(&token, secure), clear_state_cookie(secure)];
    // The dashboard lives at the site root; the session cookie carries the
    // JWT for every same-origin API call from there.
    redirect_response("/", cookies)
}

/// Clear-cookie for the OAuth state cookie.
fn clear_state_cookie(secure: bool) -> String {
    let mut cookie = format!(
        "{}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0",
        oauth_google::STATE_COOKIE_NAME
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Constant-time-ish string equality for the state comparison (both sides
/// are server-generated hex/base64url; plain `==` would be fine, but the
/// state is a CSRF token so we avoid leaking length/timing).
fn secure_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Minimal percent-decoding for query values (Google only percent-encodes
/// reserved characters in `state`/`code`; `+` stays a literal space per
/// `application/x-www-form-urlencoded` query conventions).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            _ => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn routes() -> Routes {
    Routes::new()
        .add("/auth/google/config", get(config))
        .add("/auth/google/start", get(start))
        .add("/auth/google/callback", get(callback))
}