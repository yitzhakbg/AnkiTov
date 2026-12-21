//! Public class-join waiting room (T-326).
//!
//! Students reach a class through the link a teacher shares in a group chat:
//! `GET /join/<class-code>` (phone-first page, mounted at the ROOT in
//! `app.rs`), plus two JSON endpoints under `/api/v1/public/join/<code>`
//! (mounted OUTSIDE the JWT-gated `/management` prefix):
//!
//! - `POST /api/v1/public/join/{code}` `{proposed_name, identifier?}` —
//!   records a `pending` join request (no `users` row, no enrollment) and sets
//!   an opaque device cookie; in `open` mode the request is approved
//!   immediately (one student account + one active enrollment).
//! - `GET /api/v1/public/join/{code}/status` — the student's own request
//!   status (keyed by the device cookie + class code).
//!
//! The class code only ever grants the ability to POST a request and to poll
//! the caller's own request — never read access to any class data.
//!
//! Design: `specs/design/2026-12-20-class-join-waiting-room.md`.
//!
//! CSP note: the page is dynamically rendered, so it must not rely on inline
//! script or `on*` handlers (the CSP hashes only the static dashboard
//! sources). The page loads the external same-origin `/join/join.js`
//! (allowed by `script-src 'self'`); inline `<style>` and `style=` are
//! allowed by `style-src 'self' 'unsafe-inline'`.

use std::net::IpAddr;
use std::time::Duration;

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use loco_rs::prelude::*;
use sea_orm::entity::prelude::EntityTrait;
use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, QueryOrder, Set};

use crate::models::entities::{class, class_join_request};
use crate::services::class_join;
use crate::services::rate_limit::{self, Decision};

/// Cookie lifetime for the join device token (30 days — a student may reopen
/// the link the next school day and resume polling the same request).
const DEVICE_COOKIE_MAX_AGE_SECS: i64 = 2_592_000;

/// Public JSON routes (`/api/v1/public/join/...`, mounted by `app.rs` under
/// the `/api/v1` prefix but deliberately outside `/management`).
pub fn routes() -> Routes {
    Routes::new()
        .prefix("/public/join")
        .add("/{code}", post(submit))
        .add("/{code}/status", get(status))
}

// ── Request payload ──

/// Public submit body. Everything is optional at the deserialize layer so a
/// missing/blank name gets a clear 400 message instead of a raw 422.
#[derive(Debug, Default, serde::Deserialize)]
pub struct SubmitRequest {
    #[serde(default)]
    pub proposed_name: Option<String>,
    #[serde(default)]
    pub identifier: Option<String>,
}

// ── Public handlers ──

/// `POST /api/v1/public/join/{code}` — submit (or update) a join request.
///
/// Normalizes the class code (trim + uppercase), refuses unknown codes with
/// a JSON 404 and `closed` classes with `200 {"status":"closed"}` (a student
/// surface never answers 403), then throttles per client IP and upserts the
/// request for the caller's device cookie.
pub async fn submit(
    State(ctx): State<AppContext>,
    axum::extract::Path(code): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    let code = normalize_code(&code);
    let class_row = match find_class_by_code(&ctx, &code).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return json_response(
                StatusCode::NOT_FOUND,
                "This join link is no longer valid. Ask your teacher for a new link.",
            )
        }
        Err(_) => return internal_error_response(),
    };

    if class_row.join_mode == "closed" {
        return axum::Json(serde_json::json!({ "status": "closed" })).into_response();
    }

    let ip = super::auth::client_ip(&req);
    let rate_key = format!("join:ip:{ip}");
    if let Decision::Limited { retry_after_secs } = rate_limit::hit(
        &rate_key,
        class_join::RATE_MAX_HITS,
        Duration::from_secs(class_join::RATE_WINDOW_SECS),
    ) {
        return super::auth::rate_limited_response(retry_after_secs);
    }

    // Capture headers before `req` is consumed by the body parser.
    let headers = req.headers().clone();
    let secure_cookie = join_cookie_is_secure(&headers);
    let device_token = device_token_from_headers(&headers)
        .unwrap_or_else(class_join::generate_device_token);

    let payload: SubmitRequest = match super::auth::parse_json_body(req).await {
        Ok(p) => p,
        Err(resp) => return *resp,
    };

    let name = clean_text(payload.proposed_name.as_deref().unwrap_or(""));
    if name.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, "Please type the name your teacher should use.");
    }
    if name.chars().count() > class_join::MAX_NAME_LEN {
        return json_response(
            StatusCode::BAD_REQUEST,
            &format!(
                "That name is too long ({} characters max).",
                class_join::MAX_NAME_LEN
            ),
        );
    }
    let identifier = payload
        .identifier
        .as_deref()
        .map(clean_text)
        .filter(|s| !s.is_empty());
    if let Some(id) = &identifier {
        if id.chars().count() > class_join::MAX_IDENTIFIER_LEN {
            return json_response(
                StatusCode::BAD_REQUEST,
                &format!(
                    "That ID is too long ({} characters max).",
                    class_join::MAX_IDENTIFIER_LEN
                ),
            );
        }
    }
    let normalized = class_join::normalize_name(&name);
    let cookie = device_cookie(&device_token, secure_cookie);

    // The caller's most recent request for this class (by device token).
    let latest = match class_join_request::Entity::find()
        .filter(class_join_request::Column::ClassId.eq(&class_row.id))
        .filter(class_join_request::Column::DeviceToken.eq(device_token.as_str()))
        .order_by_desc(class_join_request::Column::Id)
        .one(&ctx.db)
        .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::error!("join submit: request lookup failed: {e:?}");
            return internal_error_response();
        }
    };

    // Same device resubmitting after a decision: return the decision as-is —
    // never create a second account for the same device+class.
    if let Some(existing) = &latest {
        match existing.status.as_str() {
            "approved" => {
                let meta = request_meta(existing);
                let body = serde_json::json!({
                    "status": "approved",
                    "request_id": existing.id,
                    "display_name": meta_str(&meta, "display_name")
                        .unwrap_or_else(|| existing.proposed_name.clone()),
                    "login": meta_str(&meta, "login"),
                });
                return super::auth::json_body_with_cookie(
                    StatusCode::OK,
                    json_string(&body),
                    cookie,
                );
            }
            "merged" => {
                let meta = request_meta(existing);
                let body = serde_json::json!({
                    "status": "merged",
                    "request_id": existing.id,
                    "display_name": meta_str(&meta, "display_name")
                        .unwrap_or_else(|| existing.proposed_name.clone()),
                });
                return super::auth::json_body_with_cookie(
                    StatusCode::OK,
                    json_string(&body),
                    cookie,
                );
            }
            _ => {}
        }
    }

    // A still-pending request is updated in place (same row id, same
    // created_at) so a student correcting a typo does not pile up queue rows.
    if let Some(existing) = &latest {
        if existing.status == "pending" {
            let mut active: class_join_request::ActiveModel = existing.clone().into();
            active.proposed_name = Set(name.clone());
            active.normalized_name = Set(normalized.clone());
            active.identifier = Set(identifier.clone());
            let updated = match active.update(&ctx.db).await {
                Ok(row) => row,
                Err(e) => {
                    tracing::error!("join submit: pending update failed: {e:?}");
                    return internal_error_response();
                }
            };
            return finish_submission(&ctx, &class_row, &updated, cookie).await;
        }
    }

    // New request (no prior request for this device, or the previous one was
    // rejected — a rejected student may ask again).
    match class_join::pending_count(&ctx.db, &class_row.id).await {
        Ok(count) if count >= class_join::PENDING_CAP => {
            return bucket_full_response()
        }
        Ok(_) => {}
        Err(_) => return internal_error_response(),
    }

    let new_row = class_join_request::ActiveModel {
        class_id: Set(class_row.id.clone()),
        proposed_name: Set(name),
        normalized_name: Set(normalized),
        identifier: Set(identifier),
        device_token: Set(Some(device_token)),
        status: Set("pending".to_string()),
        created_at: Set(chrono::Utc::now().timestamp()),
        ..Default::default()
    };
    let inserted = match new_row.insert(&ctx.db).await {
        Ok(row) => row,
        Err(e) => {
            tracing::error!("join submit: request insert failed: {e:?}");
            return internal_error_response();
        }
    };
    finish_submission(&ctx, &class_row, &inserted, cookie).await
}

/// Shared tail of `submit`: in `open` mode activate the request now (one
/// student account + one active enrollment), otherwise report `pending`.
async fn finish_submission(
    ctx: &AppContext,
    class_row: &class::Model,
    request: &class_join_request::Model,
    cookie: String,
) -> Response {
    let body = if class_row.join_mode == "open" {
        match class_join::approve_pending(&ctx.db, class_row, request, None, None).await {
            Ok(out) => serde_json::json!({
                "status": "approved",
                "request_id": out.request_id,
                "user_id": out.user_id,
                "display_name": out.display_name,
                "login": out.login,
                "activation_code": out.activation_code,
            }),
            Err(loco_rs::Error::BadRequest(msg)) => {
                return json_response(StatusCode::BAD_REQUEST, &msg)
            }
            Err(_) => return internal_error_response(),
        }
    } else {
        serde_json::json!({
            "status": "pending",
            "request_id": request.id,
            "proposed_name": request.proposed_name,
        })
    };
    super::auth::json_body_with_cookie(StatusCode::OK, json_string(&body), cookie)
}

/// `GET /api/v1/public/join/{code}/status` — the caller's own request status,
/// keyed by the device cookie. Always 200 JSON (`{"status":"none"}` when the
/// caller has no request for this class).
pub async fn status(
    State(ctx): State<AppContext>,
    axum::extract::Path(code): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    let code = normalize_code(&code);
    let class_row = match find_class_by_code(&ctx, &code).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return json_response(
                StatusCode::NOT_FOUND,
                "This join link is no longer valid. Ask your teacher for a new link.",
            )
        }
        Err(_) => return internal_error_response(),
    };
    if class_row.join_mode == "closed" {
        return axum::Json(serde_json::json!({ "status": "closed" })).into_response();
    }
    let Some(device_token) = device_token_from_headers(&headers) else {
        return axum::Json(serde_json::json!({ "status": "none" })).into_response();
    };
    let latest = match class_join_request::Entity::find()
        .filter(class_join_request::Column::ClassId.eq(&class_row.id))
        .filter(class_join_request::Column::DeviceToken.eq(device_token.as_str()))
        .order_by_desc(class_join_request::Column::Id)
        .one(&ctx.db)
        .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::error!("join status: lookup failed: {e:?}");
            return internal_error_response();
        }
    };
    let Some(req) = latest else {
        return axum::Json(serde_json::json!({ "status": "none" })).into_response();
    };
    let meta = request_meta(&req);
    let body = match req.status.as_str() {
        "pending" => serde_json::json!({
            "status": "pending",
            "request_id": req.id,
            "proposed_name": req.proposed_name,
        }),
        "approved" => serde_json::json!({
            "status": "approved",
            "request_id": req.id,
            "display_name": meta_str(&meta, "display_name")
                .unwrap_or_else(|| req.proposed_name.clone()),
            "login": meta_str(&meta, "login"),
        }),
        "rejected" => serde_json::json!({
            "status": "rejected",
            "request_id": req.id,
            "reason": meta_str(&meta, "reason").unwrap_or_default(),
        }),
        "merged" => serde_json::json!({
            "status": "merged",
            "request_id": req.id,
            "display_name": meta_str(&meta, "display_name")
                .unwrap_or_else(|| req.proposed_name.clone()),
            "login": meta_str(&meta, "login"),
        }),
        _ => serde_json::json!({ "status": "none" }),
    };
    axum::Json(body).into_response()
}

/// `GET /join/{code}` — the phone-first join page (root route, `app.rs`).
pub async fn join_page(
    State(ctx): State<AppContext>,
    axum::extract::Path(code): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    let code = normalize_code(&code);
    let class_row = match find_class_by_code(&ctx, &code).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return message_page(
                StatusCode::NOT_FOUND,
                "Join link not found",
                "This join link is invalid. Ask your teacher for a fresh link.",
            )
        }
        Err(_) => {
            return message_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
                "The school server is having trouble right now. Please try again in a minute.",
            )
        }
    };

    let mode = if class_join::JOIN_MODES.contains(&class_row.join_mode.as_str()) {
        class_row.join_mode.as_str()
    } else {
        class_join::DEFAULT_JOIN_MODE
    };
    let closed = mode == "closed";
    let html = PAGE_TEMPLATE
        .replace("__CLASS_NAME__", &escape_html(&class_row.name))
        .replace("__CODE__", &escape_html(&code))
        .replace("__MODE__", &escape_html(mode))
        .replace(
            "__REQUIRE_ID__",
            if class_row.require_identifier { "true" } else { "false" },
        )
        .replace("__FORM_HIDDEN__", if closed { " hidden" } else { "" })
        .replace("__CLOSED_HIDDEN__", if closed { "" } else { " hidden" })
        .replace(
            "__IDENT_HIDDEN__",
            if class_row.require_identifier { "" } else { " hidden" },
        )
        .replace(
            "__HINT_HIDDEN__",
            if host_is_private(&headers) { "" } else { " hidden" },
        );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

/// `GET /join/join.js` — the external script for the join page (same-origin,
/// so the CSP needs no inline-script hash for the dynamic page).
pub async fn join_js() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        include_str!("../../resources/join/join.js"),
    )
        .into_response()
}

// ── Helpers ──

/// Class codes are generated uppercase; accept typed links case-insensitively.
fn normalize_code(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

async fn find_class_by_code(
    ctx: &AppContext,
    code: &str,
) -> Result<Option<class::Model>, sea_orm::DbErr> {
    class::Entity::find()
        .filter(class::Column::ClassCode.eq(code))
        .one(&ctx.db)
        .await
}

/// JSON `{ "error": message }` response.
fn json_response(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(serde_json::json!({ "error": message }))).into_response()
}

fn internal_error_response() -> Response {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. Please try again.",
    )
}

/// `429` when the waiting room is at its pending cap (JSON error text + a
/// `Retry-After` hint, same shape the join page script understands).
fn bucket_full_response() -> Response {
    let body = serde_json::json!({
        "error": "This class's waiting room is full. Ask your teacher to clear pending requests and try again.",
    })
    .to_string();
    axum::http::Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::RETRY_AFTER, "60")
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| {
            json_response(StatusCode::TOO_MANY_REQUESTS, "waiting room is full")
        })
}

fn json_string(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
}

fn request_meta(req: &class_join_request::Model) -> serde_json::Value {
    req.metadata_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

fn meta_str(meta: &serde_json::Value, key: &str) -> Option<String> {
    meta.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// Trim, collapse whitespace, and replace control characters with spaces.
fn clean_text(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Read one named cookie from `Cookie` headers.
fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE).iter() {
        let Ok(raw) = value.to_str() else { continue };
        for part in raw.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

/// The device token from the cookie — only accepted in the exact shape the
/// server generates (32 lowercase hex chars); anything else is a fresh device.
fn device_token_from_headers(headers: &HeaderMap) -> Option<String> {
    let token = read_cookie(headers, class_join::DEVICE_COOKIE)?;
    let valid = token.len() == 32
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    valid.then_some(token)
}

fn device_cookie(token: &str, secure: bool) -> String {
    let mut cookie = format!(
        "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        class_join::DEVICE_COOKIE,
        token,
        DEVICE_COOKIE_MAX_AGE_SECS
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Whether the device cookie should carry `Secure`: behind a TLS-terminating
/// proxy (`X-Forwarded-Proto: https`) yes; otherwise only on non-private
/// hosts — a LAN appliance (`http://192.168.1.20:5150`) serves plain HTTP, and
/// a `Secure` cookie there would be silently dropped by the phone browser.
fn join_cookie_is_secure(headers: &HeaderMap) -> bool {
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
    {
        return proto
            .split(',')
            .next()
            .map(|p| p.trim().eq_ignore_ascii_case("https"))
            .unwrap_or(false);
    }
    !host_is_private(headers) && super::auth::cookie_is_secure(headers)
}

/// Host header without its port (IPv6 brackets stripped), lowercased.
fn host_only(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())?
        .trim()
        .to_ascii_lowercase();
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return Some(rest[..end].to_string());
        }
    }
    Some(raw.split(':').next().unwrap_or(raw.as_str()).to_string())
}

/// True when the request's Host is a loopback / LAN / private address (the
/// join page then shows the "open this at school" reachability hint).
fn host_is_private(headers: &HeaderMap) -> bool {
    let Some(host) = host_only(headers) else {
        return true;
    };
    if host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".localhost")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
        || host.ends_with(".localdomain")
        || host.ends_with(".home.arpa")
    {
        return true;
    }
    // Single-label hostnames (e.g. `ankitov`) only resolve on a LAN.
    if !host.contains('.') {
        return true;
    }
    host.parse::<IpAddr>()
        .map(ip_is_private)
        .unwrap_or(false)
}

fn ip_is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return ip_is_private(IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

// ── Templates ──

const PAGE_TEMPLATE: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>Join __CLASS_NAME__ — AnkiTov</title>
<style>
  :root { color-scheme: light; }
  * { box-sizing: border-box; }
  [hidden] { display: none !important; }
  html, body { margin: 0; padding: 0; }
  body {
    min-height: 100vh; background: #f7f5f0; color: #1d2b24;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
    font-size: 17px; line-height: 1.5;
    display: flex; align-items: flex-start; justify-content: center;
    padding: 1rem;
  }
  .card {
    width: 100%; max-width: 30rem; background: #ffffff; border-radius: 1rem;
    padding: 1.25rem 1.25rem 1.5rem; box-shadow: 0 1px 2px rgba(0,0,0,.06), 0 8px 24px rgba(0,0,0,.06);
    margin-top: 0.5rem;
  }
  .brand { font-size: 0.85rem; font-weight: 700; letter-spacing: 0.04em; text-transform: uppercase; color: #2f6f4f; margin-bottom: 0.5rem; }
  h1 { font-size: 1.5rem; line-height: 1.25; margin: 0 0 0.5rem; }
  h2 { font-size: 1.25rem; line-height: 1.3; margin: 0 0 0.5rem; }
  p { margin: 0 0 0.75rem; }
  .lede, .muted, .hint, footer { color: #5a6a62; }
  .muted { font-size: 0.92rem; }
  label { display: block; font-weight: 600; margin: 0 0 0.35rem; }
  input[type="text"] {
    width: 100%; font-size: 16px; min-height: 48px; padding: 0.65rem 0.8rem;
    border: 1px solid #b9c5be; border-radius: 0.6rem; background: #fff; color: inherit;
    margin-bottom: 0.9rem;
  }
  input[type="text"]:focus { outline: 2px solid #2f6f4f; outline-offset: 1px; border-color: #2f6f4f; }
  button {
    width: 100%; min-height: 48px; font-size: 17px; font-weight: 600; cursor: pointer;
    background: #2f6f4f; color: #ffffff; border: 0; border-radius: 0.6rem; padding: 0.6rem 1rem;
  }
  button:disabled { opacity: 0.6; cursor: default; }
  .error { color: #a3241c; font-weight: 600; margin: 0 0 0.75rem; }
  .mono { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 1.15rem; font-weight: 700; background: #eef4f0; border-radius: 0.5rem; padding: 0.6rem 0.75rem; margin: 0 0 0.75rem; word-break: break-all; }
  .spinner {
    width: 1.6rem; height: 1.6rem; border-radius: 50%;
    border: 3px solid #cfe0d6; border-top-color: #2f6f4f; margin: 0 0 0.75rem;
    animation: spin 0.9s linear infinite;
  }
  @keyframes spin { to { transform: rotate(360deg); } }
  .hint { font-size: 0.88rem; background: #fff7e0; border: 1px solid #ecd28a; border-radius: 0.6rem; padding: 0.6rem 0.75rem; margin-top: 1rem; }
  footer { font-size: 0.8rem; margin-top: 1.25rem; text-align: center; }
</style>
</head>
<body>
<main class="card" id="join-app" data-code="__CODE__" data-mode="__MODE__" data-require-identifier="__REQUIRE_ID__">
  <div class="brand">AnkiTov</div>
  <h1>Join __CLASS_NAME__</h1>

  <form id="join-form"__FORM_HIDDEN__ novalidate>
    <p class="lede">Type the name your teacher should use for you. Your teacher will approve you before you start practicing.</p>
    <label for="proposed-name">What should your teacher call you?</label>
    <input id="proposed-name" name="proposed_name" type="text" maxlength="80" autocomplete="nickname" autocapitalize="words" enterkeyhint="send" required>
    <div id="identifier-field"__IDENT_HIDDEN__>
      <label for="identifier">School ID</label>
      <input id="identifier" name="identifier" type="text" maxlength="80" autocomplete="off" enterkeyhint="send">
    </div>
    <p id="join-error" class="error" role="alert" hidden></p>
    <button id="join-submit" type="submit">Send request</button>
  </form>

  <section id="join-pending" hidden>
    <div class="spinner" aria-hidden="true"></div>
    <h2>Waiting for your teacher</h2>
    <p>You asked to join as <strong id="pending-name"></strong>.</p>
    <p class="muted">Keep this page open — it updates by itself when your teacher approves you.</p>
  </section>

  <section id="join-approved" hidden>
    <h2>You're in!</h2>
    <p>Your teacher approved <strong id="approved-name"></strong>.</p>
    <div id="approved-creds" hidden>
      <p>Sign in with this username:</p>
      <p class="mono" id="approved-login"></p>
      <div id="approved-code-row" hidden>
        <p>One-time activation code:</p>
        <p class="mono" id="approved-code"></p>
        <p class="muted">Write the code down now — it is shown only once.</p>
      </div>
    </div>
  </section>

  <section id="join-rejected" hidden>
    <h2>Request declined</h2>
    <p id="rejected-reason"></p>
    <p class="muted">Ask your teacher for help, or send a new request with a name your teacher will recognize.</p>
  </section>

  <section id="join-merged" hidden>
    <h2>You're in!</h2>
    <p>Your teacher linked this request to your student record: <strong id="merged-name"></strong>.</p>
  </section>

  <section id="join-closed"__CLOSED_HIDDEN__>
    <h2>Joining is closed</h2>
    <p>This class is not accepting new students right now. Ask your teacher for a fresh join link.</p>
  </section>

  <p id="join-network-hint" class="hint"__HINT_HIDDEN__>This link only works on the school network. Open it at school (or on the school Wi-Fi); if you are already there, ask your teacher for the class link again.</p>

  <footer>AnkiTov · only what you type here is sent to your teacher</footer>
</main>
<script src="/join/join.js" defer></script>
</body>
</html>
"#;

const MESSAGE_TEMPLATE: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>__TITLE__ — AnkiTov</title>
<style>
  body { margin: 0; min-height: 100vh; background: #f7f5f0; color: #1d2b24; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif; font-size: 17px; line-height: 1.5; display: flex; align-items: flex-start; justify-content: center; padding: 1rem; }
  .card { width: 100%; max-width: 30rem; background: #fff; border-radius: 1rem; padding: 1.25rem; box-shadow: 0 1px 2px rgba(0,0,0,.06), 0 8px 24px rgba(0,0,0,.06); margin-top: 0.5rem; }
  .brand { font-size: 0.85rem; font-weight: 700; letter-spacing: 0.04em; text-transform: uppercase; color: #2f6f4f; margin-bottom: 0.5rem; }
  h1 { font-size: 1.4rem; line-height: 1.25; margin: 0 0 0.5rem; }
  p { margin: 0 0 0.75rem; color: #3d4b44; }
</style>
</head>
<body>
<main class="card">
  <div class="brand">AnkiTov</div>
  <h1>__TITLE__</h1>
  <p>__MESSAGE__</p>
</main>
</body>
</html>
"#;

fn message_page(status: StatusCode, title: &str, message: &str) -> Response {
    let html = MESSAGE_TEMPLATE
        .replace("__TITLE__", &escape_html(title))
        .replace("__MESSAGE__", &escape_html(message));
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}
