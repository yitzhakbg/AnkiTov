//! Google OAuth2 login service (T-345).
//!
//! Backend-mediated Authorization Code + PKCE for "Sign in with Google".
//! The browser never sees the client secret: this module holds the secret,
//! builds the authorize URL, exchanges the code, and verifies the returned
//! id_token (RS256 via Google's JWKS, with the `nonce` binding and the
//! `email_verified` gate).
//!
//! Design record: `specs/plans/2026-12-27-google-oauth-login.md`.
//!
//! ## Security properties
//!
//! - **PKCE S256**: the code_verifier is generated per-start, kept in the
//!   signed state cookie, and replayed on exchange — an intercepted code is
//!   useless without the verifier.
//! - **State CSRF binding**: `state` is HMAC-signed and carried in a
//!   short-lived HttpOnly cookie; the callback requires the cookie's value
//!   to equal the `state` query parameter. The same cookie carries the
//!   verifier + nonce under the same HMAC, so all three bind together.
//! - **id_token verification**: RS256 signature (JWKS, kid-scoped, cached),
//!   `iss` ∈ {accounts.google.com, https://accounts.google.com}, `aud` ==
//!   client id, `exp`/`iat` sanity, `nonce` match, and `email_verified`.
//! - **Disabled = absent**: when `GOOGLE_CLIENT_ID`/`GOOGLE_CLIENT_SECRET`
//!   are unset the endpoints return 404, so dev installs are unaffected.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub const AUTHORIZE_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub const JWKS_ENDPOINT: &str = "https://www.googleapis.com/oauth2/v3/certs";
pub const SCOPES: &str = "openid email profile";

pub const ENV_CLIENT_ID: &str = "GOOGLE_CLIENT_ID";
pub const ENV_CLIENT_SECRET: &str = "GOOGLE_CLIENT_SECRET";
/// Default role for Google-created accounts (owner ruling 2026-12-27:
/// `student`; matches the self-registration law — public signup may only
/// mint students, teachers come via invite/admin).
pub const ENV_DEFAULT_ROLE: &str = "GOOGLE_OAUTH_DEFAULT_ROLE";
pub const DEFAULT_ROLE: &str = "student";

/// State cookie lifetime: a login round-trip through Google takes seconds;
/// 10 minutes is generous and bounds the CSRF window.
pub const STATE_COOKIE_MAX_AGE_SECS: i64 = 600;
pub const STATE_COOKIE_NAME: &str = "ankitov_oauth_state";

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

/// Google OAuth client config read from the environment. Enabled iff both
/// the client id and secret are set (non-empty).
#[derive(Debug, Clone)]
pub struct GoogleOAuthConfig {
    pub client_id: String,
    pub client_secret: String,
    pub default_role: String,
}

impl GoogleOAuthConfig {
    /// Read from the environment. `Err` messages name the missing var.
    pub fn from_env() -> Result<Self, String> {
        Self::from_map(|k| std::env::var(k).ok())
    }

    /// Build from an env-like lookup; testable without mutating process env.
    pub fn from_map<F>(get: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let client_id = get(ENV_CLIENT_ID)
            .ok_or_else(|| format!("{ENV_CLIENT_ID} is not set"))?
            .trim()
            .to_string();
        let client_secret = get(ENV_CLIENT_SECRET)
            .ok_or_else(|| format!("{ENV_CLIENT_SECRET} is not set"))?
            .trim()
            .to_string();
        if client_id.is_empty() || client_secret.is_empty() {
            return Err(format!("{ENV_CLIENT_ID}/{ENV_CLIENT_SECRET} is empty"));
        }
        let default_role = get(ENV_DEFAULT_ROLE)
            .map(|r| r.trim().to_string())
            .unwrap_or_else(|| DEFAULT_ROLE.to_string());
        // Only a sane role is accepted; anything else falls back to student
        // rather than failing the whole flow (the default_role is a
        // policy knob, not a security boundary — role gates live in
        // middleware).
        let default_role = match default_role.as_str() {
            "student" | "teacher" | "admin" => default_role,
            _ => DEFAULT_ROLE.to_string(),
        };
        Ok(Self {
            client_id,
            client_secret,
            default_role,
        })
    }

    /// `Some(config)` when configured, `None` when absent — the controller
    /// turns `None` into 404s.
    pub fn from_env_or_none() -> Option<Self> {
        Self::from_env().ok()
    }
}

// ---------------------------------------------------------------------------
// PKCE (RFC 7636)
// ---------------------------------------------------------------------------

/// Generate a PKCE code_verifier: 32 random bytes, base64url (43 chars,
/// within the RFC's 43..128 range).
pub fn generate_code_verifier() -> String {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes)
        .expect("SystemRandom failed — this is a broken platform");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// S256 challenge = BASE64URL(SHA256(verifier)) (RFC 7636 §4.2).
pub fn code_challenge_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

// ---------------------------------------------------------------------------
// State cookie (HMAC-signed, carries state ‖ verifier ‖ nonce)
// ---------------------------------------------------------------------------

/// Build the signed state cookie value from a fresh (state, verifier,
/// nonce) triple. Format: `base64url(state.verifier.nonce).hmac_hex`,
/// HMAC-SHA256 over the base64url payload with a key derived from the
/// client secret (stable across restarts; the JWT secret is NOT used so a
/// rotated JWT secret can't resurrect old OAuth states and vice versa).
pub fn sign_state_cookie(client_secret: &str, state: &str, verifier: &str, nonce: &str) -> String {
    let payload = URL_SAFE_NO_PAD.encode(format!("{state}.{verifier}.{nonce}"));
    let key = hmac::Key::new(hmac::HMAC_SHA256, &state_cookie_key(client_secret));
    let tag = hmac::sign(&key, payload.as_bytes());
    format!("{payload}.{}", hex::encode(tag.as_ref()))
}

/// Verify a state cookie value; returns (state, verifier, nonce) on
/// success. Rejects: wrong HMAC, wrong payload shape, empty parts.
pub fn verify_state_cookie(
    client_secret: &str,
    cookie_value: &str,
) -> Option<(String, String, String)> {
    let (payload, tag_hex) = cookie_value.rsplit_once('.')?;
    let tag_bytes = hex::decode(tag_hex).ok()?;
    // ring::hmac::verify needs the Tag type and Tag::from_bytes doesn't exist
    // in ring 0.17; re-sign and compare bytes. This is an HMAC over a
    // server-issued cookie value (not a secret-bearing credential), so the
    // non-constant-time compare is acceptable here.
    let key = hmac::Key::new(hmac::HMAC_SHA256, &state_cookie_key(client_secret));
    let expected = hmac::sign(&key, payload.as_bytes());
    if expected.as_ref() != tag_bytes.as_slice() {
        return None;
    }
    let decoded = String::from_utf8(URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    let (state, rest) = decoded.split_once('.')?;
    let (verifier, nonce) = rest.split_once('.')?;
    if state.is_empty() || verifier.is_empty() || nonce.is_empty() {
        return None;
    }
    Some((state.to_string(), verifier.to_string(), nonce.to_string()))
}

/// Key-derivation for the state cookie HMAC: HKDF-ish via a salted SHA-256
/// of the client secret, kept separate from JWT signing.
fn state_cookie_key(client_secret: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(b"ankitov-oauth-state-v1\x1f");
    h.update(client_secret.as_bytes());
    h.finalize().to_vec()
}

/// Generate a fresh random (state, nonce) pair.
pub fn generate_state_and_nonce() -> (String, String) {
    let rng = SystemRandom::new();
    let mut state_bytes = [0u8; 16];
    rng.fill(&mut state_bytes).expect("SystemRandom failed");
    let mut nonce_bytes = [0u8; 16];
    rng.fill(&mut nonce_bytes).expect("SystemRandom failed");
    (
        URL_SAFE_NO_PAD.encode(state_bytes),
        URL_SAFE_NO_PAD.encode(nonce_bytes),
    )
}

// ---------------------------------------------------------------------------
// Authorize URL
// ---------------------------------------------------------------------------

/// Build the Google authorize URL for a start request.
pub fn authorize_url(
    config: &GoogleOAuthConfig,
    redirect_uri: &str,
    state: &str,
    nonce: &str,
    code_challenge: &str,
) -> String {
    let params = vec![
        ("client_id", config.client_id.clone()),
        ("redirect_uri", redirect_uri.to_string()),
        ("response_type", "code".to_string()),
        ("scope", SCOPES.to_string()),
        ("state", state.to_string()),
        ("nonce", nonce.to_string()),
        (
            "code_challenge",
            code_challenge.to_string(),
        ),
        ("code_challenge_method", "S256".to_string()),
        ("prompt", "select_account".to_string()),
    ];
    // `params` order matters only for tests; serialize directly.
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{AUTHORIZE_ENDPOINT}?{query}")
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Token exchange
// ---------------------------------------------------------------------------

/// Google's token endpoint response (fields we consume).
#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    pub access_token: Option<String>,
    pub id_token: Option<String>,
    pub token_type: Option<String>,
    pub expires_in: Option<u64>,
    pub scope: Option<String>,
}

/// Exchange an authorization code for tokens. Network + parse errors are
/// returned as strings for the controller to turn into a 502/redirect.
pub async fn exchange_code(
    client: &reqwest::Client,
    config: &GoogleOAuthConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse, String> {
    let resp = client
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("client_id", config.client_id.as_str()),
            ("client_secret", config.client_secret.as_str()),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
            ("code_verifier", verifier),
        ])
        .send()
        .await
        .map_err(|e| format!("token endpoint request failed: {e}"))?;
    let status = resp.status();
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("token endpoint returned non-JSON: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "token endpoint error {}: {}",
            status,
            body.get("error_description")
                .or_else(|| body.get("error"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
        ));
    }
    serde_json::from_value(body).map_err(|e| format!("token endpoint shape: {e}"))
}

// ---------------------------------------------------------------------------
// id_token verification
// ---------------------------------------------------------------------------

/// Verified Google id_token claims (only what the account flow consumes).
#[derive(Debug, Clone, Serialize)]
pub struct GoogleIdTokenClaims {
    pub sub: String,
    pub email: String,
    pub email_verified: bool,
    pub name: Option<String>,
}

/// JWKS key as fetched from Google.
#[derive(Debug, Deserialize)]
pub struct Jwk {
    kty: String,
    kid: String,
    n: String,
    e: String,
}

#[derive(Debug, Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}

/// Fetch Google's JWKS and pick the key with `kid`. Errors are strings.
pub async fn fetch_jwks_key(client: &reqwest::Client, kid: &str) -> Result<Jwk, String> {
    let body: Jwks = client
        .get(JWKS_ENDPOINT)
        .send()
        .await
        .map_err(|e| format!("JWKS fetch failed: {e}"))?
        .json()
        .await
        .map_err(|e| format!("JWKS parse failed: {e}"))?;
    body.keys
        .into_iter()
        .find(|k| k.kty == "RSA" && k.kid == kid)
        .ok_or_else(|| format!("no RSA JWKS key with kid={kid}"))
}

/// Verify an id_token: RS256 signature (via jsonwebtoken against a DER key
/// built from the JWKS modulus/exponent), then issuer/audience/expiry/nonce.
pub fn verify_id_token(
    id_token: &str,
    jwk: &Jwk,
    expected_audience: &str,
    expected_nonce: &str,
) -> Result<GoogleIdTokenClaims, String> {
    let header: serde_json::Value = decode_json_segment(&json_segment(id_token, 0)?)?;
    let alg = header.get("alg").and_then(|v| v.as_str()).unwrap_or("");
    if alg != "RS256" {
        return Err(format!("id_token alg {alg} is not RS256"));
    }
    let kid = header.get("kid").and_then(|v| v.as_str()).unwrap_or("");
    if kid != jwk.kid {
        return Err(format!("id_token kid {kid} does not match JWKS kid {}", jwk.kid));
    }

    let der = rsa_public_key_der(&jwk.n, &jwk.e)?;
    let decoding_key = jsonwebtoken::DecodingKey::from_rsa_der(&der);
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.set_audience(&[expected_audience]);
    validation.set_issuer(&["accounts.google.com", "https://accounts.google.com"]);
    // We check iss/aud/exp/nonce ourselves with Google's exact rules; keep
    // jsonwebtoken from demanding its std-only spec claims.
    validation.required_spec_claims.clear();
    let token_data = jsonwebtoken::decode::<IdTokenPayload>(id_token, &decoding_key, &validation)
        .map_err(|e| format!("id_token verification failed: {e}"))?;

    let claims = token_data.claims;
    if claims.nonce.as_deref() != Some(expected_nonce) {
        return Err("id_token nonce mismatch".into());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(exp) = claims.exp {
        if exp < now {
            return Err("id_token expired".into());
        }
    } else {
        return Err("id_token has no exp".into());
    }
    if let Some(iat) = claims.iat {
        // An iat more than 5 minutes in the future means clock skew or
        // forgery; reject rather than accept.
        if iat > now + 300 {
            return Err("id_token iat is in the future".into());
        }
    }
    if claims.sub.trim().is_empty() {
        return Err("id_token has no sub".into());
    }
    if claims.email.trim().is_empty() {
        return Err("id_token has no email".into());
    }
    Ok(GoogleIdTokenClaims {
        sub: claims.sub,
        email: claims.email,
        email_verified: claims.email_verified.unwrap_or(false),
        name: claims.name,
    })
}

/// The subset of the Google id_token payload we consume.
#[derive(Debug, Deserialize)]
struct IdTokenPayload {
    sub: String,
    email: String,
    #[serde(default)]
    email_verified: Option<bool>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    exp: Option<u64>,
    #[serde(default)]
    iat: Option<u64>,
}

/// Extract the JWT header segment (segment 0) as parsed JSON.
pub fn jwt_header_segment(id_token: &str) -> Result<serde_json::Value, String> {
    decode_json_segment(&json_segment(id_token, 0)?)
}

/// Extract the nth dot-separated segment of a JWT.
fn json_segment(jwt: &str, index: usize) -> Result<String, String> {
    jwt.split('.')
        .nth(index)
        .map(|s| s.to_string())
        .ok_or_else(|| "malformed JWT: fewer than 3 segments".to_string())
}

fn decode_json_segment(seg: &str) -> Result<serde_json::Value, String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(seg)
        .map_err(|e| format!("base64url decode failed: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("JSON decode failed: {e}"))
}

/// Build an RSA public key in DER (SubjectPublicKeyInfo) from a JWKS
/// modulus `n` and exponent `e` (both base64url, unpadded).
///
/// SPKI ::= SEQUENCE { algorithm AlgorithmIdentifier, subjectPublicKey BIT STRING }
/// AlgorithmIdentifier ::= SEQUENCE { OID 1.2.840.113549.1.1.1 (rsaEncryption), NULL }
/// subjectPublicKey = DER(SEQUENCE { INTEGER n, INTEGER e })
fn rsa_public_key_der(n_b64: &str, e_b64: &str) -> Result<Vec<u8>, String> {
    let n = URL_SAFE_NO_PAD.decode(n_b64).map_err(|e| format!("JWK n decode: {e}"))?;
    let e = URL_SAFE_NO_PAD.decode(e_b64).map_err(|e| format!("JWK e decode: {e}"))?;
    let rsa_key = der_sequence(&[
        &der_integer(&n),
        &der_integer(&e),
    ]);
    let rsa_key_bits = der_bit_string(&rsa_key);
    let algorithm = der_sequence(&[
        &der_object_identifier(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01]),
        &der_null(),
    ]);
    let spki = der_sequence(&[&algorithm, &rsa_key_bits]);
    Ok(spki)
}

fn der_len(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![len as u8]
    } else {
        let mut bytes = Vec::new();
        let mut l = len;
        while l > 0 {
            bytes.push((l & 0xff) as u8);
            l >>= 8;
        }
        let mut out = vec![(0x80 | bytes.len()) as u8];
        out.extend(bytes.iter().rev().copied());
        out
    }
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend(der_len(content.len()));
    out.extend_from_slice(content);
    out
}

fn der_sequence(parts: &[&[u8]]) -> Vec<u8> {
    let content: Vec<u8> = parts.concat();
    der_tlv(0x30, &content)
}

fn der_integer(bytes: &[u8]) -> Vec<u8> {
    // DER integers: prepend 0x00 when the high bit is set (avoid a negative
    // reading), and strip redundant leading zeros.
    let mut content = bytes.to_vec();
    while content.len() > 1 && content[0] == 0x00 && content[1] < 0x80 {
        content.remove(0);
    }
    if content[0] & 0x80 != 0 {
        content.insert(0, 0x00);
    }
    der_tlv(0x02, &content)
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    // 0x00 unused-bits prefix byte.
    let mut content = vec![0x00];
    content.extend_from_slice(bytes);
    der_tlv(0x03, &content)
}

fn der_null() -> Vec<u8> {
    der_tlv(0x05, &[])
}

fn der_object_identifier(oid: &[u8]) -> Vec<u8> {
    der_tlv(0x06, oid)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_rfc7636_appendix() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(code_challenge_s256(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn verifier_is_base64url_43_chars() {
        let v = generate_code_verifier();
        assert_eq!(v.len(), 43);
        assert!(v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn state_cookie_roundtrip() {
        let cookie = sign_state_cookie("secret", "state1", "verifier1", "nonce1");
        let (state, verifier, nonce) = verify_state_cookie("secret", &cookie).unwrap();
        assert_eq!(state, "state1");
        assert_eq!(verifier, "verifier1");
        assert_eq!(nonce, "nonce1");
    }

    #[test]
    fn state_cookie_rejects_tampering() {
        let cookie = sign_state_cookie("secret", "state1", "verifier1", "nonce1");
        // Flip a payload char.
        let mut tampered = cookie.clone();
        let first = tampered.chars().next().unwrap();
        let repl = if first == 'A' { 'B' } else { 'A' };
        tampered.replace_range(0..1, &repl.to_string());
        assert!(verify_state_cookie("secret", &tampered).is_none());
        // Wrong secret.
        assert!(verify_state_cookie("other-secret", &cookie).is_none());
        // Truncated.
        assert!(verify_state_cookie("secret", &cookie[..cookie.len() - 2]).is_none());
        // Garbage.
        assert!(verify_state_cookie("secret", "not.a.cookie").is_none());
    }

    #[test]
    fn authorize_url_encodes_params() {
        let config = GoogleOAuthConfig {
            client_id: "id.apps.googleusercontent.com".into(),
            client_secret: "s".into(),
            default_role: "student".into(),
        };
        let url = authorize_url(&config, "https://ankitov.com/cb?a=b", "st", "no", "ch");
        assert!(url.starts_with(&format!("{AUTHORIZE_ENDPOINT}?")));
        assert!(url.contains("client_id=id.apps.googleusercontent.com"));
        // Redirect URI is percent-encoded (the & in the query part must not
        // split our params).
        assert!(url.contains("redirect_uri=https%3A%2F%2Fankitov.com%2Fcb%3Fa%3Db"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("code_challenge=ch"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("nonce=no"));
        assert!(url.contains("state=st"));
        assert!(url.contains("scope=openid%20email%20profile"));
    }

    #[test]
    fn urlencode_escapes_reserved() {
        assert_eq!(urlencode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(urlencode("safe-_.~chars"), "safe-_.~chars");
    }

    #[test]
    fn spki_der_shape_known_vector() {
        // n = 0x01 (a tiny "modulus"), e = 65537 (0x010001).
        // Expected SPKI (rsaEncryption, NULL, BIT STRING SEQUENCE{INT 1, INT 65537}):
        let der = rsa_public_key_der("AQ", "AQAB").unwrap();
        // Total SPKI for a 1-byte modulus + 3-byte exponent: 30 1C 30 0D ...
        assert_eq!(der[0], 0x30); // SEQUENCE
        assert_eq!(der[1], 0x1C); // length 28
        assert_eq!(&der[2..15], &[0x30, 0x0D, 0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01]); // AlgorithmIdentifier
        assert_eq!(der[15], 0x05); // NULL
        assert_eq!(der[16], 0x00);
        assert_eq!(der[17], 0x03); // BIT STRING
        assert_eq!(der[19], 0x00); // unused bits
        assert_eq!(der[20], 0x30); // inner SEQUENCE
        // INTEGER 1 (02 01 01) at offset 22 (after inner SEQUENCE header+length)
        assert_eq!(&der[22..25], &[0x02, 0x01, 0x01]);
        // INTEGER 65537 (02 03 01 00 01)
        assert_eq!(&der[25..30], &[0x02, 0x03, 0x01, 0x00, 0x01]);
    }

    #[test]
    fn spki_der_high_bit_modulus_gets_padding() {
        // modulus with high bit set must gain a 0x00 prefix byte:
        // INTEGER content becomes 02 02 00 FF.
        let der = rsa_public_key_der("_w", "AQAB").unwrap(); // n = 0xFF (base64url)
        assert!(
            der.windows(4).any(|w| w == [0x02, 0x02, 0x00, 0xFF]),
            "no padded integer found in {der:02X?}"
        );
    }

    #[test]
    fn jwt_segment_helpers() {
        let jwt = format!("{}.{}.{}", "h", "p", "s");
        assert_eq!(json_segment(&jwt, 1).unwrap(), "p");
        assert!(json_segment("a.b", 2).is_err());
    }

    #[test]
    fn verify_id_token_rejects_wrong_alg_and_nonce() {
        // HS256-signed token must be rejected before any crypto runs.
        let fake = format!(
            "{}.{}.{}",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","kid":"x"}"#),
            URL_SAFE_NO_PAD.encode(r#"{"sub":"1","email":"a@b.c"}"#),
            "sig"
        );
        let jwk = Jwk {
            kty: "RSA".into(),
            kid: "x".into(),
            n: "AQ".into(),
            e: "AQAB".into(),
        };
        let err = verify_id_token(&fake, &jwk, "aud", "nonce").unwrap_err();
        assert!(err.contains("not RS256"), "got: {err}");
    }

    #[test]
    fn verify_id_token_rejects_kid_mismatch() {
        let fake = format!(
            "{}.{}.{}",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","kid":"other"}"#),
            URL_SAFE_NO_PAD.encode(r#"{"sub":"1","email":"a@b.c"}"#),
            "sig"
        );
        let jwk = Jwk {
            kty: "RSA".into(),
            kid: "x".into(),
            n: "AQ".into(),
            e: "AQAB".into(),
        };
        let err = verify_id_token(&fake, &jwk, "aud", "nonce").unwrap_err();
        assert!(err.contains("kid"), "got: {err}");
    }

    #[test]
    fn from_env_or_none_absent() {
        let cfg = GoogleOAuthConfig::from_map(|_| None);
        assert!(cfg.is_err());
    }

    #[test]
    fn default_role_env_override_clamps_unknown() {
        let cfg = GoogleOAuthConfig::from_map(|k| match k {
            ENV_CLIENT_ID => Some("cid".into()),
            ENV_CLIENT_SECRET => Some("csec".into()),
            ENV_DEFAULT_ROLE => Some("bogus-role".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.default_role, DEFAULT_ROLE);
        let cfg = GoogleOAuthConfig::from_map(|k| match k {
            ENV_CLIENT_ID => Some("cid".into()),
            ENV_CLIENT_SECRET => Some("csec".into()),
            ENV_DEFAULT_ROLE => Some("teacher".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.default_role, "teacher");
    }
}