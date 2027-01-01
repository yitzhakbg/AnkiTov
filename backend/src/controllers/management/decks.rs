//! Deck management endpoints.
//!
//! Handles upload, distribution, and listing of Anki decks across
//! user profiles, groups, and classes.

use crate::middleware::auth::ensure_role;
use crate::middleware::auth::AuthUser;
use crate::models::entities::deck as deck_entity;
use crate::models::entities::deck_distribution as dist_entity;
use crate::models::entities::track as track_entity;
use crate::models::management::{
    ApiResponse, BindDeckTrackRequest, DeckDistributionResponse, DeckInfo, DistributeDeckRequest,
    ListDeckQuery,
};
use crate::services::anki_connect::AnkiConnectError;
use crate::services::deck_paths::upload_dir;
use crate::services::scope;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    Extension, Json,
};
use serde::Deserialize;
use utoipa::ToSchema;
use loco_rs::{app::AppContext, prelude::*};
use sea_orm::{
    entity::prelude::{EntityTrait, PaginatorTrait},
    ActiveModelTrait, ActiveValue, DatabaseConnection, QueryFilter, Set,
};
use sha2::{Digest, Sha256};

const TAG: &str = "Management Console";

/// Routes for deck management.
pub fn routes() -> Routes {
    Routes::new()
        .prefix("/management/decks")
        .add("/", get(list_decks))
        // Upload carries its own body limit — Loco's global default (2 MB)
        // is far too small for real media-bearing decks.
        .add(
            "/",
            post(upload_deck).layer(DefaultBodyLimit::max(DEFAULT_MAX_UPLOAD_BYTES)),
        )
        .add("/{deck_id}", get(get_deck))
        .add("/{deck_id}", delete(delete_deck))
        .add("/{deck_id}/distribute", post(distribute_deck))
        // P2 minimal deck-track binding
        .add("/{deck_id}/track", put(bind_deck_track))
        .add("/{deck_id}/track", delete(unbind_deck_track))
        // Deck Library — one-click import of bundled seed decks
        .add("/available", get(super::deck_library::list_available_decks))
        .add(
            "/available/{name}/import",
            post(super::deck_library::import_available_deck),
        )
        // One-click import from the internet — paste a URL, we fetch + import
        .add("/from-url", post(import_deck_from_url))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// List decks the caller owns (admins see every deck).
///
/// T-248 S2d: the list is ownership-scoped — a teacher sees only decks whose
/// `uploaded_by` is their own id, so another teacher's deck never appears in
/// their catalogue (nor its name, card count, or track binding).
#[utoipa::path(
    get,
    path = "/management/decks",
    params(
        ("page" = Option<u32>, Query, description = "Page number"),
        ("per_page" = Option<u32>, Query, description = "Items per page"),
        ("target_type" = Option<String>, Query, description = "Filter: user | group | class"),
        ("target_id" = Option<String>, Query, description = "Filter by target ID")
    ),
    responses(
        (status = 200, description = "List of decks", body = Vec<DeckInfo>)
    ),
    tag = TAG
)]
pub async fn list_decks(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Query(params): Query<ListDeckQuery>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    tracing::info!(
        "Listing decks — page={}, per_page={}, target={:?}",
        params.page,
        params.per_page,
        params.target_type
    );

    let page: u64 = params.page.max(1) as u64;
    let per_page: u64 = params.per_page.max(1) as u64;

    // T-248 S2d: admin unscoped, teacher sees only their own uploads.
    let paginator = deck_entity::Entity::find()
        .filter(scope::deck_scope(&user))
        .paginate(&ctx.db, per_page);

    let decks: Vec<DeckInfo> = paginator
        .fetch_page(page.saturating_sub(1))
        .await
        .map_err(|e| {
            tracing::error!("list_decks DB error: {:?}", e);
            loco_rs::Error::InternalServerError
        })?
        .into_iter()
        .map(|d| DeckInfo {
            id: d.id.to_string(),
            name: d.name,
            card_count: d.card_count as u32,
            created_at: d.created_at,
            updated_at: d.updated_at,
            distribution_count: 0, // TODO: count from DeckDistribution
            track_id: d.track_id.clone(),
        })
        .collect();

    format::json(decks)
}

/// Maximum accepted upload size. The route also carries a matching
/// `DefaultBodyLimit` layer (Loco's global default is 2 MB, far too small
/// for real media-bearing decks). Override for tests/ops via
/// `ANKITOV_UPLOAD_MAX_BYTES`.
const DEFAULT_MAX_UPLOAD_BYTES: usize = 100 * 1024 * 1024;

fn max_upload_bytes() -> usize {
    std::env::var("ANKITOV_UPLOAD_MAX_BYTES")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_UPLOAD_BYTES)
}

/// Reduce a filename stem to a safe on-disk component
/// (`[A-Za-z0-9._-]`, everything else → `_`).
fn sanitize_stem(stem: &str) -> String {
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "deck".to_string()
    } else {
        cleaned
    }
}

/// Upload a new deck package (.apkg) and import it into the shared
/// collection.
///
/// Unlike the deck library (bundled seed packages), this accepts arbitrary
/// teacher-provided packages. The upload is REAL: the package is persisted
/// under the data dir, imported through AnkiConnect `importPackage` (Zone 2
/// — the only scheduler-safe import path), and registered with the deck's
/// actual name (resolved by diffing `deckNames` across the import) and its
/// real card count (queried from the collection after import).
///
/// Validation: `.apkg` filename only, non-empty body, size cap
/// (`max_upload_bytes`). Duplicate uploads (same SHA-256) are idempotent —
/// the existing deck record is returned without re-importing.
#[utoipa::path(
    post,
    path = "/management/decks",
    request_body(content = String, description = "APKG file multipart body", content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "Deck uploaded and imported successfully", body = DeckInfo),
        (status = 400, description = "Invalid deck package (not .apkg, empty, oversized, or rejected by Anki)"),
        (status = 503, description = "AnkiConnect unreachable — import needs Anki running")
    ),
    tag = TAG
)]
pub async fn upload_deck(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    mut multipart: Multipart,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let mut file_data = Bytes::new();
    let mut filename = String::new();

    // Iterate over multipart fields
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" {
            if let Some(fname) = field.file_name() {
                filename = fname.to_string();
            }
            if let Ok(bytes) = field.bytes().await {
                file_data = bytes;
            }
        }
    }

    import_package(&user, &ctx, file_data, &filename, None).await
}

/// Shared deck-import path: validate the package bytes, persist under the
/// data dir, import through AnkiConnect `importPackage` (Zone 2), and
/// register the deck row.
///
/// Both entry points land here — [`upload_deck`] (teacher-uploaded file) and
/// [`import_deck_from_url`] (fetched from a link) — so the two flows can
/// never drift in behaviour. `source_note` is `Some(url)` for link imports
/// and `None` for uploads; it only colours the description column.
/// Human-facing 503 body for "Anki not reachable". Shape-aware: a
/// containerized backend cannot launch Anki, so the message tells the
/// operator what actually fixes it in their deploy.
fn anki_unreachable_message(launch: &crate::services::anki_launcher::LaunchResult) -> String {
    let launch_note = match launch {
        crate::services::anki_launcher::LaunchResult::NotConfigured { reason } => {
            format!(" Auto-launch failed: {reason}")
        }
        _ => String::new(),
    };
    let remote = std::env::var("ANKICONNECT_HOST")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| "localhost".to_string());
    if remote == "localhost" || remote == "127.0.0.1" || remote == "::1" {
        format!(
            "Deck import needs Anki running with the AnkiConnect add-on, but \
             it could not be reached. Start Anki (or click Refresh to \
             auto-launch it) and try again.{launch_note}"
        )
    } else {
        format!(
            "Deck import needs Anki running with the AnkiConnect add-on, but \
             the backend could not reach it at {remote}. Start Anki on the \
             host running Anki (in Docker: it must be running on the Docker \
             host, reachable via ANKICONNECT_HOST=host.docker.internal), and \
             try again.{launch_note}"
        )
    }
}

async fn import_package(
    user: &AuthUser,
    ctx: &AppContext,
    file_data: Bytes,
    filename: &str,
    source_note: Option<&str>,
) -> Result<Response> {
    if file_data.is_empty() {
        return format::json(ApiResponse {
            success: false,
            message: "No file uploaded or file is empty".to_string(),
        });
    }

    // .apkg-only: the Zone 2 import path (AnkiConnect importPackage) only
    // accepts Anki package archives. .zip was accepted by the old stub but
    // never actually imported — reject it up front with a clear message.
    if !filename.ends_with(".apkg") {
        return format::json(ApiResponse {
            success: false,
            message: "Only .apkg deck packages are supported".to_string(),
        });
    }

    if file_data.len() > max_upload_bytes() {
        return format::json(ApiResponse {
            success: false,
            message: format!(
                "Deck package too large ({} bytes; limit is {} bytes)",
                file_data.len(),
                max_upload_bytes()
            ),
        });
    }

    let checksum = hex::encode(Sha256::digest(&file_data));

    // Idempotency: a deck row with the same checksum means this exact
    // package was already uploaded and imported — return it unchanged
    // instead of re-importing into the collection.
    //
    // T-248 S2d: the lookup is owner-scoped. Two teachers uploading the same
    // bytes must each get their own row, not one teacher's deck id.
    let existing = deck_entity::Entity::find()
        .filter(deck_entity::Column::ChecksumSha256.eq(checksum.clone()))
        .filter(deck_entity::Column::UploadedBy.eq(scope::owner_id(user)))
        .one(&ctx.db)
        .await
        .map_err(|e| {
            tracing::error!("import_package dedupe lookup failed: {:?}", e);
            loco_rs::Error::InternalServerError
        })?;
    if let Some(existing) = existing {
        return format::json(DeckInfo {
            id: existing.id.to_string(),
            name: existing.name.clone(),
            card_count: existing.card_count as u32,
            created_at: existing.created_at,
            updated_at: existing.updated_at,
            distribution_count: 0,
            track_id: existing.track_id.clone(),
        });
    }

    // Persist under the data dir so the package survives restarts and can
    // be re-imported (e.g. after the DB row is removed).
    let stem = filename.strip_suffix(".apkg").unwrap_or(&filename);
    let dir = upload_dir();
    std::fs::create_dir_all(&dir).map_err(|e| {
        tracing::error!("import_package create_dir_all {:?} failed: {:?}", dir, e);
        loco_rs::Error::InternalServerError
    })?;
    let package_file = format!("{}-{}.apkg", &checksum[..8], sanitize_stem(stem));
    let path = dir.join(&package_file);
    std::fs::write(&path, &file_data).map_err(|e| {
        tracing::error!("import_package write {:?} failed: {:?}", path, e);
        loco_rs::Error::InternalServerError
    })?;
    // AnkiConnect resolves package paths against the Anki process's CWD,
    // not ours — hand it an absolute path or the import fails with
    // "No such file or directory" whenever the two CWDs differ.
    let abs_path = std::fs::canonicalize(&path).map_err(|e| {
        tracing::error!("import_package canonicalize {:?} failed: {:?}", path, e);
        loco_rs::Error::InternalServerError
    })?;

    // Import through Anki's own scheduler (Zone 2 — the only safe path),
    // resolving the deck's actual name by diffing deckNames across the
    // import (AnkiConnect importPackage takes only the path).
    let client = super::deck_library::anki_client();
    let expected_name = sanitize_stem(stem);
    let before: std::collections::HashSet<String> = client
        .deck_names()
        .await
        .map(|names| names.into_iter().collect())
        .unwrap_or_default();

    let imported = match client
        .import_package(&abs_path.display().to_string())
        .await
    {
        Ok(imported) => imported,
        Err(AnkiConnectError::Unreachable(_)) => {
            // Anki not running — try the headless auto-launch once (native
            // deploys only: a containerized backend has no Anki binary and
            // cannot spawn one on the host), then retry the import.
            tracing::info!(
                "import_package: AnkiConnect unreachable — attempting \
                 headless Anki auto-launch"
            );
            let port: u16 = std::env::var("ANKICONNECT_PORT")
                .unwrap_or_else(|_| "8765".to_string())
                .parse()
                .unwrap_or(8765);
            let launch = crate::services::anki_launcher::ensure_anki_running(port).await;
            if !launch.is_ok() {
                let _ = std::fs::remove_file(&path);
                return Err(loco_rs::Error::CustomError(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    loco_rs::controller::ErrorDetail::new(
                        "anki_unreachable",
                        anki_unreachable_message(&launch),
                    ),
                ));
            }
            tracing::info!("import_package: Anki auto-launch ok ({launch:?}) — retrying import");
            client
                .import_package(&abs_path.display().to_string())
                .await
                .map_err(|e| {
                    let _ = std::fs::remove_file(&path);
                    if matches!(e, AnkiConnectError::Unreachable(_)) {
                        return loco_rs::Error::CustomError(
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            loco_rs::controller::ErrorDetail::new(
                                "anki_unreachable",
                                anki_unreachable_message(&crate::services::anki_launcher::LaunchResult::Timeout {
                                    elapsed: std::time::Duration::ZERO,
                                }),
                            ),
                        );
                    }
                    tracing::warn!("import_package import {filename} rejected: {:?}", e);
                    loco_rs::Error::BadRequest(format!("Anki rejected the package: {e}"))
                })?
        }
        Err(e) => {
            // No DB row was created, so the persisted package is now an
            // orphan — best-effort cleanup.
            let _ = std::fs::remove_file(&path);
            // Anki rejected the package (corrupt archive, unsupported
            // notetypes, …) — a client error, not a server fault.
            tracing::warn!("import_package import {filename} rejected: {:?}", e);
            return Err(loco_rs::Error::BadRequest(format!(
                "Anki rejected the package: {e}"
            )));
        }
    };
    if !imported {
        tracing::warn!("import_package import {filename}: AnkiConnect returned false");
    }

    // Anki's .apkg importer materializes the deck shortly AFTER importPackage
    // responds (observed ~100-300ms lag), so poll deckNames briefly instead of
    // snapshotting once — an immediate snapshot can miss the new deck and fall
    // back to the filename stem with a 0 card count. A diff that never grows
    // is still legitimate (re-import of a package whose deck already exists
    // merges by note GUID), so stop early when the expected name was already
    // present before the import.
    let expected_in_collection = before.contains(&expected_name);
    let mut new_decks: Vec<String> = Vec::new();
    for _ in 0..20 {
        match client.deck_names().await {
            Ok(after) => {
                new_decks = after.into_iter().filter(|n| !before.contains(n)).collect();
            }
            Err(e) => {
                tracing::warn!(
                    "import_package post-import deckNames failed for {filename}: {:?}",
                    e
                );
                break;
            }
        }
        if !new_decks.is_empty() || expected_in_collection {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let deck_name = if new_decks.len() == 1 {
        new_decks[0].clone()
    } else if new_decks.iter().any(|n| n == &expected_name) {
        expected_name.clone()
    } else if new_decks.is_empty() {
        // Deck already existed in the collection (e.g. re-import
        // after the DB row was removed) — Anki merged by note GUID.
        expected_name.clone()
    } else {
        // Multiple new decks (subdecks): deterministic pick.
        let picked = new_decks
            .into_iter()
            .min()
            .unwrap_or_else(|| expected_name.clone());
        tracing::warn!("import_package import {filename}: multiple new decks, picked {picked:?}");
        picked
    };

    // Real card count from the collection after import.
    let card_count: i32 = match client.find_cards(&format!("deck:\"{deck_name}\"")).await {
        Ok(cards) => cards.len() as i32,
        Err(e) => {
            tracing::warn!(
                "import_package post-import count failed for {deck_name}: {:?}",
                e
            );
            0
        }
    };

    let now_ts = chrono::Utc::now().timestamp();
    let deck = deck_entity::ActiveModel {
        id: ActiveValue::NotSet,
        name: Set(deck_name.clone()),
        description: Set(Some(match source_note {
            Some(src) => format!("Imported from {src} ({filename})"),
            None => format!("Uploaded via management console ({filename})"),
        })),
        card_count: Set(card_count),
        file_size_bytes: Set(file_data.len() as i64),
        checksum_sha256: Set(checksum),
        uploaded_by: Set(user.id.to_string()),
        created_at: Set(now_ts),
        updated_at: Set(now_ts),
        track_id: ActiveValue::NotSet,
        // T-234: record the persisted bare file name so drill links and
        // seat staging can recover the on-disk package from the row.
        package_file: Set(Some(package_file)),
        // A manual upload is not library provenance.
        imported_package: ActiveValue::NotSet,
    }
    .insert(&ctx.db)
    .await
    .map_err(|e| {
        tracing::error!("import_package insert failed: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    tracing::info!(
        "Deck uploaded and imported: id={}, name={}, file={}, cards={}",
        deck.id,
        deck.name,
        filename,
        card_count
    );

    format::json(DeckInfo {
        id: deck.id.to_string(),
        name: deck.name,
        card_count: deck.card_count as u32,
        created_at: deck.created_at,
        updated_at: deck.updated_at,
        distribution_count: 0,
        track_id: deck.track_id.clone(),
    })
}

// ---------------------------------------------------------------------------
// One-click import from the internet (URL)
// ---------------------------------------------------------------------------

/// Request body for [`import_deck_from_url`].
#[derive(Debug, Deserialize, ToSchema)]
pub struct ImportFromUrlRequest {
    /// Link to an `.apkg` package, or an AnkiWeb shared-deck page
    /// (`https://ankiweb.net/shared/decks/<key>`).
    pub url: String,
}

/// Import a deck straight from a URL — no download-then-upload dance.
///
/// Accepts a direct `.apkg` link or an AnkiWeb shared-deck page URL (the
/// share key is translated to the package download endpoint). The fetch is
/// SSRF-guarded (public hosts only, redirects re-checked per hop), size-capped
/// like an upload, and ZIP-magic-checked so HTML error pages fail with a
/// clear message. The bytes then go through the exact same
/// [`import_package`] path as a manual upload.
#[utoipa::path(
    post,
    path = "/management/decks/from-url",
    request_body(content = ImportFromUrlRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "Deck fetched and imported successfully", body = DeckInfo),
        (status = 400, description = "Invalid URL, unreachable/private host, oversized or non-.apkg response"),
        (status = 503, description = "AnkiConnect unreachable — import needs Anki running")
    ),
    tag = TAG
)]
pub async fn import_deck_from_url(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Json(req): Json<ImportFromUrlRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;

    let (download_url, fallback_name) = match normalize_import_url(&req.url) {
        Ok(v) => v,
        Err(msg) => {
            return format::json(ApiResponse {
                success: false,
                message: msg,
            })
        }
    };

    let (file_data, filename) = match download_apkg(&download_url, &fallback_name).await {
        Ok(v) => v,
        Err(msg) => {
            tracing::warn!("import_deck_from_url fetch failed for {}: {msg}", req.url.trim());
            return format::json(ApiResponse {
                success: false,
                message: msg,
            });
        }
    };

    import_package(&user, &ctx, file_data, &filename, Some(req.url.trim())).await
}

/// Maximum redirects followed when fetching a deck URL.
const MAX_DECK_REDIRECTS: usize = 5;

/// Turn a user-pasted link into `(download_url, filename)`.
///
/// Rules:
/// - `http`/`https` only;
/// - AnkiWeb shared-deck pages (`/shared/decks/<key>`) become the direct
///   package download (`/apkg/download/<key>`) — the one-click path for the
///   biggest deck source on the internet;
/// - the filename comes from the last path segment (`.apkg` suffix ensured —
///   [`import_package`] rejects anything else) or a sensible default.
fn normalize_import_url(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Paste a deck link first.".to_string());
    }
    let mut url = reqwest::Url::parse(trimmed)
        .map_err(|_| format!("`{trimmed}` is not a valid URL"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Only http and https links are supported".to_string());
    }

    if url.host_str() == Some("ankiweb.net") {
        let key = url
            .path()
            .strip_prefix("/shared/decks/")
            .map(|k| k.to_string());
        if let Some(key) = key {
            let ok = !key.is_empty()
                && !key.contains('/')
                && key.chars().all(|c| c.is_ascii_alphanumeric());
            if ok {
                url.set_path(&format!("/apkg/download/{key}"));
                return Ok((url.into(), format!("{key}.apkg")));
            }
        }
    }

    let stem = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .unwrap_or("internet-deck");
    let filename = if stem.to_ascii_lowercase().ends_with(".apkg") {
        stem.to_string()
    } else {
        format!("{stem}.apkg")
    };
    Ok((url.into(), filename))
}

/// True for IPs a deck fetch must never target (SSRF guard).
fn is_disallowed_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            // std::is_private() does not cover CGNAT 100.64.0.0/10 on this
            // toolchain — that range matters here (Tailscale IPs live in it).
            let cgnat = v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 0x40;
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || cgnat
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            // IPv4-mapped (::ffff:a.b.c.d) — judge the embedded v4.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_disallowed_ip(IpAddr::V4(v4));
            }
            // Unique-local fc00::/7.
            (v6.octets()[0] & 0xfe) == 0xfc
        }
    }
}

/// Resolve `host` and refuse anything that lands on a private/reserved IP.
///
/// Every address the hostname resolves to must be public — one private
/// answer is enough to reject (no partial trust). Residual note: this check
/// and the subsequent connect are two DNS lookups, so a rebinding attack
/// could in theory slip past; the endpoint is teacher/admin-authenticated
/// and redirects are re-checked per hop, which closes the realistic vectors.
async fn assert_public_host(host: &str) -> Result<(), String> {
    use std::net::IpAddr;
    // Test escape hatch (house pattern: ANKITOV_ANKI=test stubs). The
    // integration harness serves mock decks from wiremock on 127.0.0.1,
    // which the guard below refuses by design.
    if matches!(
        std::env::var("ANKITOV_DECK_URL_ALLOW_PRIVATE").as_deref(),
        Ok("1") | Ok("test")
    ) {
        return Ok(());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_disallowed_ip(ip) {
            return Err("That link points at a non-public address".to_string());
        }
        return Ok(());
    }
    let addrs: Vec<IpAddr> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|_| format!("Could not resolve the host `{host}`"))?
        .map(|a| a.ip())
        .collect();
    if addrs.is_empty() {
        return Err(format!("Could not resolve the host `{host}`"));
    }
    if addrs.iter().any(|ip| is_disallowed_ip(*ip)) {
        return Err("That link points at a non-public address".to_string());
    }
    Ok(())
}

/// Extract a `filename=` value from a Content-Disposition header value.
fn content_disposition_filename(header: &str) -> Option<String> {
    for part in header.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("filename=") {
            let rest = rest.trim();
            let name = if let Some(inner) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
            {
                inner
            } else {
                rest
            };
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

/// Fetch a deck package from `url` with SSRF guard, redirect cap, size cap
/// and ZIP-magic check. Returns the bytes and the best-known filename.
async fn download_apkg(url: &str, fallback_name: &str) -> Result<(Bytes, String), String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(120))
        .user_agent(concat!("AnkiTov/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("Download failed: {e}"))?;

    let cap = max_upload_bytes();
    let mut current = url.to_string();
    let mut filename = fallback_name.to_string();

    for _ in 0..=MAX_DECK_REDIRECTS {
        let parsed = reqwest::Url::parse(&current)
            .map_err(|_| "Redirect target is not a valid URL".to_string())?;
        let host = parsed
            .host_str()
            .ok_or_else(|| "Link has no host".to_string())?;
        assert_public_host(host).await?;

        let resp = client
            .get(&current)
            .send()
            .await
            .map_err(|e| format!("Download failed: {e}"))?;
        let status = resp.status();

        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok());
            let Some(loc) = loc else {
                return Err("Server redirected without a Location header".to_string());
            };
            current = parsed
                .join(loc)
                .map_err(|_| "Redirect target is not a valid URL".to_string())?
                .into();
            continue;
        }

        if !status.is_success() {
            return Err(format!("The link returned HTTP {status}"));
        }
        if let Some(len) = resp.content_length() {
            if len > cap as u64 {
                return Err(format!(
                    "Deck package too large ({len} bytes; limit is {cap} bytes)"
                ));
            }
        }

        // A Content-Disposition filename beats the URL-derived guess —
        // read it before `bytes()` consumes the response.
        let cd_name = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(content_disposition_filename)
            .filter(|name| name.to_ascii_lowercase().ends_with(".apkg"));

        let data = resp
            .bytes()
            .await
            .map_err(|e| format!("Download failed: {e}"))?;
        if data.is_empty() {
            return Err("The link returned an empty response".to_string());
        }
        if data.len() > cap {
            return Err(format!(
                "Deck package too large ({} bytes; limit is {cap} bytes)",
                data.len()
            ));
        }
        // Every real .apkg is a ZIP archive. An HTML error page, a login
        // wall or a PDF would otherwise only fail deep inside Anki.
        if data.len() < 4 || data[..4] != *b"PK\x03\x04" {
            return Err(
                "That link does not point to an .apkg deck package".to_string(),
            );
        }

        if let Some(name) = cd_name {
            filename = name;
        }
        return Ok((data, filename));
    }

    Err(format!("Too many redirects (limit {MAX_DECK_REDIRECTS})"))
}

/// Resolve a deck row's on-disk package file name (T-234).
///
/// Returns the BARE persisted file name for an already-loaded `decks` row:
///
/// 1. `decks.package_file` when recorded (post-T-234 uploads) and the
///    file still exists in the upload dir;
/// 2. otherwise a checksum-prefix glob `<checksum8>-*.apkg` over the
///    upload dir (rows created before the column existed — the sanitized
///    stem of the original filename is not recoverable, so exactly one
///    match is required).
///
/// Row lookup (and therefore ownership scoping) is the caller's job — see
/// [`crate::services::scope::find_owned_deck`]; this helper never touches
/// the database, so it cannot be used to reach a deck the caller may not
/// read.
///
/// Returns `Err(message)` — the caller maps it onto its own error shape
/// (drill-link creation turns it into a 400).
pub(super) fn resolve_package_file(deck: &deck_entity::Model) -> Result<String, String> {
    let deck_id = deck.id;

    // 1. Direct hit: the row records the persisted file name.
    if let Some(pf) = &deck.package_file {
        if upload_dir().join(pf).is_file() {
            return Ok(pf.clone());
        }
        tracing::warn!(
            "resolve_package_file: deck {deck_id} records package_file {pf:?} but the file is missing from the upload dir"
        );
    }

    // 2. Fallback for pre-column rows: exactly one checksum-prefix match.
    let prefix = deck
        .checksum_sha256
        .get(..8)
        .unwrap_or(&deck.checksum_sha256)
        .to_string();
    let mut matches: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(upload_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(&prefix) && name.ends_with(".apkg") {
                matches.push(name);
            }
        }
    }
    matches.sort();
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(format!(
            "uploaded package file for deck {deck_id} is missing from the upload directory — re-upload the deck"
        )),
        _ => Err(format!(
            "uploaded package for deck {deck_id} is ambiguous ({} checksum-prefix matches) — re-upload the deck",
            matches.len()
        )),
    }
}

/// Resolve a distribution target and prove the caller may reach it, returning
/// the canonical id to persist.
///
/// - `class` → the caller must own the class (admins may reach any existing
///   class) per [`scope::require_class_owner`]; canonical id is the class UUID.
/// - `user` → the id **or** username must resolve to a real `student` row
///   ([`scope::resolve_student_key`]) that the caller may see
///   ([`scope::require_student_visible`]); canonical id is the numeric id.
/// - anything else (notably `group`) → `None`. There is no group/cohort
///   membership store to authorize against (cohorts are free-text
///   `users.subsection_id` with no owner), so it fails closed.
///
/// `Ok(None)` covers both missing and foreign targets: the caller answers with
/// one body either way, so the endpoint stays free of an existence oracle.
/// Database failures propagate.
async fn authorized_target(
    db: &DatabaseConnection,
    user: &AuthUser,
    target_type: &str,
    target_id: &str,
) -> Result<Option<String>> {
    match target_type {
        "class" => match scope::require_class_owner(db, user, target_id).await {
            Ok(class) => Ok(Some(class.id)),
            Err(loco_rs::Error::NotFound) => Ok(None),
            Err(e) => Err(e),
        },
        "user" => {
            let student = match scope::resolve_student_key(db, target_id).await {
                Ok(s) => s,
                Err(loco_rs::Error::NotFound) => return Ok(None),
                Err(e) => return Err(e),
            };
            match scope::require_student_visible(db, user, student.id).await {
                Ok(()) => Ok(Some(student.id.to_string())),
                Err(loco_rs::Error::NotFound) => Ok(None),
                Err(e) => Err(e),
            }
        }
        _ => Ok(None),
    }
}

#[utoipa::path(
    post,
    path = "/management/decks/{deck_id}/distribute",
    params(
        ("deck_id" = String, Path, description = "Deck ID to distribute")
    ),
    request_body = DistributeDeckRequest,
    responses(
        (status = 201, description = "Deck distributed successfully", body = DeckDistributionResponse),
        (status = 404, description = "Deck not found"),
        (status = 400, description = "Invalid target")
    ),
    tag = TAG
)]
pub async fn distribute_deck(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(deck_id): Path<String>,
    Json(payload): Json<DistributeDeckRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let deck_i32: i32 = match deck_id.parse() {
        Ok(n) => n,
        Err(_) => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Invalid deck ID: {}", deck_id),
            });
        }
    };

    tracing::info!(
        "Distributing deck {} ({}) to {}:{}",
        deck_id,
        deck_i32,
        payload.target_type,
        payload.target_id
    );

    if !["user", "group", "class"].contains(&payload.target_type.as_str()) {
        return format::json(ApiResponse {
            success: false,
            message: "target_type must be one of: user, group, class".to_string(),
        });
    }

    let _deck = match scope::find_owned_deck(&ctx.db, &user, deck_i32).await? {
        Some(d) => d,
        // T-248 S2d: a foreign deck answers exactly like a missing one.
        None => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Deck {} not found", deck_id),
            });
        }
    };

    // T-248 S2d follow-up: owning (or being allowed to see) the deck is not
    // enough — the *recipient* must be reachable by the caller too. Foreign and
    // missing targets answer with the same body and write no row, and the
    // message echoes only values the caller supplied, so this is not an
    // existence oracle.
    let target_id =
        match authorized_target(&ctx.db, &user, &payload.target_type, &payload.target_id).await? {
            Some(id) => id,
            None => {
                return format::json(ApiResponse {
                    success: false,
                    message: format!(
                        "Target {} {} not found",
                        payload.target_type, payload.target_id
                    ),
                });
            }
        };

    let dist = dist_entity::ActiveModel {
        id: ActiveValue::NotSet, // pk_auto handles this
        deck_id: Set(deck_i32),
        target_type: Set(payload.target_type.clone()),
        target_id: Set(target_id.clone()),
        // T-248 S2d: record who actually distributed the deck (the audit
        // trail was writing the nil UUID, so every distribution looked
        // anonymous).
        distributed_by: Set(scope::owner_id(&user)),
        distributed_at: Set(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64),
    }
    .insert(&ctx.db)
    .await
    .map_err(|e| {
        tracing::error!("distribute_deck insert DB error: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    tracing::info!(
        "Deck {} distributed to {}:{}",
        deck_id,
        dist.target_type,
        dist.target_id
    );

    format::json(DeckDistributionResponse {
        deck_id: dist.deck_id.to_string(),
        target_type: dist.target_type.clone(),
        target_id: dist.target_id.clone(),
        status: "distributed".to_string(),
        distributed_at: dist.distributed_at,
    })
}

/// Get metadata for a single deck.
#[utoipa::path(
    get,
    path = "/management/decks/{deck_id}",
    params(
        ("deck_id" = String, Path, description = "Deck ID")
    ),
    responses(
        (status = 200, description = "Deck metadata", body = DeckInfo),
        (status = 404, description = "Deck not found")
    ),
    tag = TAG
)]
pub async fn get_deck(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(deck_id): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let deck_i32: i32 = match deck_id.parse() {
        Ok(n) => n,
        Err(_) => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Invalid deck ID: {}", deck_id),
            });
        }
    };

    let deck = match scope::find_owned_deck(&ctx.db, &user, deck_i32).await? {
        Some(d) => d,
        // T-248 S2d: a foreign deck is indistinguishable from a missing one.
        None => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Deck {} not found", deck_id),
            });
        }
    };

    format::json(DeckInfo {
        id: deck.id.to_string(),
        name: deck.name,
        card_count: deck.card_count as u32,
        created_at: deck.created_at,
        updated_at: deck.updated_at,
        distribution_count: 0,
        track_id: deck.track_id.clone(),
    })
}

/// Delete a deck (only if not distributed to any targets).
#[utoipa::path(
    delete,
    path = "/management/decks/{deck_id}",
    params(
        ("deck_id" = String, Path, description = "Deck ID")
    ),
    responses(
        (status = 200, description = "Deck deleted", body = ApiResponse),
        (status = 409, description = "Deck has active distributions — cannot delete")
    ),
    tag = TAG
)]
pub async fn delete_deck(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(deck_id): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    tracing::warn!("Delete request for deck: {}", deck_id);

    let deck_i32: i32 = match deck_id.parse() {
        Ok(n) => n,
        Err(_) => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Invalid deck ID: {}", deck_id),
            });
        }
    };

    // T-248 S2d: ownership first. The distribution-count check below can only
    // run for a deck the caller owns — otherwise its message
    // ("has N active distributions") would confirm that a foreign deck id
    // exists.
    let deck = match scope::find_owned_deck(&ctx.db, &user, deck_i32).await? {
        Some(d) => d,
        None => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Deck {} not found", deck_id),
            });
        }
    };

    // Check for active distributions
    let dist_count: u64 = dist_entity::Entity::find()
        .filter(dist_entity::Column::DeckId.eq(deck_id.clone()))
        .count(&ctx.db)
        .await
        .map_err(|e| {
            tracing::error!("delete_deck count DB error: {:?}", e);
            loco_rs::Error::InternalServerError
        })?;

    if dist_count > 0 {
        return format::json(ApiResponse {
            success: false,
            message: format!(
                "Cannot delete deck {} — has {} active distributions",
                deck_id, dist_count
            ),
        });
    }

    let deck_model: deck_entity::ActiveModel = deck.into();
    deck_model.delete(&ctx.db).await.map_err(|e| {
        tracing::error!("delete_deck delete DB error: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    format::json(ApiResponse {
        success: true,
        message: format!("Deck {} deleted", deck_id),
    })
}

/// Bind a deck to a track (P2 minimal deck-track binding).
#[utoipa::path(
    put,
    path = "/management/decks/{deck_id}/track",
    params(
        ("deck_id" = i32, Path, description = "Deck ID")
    ),
    request_body = BindDeckTrackRequest,
    responses(
        (status = 200, description = "Deck bound to track", body = ApiResponse)
    ),
    tag = TAG
)]
pub async fn bind_deck_track(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Path(deck_id): Path<String>,
    Json(payload): Json<BindDeckTrackRequest>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;

    let deck_i32: i32 = match deck_id.parse() {
        Ok(n) => n,
        Err(_) => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Invalid deck ID: {}", deck_id),
            });
        }
    };

    let deck = match scope::find_owned_deck(&ctx.db, &user, deck_i32).await? {
        Some(d) => d,
        // T-248 S2d: a foreign deck is indistinguishable from a missing one.
        None => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Deck {} not found", deck_id),
            });
        }
    };

    let track = match track_entity::Entity::find_by_id(payload.track_id.clone())
        .one(&ctx.db)
        .await
        .map_err(|e| {
            tracing::error!("bind_deck_track DB error (track lookup): {:?}", e);
            loco_rs::Error::InternalServerError
        })? {
        Some(t) => t,
        None => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Track {} not found", payload.track_id),
            });
        }
    };

    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let mut deck: deck_entity::ActiveModel = deck.into();
    deck.track_id = Set(Some(payload.track_id.clone()));
    deck.updated_at = Set(now_ts);
    deck.update(&ctx.db).await.map_err(|e| {
        tracing::error!("bind_deck_track update failed: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    tracing::info!(
        "Deck {} bound to track {} ({})",
        deck_i32,
        payload.track_id,
        track.name
    );
    format::json(ApiResponse {
        success: true,
        message: format!("Deck {} bound to track {}", deck_i32, payload.track_id),
    })
}

/// Unbind a deck from its track (P2 minimal deck-track binding).
#[utoipa::path(
    delete,
    path = "/management/decks/{deck_id}/track",
    params(
        ("deck_id" = i32, Path, description = "Deck ID")
    ),
    responses(
        (status = 200, description = "Deck unbound from track", body = ApiResponse)
    ),
    tag = TAG
)]
pub async fn unbind_deck_track(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Path(deck_id): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;

    let deck_i32: i32 = match deck_id.parse() {
        Ok(n) => n,
        Err(_) => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Invalid deck ID: {}", deck_id),
            });
        }
    };

    let deck = match scope::find_owned_deck(&ctx.db, &user, deck_i32).await? {
        Some(d) => d,
        // T-248 S2d: a foreign deck is indistinguishable from a missing one.
        None => {
            return format::json(ApiResponse {
                success: false,
                message: format!("Deck {} not found", deck_id),
            });
        }
    };

    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let mut deck: deck_entity::ActiveModel = deck.into();
    deck.track_id = Set(None);
    deck.updated_at = Set(now_ts);
    deck.update(&ctx.db).await.map_err(|e| {
        tracing::error!("unbind_deck_track update failed: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    tracing::info!("Deck {} unbound from track", deck_i32);
    format::json(ApiResponse {
        success: true,
        message: format!("Deck {} unbound from track", deck_i32),
    })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_ankiweb_share_link_becomes_download() {
        let (url, name) =
            normalize_import_url("https://ankiweb.net/shared/decks/1234567890").unwrap();
        assert_eq!(url, "https://ankiweb.net/apkg/download/1234567890");
        assert_eq!(name, "1234567890.apkg");
    }

    #[test]
    fn normalize_direct_apkg_link_keeps_basename() {
        let (url, name) =
            normalize_import_url("https://example.com/path/my%20deck.apkg?v=2").unwrap();
        assert!(url.starts_with("https://example.com/path/"));
        assert_eq!(name, "my%20deck.apkg");
    }

    #[test]
    fn normalize_ensures_apkg_suffix() {
        let (_, name) = normalize_import_url("https://example.com/download").unwrap();
        assert_eq!(name, "download.apkg");
    }

    #[test]
    fn normalize_rejects_bad_input() {
        assert!(normalize_import_url("").is_err());
        assert!(normalize_import_url("   ").is_err());
        assert!(normalize_import_url("not a url").is_err());
        assert!(normalize_import_url("ftp://example.com/x.apkg").is_err());
        assert!(normalize_import_url("file:///etc/passwd").is_err());
        // AnkiWeb path that is not a share key must not be rewritten.
        let (url, _) = normalize_import_url("https://ankiweb.net/shared/decks/../etc").unwrap();
        assert!(!url.contains("/apkg/download"));
    }

    #[test]
    fn private_addresses_are_disallowed() {
        let bad = [
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.169.254", // cloud metadata
            "100.64.0.1",      // CGNAT / Tailscale
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
        ];
        for ip in bad {
            let ip: std::net::IpAddr = ip.parse().unwrap();
            assert!(is_disallowed_ip(ip), "{ip} should be disallowed");
        }
        let good = ["8.8.8.8", "1.1.1.1", "93.184.216.34", "2606:4700::1111"];
        for ip in good {
            let ip: std::net::IpAddr = ip.parse().unwrap();
            assert!(!is_disallowed_ip(ip), "{ip} should be allowed");
        }
    }

    #[test]
    fn content_disposition_parses_quoted_and_bare() {
        assert_eq!(
            content_disposition_filename("attachment; filename=\"my deck.apkg\"").as_deref(),
            Some("my deck.apkg")
        );
        assert_eq!(
            content_disposition_filename("attachment; filename=plain.apkg").as_deref(),
            Some("plain.apkg")
        );
        assert_eq!(content_disposition_filename("attachment"), None);
    }
}
