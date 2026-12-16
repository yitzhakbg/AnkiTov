//! Deck Library — one-click import of bundled seed decks.
//!
//! ## Purpose
//!
//! Lets a teacher/admin add a deck from the built-in deck library with a
//! single click from the management console, instead of the old
//! download-then-upload ceremony. The library is the set of `.apkg` seed
//! packages shipped with the install (`content/seed/packages/`).
//!
//! ## Flow
//!
//! 1. `GET /management/decks/available` — lists every bundled package with
//!    its title, language, expected card count, size, and whether it is
//!    already imported. Metadata comes from the seed manifest
//!    (`content/seed/manifest.json`) when available, with filename-derived
//!    fallbacks.
//! 2. `POST /management/decks/available/{name}/import` — imports the package
//!    into the shared collection via AnkiConnect `importPackage` (the only
//!    scheduler-safe import path, per Zone 2 rules), then registers it in
//!    the `decks` table under the deck's actual name (AnkiConnect takes
//!    only the package path; the deck name comes from inside the package,
//!    so it is resolved by diffing `deckNames` across the import).
//!    Idempotent **per caller**: re-importing a package you already own
//!    returns your record. The Anki collection is shared, so a package
//!    imported by another teacher is adopted — a caller-owned metadata row
//!    is registered without re-running `importPackage`. Adoption keys on the
//!    `decks.imported_package` provenance marker (written only here, never
//!    accepted from a payload) and derives the row's facts from the package
//!    file and seed manifest, so no other owner's row id or metadata is ever
//!    exposed.
//!
//! ## Safety
//!
//! - Package names are validated against a strict allowlist pattern
//!   (`[A-Za-z0-9._-]+`, must end in `.apkg`) — no path traversal.
//! - Imports go through Anki's own scheduler; no direct SQLite writes.
//! - Requires `teacher` or `admin` role, like the rest of deck management.

use crate::middleware::auth::{ensure_role, AuthUser};
use crate::models::entities::deck as deck_entity;
use crate::models::management::{ApiResponse, DeckInfo};
use crate::services::anki_connect::{AnkiConnectClient, AnkiConnectError};
use axum::extract::{Path, State};
use axum::Extension;
use loco_rs::prelude::*;
use sea_orm::{entity::prelude::EntityTrait, ActiveModelTrait, ActiveValue, QueryFilter, Set};
use serde::Serialize;
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

const TAG: &str = "Management Console";

// Package-library resolvers are shared with the seat manager (T-234) and
// live in the service layer.
use crate::services::deck_paths::{seed_packages_dir, valid_package_name};
use crate::services::scope;

/// Provenance marker written by this module: the row was created by importing
/// exactly this library package. Only the import path sets it (never a request
/// payload), so it cannot be planted by a caller — which makes it the only
/// trustworthy "already in the shared collection" signal (T-248 S2d
/// follow-up).
fn has_library_provenance(deck: &deck_entity::Model, package: &str) -> bool {
    deck.imported_package.as_deref() == Some(package)
}

/// Legacy (pre-`imported_package`) "already imported" heuristic: rows written
/// before the provenance column carry the package name in their description,
/// or their name equals the expected deck title. Kept for the display-only
/// `imported` flag and for a caller's **own** pre-migration row — never as
/// cross-owner adoption evidence, because a caller can plant such a row
/// through the probe write path.
fn covers_package_legacy(deck: &deck_entity::Model, package: &str, expected_name: &str) -> bool {
    deck.description
        .as_deref()
        .map(|desc| desc.contains(package))
        .unwrap_or(false)
        || deck.name == expected_name
}

/// Human-friendly deck name from a package filename stem:
/// `english-vocabulary-en.apkg` → `English Vocabulary (en)`.
fn friendly_deck_name(stem: &str) -> String {
    let (base, lang) = match stem.rsplit_once('-') {
        Some((b, l)) if l.len() == 2 && l.chars().all(|c| c.is_ascii_alphabetic()) => (b, Some(l)),
        _ => (stem, None),
    };
    let title = base
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    match lang {
        Some(l) => format!("{title} ({l})"),
        None => title,
    }
}

/// One deck entry from the seed manifest (`content/seed/manifest.json`).
#[derive(Debug, Default, Clone)]
struct ManifestEntry {
    title: Option<String>,
    locale: Option<String>,
    card_count: Option<i64>,
}

/// Load the seed manifest keyed by package filename (e.g.
/// `english-vocabulary-en.apkg`).
///
/// The manifest lives next to the packages directory (`content/seed/
/// manifest.json`). Missing or malformed manifests degrade gracefully —
/// callers fall back to filename-derived metadata.
fn seed_manifest() -> std::collections::BTreeMap<String, ManifestEntry> {
    let mut map = std::collections::BTreeMap::new();
    let manifest_path = seed_packages_dir()
        .parent()
        .map(|p| p.join("manifest.json"));
    let Some(manifest_path) = manifest_path else {
        return map;
    };
    let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
        tracing::debug!("deck library: no seed manifest at {:?}", manifest_path);
        return map;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        tracing::warn!("deck library: seed manifest at {manifest_path:?} is not valid JSON");
        return map;
    };
    let Some(decks) = value.get("decks").and_then(|d| d.as_array()) else {
        return map;
    };
    for deck in decks {
        let file = deck.get("file").and_then(|f| f.as_str()).unwrap_or("");
        let package = file.rsplit('/').next().unwrap_or(file).to_string();
        if package.is_empty() {
            continue;
        }
        map.insert(
            package,
            ManifestEntry {
                title: deck.get("title").and_then(|t| t.as_str()).map(String::from),
                locale: deck
                    .get("locale")
                    .and_then(|l| l.as_str())
                    .map(String::from),
                card_count: deck.get("card_count").and_then(|c| c.as_i64()),
            },
        );
    }
    map
}

/// One entry in the deck library listing.
#[derive(Debug, Serialize, ToSchema)]
pub struct AvailableDeck {
    /// Package filename (the `:name` path parameter for import).
    pub package: String,
    /// Deck title (from the seed manifest when available).
    pub name: String,
    /// Language tag (manifest locale, or parsed from the filename).
    pub language: Option<String>,
    /// Expected card count from the seed manifest, if known.
    pub card_count: Option<i64>,
    /// File size in bytes.
    pub file_size_bytes: i64,
    /// True if this package is already registered/imported.
    pub imported: bool,
}

/// List the bundled deck library.
///
/// Returns every `.apkg` in the seed-packages directory with import status.
#[utoipa::path(
    get,
    path = "/management/decks/available",
    responses(
        (status = 200, description = "Deck library listing", body = Vec<AvailableDeck>),
        (status = 500, description = "Library directory unavailable")
    ),
    tag = TAG
)]
pub async fn list_available_decks(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;
    let entries = available_decks(&ctx, &user).await?;
    format::json(entries)
}

/// Core listing shared by the teacher/admin console route (formerly also by
/// the student reviewer endpoint `GET /reviewer/seed-packs`, T-204, removed
/// with the reviewer in T-237): every `.apkg` in
/// the seed-packages directory with manifest metadata and the caller's import
/// status.
///
/// `imported` is per-caller: it only reflects decks visible to `user` through
/// `scope::deck_scope` (an admin sees the whole collection; a teacher sees
/// their own rows). Another teacher's import must not flip this caller's
/// library to "already added" — each teacher adopts the package into their
/// own row via the import endpoint (T-315 bug 1a).
pub(crate) async fn available_decks(
    ctx: &AppContext,
    user: &AuthUser,
) -> Result<Vec<AvailableDeck>> {
    let dir = seed_packages_dir();
    let mut entries: Vec<AvailableDeck> = Vec::new();
    let read_dir = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) => {
            tracing::error!("deck library dir {:?} unreadable: {:?}", dir, e);
            return Err(loco_rs::Error::InternalServerError);
        }
    };

    // Decks already registered in the caller's scope (admin: whole collection;
    // teacher: own rows). Scoping here keeps the `imported` flag per-caller.
    let existing: Vec<deck_entity::Model> = deck_entity::Entity::find()
        .filter(scope::deck_scope(user))
        .all(&ctx.db)
        .await
        .unwrap_or_default();
    let manifest = seed_manifest();

    let mut packages: Vec<(String, i64)> = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("apkg") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let size = entry.metadata().map(|m| m.len() as i64).unwrap_or(0);
        packages.push((file_name.to_string(), size));
    }
    packages.sort();

    for (package, size) in packages {
        let stem = package.trim_end_matches(".apkg").to_string();
        let meta = manifest.get(&package);
        let language = meta.and_then(|m| m.locale.clone()).or_else(|| {
            stem.rsplit_once('-').and_then(|(_, l)| {
                if l.len() == 2 && l.chars().all(|c| c.is_ascii_alphabetic()) {
                    Some(l.to_string())
                } else {
                    None
                }
            })
        });
        let name = meta
            .and_then(|m| m.title.clone())
            .unwrap_or_else(|| friendly_deck_name(&stem));
        let card_count = meta.and_then(|m| m.card_count);
        // Imported = a registered deck carries this package's provenance, or
        // (display-only, pre-migration rows) its description/name looks like
        // this package. Nothing is copied from these rows — the flag only
        // drives the "already imported" badge.
        let imported = existing.iter().any(|d| {
            has_library_provenance(d, &package) || covers_package_legacy(d, &package, &name)
        });
        entries.push(AvailableDeck {
            package,
            name,
            language,
            card_count,
            file_size_bytes: size,
            imported,
        });
    }

    Ok(entries)
}

/// Import a deck from the library with one click.
///
/// Imports the named bundled package into the shared collection via
/// AnkiConnect and registers it in the `decks` table. Idempotent.
#[utoipa::path(
    post,
    path = "/management/decks/available/{name}/import",
    params(
        ("name" = String, Path, description = "Package filename from the deck library (e.g. english-vocabulary-en.apkg)")
    ),
    responses(
        // House style: client errors return 200 with `success: false`
        // (same as the rest of the management surface).
        (status = 200, description = "Deck imported (idempotent re-import returns the existing record); invalid name or unknown package returns success = false", body = DeckInfo),
        (status = 500, description = "Import failed")
    ),
    tag = TAG
)]
pub async fn import_available_deck(
    Extension(user): Extension<AuthUser>,
    State(ctx): State<AppContext>,
    Path(name): Path<String>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;

    if !valid_package_name(&name) {
        return format::json(ApiResponse {
            success: false,
            message: "Invalid package name".to_string(),
        });
    }

    let dir = seed_packages_dir();
    let path = dir.join(&name);
    if !path.is_file() {
        return format::json(ApiResponse {
            success: false,
            message: format!("Package not found in library: {name}"),
        });
    }

    let stem = name.trim_end_matches(".apkg").to_string();
    let manifest = seed_manifest();
    let expected_name = manifest
        .get(&name)
        .and_then(|m| m.title.clone())
        .unwrap_or_else(|| friendly_deck_name(&stem));

    // A registered deck carries this package's marker in its description, or
    // its name matches the expected deck title.
    let all_decks = deck_entity::Entity::find()
        .all(&ctx.db)
        .await
        .map_err(|e| {
            tracing::error!("deck library idempotency lookup failed: {:?}", e);
            loco_rs::Error::InternalServerError
        })?;
    let owner = scope::owner_id(&user);

    // Per-caller idempotency: re-importing a package you already own returns
    // your own record (never another owner's id). A caller's own pre-migration
    // row (no provenance column) still resolves via the legacy text match.
    if let Some(own) = all_decks.iter().find(|d| {
        d.uploaded_by == owner
            && (has_library_provenance(d, &name)
                || (d.imported_package.is_none()
                    && covers_package_legacy(d, &name, &expected_name)))
    }) {
        return format::json(DeckInfo {
            id: own.id.to_string(),
            name: own.name.clone(),
            card_count: own.card_count as u32,
            created_at: own.created_at,
            updated_at: own.updated_at,
            distribution_count: 0,
            track_id: own.track_id.clone(),
        });
    }

    // The collection is shared (one Anki instance serves every teacher), so
    // the package may already be imported under another owner. Adopt it ONLY
    // on library provenance (`imported_package`), never on text that a caller
    // could plant. The adopted row's facts are derived from the package
    // itself (checksum + size from the file on disk, card count from the seed
    // manifest) — nothing is copied out of the other owner's row.
    if let Some(source) = all_decks.iter().find(|d| has_library_provenance(d, &name)) {
        let file_data = std::fs::read(&path).map_err(|e| {
            tracing::error!("deck library adoption read {:?} failed: {:?}", path, e);
            loco_rs::Error::InternalServerError
        })?;
        let checksum = hex::encode(Sha256::digest(&file_data));
        let file_size = file_data.len() as i64;
        let card_count = manifest.get(&name).and_then(|m| m.card_count).unwrap_or(0) as i32;
        let now_ts = chrono::Utc::now().timestamp();
        let adopted = deck_entity::ActiveModel {
            id: ActiveValue::NotSet,
            name: Set(expected_name.clone()),
            description: Set(Some(format!("Imported from deck library ({name})"))),
            card_count: Set(card_count),
            file_size_bytes: Set(file_size),
            checksum_sha256: Set(checksum),
            uploaded_by: Set(owner.clone()),
            created_at: Set(now_ts),
            updated_at: Set(now_ts),
            // A new row starts unbound: `track_id` is per-owner state (S2e).
            track_id: ActiveValue::NotSet,
            package_file: ActiveValue::NotSet,
            imported_package: Set(Some(name.clone())),
        }
        .insert(&ctx.db)
        .await
        .map_err(|e| {
            tracing::error!("deck library adoption of {name} failed: {:?}", e);
            loco_rs::Error::InternalServerError
        })?;

        tracing::info!(
            "Deck library package {name} adopted for caller {owner}: id={} (source id={})",
            adopted.id,
            source.id
        );

        return format::json(DeckInfo {
            id: adopted.id.to_string(),
            name: adopted.name,
            card_count: adopted.card_count as u32,
            created_at: adopted.created_at,
            updated_at: adopted.updated_at,
            distribution_count: 0,
            track_id: adopted.track_id.clone(),
        });
    }

    // Import through Anki's own scheduler (Zone 2 — the only safe path).
    let client = anki_client();
    let file_data = std::fs::read(&path).map_err(|e| {
        tracing::error!("deck library read {:?} failed: {:?}", path, e);
        loco_rs::Error::InternalServerError
    })?;
    let checksum = hex::encode(Sha256::digest(&file_data));
    let file_size = file_data.len() as i64;

    // AnkiConnect's Anki runs OUTSIDE this process's filesystem view: inside
    // the flatpak the seed dir lives under /app, which the host-side Anki
    // cannot open ("Failed to open ...: No such file or directory" → 500).
    // Stage a copy into the data dir — host-visible, because the sandbox
    // mounts the real home — and hand AnkiConnect the staged path instead.
    let staging_dir = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join("anki-import-staging");
    std::fs::create_dir_all(&staging_dir).map_err(|e| {
        tracing::error!(
            "deck library staging dir {:?} create failed: {:?}",
            staging_dir,
            e
        );
        loco_rs::Error::InternalServerError
    })?;
    let staged_path = staging_dir.join(&name);
    std::fs::write(&staged_path, &file_data).map_err(|e| {
        tracing::error!(
            "deck library staging write {:?} failed: {:?}",
            staged_path,
            e
        );
        loco_rs::Error::InternalServerError
    })?;

    // AnkiConnect importPackage takes only the path — the deck name comes
    // from inside the package. Resolve the actual imported deck name by
    // diffing deckNames across the import.
    let before: std::collections::HashSet<String> = client
        .deck_names()
        .await
        .map(|names| names.into_iter().collect())
        .unwrap_or_default();

    let imported = client
        .import_package(&staged_path.display().to_string())
        .await
        .map_err(|e| {
            tracing::error!("deck library import {name} failed: {:?}", e);
            // AnkiConnect unreachable (no Anki running — common in local
            // deploys where the backend container has no Anki binary):
            // return a clear, actionable message instead of a raw 500 that
            // the console renders as an opaque "server error".
            if matches!(e, AnkiConnectError::Unreachable(_)) {
                return loco_rs::Error::CustomError(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    loco_rs::controller::ErrorDetail::new(
                        "anki_unreachable",
                        "Deck import needs Anki running with the AnkiConnect \
                         add-on, but it could not be reached. Start Anki (or \
                         click Refresh to auto-launch it) and try again.",
                    ),
                );
            }
            loco_rs::Error::InternalServerError
        })?;
    if !imported {
        tracing::warn!("deck library import {name}: AnkiConnect returned false");
    }

    let deck_name = match client.deck_names().await {
        Ok(after) => {
            let new_decks: Vec<String> =
                after.into_iter().filter(|n| !before.contains(n)).collect();
            if new_decks.len() == 1 {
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
                tracing::warn!("deck library import {name}: multiple new decks, picked {picked:?}");
                picked
            }
        }
        Err(e) => {
            tracing::warn!(
                "deck library post-import deckNames failed for {name}: {:?}",
                e
            );
            expected_name.clone()
        }
    };

    // Real card count from the collection after import.
    let card_count: i32 = match client.find_cards(&format!("deck:\"{deck_name}\"")).await {
        Ok(cards) => cards.len() as i32,
        Err(e) => {
            tracing::warn!(
                "deck library post-import count failed for {deck_name}: {:?}",
                e
            );
            0
        }
    };

    let now_ts = chrono::Utc::now().timestamp();
    let deck = deck_entity::ActiveModel {
        id: ActiveValue::NotSet,
        name: Set(deck_name.clone()),
        description: Set(Some(format!("Imported from deck library ({name})"))),
        card_count: Set(card_count),
        file_size_bytes: Set(file_size),
        checksum_sha256: Set(checksum),
        uploaded_by: Set(user.id.to_string()),
        created_at: Set(now_ts),
        updated_at: Set(now_ts),
        track_id: ActiveValue::NotSet,
        // Seed packages resolve by name against the seed library at seat
        // spawn — no persisted-file record (T-234).
        package_file: ActiveValue::NotSet,
        // Library provenance: this row was created by importing this package.
        imported_package: Set(Some(name.clone())),
    }
    .insert(&ctx.db)
    .await
    .map_err(|e| {
        tracing::error!("deck library register {deck_name} failed: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    tracing::info!(
        "Deck imported from library: id={}, name={}, package={}, cards={}",
        deck.id,
        deck.name,
        name,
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

/// Construct a Zone 2 AnkiConnect client from environment config
/// (same resolution as `management::anki_ops`). Shared with the manual
/// deck upload path (`management::decks::upload_deck`), which routes
/// through the same Zone 2 import machinery.
pub(crate) fn anki_client() -> AnkiConnectClient {
    let port: u16 = std::env::var("ANKICONNECT_PORT")
        .unwrap_or_else(|_| "8765".to_string())
        .parse()
        .unwrap_or(8765);
    let api_key = std::env::var("ANKICONNECT_API_KEY").ok();
    AnkiConnectClient::new(port, api_key)
}
