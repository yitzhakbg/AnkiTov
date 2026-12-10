//! Seat stream authorization — the Caddy `forward_auth` target.
//!
//! Owner decision 2026-11-23: proxy-level auth for the public seat surface
//! (`https://practice.ankitov.com/seat/<port>/`). Caddy validates EVERY
//! `/seat/*` request against this endpoint before proxying to the seat;
//! non-2xx responses (401 deny, 302 exchange) are copied back to the client
//! verbatim by Caddy's forward_auth.
//!
//! Why not JWT: the backend authenticates APIs via `Authorization: Bearer`
//! (see `middleware::auth`), but a student reaching the seat is a plain
//! browser NAVIGATION — no header injection possible, and the Selkies
//! client's websocket upgrades cannot replay a query param either. So the
//! credential is a per-seat random token (`SeatInfo.token`) with a
//! token→cookie exchange:
//!
//! 1. First navigation opens `…/seat/<port>/?seat_token=<token>` (the URL
//!    the teacher/API hands over).
//! 2. This endpoint validates token ↔ port against the LIVE seat table and
//!    answers `302` to the same path minus the token, with
//!    `Set-Cookie: ankitov_seat_token=…; Path=/seat; HttpOnly`.
//! 3. The browser follows the redirect; every subsequent request — page,
//!    assets, websocket upgrades — carries the cookie and authenticates.
//!
//! The seat table is the source of truth on every request: a cookie for a
//! stopped/reaped seat is just a 401, and the token↔port binding means one
//! student's token never opens another student's seat. Teachers previewing
//! a seat use the same token (it is in the start/list API response).

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use loco_rs::prelude::*;

use crate::services::seat_manager::SeatManager;

const COOKIE_NAME: &str = "ankitov_seat_token";
/// Cookie lifetime. Seats are reaped after `ANKITOV_SEAT_IDLE_SECS` (300s
/// default) and every request re-validates against the live seat table, so
/// this only bounds how long a stale cookie lingers in the browser.
const COOKIE_MAX_AGE_SECS: i64 = 3600;

pub fn routes() -> Routes {
    Routes::new()
        .prefix("/seats")
        .add("/authz", get(authz))
        // Durable-seat heartbeat (§3.2): the in-seat activity watcher proves
        // token↔port exactly like the browser does below, then touches the
        // seat so mouse/keyboard activity resets the idle timer. GET is the
        // documented shape and is idempotent by nature (a ping).
        .add("/heartbeat", get(heartbeat))
}

/// GET /seats/authz — forward_auth target. NOT JWT-gated: the caller is
/// Caddy relaying the student's browser request (no Authorization header on
/// navigations). Access is granted purely on the per-seat token.
#[utoipa::path(
    get,
    path = "/seats/authz",
    responses((status = 200, description = "Seat access granted")),
    tag = "Seats"
)]
pub async fn authz(headers: HeaderMap) -> Response {
    // 1. The ORIGINAL request URI, relayed by Caddy as X-Forwarded-Uri.
    let orig = headers
        .get("x-forwarded-uri")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(port) = seat_port_from_uri(orig) else {
        return deny("missing or malformed seat path", false);
    };

    // 2. A live seat must exist on exactly this port (token↔port binding).
    let Some(seat) = SeatManager::global()
        .list()
        .into_iter()
        .find(|s| s.port == port)
    else {
        // The seat is GONE (reaped / stopped): this is the re-exchange case,
        // not a bad credential — the 401 says so (`stale: true`).
        return deny("no live seat on this port", true);
    };

    // 3. Credential: cookie or X-Seat-Token header → direct verdict;
    //    ?seat_token= query → exchange for a cookie (302).
    let presented = cookie_value(&headers, COOKIE_NAME).or_else(|| header_token(&headers));
    if presented.as_deref() == Some(seat.token.as_str()) {
        return StatusCode::OK.into_response();
    }
    if query_param(orig, "seat_token").as_deref() == Some(seat.token.as_str()) {
        return exchange_for_cookie(&headers, orig, &seat.token);
    }
    deny("seat token required", false)
}

/// One heartbeat request's query. The watcher always sends its own port.
#[derive(Debug, serde::Deserialize)]
pub struct HeartbeatQuery {
    pub port: Option<u16>,
}

/// GET /seats/heartbeat?port=<port> — in-seat activity touch (§3.2).
///
/// The seat-local watcher samples mouse/keyboard activity every 30 s and
/// calls this when it changed. Validation is EXACTLY the authz contract —
/// a live seat must exist on this port and the caller must present that
/// seat's stream token (`X-Seat-Token` header; the cookie is path-scoped to
/// `/seat` and never rides along here) — so this adds no new unauthenticated
/// surface: the seat already holds its own token.
///
/// Fail-safe by design: any rejection is a cheap 401/400 and touches
/// nothing, so a watcher that loses the backend degrades to answer-only
/// activity detection (the pre-heartbeat behaviour) rather than disturbing
/// the seat.
#[utoipa::path(
    get,
    path = "/seats/heartbeat",
    params(("port" = u16, Query, description = "Seat stream port the watcher serves")),
    responses(
        (status = 204, description = "Seat touched"),
        (status = 400, description = "Missing port"),
        (status = 401, description = "No live seat on that port, or wrong token"),
    ),
    tag = "Seats"
)]
pub async fn heartbeat(
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HeartbeatQuery>,
) -> Response {
    let Some(port) = q.port else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "ok": false, "reason": "port required" })),
        )
            .into_response();
    };
    let Some(seat) = SeatManager::global()
        .list()
        .into_iter()
        .find(|s| s.port == port)
    else {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({
                "ok": false,
                "stale": true,
                "reason": "no live seat on this port",
            })),
        )
            .into_response();
    };
    let presented = cookie_value(&headers, COOKIE_NAME).or_else(|| header_token(&headers));
    if presented.as_deref() != Some(seat.token.as_str()) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({
                "ok": false,
                "stale": false,
                "reason": "seat token required",
            })),
        )
            .into_response();
    }
    // Port ↔ seat binding is resolved inside the manager, so the watcher
    // never needs to know which student it serves.
    SeatManager::global().touch_port(port);
    StatusCode::NO_CONTENT.into_response()
}

/// 302 back to the same path minus the token, setting the scoped cookie.
/// Caddy copies this response to the client verbatim (non-2xx forward_auth
/// responses are relayed), so the browser lands on the seat already
/// authenticated and the token never stays in the address bar.
fn exchange_for_cookie(headers: &HeaderMap, orig_uri: &str, token: &str) -> Response {
    let (path, query) = orig_uri.split_once('?').unwrap_or((orig_uri, ""));
    let kept: Vec<&str> = query
        .split('&')
        .filter(|p| !p.is_empty() && !p.starts_with("seat_token="))
        .collect();
    let location = if kept.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", kept.join("&"))
    };
    // Secure only when the client actually came in over TLS (Caddy sets
    // X-Forwarded-Proto); local http testing must keep working.
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    let cookie = format!(
        "{COOKIE_NAME}={token}; Path=/seat; HttpOnly; SameSite=Lax; Max-Age={COOKIE_MAX_AGE_SECS}{}",
        if secure { "; Secure" } else { "" }
    );
    axum::http::Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, location)
        .header(header::SET_COOKIE, cookie)
        .body(axum::body::Body::empty())
        .expect("building seat-auth 302")
}

/// 401 with a human-readable page (students land here on stale links).
///
/// `stale` distinguishes the two failure modes a client must react to
/// differently (E6): the seat is GONE (`stale: true` — re-open the durable
/// entry to get a fresh seat/token) versus a bad/absent credential on a LIVE
/// seat (`stale: false` — the cookie or token is wrong). The machine-readable
/// marker rides in the body as JSON and in the `X-Seat-Stale` header, so a
/// kiosk watchdog can branch without parsing prose.
fn deny(msg: &str, stale: bool) -> Response {
    let marker = serde_json::json!({ "stale": stale, "reason": msg });
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                header::HeaderName::from_static("x-seat-stale"),
                if stale { "true" } else { "false" },
            ),
        ],
        format!(
            "<html><body style=\"font-family:sans-serif;text-align:center;padding-top:8vh\">\
             <h2>Seat access denied</h2>\
             <p>{msg}.</p>\
             <p>Open the practice link your teacher gave you, or ask them to restart your seat.</p>\
             <script type=\"application/json\" id=\"ankitov-seat-status\">{marker}</script>\
             </body></html>"
        ),
    )
        .into_response()
}

/// Seat port from an original URI like `/seat/8100/` or `/seat/8100/ws`.
fn seat_port_from_uri(uri: &str) -> Option<u16> {
    let path = uri.split('?').next().unwrap_or("");
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    if segs.next()? != "seat" {
        return None;
    }
    segs.next()?.parse().ok()
}

/// One query param's value from a raw URI (no url crate needed).
fn query_param(uri: &str, name: &str) -> Option<String> {
    let q = uri.split_once('?')?.1;
    q.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| v.to_owned())
    })
}

/// One cookie's value from the request headers.
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|c| {
        let (k, v) = c.trim().split_once('=')?;
        (k == name).then(|| v.to_owned())
    })
}

fn header_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-seat-token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat_port_parses() {
        assert_eq!(seat_port_from_uri("/seat/8100/"), Some(8100));
        assert_eq!(seat_port_from_uri("/seat/8100/ws?x=1"), Some(8100));
        assert_eq!(seat_port_from_uri("/seat/8100"), Some(8100));
        assert_eq!(seat_port_from_uri("/seat/abc/"), None);
        assert_eq!(seat_port_from_uri("/other/8100/"), None);
        assert_eq!(seat_port_from_uri(""), None);
    }

    #[test]
    fn query_param_extracts() {
        assert_eq!(
            query_param("/seat/8100/?seat_token=abc&x=2", "seat_token"),
            Some("abc".into())
        );
        assert_eq!(query_param("/seat/8100/", "seat_token"), None);
        assert_eq!(query_param("/seat/8100/?a=1", "seat_token"), None);
    }

    /// E6: the 401 must tell a client whether the seat is GONE (re-exchange)
    /// or the credential is wrong (denied) — both in a header and in the
    /// body as a JSON marker a kiosk watchdog can regex.
    #[tokio::test]
    async fn deny_marks_stale_only_when_the_seat_is_gone() {
        let gone = deny("no live seat on this port", true);
        assert_eq!(gone.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            gone.headers()
                .get("x-seat-stale")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        let body = axum::body::to_bytes(gone.into_body(), 8192)
            .await
            .expect("deny body");
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("\"stale\":true"),
            "body must carry the stale marker: {text}"
        );

        let denied = deny("seat token required", false);
        assert_eq!(
            denied
                .headers()
                .get("x-seat-stale")
                .and_then(|v| v.to_str().ok()),
            Some("false")
        );
        let body = axum::body::to_bytes(denied.into_body(), 8192)
            .await
            .expect("deny body");
        assert!(String::from_utf8_lossy(&body).contains("\"stale\":false"));
    }
}
