//! Integration tests for the dashboard UI.

use loco_rs::testing;

#[tokio::test]
async fn dashboard_index_returns_html() {
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        let resp = server.get("/dashboard/").await;
        assert_eq!(resp.status_code(), 200, "dashboard index should return 200");

        let body = resp.text();
        assert!(
            body.contains("AnkiTov"),
            "dashboard should contain AnkiTov branding"
        );
        assert!(
            body.contains("Management Console"),
            "dashboard should contain Management Console title"
        );
        assert!(
            body.contains("Dashboard"),
            "dashboard should contain Dashboard nav"
        );
        assert!(
            body.contains("Decks"),
            "dashboard should contain Decks section"
        );
    })
    .await;
}

#[tokio::test]
async fn dashboard_health_returns_ok() {
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        let resp = server.get("/dashboard/health").await;
        assert_eq!(
            resp.status_code(),
            200,
            "dashboard health should return 200"
        );
        assert!(
            resp.text().contains("OK"),
            "health endpoint should return OK"
        );
    })
    .await;
}

#[tokio::test]
async fn api_health_returns_json() {
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        let resp = server.get("/api/v1/health").await;
        assert_eq!(resp.status_code(), 200, "API health should return 200");

        let body = resp.text();
        assert!(body.contains(r#""ok""#), "should return status ok");
        assert!(body.contains("ankitov"), "should mention service name");
    })
    .await;
}

// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// T-249b — Content-Security-Policy (ENFORCING, server-computed hashes)
//
// The dashboard ships an enforcing `Content-Security-Policy` whose
// `script-src` lists a `sha256-…` hash for every inline `<script>` block and
// every inline event-handler value present in the dashboard sources. An
// injected script or handler whose text is not on that list cannot execute.
//
// The hashes are computed from the embedded sources at startup, never from the
// response body: hashing the body would let a reflected-XSS payload hash
// itself into the policy.
//
// These tests re-derive the hashes from the *served* HTML with their own
// parser and base64 encoder and require every one of them to be present in the
// header, so adding an inline script without re-deriving the policy fails here
// rather than silently at runtime. `scripts/qa/xss_probe.py` is the
// independent browser-side oracle for "an injected inline script is blocked".
// ---------------------------------------------------------------------------

use sha2::{Digest, Sha256};

/// Standard-alphabet, padded base64 — the encoding a CSP `sha256-…` source
/// uses.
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
/// ones the console emits from JavaScript template literals.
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

/// The source-expressions of the `script-src` directive.
fn script_src_tokens(policy: &str) -> Vec<String> {
    policy
        .split(';')
        .map(str::trim)
        .find(|directive| directive.starts_with("script-src"))
        .unwrap_or_else(|| panic!("CSP must carry a script-src directive: {policy}"))
        .split_whitespace()
        .skip(1)
        .map(str::to_string)
        .collect()
}

fn enforcing_policy(headers: &axum::http::HeaderMap, path: &str) -> String {
    assert!(
        headers.get("content-security-policy-report-only").is_none(),
        "{path} must ship only the enforcing CSP once hashes cover the inline code"
    );
    headers
        .get("content-security-policy")
        .unwrap_or_else(|| panic!("{path} must carry the enforcing Content-Security-Policy"))
        .to_str()
        .unwrap_or_else(|_| panic!("{path} CSP header must be valid ASCII"))
        .to_string()
}

#[tokio::test]
async fn dashboard_html_routes_send_enforcing_csp() {
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        for path in [
            "/",
            "/dashboard",
            "/dashboard/",
            "/imp-console",
            "/setup",
            "/d/invite-id/token",
        ] {
            let resp = server.get(path).await;
            let policy = enforcing_policy(resp.headers(), path);
            // The rest of the T-249 policy survives the flip to enforcement.
            // Styles and images are deliberately loose (see the middleware
            // docs); script-src is the one directive pinned to hashes.
            for directive in [
                "default-src 'self'",
                "style-src 'self' 'unsafe-inline'",
                "img-src 'self' data:",
                "object-src 'none'",
                "base-uri 'none'",
                "form-action 'self'",
                "frame-ancestors 'none'",
            ] {
                assert!(
                    policy.contains(directive),
                    "{path}: CSP lost `{directive}`: {policy}"
                );
            }
            let tokens = script_src_tokens(&policy);
            assert!(
                tokens.iter().any(|token| token == "'self'"),
                "{path}: script-src must keep 'self' for the external scripts"
            );
            for forbidden in ["'unsafe-inline'", "'unsafe-eval'", "*", "data:", "http:"] {
                assert!(
                    !tokens.iter().any(|token| token == forbidden),
                    "{path}: script-src must not allow {forbidden}: {policy}"
                );
            }
        }
    })
    .await;
}

#[tokio::test]
async fn csp_hashes_cover_every_inline_script_and_handler() {
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        // Every page that carries inline code must be fully covered.
        for path in [
            "/dashboard/",
            "/imp-console",
            "/setup",
            "/d/invite-id/token",
        ] {
            let resp = server.get(path).await;
            assert_eq!(resp.status_code(), 200, "{path} should serve its page");
            let policy = enforcing_policy(resp.headers(), path);
            let body = resp.text();
            let tokens = script_src_tokens(&policy);

            let scripts = inline_script_bodies(&body);
            assert!(
                !scripts.is_empty(),
                "{path} must carry an inline <script> block — otherwise this test proves nothing"
            );
            for (index, script) in scripts.iter().enumerate() {
                let hash = csp_hash(script);
                assert!(
                    tokens.contains(&hash),
                    "{path}: inline script #{index} ({len} bytes) is not in script-src. \
                     The policy is derived from the embedded sources, so this means the \
                     served HTML and `include_str!` have drifted, or the hash list is stale.",
                    len = script.len()
                );
            }

            for value in inline_handler_values(&body) {
                assert!(
                    !value.contains("${"),
                    "{path}: inline handler `{value}` is built by runtime interpolation, so \
                     its text is not stable and cannot be hashed. Convert it to a `data-*` \
                     attribute plus a delegated listener."
                );
                let hash = csp_hash(&value);
                assert!(
                    tokens.contains(&hash),
                    "{path}: inline handler value `{value}` is not in script-src"
                );
            }

            // With inline handlers in play the policy must opt into
            // `'unsafe-hashes'`, otherwise browsers ignore the hashes on
            // attributes and block every handler on the page.
            if !inline_handler_values(&body).is_empty() {
                assert!(
                    tokens.iter().any(|token| token == "'unsafe-hashes'"),
                    "{path}: inline handlers remain, so script-src needs 'unsafe-hashes'"
                );
            }
        }
    })
    .await;
}

#[tokio::test]
async fn non_html_routes_do_not_send_csp() {
    testing::request::request::<backend::App, _, _>(|server, _ctx| async move {
        for path in [
            "/api/v1/health",
            "/dashboard/health",
            "/dashboard/i18n.js",
            "/dashboard/locales/en-US.json",
        ] {
            let resp = server.get(path).await;
            for header in [
                "content-security-policy",
                "content-security-policy-report-only",
            ] {
                assert!(
                    resp.headers().get(header).is_none(),
                    "{path} is not HTML and must not carry {header}"
                );
            }
        }
    })
    .await;
}
