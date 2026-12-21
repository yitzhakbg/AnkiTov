//! Live state of the self-hosted Anki sync server (T-327 Task 4).
//!
//! Two read-only probes feed the dashboard's Sync page:
//!
//! - [`server_health`]: `GET {internal}/health` on the loopback URL the
//!   `ankitov-sync` unit listens on (2 s timeout).
//! - [`last_sync_for`]: the mtime of `SYNC_BASE/<username>/collection.anki2`.
//!   The upstream server writes that file on every sync that changes the
//!   collection and creates it on the first one, so "no file" = never synced.
//!   The backend user is in the `ankitov-sync` group (postinst) and only stats
//!   the file; it never opens a student's collection.
//!
//! Plan: `specs/plans/2026-12-21-classic-deck-sync.md` (Task 4).

use std::path::PathBuf;
use std::time::Duration;

/// Loopback URL of the sync server (the unit's `SYNC_HOST:SYNC_PORT`).
pub const DEFAULT_INTERNAL_URL: &str = "http://127.0.0.1:27701/";
/// The unit's `SYNC_BASE` (`StateDirectory=ankitov-sync`).
pub const DEFAULT_SYNC_BASE: &str = "/var/lib/ankitov-sync";
/// A student whose last sync is older than this reads as `stale`.
pub const STALE_AFTER_SECS: i64 = 7 * 24 * 3600;

/// `ANKITOV_SYNC_INTERNAL_URL`, or the packaged default.
pub fn internal_url() -> String {
    std::env::var("ANKITOV_SYNC_INTERNAL_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_INTERNAL_URL.to_string())
}

/// `ANKITOV_SYNC_BASE`, or the packaged default.
pub fn sync_base() -> PathBuf {
    std::env::var("ANKITOV_SYNC_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SYNC_BASE))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHealth {
    pub reachable: bool,
    pub latency_ms: Option<u64>,
}

/// Probe `GET {internal_url}/health`. Any transport error, timeout or non-2xx
/// is `reachable: false`.
pub async fn server_health(internal_url: &str) -> ServerHealth {
    let url = format!("{}/health", internal_url.trim_end_matches('/'));
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            return ServerHealth {
                reachable: false,
                latency_ms: None,
            }
        }
    };
    let started = std::time::Instant::now();
    match client.get(&url).send().await {
        Ok(r) if r.status().is_success() => ServerHealth {
            reachable: true,
            latency_ms: Some(started.elapsed().as_millis() as u64),
        },
        _ => ServerHealth {
            reachable: false,
            latency_ms: None,
        },
    }
}

/// Unix seconds of the student's last sync, or `None` if they never synced.
/// `username` is a stored `s<id>` (never user input), but anything that could
/// escape `SYNC_BASE` is refused anyway.
pub fn last_sync_for(username: &str) -> Option<i64> {
    if username.is_empty() || !username.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let path = sync_base().join(username).join("collection.anki2");
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let secs = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    i64::try_from(secs).ok()
}

/// `never` | `ok` | `stale` (older than [`STALE_AFTER_SECS`]).
pub fn classify(last_sync: Option<i64>, now: i64) -> &'static str {
    match last_sync {
        None => "never",
        Some(t) if now - t > STALE_AFTER_SECS => "stale",
        Some(_) => "ok",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_buckets() {
        let now = 1_000_000_000;
        assert_eq!(classify(None, now), "never");
        assert_eq!(classify(Some(now - 60), now), "ok");
        assert_eq!(classify(Some(now - STALE_AFTER_SECS - 1), now), "stale");
    }

    #[test]
    fn last_sync_refuses_path_escape() {
        assert_eq!(last_sync_for("../etc"), None);
        assert_eq!(last_sync_for("s1/../../x"), None);
        assert_eq!(last_sync_for(""), None);
    }
}
