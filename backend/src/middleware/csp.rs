//! Content-Security-Policy middleware — **enforcing**, with server-computed
//! hashes for the inline code the dashboard ships (T-249b).
//!
//! The dashboard is served from the relay's own origin and loads every script
//! from `/dashboard/*`, so the policy below is the tight one: nothing but
//! same-origin resources, no plugins, no `<base>` rewriting, and no framing.
//!
//! ## Why hashes rather than a build step
//!
//! The console (`imp-console.html`) is a single ~7k-line file with one large
//! inline `<script>` block plus a tail of static inline `onclick=` handlers.
//! An enforcing `script-src 'self'` alone would block all of them, i.e. the
//! whole UI. Rather than introduce a bundler (the lanes keep editing these
//! HTML files directly), the middleware hashes the inline code **from the
//! embedded sources** at first use and lists every hash in `script-src`:
//!
//! * each inline `<script>` body → `'sha256-…'`;
//! * each inline handler *value* → `'sha256-…'`, which the browser only
//!   honours when `'unsafe-hashes'` is also present.
//!
//! The hashes are computed once from `include_str!` constants, never from the
//! response body: hashing the body at request time would let a reflected-XSS
//! payload hash itself into the policy and execute. Unknown inline code is
//! therefore fail-closed — a `<script>` appended to a resource file without a
//! process restart is blocked, and restart re-derives the policy.
//!
//! `'unsafe-hashes'` is not `'unsafe-inline'`: it authorises *exactly* the
//! listed attribute texts. An injected `onerror="alert(1)"` hashes differently
//! and is blocked, which `scripts/qa/xss_probe.py` verifies in a real browser.
//!
//! ## Why `style-src` still allows `'unsafe-inline'`
//!
//! Scripts are the only vector that executes code, so they are hash-locked.
//! Styles are not: the two dashboards ship 380 inline `style="…"` attributes
//! (207 distinct) and four `<style>` blocks, and 9 of those attribute values
//! are built by runtime interpolation (`width:${pct}%`), so their text is not
//! stable and cannot be hashed at all. Browser support for hashed *style*
//! attributes is also inconsistent. Restricting `style-src` would therefore
//! either break the layout or add ~11 KB of policy for no execution primitive,
//! so it stays `'unsafe-inline'`. `img-src` needs `data:` for the inline
//! SVG logos (`index.html`, `imp-console.html`).
//!
//! ## Flipping to report-only
//!
//! `csp.enforce` in the Loco `settings:` block selects the header:
//!
//! ```yaml
//! settings:
//!   csp:
//!     enforce: true # default; false sends the SAME policy report-only
//! ```
//!
//! `false` emits `Content-Security-Policy-Report-Only` with the full hashed
//! policy, so a release can watch the violation stream without blocking
//! anything.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use axum::{
    extract::{Request, State},
    http::{header, HeaderName, HeaderValue},
    middleware::Next,
    response::Response,
};
use sha2::{Digest, Sha256};

/// The dashboard documents whose inline code the policy authorises.
///
/// `include_str!` (not a runtime read) keeps the source of truth the same file
/// the controllers serve, so a hash can never describe a stale copy.
const DASHBOARD_SOURCES: [&str; 4] = [
    include_str!("../../resources/dashboard/index.html"),
    include_str!("../../resources/dashboard/imp-console.html"),
    include_str!("../../resources/dashboard/setup.html"),
    include_str!("../../resources/dashboard/first-login.html"),
];

/// Enforcing header name; `http` exposes no constant for it.
const ENFORCING_HEADER: &str = "content-security-policy";
/// Report-only header name.
const REPORT_ONLY_HEADER: &str = "content-security-policy-report-only";

/// Policy value shipped on HTML responses, computed once per process.
///
/// * `default-src 'self'` — no third-party origins at all.
/// * `script-src 'self' 'unsafe-hashes' 'sha256-…'…` — same-origin scripts
///   plus exactly the inline bodies/handlers that ship with the dashboard.
/// * `style-src 'self' 'unsafe-inline'` — inline `style=` attributes and
///   `<style>` blocks, which cannot execute (see the module docs).
/// * `img-src 'self' data:` — same-origin images plus the inline SVG logos.
/// * `object-src 'none'` — no Flash/Java/PDF plugin objects.
/// * `base-uri 'none'` — an injected `<base>` cannot re-point relative URLs.
/// * `form-action 'self'` — a form cannot post to a third-party origin
///   (`form-action` does not inherit from `default-src`).
/// * `frame-ancestors 'none'` — the served dashboard cannot be framed at all,
///   which is the strictest possible clickjacking answer and what T-249
///   shipped. Note for a future change: `index.html` embeds `/imp-console` in a
///   same-origin iframe (`#section-imp`), but that document is *not* routed —
///   `after_routes` serves `imp_console` at `/`, `/dashboard`, `/dashboard/` and
///   `/imp-console` (07d8f593b), so nothing served today frames anything. If
///   `index.html` is ever re-registered, relax this to `'self'` or the console
///   panel renders blank.
fn policy_value() -> &'static str {
    static POLICY: OnceLock<String> = OnceLock::new();
    POLICY.get_or_init(build_policy)
}

/// Styles are inline by construction; see the module docs for why they are not
/// hashed. `'unsafe-inline'` here authorises styles only, never script.
const STYLE_SRC: &str = "style-src 'self' 'unsafe-inline'";
/// Both dashboards inline their logo as `data:image/svg+xml;base64,…`.
const IMG_SRC: &str = "img-src 'self' data:";

/// Build the policy string from the embedded dashboard sources.
fn build_policy() -> String {
    let mut hashes: BTreeSet<String> = BTreeSet::new();
    let mut handler_count = 0usize;

    for html in DASHBOARD_SOURCES {
        for body in inline_script_bodies(html) {
            hashes.insert(csp_hash(&body));
        }
        for value in inline_handler_values(html) {
            hashes.insert(csp_hash(&value));
            handler_count += 1;
        }
    }

    let mut script_src = String::from("script-src 'self'");
    if handler_count > 0 {
        // Only meaningful when handler hashes are listed, and only ever
        // authorises the exact attribute texts hashed above.
        script_src.push_str(" 'unsafe-hashes'");
    }
    for hash in &hashes {
        script_src.push(' ');
        script_src.push_str(hash);
    }

    format!(
        "default-src 'self'; {script_src}; {STYLE_SRC}; {IMG_SRC}; object-src 'none'; \
base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    )
}

/// Standard-alphabet, padded base64 — the encoding a CSP `sha256-…` source
/// uses.
///
/// Hand-rolled rather than adding `base64` to the crate graph: `Cargo.toml` is
/// shared working-copy state and the encoder is a dozen lines.
fn csp_b64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// A CSP source expression for one inline text.
fn csp_hash(text: &str) -> String {
    format!("'sha256-{}'", csp_b64(&Sha256::digest(text.as_bytes())))
}

/// Bodies of every inline `<script>` element. Blocks with `src=` are external
/// and already covered by `'self'`.
fn inline_script_bodies(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(open) = lower[cursor..].find("<script") {
        let tag_start = cursor + open;
        let Some(gt) = lower[tag_start..].find('>') else {
            break;
        };
        let body_start = tag_start + gt + 1;
        let Some(close) = lower[body_start..].find("</script>") else {
            break;
        };
        let attrs = &lower[tag_start + "<script".len()..tag_start + gt];
        if !attrs.contains("src=") {
            out.push(html[body_start..body_start + close].to_string());
        }
        cursor = body_start + close + "</script>".len();
    }
    out
}

/// Values of every inline event-handler attribute (`on…="…"`), including the
/// ones the console's JavaScript templates emit.
fn inline_handler_values(html: &str) -> Vec<String> {
    let bytes = html.as_bytes();
    let mut out = Vec::new();
    let mut i = 1usize;
    while i < bytes.len() {
        let boundary = matches!(
            bytes[i - 1],
            b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'"' | b'\''
        );
        if !boundary || bytes[i] != b'o' || bytes.get(i + 1) != Some(&b'n') {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
            j += 1;
        }
        if j == i + 2 {
            i += 1;
            continue;
        }
        let mut k = j;
        while k < bytes.len() && matches!(bytes[k], b' ' | b'\t' | b'\r' | b'\n') {
            k += 1;
        }
        if bytes.get(k) != Some(&b'=') {
            i = j;
            continue;
        }
        let mut v = k + 1;
        while v < bytes.len() && matches!(bytes[v], b' ' | b'\t' | b'\r' | b'\n') {
            v += 1;
        }
        if bytes.get(v) == Some(&b'"') {
            let value_start = v + 1;
            if let Some(end) = html[value_start..].find('"') {
                out.push(html[value_start..value_start + end].to_string());
                i = value_start + end + 1;
                continue;
            }
        }
        i = j;
    }
    out
}

/// Whether `csp.enforce` is on (the default) in the Loco `settings:` block.
///
/// Absent block, absent key, or a non-boolean value all mean "enforce": the
/// secure state is the default, and only an explicit `false` downgrades the
/// header to report-only.
pub fn enforcement_enabled(settings: Option<&serde_json::Value>) -> bool {
    settings
        .and_then(|settings| settings.get("csp"))
        .and_then(|csp| csp.get("enforce"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

/// The header a [`csp`] layer attaches: name and pre-built value.
///
/// Cloned into every HTML response, so the policy string is built once (see
/// [`policy_value`]) instead of per request.
#[derive(Clone)]
pub struct CspPolicy {
    header: HeaderName,
    value: HeaderValue,
}

impl CspPolicy {
    /// Build the policy for the requested mode.
    ///
    /// `enforce = true` sends `Content-Security-Policy` with the full hashed
    /// policy; `false` sends the SAME policy as
    /// `Content-Security-Policy-Report-Only` (violations are the canary).
    pub fn new(enforce: bool) -> Self {
        let header = HeaderName::from_static(if enforce {
            ENFORCING_HEADER
        } else {
            REPORT_ONLY_HEADER
        });
        // ASCII by construction (directives, base64 hashes); an invalid value
        // would be a bug in `build_policy`, which the unit tests cover.
        let value = HeaderValue::from_static(policy_value());
        Self { header, value }
    }
}

/// Attach the CSP to every `text/html` response.
///
/// Applied as a router-wide `axum::middleware::from_fn_with_state` layer in
/// `App::after_routes`, so it covers the public dashboard entry points
/// (`/`, `/dashboard`, `/imp-console`, `/setup`, `/d/{invite}/{token}`) as well
/// as anything a controller returns as HTML later. Non-HTML responses (JSON,
/// `i18n.js`, static CSS, health probes) are passed through untouched — a CSP
/// on a JSON body is noise, and the tests pin that.
///
/// This middleware never mutates the request and never fails: if the response
/// is not HTML, or already carries the header (a controller may be more
/// specific), it is returned as-is.
pub async fn csp(State(policy): State<CspPolicy>, req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;

    if !is_html(&response) || response.headers().contains_key(&policy.header) {
        return response;
    }
    response
        .headers_mut()
        .insert(policy.header.clone(), policy.value.clone());
    response
}

/// Whether a response body should be treated as an HTML document.
fn is_html(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            let value = value.trim_start().to_ascii_lowercase();
            value.starts_with("text/html")
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of one directive (`script-src …` up to the next `;`).
    fn directive(policy: &str, name: &str) -> String {
        policy
            .split(';')
            .map(str::trim)
            .find(|part| part.split(' ').next() == Some(name))
            .unwrap_or_else(|| panic!("policy must carry a {name} directive: {policy}"))
            .to_string()
    }

    #[test]
    fn script_src_allows_no_arbitrary_inline_code() {
        // Only `script-src` matters here: it is the one directive that can
        // execute. `'unsafe-hashes'` is intentionally allowed, because it
        // authorises only the listed attribute texts.
        let script_src = directive(policy_value(), "script-src");
        for forbidden in ["'unsafe-inline'", "'unsafe-eval'", "*", "data:", "http:"] {
            assert!(
                !script_src.contains(forbidden),
                "script-src must not allow {forbidden}: {script_src}"
            );
        }
        for token in script_src.split(' ').skip(1) {
            assert!(
                token == "'self'" || token == "'unsafe-hashes'" || token.starts_with("'sha256-"),
                "script-src must only carry 'self', 'unsafe-hashes' and hashes, found {token}"
            );
        }
    }

    #[test]
    fn styles_and_images_stay_usable_without_unlocking_script() {
        let policy = policy_value();
        // 380 inline style attributes and 9 runtime-interpolated ones cannot be
        // hashed; `'unsafe-inline'` in style-src does not execute script.
        assert_eq!(
            directive(policy, "style-src"),
            "style-src 'self' 'unsafe-inline'"
        );
        assert_eq!(directive(policy, "img-src"), "img-src 'self' data:");
        // `default-src` must not become the loose fallback for script.
        assert_eq!(directive(policy, "default-src"), "default-src 'self'");
    }

    #[test]
    fn policy_pins_the_directives() {
        for directive in [
            "default-src 'self'",
            "script-src 'self'",
            "style-src 'self' 'unsafe-inline'",
            "img-src 'self' data:",
            "object-src 'none'",
            "base-uri 'none'",
            "form-action 'self'",
            "frame-ancestors 'none'",
        ] {
            assert!(
                policy_value().contains(directive),
                "policy must contain {directive}"
            );
        }
    }

    #[test]
    fn policy_hashes_every_embedded_inline_script() {
        let policy = policy_value();
        for html in DASHBOARD_SOURCES {
            for body in inline_script_bodies(html) {
                let hash = csp_hash(&body);
                assert!(policy.contains(&hash), "missing hash for inline script");
            }
        }
    }

    #[test]
    fn enforcement_flag_defaults_to_true() {
        assert!(enforcement_enabled(None));
        assert!(enforcement_enabled(Some(&serde_json::json!({}))));
        assert!(enforcement_enabled(Some(&serde_json::json!({"csp": {}}))));
        assert!(enforcement_enabled(Some(
            &serde_json::json!({"csp": {"enforce": true}})
        )));
        assert!(enforcement_enabled(Some(
            &serde_json::json!({"csp": {"enforce": "no"}})
        )));
    }

    #[test]
    fn enforcement_flag_can_be_disabled() {
        assert!(!enforcement_enabled(Some(
            &serde_json::json!({"csp": {"enforce": false}})
        )));
    }

    #[test]
    fn enforcing_layers_use_the_matching_header_name() {
        let enforcing = CspPolicy::new(true);
        assert_eq!(enforcing.header.as_str(), ENFORCING_HEADER);
        let report_only = CspPolicy::new(false);
        assert_eq!(report_only.header.as_str(), REPORT_ONLY_HEADER);
        assert_eq!(enforcing.value, report_only.value);
    }

    #[test]
    fn base64_matches_known_vectors() {
        // Buffer sizes on either side of a padding boundary.
        assert_eq!(csp_b64(b""), "");
        assert_eq!(csp_b64(b"f"), "Zg==");
        assert_eq!(csp_b64(b"fo"), "Zm8=");
        assert_eq!(csp_b64(b"foo"), "Zm9v");
        assert_eq!(csp_b64(b"foob"), "Zm9vYg==");
        assert_eq!(csp_b64(b"fooba"), "Zm9vYmE=");
        assert_eq!(csp_b64(b"foobar"), "Zm9vYmFy");
    }
}
