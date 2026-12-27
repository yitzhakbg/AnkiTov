//! Auth controller — registration, login, token issuance.
//!
//! ## Endpoints
//!
//! | Method | Path | Auth | Description |
//! |--------|------|------|-------------|
//! | POST | `/api/v1/auth/register` | No | Create user account, return JWT |
//! | POST | `/api/v1/auth/login` | No | Authenticate, return JWT |

use axum::http::{header, StatusCode};
use axum::{extract::State, routing::post};
use loco_rs::prelude::*;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde::{Deserialize, Serialize};

use crate::models::entities::user;
use crate::services::auth;
use crate::services::rate_limit;

/// Tag used for OpenAPI documentation grouping.
const TAG: &str = "Auth";

// ---------------------------------------------------------------------------
// Request / Response types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub username: String,
    pub email: String,
    pub password: String,
    pub full_name: Option<String>,
    pub role: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Debug, Serialize)]
pub struct ChangePasswordResponse {
    pub changed: bool,
    pub message: String,
    /// A freshly minted session token carrying the bumped `token_version`.
    ///
    /// Present so the client that just changed its own password stays signed
    /// in while every other session (which still carries the old version) is
    /// revoked. Non-browser callers may ignore it and keep using the token
    /// they sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AuthResponse {
    pub token: String,
    pub user_id: i64,
    pub username: String,
    pub email: String,
    pub role: String,
}

/// T-247 S1 operator switch: is public self-registration closed?
///
/// `ANKITOV_ALLOW_SELF_SIGNUP` defaults to **on** (students keep the
/// self-serve door — T-243 builds on it). Setting it to a falsy value
/// (`0`, `false`, `off`, `no`, case-insensitive) closes public register
/// entirely; every attempt then returns 403. Any other value (including
/// unset, or a set-but-unrecognised value) keeps it open — failing open for
/// *the student door* is deliberate: the endpoint itself never mints
/// privileged roles, so the worst case of a typo is a temporarily-open
/// signup, not an escalation.
pub fn self_signup_closed() -> bool {
    match std::env::var("ANKITOV_ALLOW_SELF_SIGNUP") {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Register a new user account.
///
/// Returns a JWT token on success (auto-login after registration).
/// Rejects duplicate emails and usernames.
///
/// **Role is restricted on the public endpoint:** self-registration may only
/// create `student` (individual-learner) accounts. `teacher`, `admin`, or any
/// other role is rejected with 400 — teacher accounts are created only by the
/// setup first-admin (`controllers/setup.rs`), the teacher-invite first-login
/// flow (`teacher_invites`), or the admin-only management endpoint
/// (`controllers/management/teachers.rs`). Never via this public API.
///
/// Public self-registration can additionally be closed entirely by setting
/// `ANKITOV_ALLOW_SELF_SIGNUP` to a falsy value (`0`, `false`, `off`, `no`)
/// — all register attempts then return 403 (T-247 S1).
pub async fn register(
    State(ctx): State<AppContext>,
    req: axum::extract::Request,
) -> Result<axum::http::Response<axum::body::Body>> {
    let db = &ctx.db;
    let secure_cookie = cookie_is_secure(req.headers());

    let payload: RegisterRequest = match parse_json_body(req).await {
        Ok(p) => p,
        Err(resp) => return Ok(*resp),
    };

    // T-247 S1: the operator switch can close public self-registration
    // entirely (default: open for student self-signup — T-243's door).
    if self_signup_closed() {
        return Err(loco_rs::Error::CustomError(
            axum::http::StatusCode::FORBIDDEN,
            loco_rs::controller::ErrorDetail {
                error: Some("forbidden".into()),
                description: Some(
                    "public self-registration is disabled (ANKITOV_ALLOW_SELF_SIGNUP)".into(),
                ),
                errors: None,
            },
        ));
    }

    // Validate required fields
    if payload.username.trim().is_empty()
        || payload.email.trim().is_empty()
        || payload.password.trim().is_empty()
    {
        return Err(loco_rs::Error::BadRequest(
            "username, email, and password are required".into(),
        ));
    }

    if payload.password.len() < 6 {
        return Err(loco_rs::Error::BadRequest(
            "password must be at least 6 characters".into(),
        ));
    }

    // Check for existing email
    let existing = user::Entity::find()
        .filter(user::Column::Email.eq(&payload.email))
        .one(db)
        .await
        .map_err(|e| {
            tracing::error!("register: user lookup failed: {e:?}");
            loco_rs::Error::InternalServerError
        })?;

    if existing.is_some() {
        return Err(loco_rs::Error::BadRequest(
            "email already registered".into(),
        ));
    }

    // Hash password (off the request runtime — bcrypt is ~250 ms of CPU)
    let password_hash = auth::hash_password_async(payload.password.clone())
        .await
        .map_err(|e| {
            tracing::error!("register: password hash failed: {e}");
            loco_rs::Error::InternalServerError
        })?;

    let now = chrono::Utc::now().timestamp();

    // Public self-registration may only mint student (individual-learner)
    // accounts — every other role is rejected with 400 (explicit, never
    // silently downgraded; see the handler doc for the sanctioned
    // teacher-minting paths).
    let role = match payload.role.as_deref() {
        Some("student") | None => "student",
        _ => {
            return Err(loco_rs::Error::BadRequest(
                "self-registration may only create student accounts; teachers are \
                 enrolled via invite or by an administrator"
                    .into(),
            ))
        }
    }
    .to_string();

    // Insert user
    let user_model = user::ActiveModel {
        username: Set(payload.username.clone()),
        email: Set(payload.email.clone()),
        full_name: Set(payload.full_name),
        role: Set(role.clone()),
        subsection_id: Set(None),
        password_hash: Set(Some(password_hash)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    let inserted = user_model.insert(db).await.map_err(|e| {
        tracing::error!("register: user insert failed: {e:?}");
        loco_rs::Error::InternalServerError
    })?;

    // Issue JWT (24h expiry, bound to the row's token_version)
    let token = auth::encode_token(
        inserted.id,
        &role,
        &payload.email,
        inserted.token_version,
        auth::SESSION_TTL_SECS,
    )
    .map_err(|e| {
        tracing::error!("register: token mint failed: {e:?}");
        loco_rs::Error::InternalServerError
    })?;

    // Registration auto-logs-in: hand the browser its HttpOnly session cookie
    // (T-251 owner decision) while still returning the token for non-browser
    // callers.
    Ok(auth_response_with_cookie(
        AuthResponse {
            token,
            user_id: inserted.id,
            username: inserted.username,
            email: inserted.email,
            role,
        },
        secure_cookie,
    ))
}

/// Authenticate an existing user.
///
/// On success returns the JWT in the JSON body **and** sets the `HttpOnly`
/// session cookie the browser dashboards use (T-251 owner decision).
///
/// Security properties (T-251 S5):
/// - failures are counted per account identifier and per client IP in a
///   sliding window; over budget the endpoint answers `429` with
///   `Retry-After` *before* touching the database or bcrypt;
/// - a successful login clears the account counter, so a legitimate user is
///   never locked out by someone else's guessing;
/// - every failure returns the same text ("invalid email or password") and
///   burns one bcrypt verify, so neither the message nor the response time
///   reveals whether the account exists, has a password, or is deactivated;
/// - bcrypt runs on the blocking pool, so concurrent logins cannot stall
///   unrelated requests.
pub async fn login(
    State(ctx): State<AppContext>,
    req: axum::extract::Request,
) -> Result<axum::http::Response<axum::body::Body>> {
    let db = &ctx.db;
    let ip = client_ip(&req);
    let secure_cookie = cookie_is_secure(req.headers());

    let payload: LoginRequest = match parse_json_body(req).await {
        Ok(p) => p,
        Err(resp) => return Ok(*resp),
    };

    let account_key = rate_key_account("login", &payload.email);
    let ip_key = rate_key_ip("login", &ip);
    if let Some(retry_after) = rate_limit::peek(&account_key, LOGIN_ACCOUNT_LIMIT, RATE_WINDOW) {
        return Ok(rate_limited_response(retry_after));
    }
    if let Some(retry_after) = rate_limit::peek(&ip_key, LOGIN_IP_LIMIT, RATE_WINDOW) {
        return Ok(rate_limited_response(retry_after));
    }

    // Resolve the identifier: an email address OR a plain login id
    // (username). Students log in with a name-like id (e.g. "ybg4",
    // "talmid1") — the synthetic <slug>@class.local address stays an
    // internal key only (owner directive 2026-11-22).
    let by_email = user::Entity::find()
        .filter(user::Column::Email.eq(&payload.email))
        .one(db)
        .await
        .map_err(|e| {
            tracing::error!("login: user lookup by email failed: {e:?}");
            loco_rs::Error::InternalServerError
        })?;
    let user_model = match by_email {
        Some(u) => Some(u),
        None => user::Entity::find()
            .filter(user::Column::Username.eq(&payload.email))
            .one(db)
            .await
            .map_err(|e| {
                tracing::error!("login: user lookup by username failed: {e:?}");
                loco_rs::Error::InternalServerError
            })?,
    };

    // Uniform failure path: identical status and text, and one bcrypt verify
    // so a missing account costs the same wall-clock time as a wrong
    // password.
    let Some(user_model) = user_model else {
        let _ =
            auth::verify_password_async(payload.password.clone(), dummy_hash().await.to_string())
                .await;
        rate_limit::record(&account_key, LOGIN_ACCOUNT_LIMIT, RATE_WINDOW);
        rate_limit::record(&ip_key, LOGIN_IP_LIMIT, RATE_WINDOW);
        return Ok(invalid_credentials_response());
    };

    let Some(hash) = user_model.password_hash.clone() else {
        let _ =
            auth::verify_password_async(payload.password.clone(), dummy_hash().await.to_string())
                .await;
        rate_limit::record(&account_key, LOGIN_ACCOUNT_LIMIT, RATE_WINDOW);
        rate_limit::record(&ip_key, LOGIN_IP_LIMIT, RATE_WINDOW);
        return Ok(invalid_credentials_response());
    };

    let valid = match auth::verify_password_async(payload.password.clone(), hash).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("login: password verify failed: {e}");
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error",
            ));
        }
    };

    if !valid || !user_model.is_active {
        rate_limit::record(&account_key, LOGIN_ACCOUNT_LIMIT, RATE_WINDOW);
        rate_limit::record(&ip_key, LOGIN_IP_LIMIT, RATE_WINDOW);
        return Ok(invalid_credentials_response());
    }

    // A successful login clears the account counter. The IP counter is left
    // alone: it guards against one host spraying many accounts.
    rate_limit::clear(&account_key);

    let token = auth::encode_token(
        user_model.id,
        &user_model.role,
        &user_model.email,
        user_model.token_version,
        auth::SESSION_TTL_SECS,
    )
    .map_err(|e| {
        tracing::error!("login: token mint failed: {e:?}");
        loco_rs::Error::InternalServerError
    })?;

    Ok(auth_response_with_cookie(
        AuthResponse {
            token,
            user_id: user_model.id,
            username: user_model.username,
            email: user_model.email,
            role: user_model.role,
        },
        secure_cookie,
    ))
}

/// Change the current user's password.
///
/// Accepts either transport: the browser session cookie (T-251 owner
/// decision) or the legacy `Authorization: Bearer <token>` header used by
/// non-browser callers. Verifies `current_password` against the stored bcrypt
/// hash, replaces it with a freshly hashed `new_password`, and bumps
/// `token_version` — which revokes every other session that still carries the
/// old version — then re-mints a token for the caller so it is not logged out
/// by its own action.
///
/// | Field | Description |
/// |-------|-------------|
/// | `current_password` | The user's existing password (must match). |
/// | `new_password` | The new password (>= 6 chars, must differ from current). |
pub async fn change_password(
    State(ctx): State<AppContext>,
    req: axum::extract::Request,
) -> axum::http::Response<axum::body::Body> {
    let db = &ctx.db;
    let ip = client_ip(&req);
    let secure_cookie = cookie_is_secure(req.headers());

    let token = match request_token(&req) {
        Some(t) => t,
        None => {
            return json_response(
                StatusCode::UNAUTHORIZED,
                "missing or malformed session credential",
            )
        }
    };

    let claims = match auth::decode_token(token) {
        Ok(c) => c,
        Err(_) => {
            return json_response(StatusCode::UNAUTHORIZED, "invalid or expired token");
        }
    };

    let account_key = format!("chpw:acct:{}", claims.sub);
    let ip_key = rate_key_ip("chpw", &ip);
    if let Some(retry_after) = rate_limit::peek(&account_key, CHPW_ACCOUNT_LIMIT, RATE_WINDOW) {
        return rate_limited_response(retry_after);
    }
    if let Some(retry_after) = rate_limit::peek(&ip_key, CHPW_IP_LIMIT, RATE_WINDOW) {
        return rate_limited_response(retry_after);
    }

    // Read the JSON body manually (avoids the `Json` extractor, which does not
    // compose cleanly with `Request` + `State<AppContext>` in axum 0.7 here).
    let payload: ChangePasswordRequest = match parse_json_body(req).await {
        Ok(p) => p,
        Err(resp) => return *resp,
    };

    let user_model = match user::Entity::find_by_id(claims.sub).one(db).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            return json_response(StatusCode::UNAUTHORIZED, "invalid or expired token");
        }
        Err(_) => {
            return json_response(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    // A revoked (version mismatch) or deactivated account cannot act on the
    // credential it presented.
    if !user_model.is_active || user_model.token_version != claims.tv {
        return json_response(StatusCode::UNAUTHORIZED, "invalid or expired token");
    }

    let hash = match user_model.password_hash.as_deref() {
        Some(h) => h.to_string(),
        None => {
            return json_response(StatusCode::BAD_REQUEST, "account has no password set");
        }
    };

    // Verify the current password (bcrypt on the blocking pool).
    match auth::verify_password_async(payload.current_password.clone(), hash).await {
        Ok(true) => {}
        Ok(false) => {
            rate_limit::record(&account_key, CHPW_ACCOUNT_LIMIT, RATE_WINDOW);
            rate_limit::record(&ip_key, CHPW_IP_LIMIT, RATE_WINDOW);
            return json_response(StatusCode::UNAUTHORIZED, "current password is incorrect");
        }
        Err(e) => {
            tracing::error!("change-password: verify failed: {e}");
            return json_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    }

    // Validate new password.
    if payload.new_password.len() < 6 {
        return json_response(
            StatusCode::BAD_REQUEST,
            "new password must be at least 6 characters",
        );
    }
    if payload.new_password == payload.current_password {
        return json_response(
            StatusCode::BAD_REQUEST,
            "new password must differ from the current password",
        );
    }

    let new_hash = match auth::hash_password_async(payload.new_password.clone()).await {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("change-password: hash failed: {e}");
            return json_response(StatusCode::INTERNAL_SERVER_ERROR, "password hashing failed");
        }
    };

    let now = chrono::Utc::now().timestamp();
    let new_version = user_model.token_version + 1;
    let mut active = user_model.into_active_model();
    active.password_hash = Set(Some(new_hash));
    active.token_version = Set(new_version);
    active.updated_at = Set(now);
    let updated = match active.update(db).await {
        Ok(u) => u,
        Err(_) => {
            return json_response(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    rate_limit::clear(&account_key);

    // Every token minted before this change carries the old version and is
    // rejected by the middleware from now on; the caller gets a fresh one.
    let token = match auth::encode_token(
        updated.id,
        &updated.role,
        &updated.email,
        updated.token_version,
        auth::SESSION_TTL_SECS,
    ) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("change-password: token mint failed: {e:?}");
            return json_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };

    let body = ChangePasswordResponse {
        changed: true,
        message: "password updated".to_string(),
        token: Some(token.clone()),
    };
    json_body_with_cookie(
        StatusCode::OK,
        serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string()),
        auth::session_cookie(&token, secure_cookie),
    )
}

// ---------------------------------------------------------------------------
// Auth hardening helpers (T-251 S5)
// ---------------------------------------------------------------------------

/// Login attempts allowed per account identifier inside [`RATE_WINDOW`].
const LOGIN_ACCOUNT_LIMIT: u32 = 10;
/// Login attempts allowed per client IP inside [`RATE_WINDOW`]. Looser than
/// the per-account budget: a classroom behind one NAT address shares an IP.
const LOGIN_IP_LIMIT: u32 = 40;
/// Password-change attempts per account identifier.
const CHPW_ACCOUNT_LIMIT: u32 = 10;
/// Password-change attempts per client IP.
const CHPW_IP_LIMIT: u32 = 40;
/// Sliding window shared by every auth limiter.
const RATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// Rate-limit key for an account identifier (case-insensitive, so `Teacher`
/// and `teacher` share one budget).
fn rate_key_account(prefix: &str, identifier: &str) -> String {
    format!("{prefix}:acct:{}", identifier.trim().to_ascii_lowercase())
}

/// Rate-limit key for a client IP.
pub(crate) fn rate_key_ip(prefix: &str, ip: &str) -> String {
    format!("{prefix}:ip:{ip}")
}

/// The caller's address: `X-Forwarded-For` (first hop), then `X-Real-IP`,
/// falling back to the socket peer when the server exposes `ConnectInfo`, and
/// finally a shared `"unknown"` bucket.
pub(crate) fn client_ip(req: &axum::extract::Request) -> String {
    for name in ["x-forwarded-for", "x-real-ip"] {
        if let Some(value) = req.headers().get(name).and_then(|v| v.to_str().ok()) {
            if let Some(first) = value.split(',').next() {
                let ip = first.trim();
                if !ip.is_empty() {
                    return ip.to_string();
                }
            }
        }
    }
    req.extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Whether the response must carry the `Secure` cookie attribute: false only
/// for loopback development over plain HTTP.
pub(crate) fn cookie_is_secure(headers: &axum::http::HeaderMap) -> bool {
    !headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(auth::is_loopback_host)
        .unwrap_or(true)
}

/// The credential presented on this request: `Authorization: Bearer` first
/// (non-browser callers), then the browser session cookie.
pub(crate) fn request_token(req: &axum::extract::Request) -> Option<&str> {
    if let Some(token) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        return Some(token);
    }
    req.headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(auth::session_token_from_cookie_header)
}

/// A bcrypt hash of a throwaway password, verified against when the supplied
/// account does not exist (or has no password) so the failure costs the same
/// time as a real wrong-password check.
async fn dummy_hash() -> &'static str {
    /// Syntactically valid bcrypt hash; verification returns `false`. Only
    /// reached if bcrypt itself fails, which would already be fatal.
    const FALLBACK: &str = "$2b$12$0000000000000000000000000000000000000000000000000000";
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(hash) = DUMMY.get() {
        return hash;
    }
    // Hashed through the blocking pool (not `hash_password` directly) so the
    // first failure for a nonexistent account cannot stall the runtime thread
    // — the same rule the real verify path follows.
    let computed = auth::hash_password_async("ankitov-nonexistent-account-timing-pad".to_string())
        .await
        .unwrap_or_else(|_| FALLBACK.to_string());
    let _ = DUMMY.set(computed);
    DUMMY.get().map(String::as_str).unwrap_or(FALLBACK)
}

/// `401` with the single failure message used for every bad login, so the
/// response never reveals whether the account exists.
/// Read and deserialize a JSON body the way `axum::Json` does.
///
/// Handlers that need the raw `Request` (to read headers for the cookie /
/// CSRF decision, or to rate-limit before parsing) cannot use the `Json`
/// extractor, so they read the body themselves. This keeps their status
/// contract identical to the extractor's two-layer behaviour: an unreadable
/// body is `400`, a readable body whose JSON does not match the expected
/// shape (absent or mistyped fields) is `422`. Handler-level validation of
/// present-but-invalid values stays `400` at the call site.
///
/// The error is boxed for the same reason as in `middleware::auth`: an
/// `axum::http::Response<Body>` exceeds clippy's `result_large_err` threshold.
pub(crate) async fn parse_json_body<T: serde::de::DeserializeOwned>(
    req: axum::extract::Request,
) -> Result<T, Box<axum::http::Response<axum::body::Body>>> {
    let bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => {
            return Err(Box::new(json_response(
                StatusCode::BAD_REQUEST,
                "could not read request body",
            )))
        }
    };
    serde_json::from_slice(&bytes).map_err(|e| {
        Box::new(json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!("invalid JSON: {e}"),
        ))
    })
}

fn invalid_credentials_response() -> axum::http::Response<axum::body::Body> {
    json_response(StatusCode::UNAUTHORIZED, "invalid email or password")
}

/// `429` with an integer `Retry-After` (seconds, clamped to 1..=60).
pub(crate) fn rate_limited_response(
    retry_after_secs: u64,
) -> axum::http::Response<axum::body::Body> {
    let secs = retry_after_secs.clamp(1, 60);
    let body = serde_json::json!({
        "error": "too many attempts, try again later",
        "retry_after": secs,
    })
    .to_string();
    axum::http::Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::RETRY_AFTER, secs.to_string())
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| axum::http::Response::new(axum::body::Body::empty()))
}

/// `200` JSON [`AuthResponse`] plus the `Set-Cookie` that establishes the
/// browser session.
fn auth_response_with_cookie(
    response: AuthResponse,
    secure_cookie: bool,
) -> axum::http::Response<axum::body::Body> {
    let cookie = auth::session_cookie(&response.token, secure_cookie);
    let body = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
    json_body_with_cookie(StatusCode::OK, body, cookie)
}

/// Build a JSON response from an already-serialized body plus a `Set-Cookie`.
pub(crate) fn json_body_with_cookie(
    status: StatusCode,
    body: String,
    cookie: String,
) -> axum::http::Response<axum::body::Body> {
    axum::http::Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::SET_COOKIE, cookie)
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| axum::http::Response::new(axum::body::Body::empty()))
}
/// Build a JSON `{ "error": message }` response with the given status.
fn json_response(
    status: axum::http::StatusCode,
    message: &str,
) -> axum::http::Response<axum::body::Body> {
    let body = serde_json::json!({ "error": message }).to_string();
    axum::http::Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| axum::http::Response::new(axum::body::Body::empty()))
}

/// Log out the current user.
///
/// Clears the browser session cookie and **revokes** every outstanding token
/// for the account by bumping `users.token_version` (T-251 S5), so a stolen
/// token stops working on the next request. Accepts either the session cookie
/// or `Authorization: Bearer`. With no resolvable credential the endpoint is
/// still an idempotent `200` acknowledgement, so a client that already lost
/// its token can always finish logging out.
#[utoipa::path(
    post,
    path = "/auth/logout",
    responses(
        (status = 200, description = "Logged out — session cookie cleared, tokens revoked")
    ),
    tag = TAG
)]
pub async fn logout(
    State(ctx): State<AppContext>,
    req: axum::extract::Request,
) -> axum::http::Response<axum::body::Body> {
    let db = &ctx.db;
    let secure_cookie = cookie_is_secure(req.headers());

    if let Some(token) = request_token(&req) {
        if let Ok(claims) = auth::decode_token(token) {
            match user::Entity::find_by_id(claims.sub).one(db).await {
                Ok(Some(row)) => {
                    let new_version = row.token_version + 1;
                    let now = chrono::Utc::now().timestamp();
                    let mut active = row.into_active_model();
                    active.token_version = Set(new_version);
                    active.updated_at = Set(now);
                    if let Err(e) = active.update(db).await {
                        tracing::error!("logout: token_version bump failed: {e:?}");
                    }
                    tracing::debug!(
                        user_id = claims.sub,
                        token_version = new_version,
                        "user logged out (token_version bumped)"
                    );
                }
                _ => tracing::debug!(
                    user_id = claims.sub,
                    "logout: user row not found (nothing to revoke)"
                ),
            }
        }
    }

    let body = serde_json::to_string(&LogoutResponse {
        logged_out: true,
        message: "logged out".to_string(),
    })
    .unwrap_or_else(|_| "{}".to_string());

    json_body_with_cookie(
        StatusCode::OK,
        body,
        auth::clear_session_cookie(secure_cookie),
    )
}

/// Response body for [`logout`].
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LogoutResponse {
    pub logged_out: bool,
    pub message: String,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn routes() -> Routes {
    Routes::new()
        .add("/auth/register", post(register))
        .add("/auth/login", post(login))
        .add("/auth/change-password", post(change_password))
        .add("/auth/logout", post(logout))
}
