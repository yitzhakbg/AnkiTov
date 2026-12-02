//! In-process sliding-window rate limiter (T-251).
//!
//! Extracted from the drill-link front door (`controllers/drill.rs`, T-215)
//! so credential endpoints can share one tested implementation. The backend
//! is a single process, so a `Mutex<HashMap>` is sufficient — no Redis, no
//! extra dependency.
//!
//! # Semantics
//!
//! A key's window starts on its first recorded hit and lasts `window`. The
//! first `limit` hits inside the window are allowed; hit `limit + 1` and
//! every hit after it are [`Decision::Limited`] until the window rolls over,
//! at which point the counter resets.
//!
//! Callers that rate-limit only *failures* (e.g. failed logins) record a hit
//! after the failure and call [`peek`] before doing the expensive work, so a
//! successful attempt never consumes budget and a tripped key never reaches
//! password verification.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Outcome of a rate-limit check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The hit is within budget.
    Allowed,
    /// The hit is over budget; `retry_after_secs` is the whole-second wait
    /// (always `>= 1`) until the window resets.
    Limited { retry_after_secs: u64 },
}

/// Maximum distinct keys retained before stale windows are pruned, so a
/// spray of unique keys cannot grow the map without bound.
const PRUNE_THRESHOLD: usize = 4096;

/// One key's window: start instant and hit count.
type Window = (Instant, u32);

fn limiter() -> &'static Mutex<HashMap<String, Window>> {
    static LIMITER: OnceLock<Mutex<HashMap<String, Window>>> = OnceLock::new();
    LIMITER.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_map<T>(f: impl FnOnce(&mut HashMap<String, Window>) -> T) -> T {
    let mut guard = limiter().lock().unwrap_or_else(|p| p.into_inner());
    f(&mut guard)
}

/// Reset `key`'s window and count when it has expired, and return the entry
/// for further use.
fn fresh_entry<'a>(
    map: &'a mut HashMap<String, Window>,
    key: &str,
    now: Instant,
    window: Duration,
) -> &'a mut Window {
    if map.len() > PRUNE_THRESHOLD {
        map.retain(|_, (start, _)| now.duration_since(*start) < 2 * window);
    }
    let entry = map.entry(key.to_string()).or_insert((now, 0));
    if now.duration_since(entry.0) >= window {
        *entry = (now, 0);
    }
    entry
}

/// Whole seconds left in the window, clamped to `1..=window`.
fn retry_after(now: Instant, start: Instant, window: Duration) -> u64 {
    let left = window.saturating_sub(now.duration_since(start)).as_secs();
    let cap = window.as_secs().max(1);
    left.clamp(1, cap)
}

/// Report whether `key` has exhausted its budget **without recording a hit**.
///
/// Returns `Some(retry_after_secs)` once `limit` hits have been recorded in
/// the current window (the next call to [`hit`] would be `Limited`), and
/// `None` while budget remains or the key is unknown.
pub fn peek(key: &str, limit: u32, window: Duration) -> Option<u64> {
    with_map(|map| {
        let now = Instant::now();
        let (start, count) = *map.get(key)?;
        if now.duration_since(start) >= window {
            return None;
        }
        (count >= limit).then(|| retry_after(now, start, window))
    })
}

/// Record one hit for `key` and report whether it was allowed.
pub fn hit(key: &str, limit: u32, window: Duration) -> Decision {
    with_map(|map| {
        let now = Instant::now();
        let entry = fresh_entry(map, key, now, window);
        entry.1 += 1;
        if entry.1 > limit {
            Decision::Limited {
                retry_after_secs: retry_after(now, entry.0, window),
            }
        } else {
            Decision::Allowed
        }
    })
}

/// Record one hit for `key`, discarding the decision.
///
/// Used by failure-only callers after a rejected credential attempt.
pub fn record(key: &str, limit: u32, window: Duration) {
    let _ = hit(key, limit, window);
}

/// Forget `key` entirely (e.g. after a successful login from that account).
pub fn clear(key: &str) {
    with_map(|map| {
        map.remove(key);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key unique per test so the shared process-wide map cannot bleed
    /// state between tests.
    fn unique(prefix: &str) -> String {
        format!("{prefix}-{}", uuid::Uuid::new_v4())
    }

    #[test]
    fn allows_limit_then_limits() {
        let key = unique("rl");
        let window = Duration::from_secs(60);
        for _ in 0..3 {
            assert_eq!(hit(&key, 3, window), Decision::Allowed);
        }
        match hit(&key, 3, window) {
            Decision::Limited { retry_after_secs } => {
                assert!((1..=60).contains(&retry_after_secs));
            }
            Decision::Allowed => panic!("over-budget hit must be limited"),
        }
        // Other keys are unaffected.
        assert_eq!(hit(&unique("rl-other"), 3, window), Decision::Allowed);
        clear(&key);
        assert!(peek(&key, 3, window).is_none());
    }

    #[test]
    fn peek_does_not_consume_budget() {
        let key = unique("peek");
        let window = Duration::from_secs(60);
        for _ in 0..40 {
            assert!(peek(&key, 2, window).is_none());
        }
    }

    #[test]
    fn clear_resets_counter() {
        let key = unique("clear");
        let window = Duration::from_secs(60);
        for _ in 0..2 {
            record(&key, 2, window);
        }
        assert!(peek(&key, 2, window).is_some());
        clear(&key);
        assert!(peek(&key, 2, window).is_none());
    }

    #[test]
    fn zero_limit_limits_every_hit() {
        let key = unique("zero");
        assert!(matches!(
            hit(&key, 0, Duration::from_secs(60)),
            Decision::Limited { .. }
        ));
    }
}
