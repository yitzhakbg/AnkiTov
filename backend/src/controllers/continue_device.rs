//! "Continue on your own device" (T-327 Task 3).
//!
//! A student keeps practicing the same collection in Anki desktop, AnkiDroid
//! or AnkiMobile, synced against the school's self-hosted sync server (no
//! AnkiWeb). This controller serves:
//!
//! - `GET /continue` — the student page (root route, like `/join/{code}`);
//!   all copy and behavior live in `/continue/continue.js` (CSP: no inline
//!   script, no `on*` handlers). `lang`/`dir` come from `app_settings.locale`.
//! - `GET /api/v1/me/sync` — the signed-in student's server URL + sync
//!   username and whether a password has been made (`password_set`). Never
//!   includes the password itself. Creates the account lazily, so students
//!   enrolled before T-327 get one on first visit. `enabled: false` until the
//!   school sets `app_settings.sync_url` — the formerly dead store made real.
//! - `POST /api/v1/me/sync/password` — issue a new password and return it
//!   (`Cache-Control: no-store`). The password is stored AES-256-GCM
//!   encrypted (`sync_accounts.password_enc`, key in a 0600 file outside the
//!   DB) so the student can see or copy it again; the sync server only ever
//!   gets its PBKDF2 hash.
//! - `GET /api/v1/me/sync/password` — show the current password again to the
//!   signed-in student (`Cache-Control: no-store`), so a lost password is
//!   not a lockout and a 16-symbol password never has to be memorised or
//!   typed twice. `409 {"status":"no_password"}` when none was made yet.
//!
//! All API routes need a session (Bearer or the HttpOnly cookie, with the
//! cookie's CSRF origin check) — see `middleware::auth::is_self_service_path`
//! — and are for `student` accounts only.
//!
//! Plan: `specs/plans/2026-12-21-classic-deck-sync.md` (Task 3).

use axum::extract::{Extension, State};
use axum::http::{header, StatusCode};
use loco_rs::{app::AppContext, prelude::*};

use crate::middleware::auth::{ensure_role, AuthUser};
use crate::services::{rate_limit, settings, sync_status, sync_user};

/// New passwords per student per hour. Each rotation rewrites the users file,
/// which restarts the sync server for the whole school, so a student (or a
/// stolen session) must not be able to keep it restarting.
pub const ROTATE_LIMIT: u32 = 5;
const ROTATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(3600);

/// API routes (mounted under `/api/v1`).
pub fn routes() -> Routes {
    Routes::new()
        .add("/me/sync", get(me_sync))
        .add(
            "/me/sync/password",
            get(reveal_password).post(rotate_password),
        )
}

async fn sync_url(db: &DatabaseConnection) -> Result<Option<String>> {
    Ok(settings::get(db, settings::KEY_SYNC_URL)
        .await?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

fn json_no_store(code: StatusCode, body: serde_json::Value) -> Response {
    (
        code,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        axum::Json(body),
    )
        .into_response()
}

fn sync_error(e: sync_user::SyncUserError) -> Error {
    tracing::error!("me/sync: {e}");
    Error::InternalServerError
}

/// `GET /api/v1/me/sync`
pub async fn me_sync(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
) -> Result<Response> {
    ensure_role(&user, &["student"])?;
    let Some(url) = sync_url(&ctx.db).await? else {
        return Ok(json_no_store(
            StatusCode::OK,
            serde_json::json!({ "enabled": false }),
        ));
    };
    let account = sync_user::ensure_account(&ctx.db, user.id)
        .await
        .map_err(sync_error)?;
    Ok(json_no_store(
        StatusCode::OK,
        serde_json::json!({
            "enabled": true,
            "sync_url": url,
            "username": account.username,
            "password_set": account.password_enc.is_some(),
            "last_sync": sync_status::last_sync_for(&account.username),
        }),
    ))
}

/// `POST /api/v1/me/sync/password` — issue a new password (the old one and
/// its hkey stop working once the sync server reloads the users file).
pub async fn rotate_password(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
) -> Result<Response> {
    ensure_role(&user, &["student"])?;
    let Some(url) = sync_url(&ctx.db).await? else {
        return Ok(json_no_store(
            StatusCode::CONFLICT,
            serde_json::json!({ "status": "sync_not_configured" }),
        ));
    };
    if let rate_limit::Decision::Limited { retry_after_secs } = rate_limit::hit(
        &format!("me-sync-rotate:{}", user.id),
        ROTATE_LIMIT,
        ROTATE_WINDOW,
    ) {
        let mut resp = json_no_store(
            StatusCode::TOO_MANY_REQUESTS,
            serde_json::json!({ "status": "rate_limited", "retry_after_secs": retry_after_secs }),
        );
        if let Ok(v) = header::HeaderValue::from_str(&retry_after_secs.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return Ok(resp);
    }
    let (account, password) = sync_user::rotate_password(&ctx.db, user.id)
        .await
        .map_err(sync_error)?;
    tracing::info!("me/sync: user {} generated a new sync password", user.id);
    Ok(json_no_store(
        StatusCode::OK,
        serde_json::json!({
            "sync_url": url,
            "username": account.username,
            "password": password,
        }),
    ))
}

/// `GET /api/v1/me/sync/password` — show the current password again to the
/// signed-in student (`Cache-Control: no-store`). Read-only on the sync
/// server: no rotation, no users-file rewrite, no server restart.
pub async fn reveal_password(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
) -> Result<Response> {
    ensure_role(&user, &["student"])?;
    let Some(url) = sync_url(&ctx.db).await? else {
        return Ok(json_no_store(
            StatusCode::CONFLICT,
            serde_json::json!({ "status": "sync_not_configured" }),
        ));
    };
    let Some((account, password)) = sync_user::reveal_password(&ctx.db, user.id)
        .await
        .map_err(sync_error)?
    else {
        return Ok(json_no_store(
            StatusCode::CONFLICT,
            serde_json::json!({ "status": "no_password" }),
        ));
    };
    tracing::info!("me/sync: user {} viewed their sync password", user.id);
    Ok(json_no_store(
        StatusCode::OK,
        serde_json::json!({
            "sync_url": url,
            "username": account.username,
            "password": password,
        }),
    ))
}

/// `GET /continue` — the student page.
pub async fn continue_page(State(ctx): State<AppContext>) -> Response {
    let locale = settings::get(&ctx.db, settings::KEY_LOCALE)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let (lang, dir) = page_lang(&locale);
    let html = PAGE_TEMPLATE
        .replace("__LANG__", lang)
        .replace("__DIR__", dir);
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response()
}

/// `GET /continue/continue.js`
pub async fn continue_js() -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        include_str!("../../resources/continue/continue.js"),
    )
        .into_response()
}

/// The page ships en / he / ar; anything else renders in English.
pub fn page_lang(locale: &str) -> (&'static str, &'static str) {
    match locale
        .trim()
        .to_ascii_lowercase()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
    {
        "he" | "iw" => ("he", "rtl"),
        "ar" => ("ar", "rtl"),
        _ => ("en", "ltr"),
    }
}

/// Static page; every string is filled by `continue.js` from its `{en,he,ar}`
/// table via `textContent` (the English here is only the no-JS fallback).
const PAGE_TEMPLATE: &str = r#"<!DOCTYPE html>
<html lang="__LANG__" dir="__DIR__">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>Continue on your own device — AnkiTov</title>
<style>
  :root { color-scheme: light; }
  * { box-sizing: border-box; }
  [hidden] { display: none !important; }
  html, body { margin: 0; padding: 0; }
  body {
    min-height: 100vh; background: #f7f5f0; color: #1d2b24;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
    font-size: 17px; line-height: 1.5;
    display: flex; align-items: flex-start; justify-content: center; padding: 1rem;
  }
  .card {
    width: 100%; max-width: 34rem; background: #fff; border-radius: 1rem;
    padding: 1.25rem 1.25rem 1.5rem; box-shadow: 0 1px 2px rgba(0,0,0,.06), 0 8px 24px rgba(0,0,0,.06);
    margin-top: 0.5rem;
  }
  .brand { font-size: 0.85rem; font-weight: 700; letter-spacing: 0.04em; text-transform: uppercase; color: #2f6f4f; margin-bottom: 0.5rem; }
  h1 { font-size: 1.5rem; line-height: 1.25; margin: 0 0 0.5rem; }
  h2 { font-size: 1.15rem; line-height: 1.3; margin: 1.25rem 0 0.5rem; }
  p { margin: 0 0 0.75rem; }
  .lede, .muted, footer { color: #5a6a62; }
  .muted { font-size: 0.92rem; }
  label, .label { display: block; font-weight: 600; margin: 0.5rem 0 0.35rem; }
  input {
    width: 100%; font-size: 16px; min-height: 48px; padding: 0.65rem 0.8rem;
    border: 1px solid #b9c5be; border-radius: 0.6rem; background: #fff; color: inherit; margin-bottom: 0.6rem;
  }
  input:focus { outline: 2px solid #2f6f4f; outline-offset: 1px; border-color: #2f6f4f; }
  button {
    min-height: 44px; font-size: 16px; font-weight: 600; cursor: pointer;
    background: #2f6f4f; color: #fff; border: 0; border-radius: 0.6rem; padding: 0.55rem 1rem;
  }
  button.wide { width: 100%; }
  button.ghost { background: #eef4f0; color: #1d2b24; }
  .stack { display: flex; flex-direction: column; gap: 0.5rem; margin-bottom: 0.6rem; }
  button:disabled { opacity: 0.6; cursor: default; }
  .row { display: flex; gap: 0.5rem; align-items: stretch; margin-bottom: 0.6rem; }
  .mono {
    flex: 1; font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 1.05rem; font-weight: 700;
    background: #eef4f0; border-radius: 0.5rem; padding: 0.6rem 0.75rem; word-break: break-all; direction: ltr; text-align: left;
  }
  .error { color: #a3241c; font-weight: 600; }
  .hint { font-size: 0.9rem; background: #fff7e0; border: 1px solid #ecd28a; border-radius: 0.6rem; padding: 0.6rem 0.75rem; margin-top: 0.75rem; }
  .tabs { display: flex; gap: 0.4rem; flex-wrap: wrap; margin-bottom: 0.5rem; }
  .tabs button { background: #eef4f0; color: #1d2b24; }
  .tabs button[aria-selected="true"] { background: #2f6f4f; color: #fff; }
  ol { padding-inline-start: 1.4rem; margin: 0 0 0.5rem; }
  li { margin-bottom: 0.4rem; }
  .spinner { width: 1.6rem; height: 1.6rem; border-radius: 50%; border: 3px solid #cfe0d6; border-top-color: #2f6f4f; animation: spin 0.9s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }
  footer { font-size: 0.8rem; margin-top: 1.25rem; text-align: center; }
</style>
</head>
<body>
<main class="card" id="continue-app">
  <div class="brand">AnkiTov</div>
  <h1 data-k="title">Continue on your own device</h1>
  <p class="lede" data-k="lede">Keep practicing the same cards in Anki on your computer or phone.</p>

  <div id="loading"><div class="spinner"></div></div>
  <noscript><p class="error">This page needs JavaScript.</p></noscript>

  <form id="login" hidden novalidate>
    <p class="muted" data-k="signInLede"></p>
    <label for="login-user" data-k="loginUser"></label>
    <input id="login-user" type="text" autocomplete="username" autocapitalize="none" spellcheck="false" required>
    <label for="login-pw" data-k="loginPw"></label>
    <input id="login-pw" type="password" autocomplete="current-password" required>
    <p class="error" id="login-err" hidden></p>
    <button class="wide" type="submit" data-k="signIn"></button>
  </form>

  <section id="off" hidden>
    <p class="hint" data-k="notEnabled"></p>
  </section>

  <section id="ready" hidden>
    <h2 data-k="yourAccount"></h2>
    <span class="label" data-k="serverUrl"></span>
    <div class="row"><div class="mono" id="v-url"></div><button type="button" class="ghost" data-copy="v-url" data-k="copy"></button></div>
    <span class="label" data-k="username"></span>
    <div class="row"><div class="mono" id="v-user"></div><button type="button" class="ghost" data-copy="v-user" data-k="copy"></button></div>
    <span class="label" data-k="password"></span>
    <p class="muted" id="pw-state"></p>
    <div class="row" id="pw-row" hidden><div class="mono" id="v-pw"></div><button type="button" class="ghost" data-copy="v-pw" data-k="copy"></button></div>
    <p class="hint" id="pw-hint" data-k="pwHint" hidden></p>
    <div class="stack">
      <button type="button" class="wide ghost" id="pw-show" data-k="pwShow" hidden></button>
      <button type="button" class="wide ghost" id="copy-all" data-k="copyAll" hidden></button>
      <button type="button" class="wide" id="pw-btn"></button>
    </div>
    <p class="muted" id="copy-note" hidden></p>
    <p class="error" id="pw-err" hidden></p>

    <h2 data-k="setup"></h2>
    <div class="tabs" role="tablist" id="tabs">
      <button type="button" role="tab" data-os="desktop" data-k="osDesktop"></button>
      <button type="button" role="tab" data-os="android" data-k="osAndroid"></button>
      <button type="button" role="tab" data-os="ios" data-k="osIos"></button>
    </div>
    <ol id="steps"></ol>
    <p class="hint" data-k="oneDevice"></p>
  </section>

  <footer>AnkiTov</footer>
</main>
<script src="/continue/continue.js"></script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::page_lang;

    #[test]
    fn rtl_for_he_and_ar_only() {
        assert_eq!(page_lang("he"), ("he", "rtl"));
        assert_eq!(page_lang("he-IL"), ("he", "rtl"));
        assert_eq!(page_lang("ar"), ("ar", "rtl"));
        assert_eq!(page_lang("en-US"), ("en", "ltr"));
        assert_eq!(page_lang("de"), ("en", "ltr"));
        assert_eq!(page_lang(""), ("en", "ltr"));
    }
}
