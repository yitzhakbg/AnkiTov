//! JWT authentication utilities.
//!
//! Provides token encoding/decoding and the `Claims` struct used by the auth
//! middleware to identify the requesting user.

use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

/// JWT secret — MUST be set via ANKITOV_JWT_SECRET env var in production.
/// Falls back to a dev-only default for local development.
fn jwt_secret() -> String {
    std::env::var("ANKITOV_JWT_SECRET")
        .unwrap_or_else(|_| "ankitov-dev-secret-change-in-production".to_string())
}

/// Claims embedded in every JWT token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    /// User ID from the `users` table.
    pub sub: i64,
    /// User role: "student", "teacher", "admin".
    pub role: String,
    /// Email address.
    pub email: String,
    /// Expiration timestamp (Unix epoch seconds).
    pub exp: usize,
    /// Issued-at timestamp (Unix epoch seconds).
    pub iat: usize,
    /// Token generation counter (T-251), mirrored from `users.token_version`
    /// at mint time. The auth middleware rejects a token whose `tv` is not
    /// the user's current `token_version`, which revokes tokens on logout,
    /// password change, role change and deactivation.
    ///
    /// `#[serde(default)]` keeps tokens minted before the T-251 migration
    /// decodable: they carry no `tv` and therefore read as generation 0,
    /// which is the value every pre-existing row starts at.
    #[serde(default)]
    pub tv: i64,
}

/// Encode a JWT token for the given user.
///
/// Tokens expire after 24 hours (configurable via `expire_secs`).
/// `token_version` is the user's current `users.token_version`; every call
/// site must pass the value read from the row so the resulting token stays
/// valid until the next revocation event.
pub fn encode_token(
    user_id: i64,
    role: &str,
    email: &str,
    token_version: i64,
    expire_secs: usize,
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = chrono::Utc::now().timestamp() as usize;
    let claims = Claims {
        sub: user_id,
        role: role.to_string(),
        email: email.to_string(),
        exp: now + expire_secs,
        iat: now,
        tv: token_version,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(jwt_secret().as_ref()),
    )
}

/// Decode and validate a JWT token.
///
/// Returns `Err` if the token is expired, malformed, or has an invalid
/// signature.
pub fn decode_token(token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
    let token_data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(jwt_secret().as_ref()),
        &Validation::default(),
    )?;
    Ok(token_data.claims)
}

/// The hard-coded development-only JWT secret.
///
/// Used by [`is_default_secret`] to detect when a real
/// `ANKITOV_JWT_SECRET` has not been configured.
pub const DEV_SECRET: &str = "ankitov-dev-secret-change-in-production";

/// Whether the active JWT secret is the insecure development default.
///
/// `true` when `ANKITOV_JWT_SECRET` is unset, empty, or exactly equal to the
/// hard-coded [`DEV_SECRET`]. Used by the startup boot guard (see
/// `app.rs`) to refuse to boot in production with an unconfigured secret and
/// to warn in development / test.
pub fn is_default_secret() -> bool {
    !matches!(std::env::var("ANKITOV_JWT_SECRET"), Ok(v) if !v.trim().is_empty() && v != DEV_SECRET)
}

// ---------------------------------------------------------------------------
// Browser session cookie (T-251, owner decision 2026-12-01)
// ---------------------------------------------------------------------------

/// Name of the browser session cookie carrying the JWT.
///
/// Owner decision (2026-12-01): the browser holds its session in an
/// `HttpOnly` cookie instead of `localStorage`, so page scripts can never
/// read the token (XSS cannot exfiltrate it) and the cookie is not attached
/// to cross-site requests (`SameSite=Strict`).
pub const SESSION_COOKIE: &str = "ankitov_session";

/// Lifetime of a session cookie / token (24 hours), in seconds.
pub const SESSION_TTL_SECS: usize = 86_400;

/// Extract the session token from a raw `Cookie` header value.
///
/// Hand-rolled because the backend carries no cookie crate; the header is a
/// `; `-separated list of `name=value` pairs.
pub fn session_token_from_cookie_header(raw: &str) -> Option<&str> {
    for pair in raw.split(';') {
        if let Some((name, value)) = pair.split_once('=') {
            if name.trim() == SESSION_COOKIE {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    None
}

/// Build the `Set-Cookie` value that establishes a browser session.
///
/// Attributes: `HttpOnly` (no script access), `SameSite=Strict` (never sent
/// cross-site — the CSRF primary defence), `Path=/`, `Max-Age` matching the
/// token lifetime, and `Secure` unless the request arrived on a loopback host
/// (plain-http local development). `Secure` is unconditional in production.
pub fn session_cookie(token: &str, secure: bool) -> String {
    let mut cookie = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={SESSION_TTL_SECS}"
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Build the `Set-Cookie` value that clears the browser session.
pub fn clear_session_cookie(secure: bool) -> String {
    let mut cookie = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Whether an HTTP `Host` header (or an `Origin` host) names this machine.
///
/// Loopback hosts (and the all-interfaces bind address) are treated as one
/// family: `localhost`, `127.0.0.1`, `::1` and `0.0.0.0` are interchangeable.
/// This is what lets the test harness (`http://localhost:PORT`) and a
/// same-origin control request written as `http://127.0.0.1` agree, and it
/// keeps plain-http local development cookie-compatible. Production hostnames
/// are compared exactly (see [`same_origin`]).
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    // `[::1]` / `[::1]:3000`
    let bare = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else if let Some((name, port)) = host.rsplit_once(':') {
        // Only strip a real port suffix, not the colons inside an IPv6 literal.
        if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
            name
        } else {
            host.as_str()
        }
    } else {
        host.as_str()
    };
    matches!(bare, "localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
}

/// Strip the port from a `Host`-style authority (`example.com:8080`).
fn authority_host(authority: &str) -> &str {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        // `[::1]:3000` → `[::1]`
        return match rest.split_once(']') {
            Some((inner, _)) => &authority[..inner.len() + 2],
            None => authority,
        };
    }
    match authority.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => authority,
    }
}

/// Whether an `Origin` header value is same-origin with the request `Host`.
///
/// Comparison is host-only (ports are ignored — an attacker cannot obtain the
/// target's hostname, and a port difference grants no cross-site power).
/// Loopback hosts are mutually equivalent (see [`is_loopback_host`]) so local
/// development and the in-process test harness agree.
pub fn same_origin(origin: &str, host_header: Option<&str>) -> bool {
    let Some(host) = host_header else {
        return false;
    };
    // `null` origin (sandboxed iframe / file://) is never same-origin.
    let Some((_scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    let origin_host = authority_host(authority);
    let request_host = authority_host(host);
    if is_loopback_host(origin_host) && is_loopback_host(request_host) {
        return true;
    }
    origin_host.eq_ignore_ascii_case(request_host)
}

/// Hash a password with bcrypt (cost factor 12).
pub fn hash_password(password: &str) -> Result<String, bcrypt::BcryptError> {
    bcrypt::hash(password, 12)
}

/// Verify a password against a bcrypt hash.
pub fn verify_password(password: &str, hash: &str) -> Result<bool, bcrypt::BcryptError> {
    bcrypt::verify(password, hash)
}

/// Hash a password on the blocking thread pool (T-251).
///
/// bcrypt at cost 12 takes ~250 ms of pure CPU. Running it inline on a Tokio
/// worker stalls the whole runtime, so concurrent logins would block
/// unrelated requests (health checks, static assets). Every request-path
/// caller must use this wrapper instead of [`hash_password`].
///
/// Returns `Err` with a human-readable message when the blocking task cannot
/// be joined or bcrypt itself fails; callers map it to a 500 without leaking
/// detail to the client.
pub async fn hash_password_async(password: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|e| format!("password hashing task failed: {e}"))?
        .map_err(|e| format!("password hashing failed: {e}"))
}

/// Verify a password on the blocking thread pool (T-251).
///
/// See [`hash_password_async`] for why bcrypt must never run on the request
/// runtime. Returns `Ok(false)` for a wrong password and `Err` only for a
/// malformed hash or a failed join.
pub async fn verify_password_async(password: String, hash: String) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || verify_password(&password, &hash))
        .await
        .map_err(|e| format!("password verification task failed: {e}"))?
        .map_err(|e| format!("password verification failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_decode_roundtrip() {
        let token = encode_token(42, "student", "alice@example.com", 7, 3600).expect("encode");
        let claims = decode_token(&token).expect("decode");
        assert_eq!(claims.sub, 42);
        assert_eq!(claims.role, "student");
        assert_eq!(claims.email, "alice@example.com");
        assert_eq!(claims.tv, 7);
    }

    #[test]
    fn test_expired_token_fails() {
        // Manually construct a token that expired 1 hour ago
        use jsonwebtoken::{encode, EncodingKey, Header};
        let claims = Claims {
            sub: 42,
            role: "student".into(),
            email: "alice@example.com".into(),
            exp: chrono::Utc::now().timestamp() as usize - 3600,
            iat: chrono::Utc::now().timestamp() as usize - 7200,
            tv: 0,
        };
        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(jwt_secret().as_ref()),
        )
        .expect("encode");
        let result = decode_token(&token);
        assert!(result.is_err(), "expired token should fail validation");
    }

    #[test]
    fn test_password_hash_verify() {
        let hash = hash_password("test1234").expect("hash");
        assert!(verify_password("test1234", &hash).expect("verify"));
        assert!(!verify_password("wrong", &hash).expect("verify wrong"));
    }
}
