//! Auth middleware — credential extraction, session validation, user injection.
//!
//! Two credential transports are accepted (T-251, owner decision 2026-12-01):
//!
//! * `Authorization: Bearer <jwt>` — non-browser callers (session driver,
//!   harness2, CLI, tests). Unchanged from before.
//! * `ankitov_session` cookie — the browser session. `HttpOnly`, so script
//!   cannot read it; `SameSite=Strict`, so it is not attached cross-site.
//!
//! Both transports carry the same JWT. Validation is no longer purely
//! stateless: after the signature check the middleware loads the user row and
//! rejects the credential when
//!
//! * the user no longer exists,
//! * the account is inactive (`users.is_active = false`),
//! * the token generation (`tv` claim) differs from `users.token_version`
//!   — this is what makes logout / password change / role change /
//!   deactivation take effect immediately, and
//!
//! and the **role is read from the database**, never from the token, so a
//! demotion applies on the very next request.
//!
//! ## Status codes
//!
//! * missing / malformed / expired / revoked credential → **401** (checked
//!   first, so an unauthenticated caller never learns whether a path is
//!   teacher-only),
//! * authenticated but not `teacher` / `admin` on the management prefix →
//!   **403**.
//!
//! ## CSRF
//!
//! `SameSite=Strict` is the primary defence. As defence in depth, a
//! state-changing request (POST / PUT / PATCH / DELETE) authenticated **by
//! cookie** is rejected with 403 when it carries an `Origin` that is not
//! same-origin with the request `Host` (loopback hosts are mutually
//! equivalent — see [`crate::services::auth::same_origin`]). Bearer-authed
//! requests are exempt: no browser attaches an `Authorization` header
//! automatically.

use axum::{
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use sea_orm::{DatabaseConnection, EntityTrait};
use serde::{Deserialize, Serialize};

use crate::models::entities::user;
use crate::services::auth as jwt;

/// Authenticated user information injected into request extensions.
///
/// `role` comes from the database row, not from the token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthUser {
    pub id: i64,
    pub role: String,
    pub email: String,
}

/// Where a request's credential came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    /// `Authorization: Bearer …` — a non-browser caller. Exempt from the
    /// cookie CSRF check.
    Bearer,
    /// `ankitov_session` cookie — a browser session.
    Cookie,
}

/// A decoded credential request, before it has been validated.
struct Credential {
    token: String,
    transport: Transport,
}

/// Build a bodiless response with the given status.
///
/// Built from the axum `http` crate type directly because Loco's prelude pulls
/// in `reqwest::StatusCode`, which shadows it. Middleware must return a real
/// `Response` (not `Err(StatusCode)`) — Loco's layer chain silently drops a
/// middleware error that is never converted via `IntoResponse`.
fn status_response(status: u16) -> Response {
    use axum::body::Body;
    use axum::http;
    http::Response::builder()
        .status(status)
        .body(Body::empty())
        .unwrap_or_else(|_| http::Response::new(Body::empty()))
}

fn unauthorized_response() -> Response {
    status_response(401)
}

fn forbidden_response() -> Response {
    status_response(403)
}

/// Pull the credential out of a request: Bearer first, then the session cookie.
///
/// Bearer wins when both are present so an explicit non-browser caller is
/// treated as such (and skips the cookie CSRF check).
fn credential(req: &Request) -> Option<Credential> {
    if let Some(token) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        return Some(Credential {
            token: token.to_string(),
            transport: Transport::Bearer,
        });
    }
    let raw = req.headers().get(header::COOKIE)?.to_str().ok()?;
    let token = jwt::session_token_from_cookie_header(raw)?;
    Some(Credential {
        token: token.to_string(),
        transport: Transport::Cookie,
    })
}

/// Decode + validate a credential against the database.
///
/// Returns the fresh [`AuthUser`] on success, or the response to send (401 for
/// a missing/expired/revoked credential, 500 on a database failure).
///
/// The error is boxed because `axum::http::Response<Body>` is far larger than
/// clippy's `result_large_err` threshold; the rejection path is cold, so the
/// extra allocation costs nothing on a successful request.
async fn authenticate(
    db: &DatabaseConnection,
    cred: &Credential,
) -> Result<AuthUser, Box<Response>> {
    let claims = jwt::decode_token(&cred.token).map_err(|_| Box::new(unauthorized_response()))?;

    let row = user::Entity::find_by_id(claims.sub)
        .one(db)
        .await
        .map_err(|e| {
            tracing::error!("auth: user lookup failed for sub {}: {e:?}", claims.sub);
            Box::new(status_response(500))
        })?
        .ok_or_else(|| Box::new(unauthorized_response()))?;

    // Revocation: the token's generation must match the row, and the account
    // must still be usable. Both are 401 — the credential is no longer valid,
    // not merely insufficiently privileged.
    if !row.is_active || row.token_version != claims.tv {
        return Err(Box::new(unauthorized_response()));
    }

    Ok(AuthUser {
        id: row.id,
        role: row.role,
        email: row.email,
    })
}

/// Reject a cookie-authenticated state-changing request whose `Origin` is not
/// same-origin with the request `Host`.
///
/// Origins are only visible to us when the browser sends one; modern browsers
/// send `Origin` on every non-GET request, and `SameSite=Strict` independently
/// prevents the cookie from riding along cross-site. A request with no
/// `Origin` (curl with a cookie jar, an old client) is therefore allowed —
/// it is not a browser-driven CSRF.
fn csrf_origin_check(req: &Request) -> Result<(), Box<Response>> {
    let method = req.method();
    let state_changing = matches!(
        *method,
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
            | axum::http::Method::DELETE
    );
    if !state_changing {
        return Ok(());
    }
    let origin = match req.headers().get(header::ORIGIN) {
        Some(value) => value.to_str().ok(),
        // No Origin header: not a cross-site browser request.
        None => return Ok(()),
    };
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok());
    match origin {
        Some(origin) if jwt::same_origin(origin, host) => Ok(()),
        _ => {
            tracing::warn!(
                path = %req.uri().path(),
                origin = ?origin,
                "auth: rejecting cookie-authenticated cross-origin state-changing request"
            );
            Err(Box::new(forbidden_response()))
        }
    }
}

/// Validate the request's credential and inject [`AuthUser`].
///
/// Shared by [`require_auth`] and [`require_auth_for_management`]; enforces the
/// cookie CSRF check before any handler runs.
async fn authenticate_request(
    db: &DatabaseConnection,
    req: &mut Request,
) -> Result<AuthUser, Box<Response>> {
    let cred = credential(req).ok_or_else(|| Box::new(unauthorized_response()))?;
    let user = authenticate(db, &cred).await?;
    if cred.transport == Transport::Cookie {
        csrf_origin_check(req)?;
    }
    Ok(user)
}

/// Axum middleware: require a valid credential, inject [`AuthUser`].
///
/// 401 when the credential is missing, malformed, expired, revoked
/// (token-version mismatch) or belongs to an inactive user.
pub async fn require_auth(
    State(db): State<DatabaseConnection>,
    mut req: Request,
    next: Next,
) -> Result<Response, std::convert::Infallible> {
    match authenticate_request(&db, &mut req).await {
        Ok(user) => {
            req.extensions_mut().insert(user);
            Ok(next.run(req).await)
        }
        Err(response) => Ok(*response),
    }
}

/// Whether a path is inside a management prefix.
fn is_management_path(path: &str) -> bool {
    path.starts_with("/api/v1/management") || path.starts_with("/management")
}

/// Middleware for **selective** management auth.
///
/// Loco's `AppRoutes::to_router` applies its default middleware stack
/// (`limit_payload`, `cors`, `catch_panic`, `etag`, `request_id`, `fallback`,
/// …) to the outer router via `Router::layer` *before* `.with_state`. A
/// separate `Router::nest` for the management routes does not survive that
/// chain — the nested routes stop matching and every `/api/v1/management/*`
/// request falls through to Loco's 200 "Welcome" fallback, with the auth
/// middleware never consulted.
///
/// The reliable pattern is therefore to register the management routes on the
/// *outer* router (so Loco's own layer chain, which is proven to work, wraps
/// them) and gate them with this middleware, which enforces auth **only** for
/// the `/api/v1/management` prefix and passes every other path through
/// untouched. Apply it with
/// `axum::middleware::from_fn_with_state(ctx.db.clone(), …)` inside a
/// `Router::layer` call in `after_routes`.
///
/// Ordering matters: the credential is validated **first** (401), then the
/// database role is checked against the teacher/admin gate (403), so a
/// student token and a missing token are distinguishable but an anonymous
/// caller always gets 401.
pub async fn require_auth_for_management(
    State(db): State<DatabaseConnection>,
    mut req: Request,
    next: Next,
) -> Result<Response, std::convert::Infallible> {
    if !is_management_path(req.uri().path()) {
        // Public path — pass through without touching the credential.
        return Ok(next.run(req).await);
    }
    match authenticate_request(&db, &mut req).await {
        Ok(user) => {
            if !user.role.eq_ignore_ascii_case("teacher")
                && !user.role.eq_ignore_ascii_case("admin")
            {
                return Ok(forbidden_response());
            }
            req.extensions_mut().insert(user);
            Ok(next.run(req).await)
        }
        Err(response) => Ok(*response),
    }
}

/// Whether a path is a session-authenticated (JWT) seat action.
///
/// Only `POST /api/v1/seats/start` — the durable student entry
/// (2026-12-09 durable-seat flow, E2) — sits here. Its siblings under the
/// same prefix are deliberately NOT session-gated:
///
/// * `/api/v1/seats/authz` is Caddy's `forward_auth` target: the caller is a
///   browser NAVIGATION carrying the per-seat stream token, never a session
///   JWT (`seats_stream` owns that contract).
/// * `/api/v1/seats/heartbeat` is posted by the in-seat activity watcher,
///   which holds the same per-seat token, not a session.
fn is_seat_session_path(path: &str) -> bool {
    let p = path.strip_prefix("/api/v1").unwrap_or(path);
    p.trim_end_matches('/') == "/seats/start"
}

/// Whether a path is a session-authenticated **self-service** route: the
/// caller acts on its own account only (T-327 `GET /api/v1/me/sync`,
/// `POST /api/v1/me/sync/password`). Same gate as [`is_seat_session_path`]:
/// credential required, no role gate here (the handlers require `student`).
fn is_self_service_path(path: &str) -> bool {
    let p = path.strip_prefix("/api/v1").unwrap_or(path);
    matches!(p.trim_end_matches('/'), "/me/sync" | "/me/sync/password")
}

/// Whether a path belongs to the registered-customer **support chat**
/// surface (T-346): `/api/v1/support` and everything beneath it
/// (`session`, `chat`, `escalate`). Session-gated with **no** role gate —
/// every active account (student, teacher, admin) is a registered customer —
/// and deliberately outside `/management`, which stays teacher/admin only.
fn is_support_path(path: &str) -> bool {
    let p = path.strip_prefix("/api/v1").unwrap_or(path);
    let p = p.trim_end_matches('/');
    p == "/support" || p.starts_with("/support/")
}

/// Axum middleware: require a valid session credential for seat actions that
/// belong to the caller, and inject [`AuthUser`].
///
/// Unlike [`require_auth_for_management`] there is no role gate: every
/// signed-in account may start **its own** seat (students practice, teachers
/// preview), and the handler derives the seat id from the credential rather
/// than from the path, so no account can reach another's seat through it.
///
/// Applied with `Router::layer` in `after_routes` for the same reason as the
/// management gate: a nested router does not survive Loco's layer chain.
pub async fn require_auth_for_seat_actions(
    State(db): State<DatabaseConnection>,
    mut req: Request,
    next: Next,
) -> Result<Response, std::convert::Infallible> {
    if !is_seat_session_path(req.uri().path())
        && !is_self_service_path(req.uri().path())
        && !is_support_path(req.uri().path())
    {
        // Public path (seat authz / heartbeat / everything else) — pass
        // through without touching the credential.
        return Ok(next.run(req).await);
    }
    match authenticate_request(&db, &mut req).await {
        Ok(user) => {
            req.extensions_mut().insert(user);
            Ok(next.run(req).await)
        }
        Err(response) => Ok(*response),
    }
}

/// Optional auth: injects [`AuthUser`] when a valid credential is present, but
/// lets unauthenticated requests through.
///
/// Useful for routes that behave differently for logged-in users. A credential
/// that fails validation is treated as absent (no error), matching the old
/// best-effort behaviour.
pub async fn optional_auth(
    State(db): State<DatabaseConnection>,
    mut req: Request,
    next: Next,
) -> Result<Response, std::convert::Infallible> {
    if let Some(cred) = credential(&req) {
        if let Ok(user) = authenticate(&db, &cred).await {
            req.extensions_mut().insert(user);
        }
    }
    Ok(next.run(req).await)
}

/// Extract an `AuthUser` from request extensions (panics if missing — only
/// call this on routes protected by `require_auth`).
pub fn get_auth_user(req: &Request) -> &AuthUser {
    req.extensions()
        .get::<AuthUser>()
        .expect("AuthUser not found in request extensions — is require_auth middleware applied?")
}

/// Gate a request by role.
///
/// Call at the top of a *write* handler (create / update / delete / enroll /
/// distribute / generate / sync / install) after `require_auth` has injected
/// the user:
///
/// ```rust,ignore
/// ensure_role(&user, &["teacher", "admin"])?; // 403 for students
/// ```
///
/// - Any role present in `allowed` (case-insensitive) passes.
/// - A role *not* in the list (e.g. `"student"` when only teachers may write)
///   yields a **403 Forbidden**.
///
/// Returns a [`loco_rs::Error::CustomError`] carrying `403`, so handlers can
/// use `?` directly — the framework converts it to an HTTP 403 response.
pub fn ensure_role(user: &AuthUser, allowed: &[&str]) -> Result<(), loco_rs::Error> {
    let ok = allowed.iter().any(|r| r.eq_ignore_ascii_case(&user.role));
    if ok {
        Ok(())
    } else {
        Err(loco_rs::Error::CustomError(
            axum::http::StatusCode::FORBIDDEN,
            loco_rs::controller::ErrorDetail {
                error: Some("forbidden".into()),
                description: Some("this action requires a teacher or admin role".into()),
                errors: None,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// E2: only the durable seat entry is session-gated. The proxy-facing
    /// seat endpoints must stay on their per-seat token contract — gating
    /// them here would break Caddy forward_auth and the in-seat watcher.
    #[test]
    fn only_seat_start_requires_a_session() {
        assert!(is_seat_session_path("/api/v1/seats/start"));
        assert!(is_seat_session_path("/api/v1/seats/start/"));
        assert!(is_seat_session_path("/seats/start"));
        assert!(!is_seat_session_path("/api/v1/seats/authz"));
        assert!(!is_seat_session_path("/api/v1/seats/heartbeat"));
        assert!(!is_seat_session_path("/api/v1/seats/start-extra"));
        assert!(!is_seat_session_path("/api/v1/management/seats/11/start"));
        assert!(!is_seat_session_path("/api/v1/health"));

        // The two gates must not overlap: management stays teacher/admin,
        // the seat entry stays any-role, and neither claims the other's path.
        assert!(is_management_path("/api/v1/management/seats/11/start"));
        assert!(!is_management_path("/api/v1/seats/start"));
    }

    /// T-346: the support chat surface is a session-gated, any-role path
    /// tree, and it must never be mistaken for a management path.
    #[test]
    fn support_paths_are_session_gated_and_outside_management() {
        assert!(is_support_path("/api/v1/support"));
        assert!(is_support_path("/api/v1/support/"));
        assert!(is_support_path("/api/v1/support/session"));
        assert!(is_support_path("/api/v1/support/chat"));
        assert!(is_support_path("/api/v1/support/escalate"));
        assert!(is_support_path("/api/v1/support/chat/"));
        assert!(is_support_path("/support/session"));
        assert!(!is_support_path("/api/v1/supportx"));
        assert!(!is_support_path("/api/v1/management/support"));
        assert!(!is_support_path("/api/v1/management/support/chat"));
        assert!(!is_support_path("/api/v1/health"));
        assert!(!is_support_path("/api/v1/me/sync"));
        for p in [
            "/api/v1/support",
            "/api/v1/support/session",
            "/api/v1/support/chat",
            "/api/v1/support/escalate",
        ] {
            assert!(!is_management_path(p), "{p} must not be management");
        }
    }

    #[test]
    fn loopback_hosts_are_equivalent() {
        assert!(jwt::same_origin("http://127.0.0.1", Some("localhost:5150")));
        assert!(jwt::same_origin(
            "http://localhost:3000",
            Some("127.0.0.1:5150")
        ));
        assert!(jwt::same_origin("http://[::1]:3000", Some("localhost")));
    }

    #[test]
    fn foreign_origin_is_rejected() {
        assert!(!jwt::same_origin(
            "https://evil.example",
            Some("localhost:5150")
        ));
        assert!(!jwt::same_origin(
            "https://evil.example",
            Some("app.example.com")
        ));
        assert!(!jwt::same_origin("null", Some("app.example.com")));
    }

    #[test]
    fn production_origins_compare_host_only() {
        assert!(jwt::same_origin(
            "https://app.example.com",
            Some("app.example.com:443")
        ));
        assert!(!jwt::same_origin(
            "https://app.example.com.evil.example",
            Some("app.example.com")
        ));
    }

    #[test]
    fn session_cookie_attributes() {
        let cookie = jwt::session_cookie("tok", false);
        assert!(cookie.starts_with("ankitov_session=tok;"));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Strict"));
        assert!(cookie.contains("Path=/"));
        assert!(!cookie.contains("Secure"));
        assert!(jwt::session_cookie("tok", true).contains("Secure"));
    }

    #[test]
    fn session_cookie_header_parsing() {
        let raw = "theme=dark; ankitov_session=abc.def.ghi; other=1";
        assert_eq!(
            jwt::session_token_from_cookie_header(raw),
            Some("abc.def.ghi")
        );
        assert_eq!(jwt::session_token_from_cookie_header("theme=dark"), None);
        assert_eq!(
            jwt::session_token_from_cookie_header("ankitov_session="),
            None
        );
    }
}
