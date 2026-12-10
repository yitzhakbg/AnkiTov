//! Property tests — recall-model invariants on the production scheduling path.
//!
//! Source of truth: `specs/audits/fsrs-sort-invariants.txt` (INVARIANT I—O).
//! Spec: `specs/harness/2026-10-04-test-gates.md` §4.
//!
//! Since T-260c (owner ruling D12) there is no in-house recall model and no
//! `ANKITOV_SCHEDULER` switch: FSRS-6 retrievability via `fsrs-rs` is the sole
//! production scorer. These properties therefore anchor on
//! [`fetch_and_sort_fsrs`], the public entry point that runs the *real*
//! pipeline (due filter → recall → urgency sort) over an open snapshot with
//! caller-supplied memory states. That keeps the invariant list below pointed
//! at shipping code instead of at a model that no longer exists.
//!
//! DB-bound pipeline invariants (L due filter, M empty tags, N track counts,
//! O missing DB) live in `property_scheduling_invariants_test.rs`; this file
//! covers the recall/scoring core (I, J, K) plus the new-card sentinel.
//!
//! Run: `cargo nextest run -p backend --test property_fsrs_sort_test`
//! Stress: `PROPTEST_CASES=10000 cargo nextest run -p backend --test property_fsrs_sort_test`

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use backend::services::fsrs_sort::fetch_and_sort_fsrs;
use backend::services::fsrs_state::{DerivedState, StateSource};
use proptest::prelude::*;
use rusqlite::{params, Connection};

/// Recall assigned to cards that carry no memory state (new cards, and the
/// defensive missing-state branch). Part of the public ranking contract.
///
/// Mirrors `NEW_CARD_SENTINEL_RECALL` in `services/fsrs_sort.rs`, which is
/// `pub(crate)` and therefore unreachable from an integration test. The
/// equality assertions below fail loudly if the production value ever drifts.
const NEW_CARD_SENTINEL_RECALL: f64 = 0.95;

/// Minimal `.anki2` schema: the columns the due-card query reads. `revlog` is
/// deliberately absent — `compute_avg_time_per_card` treats a failed revlog
/// query as "no history" and falls back to the cold-start estimate, so timing
/// is irrelevant to recall properties.
const SCHEMA: &str = "
    CREATE TABLE col (id INTEGER PRIMARY KEY, crt INTEGER NOT NULL);
    CREATE TABLE cards (
        id INTEGER PRIMARY KEY,
        nid INTEGER NOT NULL,
        type INTEGER NOT NULL DEFAULT 0,
        queue INTEGER NOT NULL DEFAULT 0,
        due INTEGER NOT NULL DEFAULT 0,
        ivl INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE notes (id INTEGER PRIMARY KEY, tags TEXT NOT NULL DEFAULT '');
";

/// One card in a synthetic collection: `(card_id, note_tags, type, queue, due, ivl)`.
type CardSpec = (i64, &'static str, i64, i64, i64, i64);

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs() as i64
}

/// Build an in-memory collection with `crt = now` (so `today_day == 0`).
///
/// Review cards therefore need `due <= 0` to be admitted, and a review card
/// with `last_review_secs == None` gets `elapsed_days == ivl` exactly — the
/// clock-free configuration the purity properties rely on.
fn collection(cards: &[CardSpec]) -> Connection {
    let conn = Connection::open_in_memory().expect("open in-memory collection");
    conn.execute_batch(SCHEMA)
        .expect("create minimal anki2 schema");
    conn.execute(
        "INSERT INTO col (id, crt) VALUES (1, ?1)",
        params![now_secs()],
    )
    .expect("insert col.crt");
    for &(id, tags, ctype, queue, due, ivl) in cards {
        conn.execute(
            "INSERT INTO notes (id, tags) VALUES (?1, ?2)",
            params![id, tags],
        )
        .expect("insert note");
        conn.execute(
            "INSERT INTO cards (id, nid, type, queue, due, ivl) \
             VALUES (?1, ?1, ?2, ?3, ?4, ?5)",
            params![id, ctype, queue, due, ivl],
        )
        .expect("insert card");
    }
    conn
}

const TAGS: [&str; 1] = ["alpha"];

fn track_tags() -> Vec<String> {
    TAGS.iter().map(|t| (*t).to_string()).collect()
}

/// Memory state for a review card reviewed `elapsed_days` ago.
fn review_state(stability: f64, difficulty: f64, elapsed_days: f64) -> DerivedState {
    DerivedState {
        stability,
        difficulty,
        last_review_secs: Some(now_secs() - (elapsed_days * 86_400.0) as i64),
        revlog_head: Some(1),
        source: StateSource::Revlog,
    }
}

/// Memory state with no review timestamp: elapsed is derived at day precision
/// from `due`/`ivl`, so recall is a pure function of the derived parameters and
/// carries no wall-clock input. This is what makes bitwise cross-call
/// comparison legitimate.
fn timeless_state(stability: f64, difficulty: f64) -> DerivedState {
    DerivedState {
        stability,
        difficulty,
        last_review_secs: None,
        revlog_head: Some(1),
        source: StateSource::Revlog,
    }
}

/// Run the production pipeline once and return `card_id → recall`.
fn recall_by_card(conn: &Connection, states: &HashMap<i64, DerivedState>) -> HashMap<i64, f64> {
    let tags = track_tags();
    let result = fetch_and_sort_fsrs(conn, &tags, 30, states).expect("fetch_and_sort_fsrs");
    result
        .ranked
        .iter()
        .map(|c| (c.card_id, c.approximate_recall))
        .collect()
}

proptest! {
    // ── INVARIANT I — recall is finite and inside [0, 1] ────────────────────
    // FSRS-6 retrievability is a probability; the pipeline clamps to [0,1] so
    // a degenerate memory state can never produce a NaN that would poison the
    // `partial_cmp` sort. Swept across the whole practical stability range.
    #[test]
    fn recall_is_finite_and_bounded(
        stability in 0.01f64..=10_000.0,
        difficulty in 1.0f64..=10.0,
        elapsed_days in 0.0f64..=100_000.0,
    ) {
        let conn = collection(&[(1, "alpha", 2, 2, 0, 10)]);
        let mut states = HashMap::new();
        states.insert(1i64, review_state(stability, difficulty, elapsed_days));

        let recalls = recall_by_card(&conn, &states);
        let r = recalls[&1];
        prop_assert!(r.is_finite(), "non-finite recall {r} for S={stability} D={difficulty} t={elapsed_days}");
        prop_assert!(
            (0.0..=1.0).contains(&r),
            "recall {r} outside [0,1] for S={stability} D={difficulty} t={elapsed_days}"
        );
    }

    // ── INVARIANT I — more elapsed time never raises recall ─────────────────
    // Both cards are scored inside ONE pipeline call, so they share the exact
    // same snapshot clock and the comparison isolates elapsed time. The
    // tolerance admits only float rounding in `powf`, never a real inversion.
    #[test]
    fn recall_non_increasing_in_elapsed_days(
        stability in 0.5f64..=3_650.0,
        difficulty in 1.0f64..=10.0,
        earlier in 0.0f64..=5_000.0,
        gap in 1.0f64..=5_000.0,
    ) {
        let later = earlier + gap;
        let conn = collection(&[
            (1, "alpha", 2, 2, 0, 10), // older review → more elapsed
            (2, "alpha", 2, 2, 0, 10), // more recent review
        ]);
        let mut states = HashMap::new();
        states.insert(1i64, review_state(stability, difficulty, later));
        states.insert(2i64, review_state(stability, difficulty, earlier));

        let recalls = recall_by_card(&conn, &states);
        let r_older = recalls[&1];
        let r_newer = recalls[&2];
        // More elapsed time ⇒ lower retrievability, never higher.
        prop_assert!(
            r_older <= r_newer + 1e-12,
            "recall increased with elapsed time: t={later} → {r_older} > t={earlier} → {r_newer}"
        );
    }

    // ── INVARIANT J — scoring is pure and domains do not interfere ──────────
    // Two cards with identical derived state must score bitwise-identically,
    // and a third card from a wildly different domain in the same batch must
    // not perturb either of them. Repeating the batch proves the result is a
    // function of the inputs alone — no hidden cache or counter survives
    // between calls. `last_review_secs == None` removes the clock from the
    // computation, which is what allows exact cross-call comparison.
    #[test]
    fn recall_is_pure_across_calls_and_domains(
        stability_a in 0.5f64..=3_650.0,
        difficulty_a in 1.0f64..=10.0,
        ivl_a in 1i64..=365,
        stability_c in 0.5f64..=3_650.0,
        difficulty_c in 1.0f64..=10.0,
        ivl_c in 1i64..=365,
    ) {
        let mut states = HashMap::new();
        states.insert(1i64, timeless_state(stability_a, difficulty_a));
        states.insert(2i64, timeless_state(stability_a, difficulty_a));
        states.insert(3i64, timeless_state(stability_c, difficulty_c));

        // A and B share every recall input; C is an unrelated domain.
        let alone = collection(&[
            (1, "alpha", 2, 2, 0, ivl_a),
            (2, "alpha", 2, 2, 0, ivl_a),
        ]);
        let with_c = collection(&[
            (1, "alpha", 2, 2, 0, ivl_a),
            (2, "alpha", 2, 2, 0, ivl_a),
            (3, "alpha", 2, 2, 0, ivl_c),
        ]);

        let first = recall_by_card(&alone, &states);
        let mixed = recall_by_card(&with_c, &states);
        let repeated = recall_by_card(&alone, &states);

        prop_assert_eq!(first[&1].to_bits(), first[&2].to_bits(),
            "identical inputs produced different recall: {} vs {}", first[&1], first[&2]);
        prop_assert_eq!(first[&1].to_bits(), mixed[&1].to_bits(),
            "cross-domain card perturbed recall: {} → {}", first[&1], mixed[&1]);
        prop_assert_eq!(first[&2].to_bits(), mixed[&2].to_bits(),
            "cross-domain card perturbed recall: {} → {}", first[&2], mixed[&2]);
        prop_assert_eq!(first[&1].to_bits(), repeated[&1].to_bits(),
            "recall is not deterministic across calls: {} → {}", first[&1], repeated[&1]);
    }

    // ── INVARIANT K — the same inputs always rank the same way ──────────────
    // Determinism at the pipeline level: repeated runs over an identical
    // snapshot must produce an identical card ordering (the tie-break chain is
    // covered separately in `property_scheduling_invariants_test.rs`).
    #[test]
    fn ranking_is_deterministic(
        stability_a in 0.5f64..=3_650.0,
        ivl_a in 1i64..=365,
        stability_b in 0.5f64..=3_650.0,
        ivl_b in 1i64..=365,
    ) {
        let conn = collection(&[
            (1, "alpha", 2, 2, 0, ivl_a),
            (2, "alpha", 2, 2, 0, ivl_b),
        ]);
        let mut states = HashMap::new();
        states.insert(1i64, timeless_state(stability_a, 5.0));
        states.insert(2i64, timeless_state(stability_b, 5.0));

        let tags = track_tags();
        let first = fetch_and_sort_fsrs(&conn, &tags, 30, &states).expect("first sort");
        for _ in 0..3 {
            let again = fetch_and_sort_fsrs(&conn, &tags, 30, &states).expect("repeat sort");
            let order_first: Vec<i64> = first.ranked.iter().map(|c| c.card_id).collect();
            let order_again: Vec<i64> = again.ranked.iter().map(|c| c.card_id).collect();
            prop_assert_eq!(order_first, order_again, "ranking order is not deterministic");
        }
    }

    // ── New cards score the sentinel ────────────────────────────────────────
    // Type 0 cards carry no memory state; they are pinned at the sentinel so
    // their position never depends on FSRS parameters.
    #[test]
    fn new_cards_score_the_sentinel(ivl in 0i64..=36_500) {
        let conn = collection(&[(1, "alpha", 0, 0, 0, ivl)]);
        let states: HashMap<i64, DerivedState> = HashMap::new();

        let recalls = recall_by_card(&conn, &states);
        prop_assert_eq!(
            recalls[&1], NEW_CARD_SENTINEL_RECALL,
            "new card scored {} instead of the sentinel", recalls[&1]
        );
    }

    // ── Defensive missing-state branch scores the sentinel ──────────────────
    // `fetch_and_sort_cached` guarantees state coverage for non-new cards, so
    // this branch is unreachable in production — but if coverage ever breaks,
    // the card must degrade to the sentinel rather than to a stale model.
    #[test]
    fn missing_state_scores_the_sentinel(ivl in 1i64..=36_500) {
        let conn = collection(&[(1, "alpha", 2, 2, 0, ivl)]);
        let states: HashMap<i64, DerivedState> = HashMap::new();

        let recalls = recall_by_card(&conn, &states);
        prop_assert_eq!(
            recalls[&1], NEW_CARD_SENTINEL_RECALL,
            "state-less review card scored {} instead of the sentinel", recalls[&1]
        );
    }
}

/// The sentinel must sit above any genuinely overdue card, otherwise "new
/// cards rank after due cards" would silently invert. Pinned with a card far
/// past its stability, where retrievability is unambiguous.
#[test]
fn sentinel_outranks_deeply_overdue_cards() {
    let conn = collection(&[
        (1, "alpha", 2, 2, 0, 1), // review card, one-day interval
        (2, "alpha", 0, 0, 0, 0), // new card
    ]);
    let mut states = HashMap::new();
    // S = 1 day, reviewed ~3 years ago → recall collapses far below the sentinel.
    states.insert(1i64, review_state(1.0, 5.0, 1_000.0));

    let recalls = recall_by_card(&conn, &states);
    assert!(
        recalls[&1] < NEW_CARD_SENTINEL_RECALL,
        "deeply overdue card scored {} — not below the {} sentinel",
        recalls[&1],
        NEW_CARD_SENTINEL_RECALL
    );
    assert_eq!(
        recalls[&2], NEW_CARD_SENTINEL_RECALL,
        "new card must sit at the sentinel"
    );
}
