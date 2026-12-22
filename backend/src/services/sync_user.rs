//! Per-student accounts on the self-hosted Anki sync server (T-327).
//!
//! # Why this exists
//!
//! The upstream Anki sync server (`anki-sync-server`, run by the
//! `ankitov-sync` systemd unit) is multi-user: it reads `SYNC_USER1..N` =
//! `name:secret` once at startup and keeps each user's collection in
//! `SYNC_BASE/<name>/`. With `PASSWORDS_HASHED=1`, `secret` is a PHC
//! `$pbkdf2-sha256$…` string, so the server never sees a plaintext password.
//!
//! The backend is the **only writer** of that user list. The source of truth
//! is the `sync_accounts` table; [`regenerate_users_file`] rewrites the whole
//! `sync-users.env` from it (one `username:password_phc` per line). The unit's
//! path watcher restarts the server when the file changes.
//!
//! # Rules
//!
//! | Rule | Enforcement |
//! |------|-------------|
//! | Username is stable | `s<user_id>`, written once in [`ensure_account`], never re-derived (the server's data folder is keyed by it) |
//! | Re-viewable, never plaintext at rest | the PHC hash feeds the sync server; the password itself is stored AES-256-GCM encrypted (`password_enc`, key in a 0600 file outside the DB) so `/continue` can show/copy it again ([`reveal_password`]) |
//! | Seats never need the password | `hkey` = `hex(sha1("{username}:{password_phc}"))`, exactly what upstream derives (`rslib/src/sync/http_server/mod.rs::derive_hkey`) |
//! | File is 0600 and written atomically | temp file + rename; unchanged content is not rewritten (no spurious server restart) |
//! | Never a write to an Anki collection | this module touches the DB row and the credential file only |
//!
//! Plan: `specs/plans/2026-12-21-classic-deck-sync.md` (Task 1).

use pbkdf2::password_hash::{PasswordHasher, SaltString};
use pbkdf2::{Params, Pbkdf2};
use rand::Rng;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, QueryOrder, Set};
use sha1::{Digest, Sha1};
use thiserror::Error;

use crate::models::entities::sync_account;

#[derive(Error, Debug)]
pub enum SyncUserError {
    #[error("could not write sync user file: {0}")]
    Io(std::io::Error),
    #[error("database error: {0}")]
    Db(#[from] sea_orm::DbErr),
    #[error("{0}")]
    Other(String),
}

/// Default credential-file path. It lives under the backend's state dir
/// because `ankitov.service` runs with `ProtectSystem=strict` and may write
/// only `/var/lib/ankitov`. `ankitov-sync.service` reads it via
/// `LoadCredential=`. Overridable with `ANKITOV_SYNC_USER_FILE`.
pub const DEFAULT_SYNC_USER_FILE: &str = "/var/lib/ankitov/sync/sync-users.env";

/// Password alphabet: lowercase + digits without the look-alikes 0 o 1 i l.
const PASSWORD_ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";
/// Four groups of four → 16 symbols ≈ 79 bits of entropy, shown as
/// `xxxx-xxxx-xxxx-xxxx` (owner ruling 2026-12-22: 16 chars for brute-force
/// posture against the public sync endpoint — the copy-first UX and the
/// re-viewable password remove the typing/memory burden that a short
/// password was meant to solve).
const PASSWORD_GROUPS: usize = 4;
const PASSWORD_GROUP_LEN: usize = 4;

/// PBKDF2 rounds. Each `hostKey` login attempt runs one verification; the
/// upstream server has no rate limit, so this count is the online-guessing
/// cost on top of the 79-bit password.
const PBKDF2_ROUNDS: u32 = 50_000;

/// Default path of the at-rest password encryption key: 32 random bytes as
/// hex, mode 0600, beside the users file and outside the database, so a copy
/// of the DB alone does not reveal passwords. Overridable with
/// `ANKITOV_SYNC_ENC_KEY_FILE`; `ANKITOV_SYNC_ENC_KEY` (64 hex chars) takes
/// precedence when set.
pub const DEFAULT_SYNC_ENC_KEY_FILE: &str = "/var/lib/ankitov/sync/password-enc.key";

/// Prefix of an encrypted `password_enc` value.
const ENC_PREFIX: &str = "v1:";

/// Resolve the file path from env (or default).
pub fn sync_user_file() -> std::path::PathBuf {
    std::env::var("ANKITOV_SYNC_USER_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(DEFAULT_SYNC_USER_FILE))
}

/// The sync-server username for a student.
pub fn username_for(user_id: i64) -> String {
    format!("s{user_id}")
}

/// A fresh random password, shown as `xxxx-xxxx-xxxx-xxxx` (16 symbols in
/// four groups of four).
pub fn generate_password() -> String {
    let mut rng = rand::thread_rng();
    let groups: Vec<String> = (0..PASSWORD_GROUPS)
        .map(|_| {
            (0..PASSWORD_GROUP_LEN)
                .map(|_| PASSWORD_ALPHABET[rng.gen_range(0..PASSWORD_ALPHABET.len())] as char)
                .collect()
        })
        .collect();
    groups.join("-")
}

/// PHC `$pbkdf2-sha256$…` string with a random salt — the format the upstream
/// server verifies when `PASSWORDS_HASHED` is set.
pub fn hash_password(password: &str) -> Result<String, SyncUserError> {
    let salt = SaltString::generate(&mut rand::rngs::OsRng);
    let params = Params {
        rounds: PBKDF2_ROUNDS,
        output_length: 32,
    };
    Pbkdf2
        .hash_password_customized(password.as_bytes(), None, None, params, &salt)
        .map(|h| h.to_string())
        .map_err(|e| SyncUserError::Other(format!("pbkdf2: {e}")))
}

/// Session key the upstream server issues for this user:
/// `hex(sha1("{username}:{password_phc}"))` over the raw `SYNC_USERn` value.
pub fn derive_hkey(username: &str, password_phc: &str) -> String {
    let mut h = Sha1::new();
    h.update(format!("{username}:{password_phc}").as_bytes());
    hex::encode(h.finalize())
}

fn enc_key_file() -> std::path::PathBuf {
    std::env::var("ANKITOV_SYNC_ENC_KEY_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(DEFAULT_SYNC_ENC_KEY_FILE))
}

fn parse_key_hex(s: &str) -> Result<[u8; 32], SyncUserError> {
    let bytes = hex::decode(s.trim())
        .map_err(|e| SyncUserError::Other(format!("sync encryption key is not hex: {e}")))?;
    let len = bytes.len();
    bytes
        .try_into()
        .map_err(|_| SyncUserError::Other(format!("sync encryption key must be 32 bytes, got {len}")))
}

/// The at-rest encryption key: `ANKITOV_SYNC_ENC_KEY` (64 hex chars) when
/// set, else the key file. The file is created with 32 fresh random bytes
/// (mode 0600, exclusive create so a racing process reads the same key) on
/// first use.
pub fn encryption_key() -> Result<[u8; 32], SyncUserError> {
    if let Ok(v) = std::env::var("ANKITOV_SYNC_ENC_KEY") {
        if !v.trim().is_empty() {
            return parse_key_hex(&v);
        }
    }
    let path = enc_key_file();
    if let Ok(existing) = std::fs::read_to_string(&path) {
        return parse_key_hex(&existing);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(SyncUserError::Io)?;
    }
    let mut key = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut key);
    let content = format!("{}\n", hex::encode(key));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(&path) {
        Ok(mut f) => {
            use std::io::Write;
            f.write_all(content.as_bytes()).map_err(SyncUserError::Io)?;
            f.sync_all().map_err(SyncUserError::Io)?;
            Ok(key)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = std::fs::read_to_string(&path).map_err(SyncUserError::Io)?;
            parse_key_hex(&existing)
        }
        Err(e) => Err(SyncUserError::Io(e)),
    }
}

fn enc_aad(user_id: i64) -> String {
    format!("ankitov-sync-password:v1:{user_id}")
}

fn aead_key(key: &[u8; 32]) -> Result<ring::aead::LessSafeKey, SyncUserError> {
    let unbound = ring::aead::UnboundKey::new(&ring::aead::AES_256_GCM, key)
        .map_err(|_| SyncUserError::Other("invalid sync encryption key".into()))?;
    Ok(ring::aead::LessSafeKey::new(unbound))
}

/// Encrypt `password` for `user_id` with AES-256-GCM under `key`, bound to
/// the student (AAD) so a ciphertext cannot be moved to another row.
/// Output: `v1:<hex(nonce || ciphertext+tag)>`.
pub fn encrypt_password_with_key(
    key: &[u8; 32],
    user_id: i64,
    password: &str,
) -> Result<String, SyncUserError> {
    use ring::aead::{Aad, Nonce, NONCE_LEN};
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce_bytes);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let aad = enc_aad(user_id);
    let mut in_out = password.as_bytes().to_vec();
    aead_key(key)?
        .seal_in_place_append_tag(nonce, Aad::from(aad.as_bytes()), &mut in_out)
        .map_err(|_| SyncUserError::Other("sync password encryption failed".into()))?;
    let mut out = Vec::with_capacity(NONCE_LEN + in_out.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&in_out);
    Ok(format!("{ENC_PREFIX}{}", hex::encode(out)))
}

/// Inverse of [`encrypt_password_with_key`]; fails on a wrong key, another
/// student's id, or a tampered value.
pub fn decrypt_password_with_key(
    key: &[u8; 32],
    user_id: i64,
    enc: &str,
) -> Result<String, SyncUserError> {
    use ring::aead::{Aad, Nonce, NONCE_LEN};
    let body = enc
        .strip_prefix(ENC_PREFIX)
        .ok_or_else(|| SyncUserError::Other("unknown sync password encoding".into()))?;
    let raw = hex::decode(body)
        .map_err(|e| SyncUserError::Other(format!("sync password encoding is not hex: {e}")))?;
    if raw.len() < NONCE_LEN + 16 {
        return Err(SyncUserError::Other("sync password ciphertext too short".into()));
    }
    let (nonce_bytes, ct) = raw.split_at(NONCE_LEN);
    let nonce_arr: [u8; NONCE_LEN] = nonce_bytes
        .try_into()
        .map_err(|_| SyncUserError::Other("bad nonce".into()))?;
    let nonce = Nonce::assume_unique_for_key(nonce_arr);
    let aad = enc_aad(user_id);
    let mut in_out = ct.to_vec();
    let plain = aead_key(key)?
        .open_in_place(nonce, Aad::from(aad.as_bytes()), &mut in_out)
        .map_err(|_| {
            SyncUserError::Other("sync password decryption failed (wrong key or tampered data)".into())
        })?;
    String::from_utf8(plain.to_vec())
        .map_err(|_| SyncUserError::Other("sync password is not valid UTF-8".into()))
}

/// Encrypt under the deployment key (env or key file).
pub fn encrypt_password(user_id: i64, password: &str) -> Result<String, SyncUserError> {
    encrypt_password_with_key(&encryption_key()?, user_id, password)
}

/// Decrypt under the deployment key (env or key file).
pub fn decrypt_password(user_id: i64, enc: &str) -> Result<String, SyncUserError> {
    decrypt_password_with_key(&encryption_key()?, user_id, enc)
}

async fn hash_blocking(password: String) -> Result<String, SyncUserError> {
    tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|e| SyncUserError::Other(format!("hash task: {e}")))?
}

/// Idempotently give `user_id` a sync account. Creates the row (with a
/// password nobody has seen yet — the student generates a visible one on
/// `/continue`) if missing, then regenerates the users file. Never rotates an
/// existing account.
pub async fn ensure_account(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<sync_account::Model, SyncUserError> {
    if let Some(existing) = sync_account::Entity::find_by_id(user_id).one(db).await? {
        regenerate_users_file(db).await?;
        return Ok(existing);
    }
    let username = username_for(user_id);
    let phc = hash_blocking(generate_password()).await?;
    let now = chrono::Utc::now().timestamp();
    let row = sync_account::ActiveModel {
        user_id: Set(user_id),
        username: Set(username.clone()),
        hkey: Set(derive_hkey(&username, &phc)),
        password_phc: Set(phc),
        password_enc: Set(None),
        created_at: Set(now),
        rotated_at: Set(now),
        revealed_at: Set(None),
    };
    let model = match row.insert(db).await {
        Ok(m) => m,
        // Lost a race with a concurrent ensure for the same student: the
        // other insert won; use its row.
        Err(e) => match sync_account::Entity::find_by_id(user_id).one(db).await? {
            Some(m) => m,
            None => return Err(SyncUserError::Db(e)),
        },
    };
    regenerate_users_file(db).await?;
    Ok(model)
}

/// Issue a new password for `user_id` (creating the account if needed) and
/// return it in plaintext. The old password and hkey stop working when the
/// server reloads the users file. The new password is kept encrypted
/// (`password_enc`) so [`reveal_password`] can show it again later.
pub async fn rotate_password(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<(sync_account::Model, String), SyncUserError> {
    let account = ensure_account(db, user_id).await?;
    let password = generate_password();
    let phc = hash_blocking(password.clone()).await?;
    let password_enc = encrypt_password(user_id, &password)?;
    let now = chrono::Utc::now().timestamp();
    let mut active: sync_account::ActiveModel = account.clone().into();
    active.hkey = Set(derive_hkey(&account.username, &phc));
    active.password_phc = Set(phc);
    active.password_enc = Set(Some(password_enc));
    active.rotated_at = Set(now);
    active.revealed_at = Set(Some(now));
    let model = active.update(db).await?;
    regenerate_users_file(db).await?;
    Ok((model, password))
}

/// Show the current password again to the signed-in student: decrypts
/// `password_enc` (that is why it is stored at all) and bumps `revealed_at`.
/// `Ok(None)` when there is no stored password yet (never generated, or an
/// account from before `password_enc` existed — the student makes a new one).
pub async fn reveal_password(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<Option<(sync_account::Model, String)>, SyncUserError> {
    let Some(account) = sync_account::Entity::find_by_id(user_id).one(db).await? else {
        return Ok(None);
    };
    let Some(enc) = account.password_enc.clone() else {
        return Ok(None);
    };
    let password = decrypt_password(user_id, &enc)?;
    let mut active: sync_account::ActiveModel = account.into();
    active.revealed_at = Set(Some(chrono::Utc::now().timestamp()));
    let model = active.update(db).await?;
    Ok(Some((model, password)))
}

/// Rewrite the users file from every `sync_accounts` row (sorted by
/// `user_id`). Returns the number of users written. Skips the write when the
/// content is unchanged so the server's path watcher does not restart it.
pub async fn regenerate_users_file(db: &DatabaseConnection) -> Result<usize, SyncUserError> {
    let rows = sync_account::Entity::find()
        .order_by_asc(sync_account::Column::UserId)
        .all(db)
        .await?;
    let content = render_users_file(&rows);
    let path = sync_user_file();
    if std::fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
        write_atomic(&path, &content)?;
    }
    Ok(rows.len())
}

/// `username:password_phc` lines, one per account, in the given order.
pub fn render_users_file(rows: &[sync_account::Model]) -> String {
    rows.iter()
        .map(|r| format!("{}:{}\n", r.username, r.password_phc))
        .collect()
}

/// Write `content` to `path` atomically (temp file + rename) with 0600 mode.
fn write_atomic(path: &std::path::Path, content: &str) -> Result<(), SyncUserError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(SyncUserError::Io)?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sync-users.env");
    let tmp = path.with_file_name(format!(".{}.{}.tmp", name, std::process::id()));

    std::fs::write(&tmp, content).map_err(SyncUserError::Io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(SyncUserError::Io)?;
    }
    std::fs::rename(&tmp, path).map_err(SyncUserError::Io)?;
    Ok(())
}

// -- tests ------------------------------------------------------------------

/// The sync credential a FULL-tier seat for `student` should carry (T-327),
/// or `None` when the school has not turned sync on (`app_settings.sync_url`
/// unset), the id is not a numeric student, or provisioning fails (logged —
/// a seat must start even when sync cannot). The endpoint is the loopback
/// server URL: seats share the host network namespace.
pub async fn seat_sync_for(
    db: &DatabaseConnection,
    student: &str,
) -> Option<crate::services::seat_manager::SeatSync> {
    let configured = crate::services::settings::get(db, crate::services::settings::KEY_SYNC_URL)
        .await
        .ok()
        .flatten()
        .is_some_and(|u| !u.trim().is_empty());
    if !configured {
        return None;
    }
    let id: i64 = student.trim().parse().ok()?;
    let user = crate::models::entities::user::Entity::find_by_id(id)
        .one(db)
        .await
        .ok()
        .flatten()?;
    if !user.role.eq_ignore_ascii_case("student") {
        return None;
    }
    match ensure_account(db, id).await {
        Ok(account) => Some(crate::services::seat_manager::SeatSync {
            endpoint: crate::services::sync_status::internal_url(),
            username: account.username,
            hkey: account.hkey,
        }),
        Err(e) => {
            tracing::warn!("seat sync: no account for student {id}: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pbkdf2::password_hash::{PasswordHash, PasswordVerifier};

    #[test]
    fn password_shape() {
        for _ in 0..50 {
            let pw = generate_password();
            assert_eq!(pw.len(), 19, "{pw}");
            let groups: Vec<&str> = pw.split('-').collect();
            assert_eq!(groups.len(), 4, "{pw}");
            assert!(groups.iter().all(|g| g.len() == 4), "{pw}");
            assert!(
                pw.bytes().all(|b| b == b'-' || PASSWORD_ALPHABET.contains(&b)),
                "{pw}"
            );
        }
    }

    #[test]
    fn password_encryption_roundtrip_and_tamper() {
        let key = [7u8; 32];
        let pw = "abcd-efgh-jkmn-pqrs";
        let enc = encrypt_password_with_key(&key, 7, pw).unwrap();
        assert!(enc.starts_with("v1:"), "{enc}");
        assert!(!enc.contains("abcd"), "ciphertext must not leak the password");
        assert_eq!(decrypt_password_with_key(&key, 7, &enc).unwrap(), pw);
        assert_ne!(
            enc,
            encrypt_password_with_key(&key, 7, pw).unwrap(),
            "fresh nonce every time"
        );
        assert!(
            decrypt_password_with_key(&key, 8, &enc).is_err(),
            "bound to the student id (AAD)"
        );
        assert!(decrypt_password_with_key(&[8u8; 32], 7, &enc).is_err());
        let mut bad = enc.clone();
        let last = bad.pop().unwrap();
        bad.push(if last == '0' { '1' } else { '0' });
        assert!(decrypt_password_with_key(&key, 7, &bad).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn enc_key_file_is_created_once_and_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync").join("password-enc.key");
        std::env::remove_var("ANKITOV_SYNC_ENC_KEY");
        std::env::set_var("ANKITOV_SYNC_ENC_KEY_FILE", &path);
        let k1 = encryption_key().unwrap();
        let k2 = encryption_key().unwrap();
        std::env::remove_var("ANKITOV_SYNC_ENC_KEY_FILE");
        assert_eq!(k1, k2, "same key on second read");
        assert_ne!(k1, [0u8; 32]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn passwords_differ() {
        assert_ne!(generate_password(), generate_password());
    }

    #[test]
    fn phc_verifies_with_pbkdf2() {
        let phc = hash_password("abcd-efgh-jkmn-pqrs").unwrap();
        assert!(phc.starts_with("$pbkdf2-sha256$"), "{phc}");
        let parsed = PasswordHash::new(&phc).unwrap();
        assert!(Pbkdf2
            .verify_password(b"abcd-efgh-jkmn-pqrs", &parsed)
            .is_ok());
        assert!(Pbkdf2
            .verify_password(b"abcd-efgh-jkmn-pqrt", &parsed)
            .is_err());
    }

    #[test]
    fn salts_are_random() {
        assert_ne!(
            hash_password("same").unwrap(),
            hash_password("same").unwrap()
        );
    }

    #[test]
    fn hkey_matches_upstream_derivation() {
        // Upstream: hex(sha1_of_data(SYNC_USERn value)); value = "s7:<phc>".
        let phc = "$pbkdf2-sha256$i=50000,l=32$c2FsdHNhbHQ$aGFzaGhhc2hoYXNo";
        let mut h = Sha1::new();
        h.update(b"s7:$pbkdf2-sha256$i=50000,l=32$c2FsdHNhbHQ$aGFzaGhhc2hoYXNo");
        assert_eq!(derive_hkey("s7", phc), hex::encode(h.finalize()));
        assert_eq!(derive_hkey("s7", phc).len(), 40);
    }

    /// Upstream-compat fixture (run by hand, see packaging/sync-login-probe.py):
    /// prints `SYNC_USER1` + expected hkey for `T327_PW` so the real
    /// `anki-sync-server` can be checked against this module's hashing.
    #[test]
    #[ignore = "manual upstream-compat check"]
    fn emit_upstream_fixture() {
        let pw = std::env::var("T327_PW").unwrap_or_else(|_| generate_password());
        let phc = hash_password(&pw).unwrap();
        println!("T327_PASSWORD={pw}");
        println!("T327_SYNC_USER1=s7:{phc}");
        println!("T327_HKEY={}", derive_hkey("s7", &phc));
    }

    #[test]
    fn username_is_stable_ascii() {
        assert_eq!(username_for(42), "s42");
    }
}
