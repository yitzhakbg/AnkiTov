//! SeatManager — one isolated real-Anki seat per practicing student.
//!
//! ## Product Law (owner directive, 2026-11-18)
//!
//! Practice happens in REAL Anki streamed via Selkies — never in
//! browser-rendered HTML cards. This service is the productization of the
//! Testing Army architecture: the backend spawns a `bwrap` sandbox per
//! active student, each running Anki + Selkies from a shared read-only
//! `seat-rootfs`, and hands the student's browser the Selkies stream URL.
//!
//! ## Why bwrap (decision record, 2026-11-19/20)
//!
//! * Shared page cache: every seat `--ro-bind`s the SAME rootfs, so
//!   QtWebEngine/Python/Qt pages are loaded into physical RAM once and
//!   shared across all seats (~2.2× marginal-RAM reduction vs per-seat
//!   container images; measured numbers pending the ub3090 load benchmark).
//! * `--dev-bind-try` gives automatic GPU passthrough when present and a
//!   silent llvmpipe/CPU-encode fallback when not — one code path for both.
//! * `--die-with-parent` + `--unshare-pid` tears the seat process tree
//!   down with the sandbox handle — but it CANNOT survive the backend
//!   process being restarted around a running seat (T-220, found live
//!   2026-11-25: the Nov-23 deploy left seat 8100 orphaned and serving
//!   while every student was authz-locked out). So start_seat also
//!   records a `seat.pid` file, and every fresh manager boot reaps
//!   pidfile-documented orphans (`reconcile_orphans`).
//! * Runs identically on bare metal (.deb/.rpm hosts), inside Docker
//!   (`--ro-bind / /`), and — never — inside Flatpak (dropped 2026-11-21).
//!
//! ## Sandbox hardening (owner-authorized 2026-12-20)
//!
//! * **Unprivileged bwrap**: `--unshare-user --uid 0 --gid 0
//!   --disable-userns --new-session` — the backend needs no root and no
//!   `CAP_SYS_ADMIN`; inside the namespace the seat's root maps to the
//!   backend uid. Because only the primary gid maps into a userns, GPU
//!   access for `/dev/dri/*` comes from a host udev ACL granting the
//!   backend user rw (not from supplemental `video`/`render` groups).
//! * **Empty environment + allowlist**: the seat is spawned with
//!   `env_clear()`. Only the explicit variables below, the operator tuning
//!   allowlist (`SELKIES_FRAMERATE`, `TZ`), and the explicit
//!   `ANKITOV_SEAT_DECK`/`ANKITOV_SEAT_PACKS` fallback reach the sandbox —
//!   never the backend's JWT secret, DB URL, or seat master password.
//! * **Wayland only**: `SELKIES_WAYLAND=true`,
//!   `SELKIES_WAYLAND_X11_FALLBACK=false`, `QT_QPA_PLATFORM=wayland`,
//!   `ANKI_WAYLAND=1`, `SELKIES_ENABLE_DUAL_MODE=false` (no coturn), and
//!   `SELKIES_WAYLAND_RENDERER=pixman` (software wlroots renderer: the
//!   nested labwc compositor cannot init GL on a virtio-gpu seat host —
//!   `CREATE_DUMB` on the render node is EACCES even with an ACL).
//! * **Loopback upstream**: the rootfs entrypoint binds Selkies to
//!   `127.0.0.1`; Caddy is the only public path and enforces `forward_auth`.
//! * **Reaped children**: a waiter thread owns each `Child` and calls
//!   `wait()`, so stopped seats leave no zombies.
//!
//! ## Configuration
//!
//! | Variable | Default | Description |
//! |----------|---------|-------------|
//! | `ANKITOV_SEAT_ROOTFS` | `/srv/ankitov-seat/rootfs` | Read-only seat rootfs (see `stream/seat-rootfs/`) |
//! | `ANKITOV_SEAT_BWRAP` | `bwrap` | bubblewrap binary |
//! | `ANKITOV_SEAT_BASE_PORT` | `8100` | First Selkies stream port |
//! | `ANKITOV_SEAT_MAX` | `64` | Concurrent seat cap |
//! | `ANKITOV_SEAT_IDLE_SECS` | `900` | Idle seconds before a full-tier seat is reaped (owner decision 2026-12-09: 300 → 900; a student reading a card must not be reaped mid-session). Per-class override via [`SeatLaunch::idle_secs`]. Preview seats use their own 120 s budget. |
//! | `ANKITOV_SEAT_RESERVE` | `2` | Free-slot reserve for the capacity-pressure rule (2026-12-09): while free slots exceed this, only seats past their full idle budget are reaped; at or below it, full seats idle > 120 s yield oldest-first (§3.3 of `specs/design/2026-12-09-durable-seat-flow.md`). |
//! | `ANKITOV_SEAT_RUNTIME_DIR` | `/srv/ankitov-seat/runtime` | Per-seat writable scratch root (s6 service dirs) + the `seat.pid` files the boot-time orphan reconcile scans (T-220) |
//! | `ANKITOV_BACKEND_URL` | `http://127.0.0.1:5150` | Told to the seat for telemetry |
//! | `ANKITOV_PUBLIC_URL` | `http://127.0.0.1` | Public base URL the browser-facing `stream_url` is built from (e.g. `https://practice.ankitov.com`); the reverse proxy terminates TLS and routes `/seat/<port>/` to the seat |
//! | `ANKITOV_SEAT_PASSWD` | random per seat | RESERVED for per-seat stream auth (product TODO). Selkies basic auth is DISABLED in seats — selkies refuses to boot with auth on and no password (EX_CONFIG 78), and the namespace + public proxy are the boundary |
//! | `ANKITOV_SEAT_PACKS` | _(unset = none)_ | Comma-separated pack entries: seed `.apkg` file names (resolved against `/decks` then `/stream/decks` in the rootfs) or uploaded persisted file names (staged by the backend under `runtime/<id>/packs` and re-anchored to `/packs/<name>`, T-234). Unset = honest empty state. |
//! | `ANKITOV_SEAT_PREVIEW_MAX` | `4` | Concurrent preview-tier seats (drill links, T-215) allowed on top of `ANKITOV_SEAT_MAX`. |
//!
//! The seat entry point (`/stream/start-seat.sh` inside the rootfs) starts
//! labwc + Selkies bound to `ANKITOV_SEAT_PORT` and launches Anki in kiosk
//! mode with the session-driver add-on (see `addons/ankitov_session_driver/`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::services::deck_paths;
/// How often the lazy reaper runs (checked on every list/start call).
const REAP_CHECK: Duration = Duration::from_secs(30);

/// Preview-tier idle budget (T-215): anonymous drill seats reap faster
/// than the manager default (900 s) so scratch collections don't linger.
const PREVIEW_IDLE: Duration = Duration::from_secs(120);

/// Capacity-pressure yield threshold (owner decision 2026-12-09, §3.3 of
/// `specs/design/2026-12-09-durable-seat-flow.md`): a full-tier seat idle
/// longer than this is "yield-eligible" and gives its slot to a student
/// who wants one — but only while free slots are at or below the reserve.
/// With capacity to spare nothing reaps before its full 900 s budget.
const SEAT_YIELD_IDLE: Duration = Duration::from_secs(120);

/// Fixed PATH for every seat: the built-in default is intentionally NOT
/// inherited (`env_clear`) — a seat must never see the backend's PATH or
/// any other ambient variable, and the container image's binaries live in
/// the standard Debian locations.
const SEAT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The ONLY parent variables forwarded into a seat beyond the explicit
/// allowlist built in [`SeatManager::build_bwrap_command`]. Operator tuning
/// knobs only — never credentials, tokens, database URLs, or flags that
/// could switch the seat off Wayland. Any `SELKIES_*` secret (e.g.
/// `SELKIES_TURN_PASSWORD`, `SELKIES_BASIC_AUTH_PASSWORD`) is deliberately
/// excluded: the 2026-12-20 audit found the backend environment leaking into
/// seats through the default inherited environment.
const SEAT_ENV_INHERIT_ALLOW: &[&str] = &["SELKIES_FRAMERATE", "TZ"];

/// A running seat.
#[derive(Debug, Clone)]
pub struct SeatInfo {
    pub student_id: String,
    /// Selkies stream port (the browser connects here).
    pub port: u16,
    /// PID of the `bwrap` process (the whole seat tree dies with it).
    pub pid: u32,
    pub started_at: Instant,
    /// Whether the seat got GPU devices bound.
    pub gpu: bool,
    /// Selkies basic-auth password (basic-auth user is always `ubuntu`).
    /// Operator-fixed via ANKITOV_SEAT_PASSWD, else random per seat —
    /// the teacher hands URL + credentials to the student (the automated
    /// student-facing flow is a follow-up).
    pub password: String,
    /// Per-seat stream token for proxy-level auth (owner decision
    /// 2026-11-23): Caddy `forward_auth` validates this token (cookie or
    /// query param) against the live seat table before proxying
    /// `/seat/<port>/`. Random per seat — one student's token must never
    /// open another student's seat.
    pub token: String,
    /// Kiosk level this seat was spawned with (0 practice-only / 1 guided /
    /// 2 full Anki) — resolved from `users.kiosk_level` at start.
    pub kiosk_level: i32,
    /// True for preview-tier seats (drill links, T-215): scratch collection
    /// under the preview root, wiped when the seat stops/reaps.
    pub preview: bool,
    /// T-327: the seat carries a sync account (full tier + school sync on).
    pub sync: bool,
}
impl SeatInfo {
    /// The URL the student's browser opens (Selkies WebRTC/WebSocket page).
    pub fn stream_url(&self) -> String {
        // Public surface: students reach seats through the reverse proxy
        // (Caddy) or the server's public address — never a loopback URL.
        // Trailing slash is REQUIRED: Caddy routes `handle_path /seat/<port>/*`
        // (a slashless /seat/<port> falls through to the backend and 404s).
        // The stream token is appended by the caller (`?seat_token=…`) —
        // kept out of here so logs/URL displays don't carry the credential.
        let base =
            std::env::var("ANKITOV_PUBLIC_URL").unwrap_or_else(|_| "http://127.0.0.1".to_string());
        format!("{}/seat/{}/", base.trim_end_matches('/'), self.port)
    }
}

/// Seat tier (T-215 First-60-Seconds): what kind of seat a launch creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SeatTier {
    /// Logged-in student seat: persistent collection, standard idle reap.
    #[default]
    Full,
    /// Anonymous drill/preview seat (T-215): scratch collection under the
    /// preview root wiped on stop/reap, kiosk forced to 0, short idle reap,
    /// its own concurrent cap (`ANKITOV_SEAT_PREVIEW_MAX`).
    Preview,
}

/// The student's sync-server credential for a full-tier seat (T-327).
///
/// The seat gets the session key (`hkey`), never the password. `endpoint` is
/// the LOOPBACK server URL — seats share the host network namespace.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SeatSync {
    pub endpoint: String,
    pub username: String,
    pub hkey: String,
}

impl std::fmt::Debug for SeatSync {
    // The hkey is a credential: never in logs or panic messages.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeatSync")
            .field("endpoint", &self.endpoint)
            .field("username", &self.username)
            .field("hkey", &"<redacted>")
            .finish()
    }
}

/// Session-end / on-demand sync result reported by the seat's session driver.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SeatSyncOutcome {
    pub ok: bool,
    /// What the seat did: `none` | `normal` | `upload` | `download`.
    pub action: String,
    pub error: Option<String>,
}

/// How long a full seat may be idle before the reaper syncs it (once per idle
/// period), well before any idle reap: progress reaches the sync server soon
/// after the student stops, even while the seat stays up. The reaper runs on
/// every `start_seat` AND on the background [`SEAT_TICK`] — without the
/// ticker an abandoned seat (tab closed, no successor start) never synced
/// and never reaped (hetzner trial 2026-12-22).
pub const SEAT_SYNC_IDLE: Duration = Duration::from_secs(120);
/// T-327: period of the background reaper ticker ([`SeatManager::spawn_ticker`]).
/// A student's progress reaches the sync server 120–150 s after their last
/// activity.
pub const SEAT_TICK: Duration = Duration::from_secs(30);
/// Upper bound for one seat sync over the session-driver port.
// Must exceed the add-on's worst case (30 s collection I/O + 30 s media wait).
const SEAT_SYNC_TIMEOUT: Duration = Duration::from_secs(90);

/// Per-launch seat configuration, resolved by the CALLER — SeatManager
/// itself stays DB-free (same principle as the kiosk-level handoff).
#[derive(Debug, Clone, Default)]
pub struct SeatLaunch {
    /// Kiosk level for the seat (0/1/2); forced to 0 for preview tier.
    pub kiosk_level: i32,
    /// Telemetry attribution email (session driver prefers it over
    /// "unknown").
    pub student_email: Option<String>,
    /// Per-seat deck override (`ANKITOV_SEAT_DECK`). `None` inherits the
    /// backend's environment — the pre-T-215 global fallback, so
    /// management-started seats keep their existing behavior.
    pub deck: Option<String>,
    /// Per-seat pack list (`ANKITOV_SEAT_PACKS`, comma-separated .apkg
    /// names). `None` inherits the backend's environment (global fallback).
    pub packs: Option<String>,
    /// Seat tier (see [`SeatTier`]); default `Full`.
    pub tier: SeatTier,
    /// Per-class idle override (seconds) for a FULL-tier seat — the caller
    /// resolves it from `classes.idle_secs` (nullable) and falls back to
    /// the manager default. Ignored for preview tier, which always reaps
    /// at [`PREVIEW_IDLE`].
    pub idle_secs: Option<u64>,
    /// T-327: the student's sync account. Honoured for FULL tier only — a
    /// preview (drill) seat never syncs and never sees student credentials,
    /// whatever the caller passes.
    pub sync: Option<SeatSync>,
}

#[derive(Debug)]
pub enum SeatError {
    NotConfigured(String),
    /// T-327: the seat has no sync account (preview tier or sync off).
    NotSyncable,
    CapReached,
    /// A start for this student is already in flight in another request
    /// (double-click / retry while the first spawn is still staging).
    /// Distinct from `CapReached`: the caller should retry shortly and will
    /// then get the finished seat back (idempotent start).
    Starting,
    NotFound,
    Spawn(String),
    Stop(String),
}

impl std::fmt::Display for SeatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured(r) => write!(f, "seat runtime not configured: {r}"),
            Self::CapReached => write!(f, "seat cap reached — no free slot"),
            Self::Starting => write!(f, "seat is already starting for this student"),
            Self::NotFound => write!(f, "no running seat for this student"),
            Self::NotSyncable => write!(f, "this seat has no sync account"),
            Self::Spawn(e) => write!(f, "failed to spawn seat: {e}"),
            Self::Stop(e) => write!(f, "failed to stop seat: {e}"),
        }
    }
}

struct SeatRecord {
    info: SeatInfo,
    last_activity: Instant,
    /// Per-seat idle budget (preview seats reap at 120 s, full seats at
    /// the manager default).
    idle_timeout: Duration,
    /// T-327: when the seat last synced (idle pre-sync / trigger); `None` =
    /// never. Skips re-syncing a seat that has been idle since.
    synced_at: Option<Instant>,
    /// T-327: when the reaper last ASKED this seat to sync (success or not).
    /// One attempt per idle period: a hung driver cannot stall every later
    /// `start_seat` (which runs the reaper) for the full sync timeout.
    sync_attempted_at: Option<Instant>,
}

pub struct SeatManager {
    rootfs: PathBuf,
    /// Writable per-seat scratch root (s6 service dirs; army pattern)
    runtime_root: PathBuf,
    bwrap: String,
    base_port: u16,
    max_seats: usize,
    /// Concurrent preview-tier cap (drill seats; T-215).
    preview_max: usize,
    /// Free-slot reserve for the capacity-pressure rule (§3.3): while free
    /// slots exceed this, reaping honors full idle budgets only.
    reserve: usize,
    idle_timeout: Duration,
    backend_url: String,
    seats: Mutex<HashMap<String, SeatRecord>>,
    /// Students whose `start_seat` is staging right now. Prevents a second
    /// concurrent request (double-click, retry after a lost response) from
    /// spawning a duplicate sandbox for the same student: the idempotency
    /// check in `start_seat` can only see seats that are already INSERTED,
    /// and staging takes seconds.
    starting: Mutex<std::collections::HashSet<String>>,
}

static MANAGER: OnceLock<SeatManager> = OnceLock::new();

impl SeatManager {
    /// Process-global manager (services are unstructured in loco; mirrors
    /// the `classroom::set_router` OnceLock pattern).
    pub fn global() -> &'static Self {
        MANAGER.get_or_init(Self::from_env)
    }

    /// T-327: start the process-wide background reaper (once per process;
    /// later calls are no-ops). Each [`SEAT_TICK`] it runs [`Self::tick`] on
    /// the global manager — but only once that manager EXISTS: the ticker
    /// never builds it, so a backend that never runs a seat never runs the
    /// boot-time orphan reconcile early (that stays tied to the first seat
    /// action, as before). Must be called inside the tokio runtime.
    pub fn spawn_ticker() {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if STARTED.swap(true, Ordering::SeqCst) {
            return;
        }
        tokio::spawn(run_ticker(SEAT_TICK, || MANAGER.get()));
    }

    /// One ticker pass: the reaper (idle pre-sync, idle reap, capacity
    /// yield). An empty seat table is a no-op. Returns how many seats were
    /// reaped.
    pub async fn tick(&self) -> usize {
        let empty = self.lock().is_empty();
        if empty {
            return 0;
        }
        self.reap_idle().await
    }

    fn from_env() -> Self {
        let env_u16 = |k: &str, d: u16| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d)
        };
        let runtime_root = std::env::var("ANKITOV_SEAT_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/srv/ankitov-seat/runtime"));
        let bwrap = std::env::var("ANKITOV_SEAT_BWRAP").unwrap_or_else(|_| "bwrap".to_string());
        // T-220: before the first seat action, reap sandboxes a backend
        // restart left orphaned (seat state is in-memory; --die-with-parent
        // protects the seat from ITS parent dying, not from the backend
        // being restarted around it). Only processes whose kernel command
        // name matches our bwrap binary are ever touched.
        let expected_comm = PathBuf::from(&bwrap)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "bwrap".to_string());
        let reaped_orphans = reconcile_orphans(&runtime_root, &expected_comm);
        if reaped_orphans > 0 {
            tracing::info!(
                "seat orphan reconcile at boot: reaped {reaped_orphans} orphaned seat(s)"
            );
        }
        Self {
            rootfs: PathBuf::from(
                std::env::var("ANKITOV_SEAT_ROOTFS")
                    .unwrap_or_else(|_| "/srv/ankitov-seat/rootfs".to_string()),
            ),
            runtime_root,
            bwrap,
            base_port: env_u16("ANKITOV_SEAT_BASE_PORT", 8100),
            max_seats: env_u16("ANKITOV_SEAT_MAX", 64) as usize,
            preview_max: env_u16("ANKITOV_SEAT_PREVIEW_MAX", 4) as usize,
            // 2026-12-09 durable-seat flow: 300 → 900 s (owner decision).
            reserve: env_u16("ANKITOV_SEAT_RESERVE", 2) as usize,
            idle_timeout: Duration::from_secs(env_u16("ANKITOV_SEAT_IDLE_SECS", 900) as u64),
            backend_url: std::env::var("ANKITOV_BACKEND_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:5150".to_string()),
            seats: Mutex::new(HashMap::new()),
            starting: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// GPU passthrough is available when a DRM device node exists.
    pub fn gpu_available() -> bool {
        PathBuf::from("/dev/dri").exists()
    }

    /// Rootfs readiness gate (T-237): both required trees present.
    ///
    /// Shared by [`Self::start_seat`] and the classroom-mode enable handler
    /// so a rootfs-less install fails LOUD — with the build command — before
    /// any student-facing surface that depends on seats is offered.
    pub fn rootfs_ready(&self) -> Result<(), SeatError> {
        if !self.rootfs.join("etc").join("service").exists() {
            return Err(SeatError::NotConfigured(format!(
                "seat rootfs missing etc/service at {} — build it with stream/seat-rootfs/build-rootfs.sh",
                self.rootfs.display()
            )));
        }
        if !self.rootfs.join("stream").join("start-seat.sh").exists() {
            return Err(SeatError::NotConfigured(format!(
                "seat rootfs missing at {} — build it with stream/seat-rootfs/build-rootfs.sh",
                self.rootfs.display()
            )));
        }
        Ok(())
    }

    /// Start (or return the already-running) seat for a student.
    ///
    /// **Idempotent** (E1, `specs/design/2026-12-09-durable-seat-flow.md`):
    /// if this student already has a live seat, the EXISTING record is
    /// returned — same port, same pid, same current stream token — and the
    /// idle clock is reset (a sign-in IS activity). A student reconnecting
    /// from a reload, a second tab, or a second device therefore re-attaches
    /// to their seat instead of being refused.
    ///
    /// Choices made for the returning request: launch parameters (deck,
    /// packs, kiosk level, email) are NOT re-applied — the live sandbox
    /// keeps what it booted with; changing them requires a stop+start.
    ///
    /// All seat policy comes from the caller via [`SeatLaunch`] —
    /// SeatManager itself stays DB-free (same principle as the kiosk-level
    /// handoff, owner decision 2026-11-23). `None` deck/packs inherit the
    /// backend's environment (pre-T-215 global fallback; per-link values
    /// come from drill links).
    pub async fn start_seat(
        &self,
        student_id: &str,
        launch: &SeatLaunch,
    ) -> Result<SeatInfo, SeatError> {
        let safe = sanitize_student_id(student_id).ok_or_else(|| {
            SeatError::NotConfigured(format!("invalid student id {student_id:?}"))
        })?;
        let preview = launch.tier == SeatTier::Preview;
        // Preview seats are anonymous drill clicks — the practice-only
        // kiosk (level 0) is the only level they may run (T-215).
        let kiosk_level = if preview { 0 } else { launch.kiosk_level };

        self.reap_idle().await;

        // E1: a live seat means "return it", not an error. Read under the
        // lock, touch outside it (touch() takes the same lock).
        let existing = self.lock().get(&safe).map(|r| r.info.clone());
        if let Some(info) = existing {
            self.touch(&safe);
            tracing::info!(
                "seat start is a no-op (already running): student={safe} port={} pid={}",
                info.port,
                info.pid
            );
            return Ok(info);
        }

        // Concurrent-start guard: staging takes seconds and the record only
        // becomes visible at the END, so without this a double-click could
        // spawn two sandboxes for one student. The guard is released by the
        // `StartingGuard` when this function returns on ANY path.
        let _starting = StartingGuard::acquire(self, &safe)?;

        {
            let seats = self.lock();
            if seats.len() >= self.max_seats {
                return Err(SeatError::CapReached);
            }
            // Preview cap is ON TOP of the global cap (T-215).
            if preview && seats.values().filter(|r| r.info.preview).count() >= self.preview_max {
                return Err(SeatError::CapReached);
            }
        }

        // The seat mounts ONLY this student's collection — the tmpfs /data
        // mask below hides the server's data dir and every other student's
        // collection from inside the sandbox.
        let collection_dir = collection_dir_for(&safe, preview);
        std::fs::create_dir_all(&collection_dir).map_err(|e| {
            SeatError::Spawn(format!(
                "cannot create collection dir {collection_dir:?}: {e}"
            ))
        })?;

        // Rootfs readiness gate (T-237): fail LOUD before any staging work.
        self.rootfs_ready()?;

        // Per-seat writable copy of the WHOLE /etc/service tree, bound
        // wholesale at /etc/service (live-proven 2026-11-23 on Hetzner).
        // s6-supervise writes supervise/ + event/ state INSIDE each service
        // dir, so neither a read-only bind nor a tmpfs + template-copy split
        // survives boot; a full writable copy is the shape that boots. Files
        // land owned by the server user (std::fs::copy does not preserve
        // ownership), which root-in-namespace can always write — no chown
        // pass needed. dbus is DROPPED: bwrap (0.11) cannot map arbitrary
        // gids, so dbus-daemon's setgid(messagebus) fails EPERM and
        // crash-loops the seat; audio rides pipewire directly, no bus needed.
        let svc_dir = self.runtime_root.join(&safe).join("etc-service");
        if svc_dir.exists() {
            std::fs::remove_dir_all(&svc_dir).map_err(|e| {
                SeatError::Spawn(format!("cannot clear seat scratch {svc_dir:?}: {e}"))
            })?;
        }
        std::fs::create_dir_all(&svc_dir).map_err(|e| {
            SeatError::Spawn(format!("cannot create seat scratch {svc_dir:?}: {e}"))
        })?;
        let svc_template = self.rootfs.join("etc/service");
        Self::copy_dir_all(&svc_template, &svc_dir)
            .map_err(|e| SeatError::Spawn(format!("cannot stage seat service tree: {e}")))?;
        let _ = std::fs::remove_dir_all(svc_dir.join("dbus"));

        let port = self.free_port(&self.lock());
        let gpu = Self::gpu_available();
        let password = self.seat_password();
        let token = Self::random_secret(32);
        // T-234: staged uploaded packs land under runtime/<id>/packs and
        // are ro-bound at /packs; seed names pass through unchanged.
        let (packs, packs_dir) = self.stage_packs(&safe, launch.packs.as_deref())?;
        // T-327: full tier only. A preview (drill) seat never syncs and
        // never receives student credentials, whatever the caller passed.
        let seat_sync = effective_sync(preview, launch);
        let mut cmd = self.build_bwrap_command(
            &safe,
            &collection_dir,
            &svc_dir,
            port,
            gpu,
            &password,
            &token,
            kiosk_level,
            launch.student_email.as_deref(),
            launch.deck.as_deref(),
            packs.as_deref(),
            packs_dir.as_deref(),
            seat_sync,
        );
        let mut child = cmd
            .spawn()
            .map_err(|e| SeatError::Spawn(format!("bwrap: {e}")))?;
        let pid = child.id();
        // Reap the bwrap child: without wait() every stopped/reaped seat
        // leaves a zombie under the backend (live-confirmed 2026-12-20:
        // `[bwrap] <defunct>` accumulated on the Hetzner host). A dedicated
        // waiter thread owns the Child and blocks in wait() for the seat's
        // whole lifetime; the manager itself stays pid-only.
        let wait_student = safe.clone();
        let _ = std::thread::Builder::new()
            .name(format!("seat-wait-{safe}"))
            .spawn(move || match child.wait() {
                Ok(status) => {
                    tracing::info!(
                        "seat sandbox exited: student={wait_student} pid={pid} status={status}"
                    )
                }
                Err(e) => {
                    tracing::warn!(
                        "seat sandbox wait failed: student={wait_student} pid={pid} err={e}"
                    )
                }
            });
        // T-220: record the spawn for the boot-time orphan reconcile —
        // written BEFORE the seat becomes visible so even a seat started
        // moments before a restart is findable. Best effort: the write
        // must never fail a seat that already spawned.
        write_pidfile(&self.runtime_root, &safe, pid, preview);
        let info = SeatInfo {
            student_id: safe.clone(),
            port,
            pid,
            started_at: Instant::now(),
            gpu,
            password,
            token,
            kiosk_level: kiosk_level.clamp(0, 2),
            preview,
            sync: seat_sync.is_some(),
        };

        tracing::info!(
            "seat started: student={safe} port={port} pid={pid} gpu={gpu} rootfs={}",
            self.rootfs.display()
        );
        self.lock().insert(
            safe,
            SeatRecord {
                info: info.clone(),
                last_activity: Instant::now(),
                idle_timeout: effective_idle(preview, launch.idle_secs, self.idle_timeout),
                synced_at: None,
                sync_attempted_at: None,
            },
        );
        Ok(info)
    }

    /// Stop a student's seat. Returns true if a seat was stopped.
    pub fn stop_seat(&self, student_id: &str) -> Result<bool, SeatError> {
        let safe = sanitize_student_id(student_id).ok_or(SeatError::NotFound)?;
        let removed = {
            let mut seats = self.lock();
            seats.remove(&safe)
        };
        match removed {
            Some(rec) => {
                // SIGTERM the bwrap root; --die-with-parent tears the tree down.
                let kill = Command::new("kill")
                    .arg("-TERM")
                    .arg(rec.info.pid.to_string())
                    .output();
                // Preview scratch is wiped whether or not the kill reported
                // success — the seat is leaving the table either way.
                wipe_preview_scratch(&rec.info, &self.runtime_root);
                // Drop the boot-reconcile pidfile (wiped with the whole
                // scratch dir for preview seats; explicit for full seats).
                let _ = std::fs::remove_file(pidfile_path(&self.runtime_root, &safe));
                match kill {
                    Ok(_) => {
                        tracing::info!("seat stopped: student={} pid={}", safe, rec.info.pid);
                        Ok(true)
                    }
                    Err(e) => Err(SeatError::Stop(format!("kill {}: {e}", rec.info.pid))),
                }
            }
            None => Ok(false),
        }
    }

    /// Ask a live seat's session driver to sync its collection now
    /// (`POST http://127.0.0.1:<port+500>/sync`, T-327). The seat keeps
    /// running. `Err(NotFound)` = no live seat, `Err(NotSyncable)` = a seat
    /// without a sync account (preview tier, or school sync off).
    pub async fn sync_seat(&self, student_id: &str) -> Result<SeatSyncOutcome, SeatError> {
        let safe = sanitize_student_id(student_id).ok_or(SeatError::NotFound)?;
        let port = {
            let seats = self.lock();
            let rec = seats.get(&safe).ok_or(SeatError::NotFound)?;
            if !rec.info.sync {
                return Err(SeatError::NotSyncable);
            }
            rec.info.port
        };
        let outcome = post_seat_sync(port).await;
        if outcome.ok {
            if let Some(rec) = self.lock().get_mut(&safe) {
                rec.synced_at = Some(Instant::now());
            }
        }
        tracing::info!(
            "seat sync: student={safe} ok={} action={} error={:?}",
            outcome.ok,
            outcome.action,
            outcome.error
        );
        Ok(outcome)
    }

    /// Stop a seat, syncing it first when it carries a sync account (T-327:
    /// "progress survives the seat"). A failed sync is logged and the seat
    /// still stops — the student's next open-sync resolves from the server.
    pub async fn sync_then_stop(&self, student_id: &str) -> Result<bool, SeatError> {
        match self.sync_seat(student_id).await {
            Ok(o) if !o.ok => tracing::warn!(
                "seat sync before stop failed: student={student_id} error={:?}",
                o.error
            ),
            _ => {}
        }
        self.stop_seat(student_id)
    }

    /// Sync every live sync-enabled full seat that has been idle past
    /// [`SEAT_SYNC_IDLE`] (or its own shorter idle budget, so a short
    /// per-class budget still syncs before the reap) and has not been asked
    /// since its last activity. The seats are asked CONCURRENTLY, outside
    /// the seat-table lock, so a `start_seat` waits for the slowest single
    /// sync, not their sum. Returns how many seats were asked.
    pub async fn sync_idle_seats(&self) -> usize {
        let due: Vec<(String, u16)> = {
            let mut seats = self.lock();
            let now = Instant::now();
            seats
                .iter_mut()
                .filter(|(_, r)| {
                    r.info.sync
                        && !r.info.preview
                        && r.last_activity.elapsed() >= SEAT_SYNC_IDLE.min(r.idle_timeout)
                        && r.synced_at.is_none_or(|t| t < r.last_activity)
                        && r.sync_attempted_at.is_none_or(|t| t < r.last_activity)
                })
                .map(|(k, r)| {
                    r.sync_attempted_at = Some(now);
                    (k.clone(), r.info.port)
                })
                .collect()
        };
        let mut tasks = tokio::task::JoinSet::new();
        for (id, port) in due.iter().cloned() {
            tasks.spawn(async move { (id, post_seat_sync(port).await) });
        }
        while let Some(joined) = tasks.join_next().await {
            let Ok((id, outcome)) = joined else { continue };
            tracing::info!(
                "seat idle sync: student={id} ok={} action={} error={:?}",
                outcome.ok,
                outcome.action,
                outcome.error
            );
            if outcome.ok {
                if let Some(rec) = self.lock().get_mut(&id) {
                    rec.synced_at = Some(Instant::now());
                }
            }
        }
        due.len()
    }

    /// All live seats (reaps stale ones first).
    pub fn list(&self) -> Vec<SeatInfo> {
        let mut seats = self.lock();
        Self::reap_locked(&mut seats, &self.runtime_root);
        let mut out: Vec<SeatInfo> = seats.values().map(|r| r.info.clone()).collect();
        out.sort_by(|a, b| a.student_id.cmp(&b.student_id));
        out
    }

    /// Stop seats idle beyond their own timeout (preview seats reap at
    /// `PREVIEW_IDLE`, full seats at their launch-resolved budget), then —
    /// under capacity pressure — yield-eligible full seats (§3.3).
    ///
    /// Capacity-pressure rule (owner decision 2026-12-09): an idle seat
    /// should surrender its slot to a student who wants one, but must not
    /// die on a stopwatch while capacity is free. While `free > reserve`
    /// only full-budget idle seats reap (the classic behavior); at or below
    /// the reserve, full-tier seats idle past `SEAT_YIELD_IDLE` (120 s)
    /// also reap, oldest `last_activity` first, until the reserve is
    /// restored. Returns how many seats were reaped.
    pub async fn reap_idle(&self) -> usize {
        // T-327: idle full seats sync BEFORE anything below can reap them
        // (the HTTP calls happen outside the lock).
        self.sync_idle_seats().await;
        let mut seats = self.lock();
        let stale: Vec<String> = seats
            .iter()
            .filter(|(_, r)| r.last_activity.elapsed() > r.idle_timeout)
            .map(|(k, _)| k.clone())
            .collect();
        let mut reaped = 0;
        for id in stale {
            let rec = seats.remove(&id);
            if let Some(rec) = rec {
                wipe_preview_scratch(&rec.info, &self.runtime_root);
                let _ = std::fs::remove_file(pidfile_path(&self.runtime_root, &id));
                let _ = Command::new("kill")
                    .arg("-TERM")
                    .arg(rec.info.pid.to_string())
                    .output();
                tracing::info!("seat reaped (idle): student={} pid={}", id, rec.info.pid);
                reaped += 1;
            }
        }

        // §3.3 capacity pressure: only when the reserve is at risk.
        let mut free = self.max_seats.saturating_sub(seats.len());
        if free <= self.reserve {
            let mut yieldable: Vec<(String, Instant)> = seats
                .iter()
                .filter(|(_, r)| !r.info.preview && r.last_activity.elapsed() > SEAT_YIELD_IDLE)
                .map(|(k, r)| (k.clone(), r.last_activity))
                .collect();
            // Oldest activity yields first (LRU).
            yieldable.sort_by_key(|(_, last)| *last);
            for (id, _) in yieldable {
                if free > self.reserve {
                    break;
                }
                if let Some(rec) = seats.remove(&id) {
                    wipe_preview_scratch(&rec.info, &self.runtime_root);
                    let _ = std::fs::remove_file(pidfile_path(&self.runtime_root, &id));
                    let _ = Command::new("kill")
                        .arg("-TERM")
                        .arg(rec.info.pid.to_string())
                        .output();
                    tracing::info!(
                        "seat yielded (capacity pressure): student={} pid={} free={} reserve={}",
                        id,
                        rec.info.pid,
                        free,
                        self.reserve
                    );
                    free += 1;
                    reaped += 1;
                }
            }
        }
        reaped
    }

    /// Touch a seat on observed student activity (called by the telemetry
    /// ingest path) so active students are never reaped mid-session.
    pub fn touch(&self, student_id: &str) {
        if let Some(safe) = sanitize_student_id(student_id) {
            if let Some(rec) = self.lock().get_mut(&safe) {
                rec.last_activity = Instant::now();
            }
        }
    }

    /// Touch the seat bound to `port`, if one is live there.
    ///
    /// The durable-seat heartbeat (§3.2) authenticates on the per-seat stream
    /// token, and the token↔port binding is resolved from this same table —
    /// so the caller passes the port it proved and never needs to know a
    /// student id. Returns whether a live seat was touched.
    pub fn touch_port(&self, port: u16) -> bool {
        let mut seats = self.lock();
        match seats.values_mut().find(|r| r.info.port == port) {
            Some(rec) => {
                rec.last_activity = Instant::now();
                true
            }
            None => false,
        }
    }

    // ── internals ─────────────────────────────────────────────────────────

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, SeatRecord>> {
        // Poisoning is not a state we can meaningfully recover from a seat
        // map; into_inner keeps the manager alive if a thread panicked while
        // holding the lock (no unwrap in production paths).
        self.seats.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn free_port(&self, seats: &HashMap<String, SeatRecord>) -> u16 {
        let mut used: Vec<u16> = seats.values().map(|r| r.info.port).collect();
        used.sort_unstable();
        let mut candidate = self.base_port;
        loop {
            // skip ports our own seats already hold
            if used.contains(&candidate) {
                candidate += 1;
                continue;
            }
            // skip FOREIGN listeners too (2026-11-22: headscale holds
            // 127.0.0.1:8080 on the seat host — a seat spawning there would
            // fight it). A probe bind is the only reliable check.
            match std::net::TcpListener::bind(("0.0.0.0", candidate)) {
                Ok(listener) => {
                    drop(listener);
                    return candidate;
                }
                Err(_) => {
                    tracing::warn!(
                        "seat port {} already in use by another process — skipping",
                        candidate
                    );
                    candidate += 1;
                }
            }
        }
    }

    /// Seat basic-auth password: operator-fixed via ANKITOV_SEAT_PASSWD
    /// (one shared classroom door code), else random per seat. Exposed to
    /// teacher/admin via the management API so the demo/class flow can hand
    /// URL + credentials to the student.
    fn seat_password(&self) -> String {
        if let Ok(p) = std::env::var("ANKITOV_SEAT_PASSWD") {
            if !p.is_empty() {
                return p;
            }
        }
        Self::random_secret(16)
    }

    /// Random alphanumeric secret (per-seat stream tokens, fallback
    /// basic-auth passwords). Always random per call — never operator-shared.
    fn random_secret(len: usize) -> String {
        use rand::Rng;
        rand::thread_rng()
            .sample_iter(&rand::distributions::Alphanumeric)
            .take(len)
            .map(char::from)
            .collect()
    }

    /// Resolve a launch's pack list for staging (T-234).
    ///
    /// Entries come from drill links and are either SEED pack names
    /// (resolved inside the rootfs against `/decks` then `/stream/decks`)
    /// or UPLOADED persisted file names (e.g. `a1b2c3d4-my-deck.apkg`)
    /// living in the backend's upload dir. Uploaded entries are copied
    /// per-seat under `runtime/<id>/packs/` and re-anchored to
    /// `/packs/<name>` so the sandbox sees them without binding the whole
    /// upload dir (which also holds decks not bound to this seat).
    ///
    /// Returns the rewritten comma list plus the staging dir to ro-bind at
    /// `/packs` (Some only when at least one entry was staged). Unknown
    /// names pass through untouched — the in-seat importer logs-and-skips
    /// missing packs (existing graceful degradation).
    fn stage_packs(
        &self,
        safe_id: &str,
        packs: Option<&str>,
    ) -> Result<(Option<String>, Option<std::path::PathBuf>), SeatError> {
        let Some(packs) = packs else {
            return Ok((None, None));
        };
        if packs.trim().is_empty() {
            return Ok((Some(packs.to_string()), None));
        }
        let mut staged: Vec<String> = Vec::new();
        let mut packs_dir: Option<std::path::PathBuf> = None;
        for name in packs.split(',') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            // Absolute paths and anything that is not a bare `.apkg` file
            // name (operator-staged paths, `/packs/...` re-entries) pass
            // through untouched — the importer resolves them as-is.
            if !deck_paths::valid_package_name(name) {
                staged.push(name.to_string());
                continue;
            }
            let upload_file = deck_paths::upload_dir().join(name);
            if upload_file.is_file() {
                let dir = self.runtime_root.join(safe_id).join("packs");
                // A previous start for the same student may have staged a
                // different pack list — clear the scratch dir first.
                if dir.exists() {
                    std::fs::remove_dir_all(&dir).map_err(|e| {
                        SeatError::Spawn(format!("cannot clear pack scratch {dir:?}: {e}"))
                    })?;
                }
                std::fs::create_dir_all(&dir).map_err(|e| {
                    SeatError::Spawn(format!("cannot create pack staging dir {dir:?}: {e}"))
                })?;
                std::fs::copy(&upload_file, dir.join(name)).map_err(|e| {
                    SeatError::Spawn(format!("cannot stage uploaded pack {name:?}: {e}"))
                })?;
                packs_dir = Some(dir);
                staged.push(format!("/packs/{name}"));
            } else {
                // Not in the upload dir: a seed name (resolved in-seat) or
                // a name that no longer exists anywhere (logged in-seat).
                staged.push(name.to_string());
            }
        }
        Ok((Some(staged.join(",")), packs_dir))
    }

    /// The exact sandbox shape approved 2026-11-19/20 (see module docs).
    // 12 parameters are deliberate: the bwrap argument sequence is the
    // security-reviewed sandbox shape; grouping them into a struct would
    // churn that reviewed surface without changing behavior.
    #[allow(clippy::too_many_arguments)]
    fn build_bwrap_command(
        &self,
        safe_id: &str,
        collection_dir: &std::path::Path,
        svc_dir: &std::path::Path,
        port: u16,
        gpu: bool,
        password: &str,
        // Per-seat stream token, exported into the sandbox as
        // `ANKITOV_SEAT_TOKEN`: the in-seat activity watcher (durable-seat
        // flow §3.2) presents it to `GET /api/v1/seats/heartbeat`, which
        // validates it exactly like the proxy authz path validates the
        // browser cookie — the watcher needs no session credential.
        token: &str,
        kiosk_level: i32,
        student_email: Option<&str>,
        deck: Option<&str>,
        packs: Option<&str>,
        packs_dir: Option<&std::path::Path>,
        // T-327: the student's sync account (full tier only; the caller
        // already dropped it for preview seats).
        sync: Option<&SeatSync>,
    ) -> Command {
        let mut cmd = Command::new(&self.bwrap);
        // SECURITY (2026-12-20 audit): NEVER inherit the backend's
        // environment. Command inherits the parent env by default and the
        // live seat was carrying ANKITOV_JWT_SECRET, ANKITOV_SEAT_PASSWD,
        // DATABASE_URL, SELKIES_TURN_PASSWORD, etc. Start from an EMPTY
        // environment and add back only what a seat needs (below).
        cmd.env_clear()
            .stdin(std::process::Stdio::null())
            .env("PATH", SEAT_PATH)
            .env("HOME", "/home/ubuntu")
            .env("USER", "ubuntu")
            .env("LANG", "C.UTF-8");
        cmd.arg("--ro-bind")
            .arg(&self.rootfs)
            .arg("/")
            // Mask the host data dir BEFORE binding the student's collection:
            // inside the sandbox, ankitov.db and other students' folders do
            // not exist.
            .arg("--tmpfs")
            .arg("/data")
            .arg("--tmpfs")
            .arg("/tmp")
            // Chromium/QtWebEngine + PipeWire abort without a real /dev/shm
            .arg("--tmpfs")
            .arg("/dev/shm")
            // The session user's home must be writable (selkies menu dirs,
            // Anki profile scratch); the collection is bound INTO it below.
            .arg("--tmpfs")
            .arg("/home/ubuntu")
            .arg("--proc")
            .arg("/proc")
            .arg("--dev")
            .arg("/dev")
            .arg("--ro-bind-try")
            .arg("/sys")
            .arg("/sys")
            // GPU when present; silent llvmpipe fallback when not.
            .arg("--dev-bind-try")
            .arg("/dev/dri")
            .arg("/dev/dri");
        if gpu {
            for dev in ["/dev/nvidia0", "/dev/nvidiactl", "/dev/nvidia-modeset"] {
                cmd.arg("--dev-bind-try").arg(dev).arg(dev);
            }
        }
        cmd.arg("--bind")
            .arg(collection_dir)
            .arg("/home/ubuntu/.local/share/Anki2")
            // Unprivileged user namespace (no CAP_SYS_ADMIN, no root
            // backend): bwrap maps our uid to 0 inside the sandbox, then
            // locks the namespace against nested user namespaces. The
            // kernel restriction for unprivileged userns must be off for
            // bwrap (Ubuntu: AppArmor profile bwrap-userns-restrict).
            .arg("--unshare-pid")
            .arg("--unshare-ipc")
            .arg("--unshare-uts")
            .arg("--die-with-parent")
            .arg("--unshare-user")
            .arg("--uid")
            .arg("0")
            .arg("--gid")
            .arg("0")
            .arg("--disable-userns")
            .arg("--new-session");
        // The staged writable service tree is bound WHOLESALE at /etc/service
        // (live-proven shape — see start_seat staging comment). Staged
        // uploaded packs (T-234) mount read-only at /packs so the in-seat
        // importer resolves `/packs/<name>` entries without the sandbox
        // seeing the whole upload dir.
        cmd.arg("--bind").arg(svc_dir).arg("/etc/service");
        if let Some(dir) = packs_dir {
            cmd.arg("--ro-bind").arg(dir).arg("/packs");
        }
        // Seat entry point (delegates to the image s6 init).
        cmd.arg("/stream/start-seat.sh")
            .env("ANKITOV_SEAT_PORT", port.to_string())
            .env("ANKITOV_SEAT_STUDENT", safe_id)
            .env("ANKITOV_BACKEND_URL", &self.backend_url)
            // Per-seat stream token (durable-seat flow §3.2): the in-seat
            // activity watcher posts it to /api/v1/seats/heartbeat so mouse/
            // keyboard activity keeps the seat alive. Scoped to THIS seat's
            // port — it grants nothing beyond the stream the student sees.
            .env("ANKITOV_SEAT_TOKEN", token)
            // Wayland is the ONLY seat session on AnkiTov (owner directive
            // 2026-11-25, enforced 2026-12-20): the labwc compositor runs
            // nested inside Selkies and Anki uses its native Wayland
            // platform plugin. Explicit, not defaulted — a stray operator
            // env line (prod's SELKIES_WAYLAND_X11_FALLBACK=true added
            // 2026-12-09) had silently flipped every seat to Xvfb/X11.
            // env_clear() above also guarantees these cannot be shadowed.
            .env("SELKIES_WAYLAND", "true")
            .env("SELKIES_WAYLAND_X11_FALLBACK", "false")
            .env("QT_QPA_PLATFORM", "wayland")
            .env("ANKI_WAYLAND", "1")
            .env("XDG_SESSION_TYPE", "wayland")
            // Nested labwc renderer: software pixman. wlroots' GL path
            // needs a working DRM render node; the Hetzner virtio-gpu
            // renderD128 rejects dumb buffers with EACCES even with the
            // seat-user ACL, so GL init fails and labwc creates no
            // output (blank stream). pixman draws one Anki window on the
            // CPU — deterministic and host-independent.
            .env("SELKIES_WAYLAND_RENDERER", "pixman")
            // Selkies config refusals (EX_CONFIG 78) seen live 2026-11-23:
            // basic auth ON with no password env refuses to start, and
            // HTTPS ON makes the seat serve TLS where the reverse proxy
            // speaks plain HTTP (502 / curl 000). Both OFF: the namespace
            // (now unprivileged user namespace) + loopback-bind + proxy
            // forward_auth are the boundary.
            .env("SELKIES_ENABLE_BASIC_AUTH", "false")
            .env("SELKIES_ENABLE_HTTPS", "false")
            // Websockets transport never dials TURN. BOTH knobs must be
            // false: the entrypoint starts coturn when mode=webrtc OR
            // SELKIES_ENABLE_DUAL_MODE is truthy, and dual mode DEFAULTS TO
            // TRUE in the image — so setting only INTERNAL_TURN=false (as
            // before 2026-12-20) still launched a turnserver in every seat.
            .env("SELKIES_ENABLE_INTERNAL_TURN", "false")
            .env("SELKIES_ENABLE_DUAL_MODE", "false")
            // Seat kiosk (owner directive 2026-11-23): 0 = practice-only
            // (deck auto-chosen, reviewer auto-started, escapes bounced),
            // 1 = guided (deck opened, UI free), 2 = full Anki. The level
            // is PER-STUDENT (users.kiosk_level, resolved by the caller —
            // owner decision 2026-11-23); clamped defensively.
            .env(
                "ANKITOV_SEAT_KIOSK_LEVEL",
                kiosk_level.clamp(0, 2).to_string(),
            )
            // Telemetry attribution: the session driver prefers this over
            // "unknown" when posting card answers (session.py).
            .env("ANKITOV_SEAT_EMAIL", student_email.unwrap_or(""))
            // The session-driver addon listens on 127.0.0.1 inside the seat —
            // and seats SHARE the host network namespace (no --unshare-net),
            // so the default :18765 would collide across seats. Derive a
            // per-seat port from the stream port (+500: 8100 -> 8600).
            .env("ANKITOV_CAPSULE_PORT", (port + 500).to_string())
            // Reserved for per-seat stream auth (product TODO): selkies
            // ignores PASSWD while basic auth is disabled.
            .env("PASSWD", password)
            // The seat session runs as root inside bwrap (the OS sandbox is
            // the boundary), and QtWebEngine refuses its setuid sandbox as
            // root — Anki crash-loops on the zygote host check without this.
            // Set here, not in the rootfs entrypoint, so it ships with the
            // backend and never drifts from the deployed rootfs copy.
            .env("QTWEBENGINE_DISABLE_SANDBOX", "1")
            // QtWebEngine needs a writable cache inside the sandbox.
            .env(
                "XDG_CACHE_HOME",
                format!("/tmp/ankitov-seat-{safe_id}/cache"),
            );
        // Operator tuning allowlist: the only parent variables a seat may
        // inherit (non-secret, cannot change transport/session type).
        for key in SEAT_ENV_INHERIT_ALLOW {
            if let Ok(value) = std::env::var(key) {
                if !value.is_empty() {
                    cmd.env(key, value);
                }
            }
        }
        // Per-launch deck/packs binding (T-215): an explicit non-empty
        // launch value wins; otherwise the operator's global
        // ANKITOV_SEAT_DECK / ANKITOV_SEAT_PACKS is forwarded explicitly
        // (the pre-T-215 env fallback — now allowlisted, not ambient).
        let effective_deck = deck
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| nonempty_env("ANKITOV_SEAT_DECK"));
        if let Some(deck) = effective_deck {
            cmd.env("ANKITOV_SEAT_DECK", deck);
        }
        let effective_packs = packs
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| nonempty_env("ANKITOV_SEAT_PACKS"));
        if let Some(packs) = effective_packs {
            cmd.env("ANKITOV_SEAT_PACKS", packs);
        }
        // T-327: the seat syncs its collection with the student's sync
        // account — the run script before the pack import (server wins on a
        // full-sync conflict), the session driver's POST /sync at session end
        // (seat wins). Explicit per launch, never inherited from the parent.
        if let Some(sync) = sync {
            cmd.env("ANKITOV_SYNC_ENDPOINT", &sync.endpoint)
                .env("ANKITOV_SYNC_USERNAME", &sync.username)
                .env("ANKITOV_SYNC_HKEY", &sync.hkey);
        }
        cmd
    }

    /// Recursive copy used to stage the per-seat /etc/service tree. Unlike
    /// `cp -a`, files created this way are OWNED BY THE SERVER USER — which
    /// is exactly what the seat needs: root-in-the-bwrap-namespace maps to
    /// the server user, and s6-supervise can write its state. Preserving
    /// foreign ownership (the army image ships runner-owned files) would
    /// recreate the "unable to mkdir .s6-svscan: Permission denied" DAC
    /// failure inside the unmapped user namespace.
    fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let to = dst.join(entry.file_name());
            if ty.is_dir() {
                Self::copy_dir_all(&entry.path(), &to)?;
            } else if ty.is_symlink() {
                #[cfg(unix)]
                {
                    let target = std::fs::read_link(entry.path())?;
                    std::os::unix::fs::symlink(&target, &to)?;
                }
            } else {
                std::fs::copy(entry.path(), &to)?;
            }
        }
        Ok(())
    }

    fn reap_locked(seats: &mut HashMap<String, SeatRecord>, runtime_root: &std::path::Path) {
        let now = Instant::now();
        let stale: Vec<String> = seats
            .iter()
            .filter(|(_, r)| {
                now.duration_since(r.last_activity) > r.idle_timeout.max(REAP_CHECK)
                    || (now.duration_since(r.last_activity) > REAP_CHECK && !pid_alive(r.info.pid))
            })
            .map(|(k, _)| k.clone())
            .collect();
        for id in stale {
            if let Some(rec) = seats.remove(&id) {
                wipe_preview_scratch(&rec.info, runtime_root);
                let _ = std::fs::remove_file(pidfile_path(runtime_root, &id));
                let _ = Command::new("kill")
                    .arg("-TERM")
                    .arg(rec.info.pid.to_string())
                    .output();
                tracing::info!("seat reaped: student={id} pid={}", rec.info.pid);
            }
        }
    }
}

/// RAII release of the in-flight start reservation held by [`SeatManager::start_seat`].
///
/// Deregisters on drop, so an early `?` return (bad config, cap reached,
/// spawn failure) never wedges the student out of future starts.
struct StartingGuard<'a> {
    mgr: &'a SeatManager,
    id: String,
}

impl<'a> StartingGuard<'a> {
    fn acquire(mgr: &'a SeatManager, id: &str) -> Result<Self, SeatError> {
        let mut starting = mgr.starting.lock().unwrap_or_else(|p| p.into_inner());
        if !starting.insert(id.to_string()) {
            return Err(SeatError::Starting);
        }
        Ok(Self {
            mgr,
            id: id.to_string(),
        })
    }
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        let mut starting = self.mgr.starting.lock().unwrap_or_else(|p| p.into_inner());
        starting.remove(&self.id);
    }
}

/// Idle budget for one seat record (E3): preview tier always reaps at
/// [`PREVIEW_IDLE`]; a full-tier seat honors the caller's per-class override
/// ([`SeatLaunch::idle_secs`]) and otherwise the manager default (900 s).
/// `Some(0)` is treated as "no override" — a zero budget would reap a seat
/// on the next tick, which no class should be able to configure by accident.
fn effective_idle(preview: bool, launch_secs: Option<u64>, default: Duration) -> Duration {
    if preview {
        return PREVIEW_IDLE;
    }
    match launch_secs {
        None | Some(0) => default,
        Some(secs) => Duration::from_secs(secs),
    }
}

/// Read an operator-supplied parent variable, treating empty as unset.
fn nonempty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn pid_alive(pid: u32) -> bool {
    // /proc is authoritative on Linux. Elsewhere (macOS dev) /proc does not
    // exist, so fall back to a kill(pid, 0) existence probe: rc 0 = can
    // signal, EPERM = exists but not ours — BOTH mean alive. A missing /proc
    // must never read as "dead", or the dead-pid reap branch would kill every
    // seat REAP_CHECK after boot on non-Linux hosts (T-215 test catch).
    #[cfg(target_os = "linux")]
    {
        PathBuf::from(format!("/proc/{pid}")).exists()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    // Windows: no libc::kill and no bwrap seats (the seat runtime is Linux
    // only), but the module still compiles and the manager is constructed on
    // desktop hosts — probe liveness with the Win32 process APIs directly so
    // no extra crate edge is needed.
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(desired_access: u32, inherit: i32, pid: u32) -> isize;
            fn GetExitCodeProcess(handle: isize, exit_code: *mut u32) -> i32;
            fn CloseHandle(handle: isize) -> i32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h == 0 {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            ok && code == STILL_ACTIVE
        }
    }
}

// ── T-220: boot-time orphan reconcile ────────────────────────────────────
//
// SeatManager's seat table is in-memory, so a backend restart leaves
// every running seat sandbox orphaned: still holding its port + RAM/GPU
// while the live seat table — and with it the stream-auth token↔port
// bindings — is empty. No student can re-enter an orphaned seat anyway
// (`/api/v1/seats/authz` validates against the LIVE table), so
// reap-then-fresh-start is the honest minimal fix (T-220, filed
// 2026-11-25; adoption cannot recover per-seat tokens, and sqlite seat
// persistence is deferred until the student-facing seat flow settles).
//
// The reconcile is pidfile-driven: start_seat records `{pid} {preview}`
// in `<runtime_root>/<student>/seat.pid`, and every fresh manager boot
// reaps what is PROVABLY still a seat sandbox — alive AND whose kernel
// command name matches our bwrap binary (pid-reuse guard; headscale
// holding 127.0.0.1:8080 on the seat host is the standing reminder that
// foreign pids must never be touched). Dirs without a pidfile are
// skipped: pre-T-220 orphans keep the documented manual recovery path.

/// How long the reconcile waits after SIGTERM before escalating to
/// SIGKILL (bwrap teardown is normally sub-100 ms).
const ORPHAN_TERM_WAIT: Duration = Duration::from_secs(2);

/// `{pid} {preview_flag}` — the seat.pid content start_seat records
/// (1 = preview-tier).
fn parse_pidfile(text: &str) -> Option<(u32, bool)> {
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse().ok()?;
    let preview = parts.next().is_some_and(|f| f == "1");
    Some((pid, preview))
}

/// `<runtime_root>/<student>/seat.pid` — the reconcile's only handle on a
/// spawned seat.
fn pidfile_path(runtime_root: &std::path::Path, safe_id: &str) -> PathBuf {
    runtime_root.join(safe_id).join("seat.pid")
}

/// Record a spawn in the per-seat runtime dir (T-220). Best effort: the
/// pidfile only powers boot-time reaping, and a failed write must NOT
/// fail a seat that already spawned — that would orphan exactly the
/// sandbox we were trying to account for.
fn write_pidfile(runtime_root: &std::path::Path, safe_id: &str, pid: u32, preview: bool) {
    let path = pidfile_path(runtime_root, safe_id);
    let write = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")))
        .and_then(|_| std::fs::write(&path, format!("{pid} {}\n", preview as u8)));
    if let Err(e) = write {
        tracing::warn!("seat pidfile write failed {}: {e}", path.display());
    }
}

/// Kernel-reported command name for `pid` (best effort): Linux reads
/// /proc/<pid>/comm directly; elsewhere `ps -o comm=`. None = unknown.
fn process_comm(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|comm| comm.trim().to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Command::new("ps")
            .arg("-o")
            .arg("comm=")
            .arg("-p")
            .arg(pid.to_string())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|comm| !comm.is_empty())
    }
}

/// True when `pid` exists AND still runs the expected binary — the
/// pid-reuse guard: a pidfile can outlive its process, and the pid may
/// have been reused by an unrelated process (never touch one).
fn pid_matches(pid: u32, expected_comm: &str) -> bool {
    pid_alive(pid) && process_comm(pid).is_some_and(|comm| comm == expected_comm)
}

/// Poll `pid` up to `budget` so a normal shutdown is allowed to finish
/// before escalating to SIGKILL.
fn wait_for_death(pid: u32, budget: Duration) {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Reap orphaned seat sandboxes recorded by pidfiles under
/// `runtime_root` (see the block comment above). Returns how many were
/// reaped.
fn reconcile_orphans(runtime_root: &std::path::Path, expected_comm: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(runtime_root) else {
        return 0; // fresh host / no seat runtime yet — nothing to do
    };
    let mut reaped = 0;
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|ty| ty.is_dir()) {
            continue;
        }
        let pidfile = entry.path().join("seat.pid");
        let Ok(text) = std::fs::read_to_string(&pidfile) else {
            // No pidfile: a pre-T-220 orphan (manual recovery path) or a
            // non-seat dir. Leave it alone.
            continue;
        };
        let safe = entry.file_name().to_string_lossy().into_owned();
        let Some((pid, preview)) = parse_pidfile(&text) else {
            // Corrupt pidfile — unusable by construction; drop the file so
            // a fresh start records a clean one.
            let _ = std::fs::remove_file(&pidfile);
            tracing::warn!("seat pidfile corrupt, dropped: {}", pidfile.display());
            continue;
        };
        if pid_matches(pid, expected_comm) {
            // Same shape as stop_seat: SIGTERM the bwrap root —
            // --die-with-parent tears the tree down.
            let _ = Command::new("kill")
                .arg("-TERM")
                .arg(pid.to_string())
                .output();
            wait_for_death(pid, ORPHAN_TERM_WAIT);
            if pid_matches(pid, expected_comm) {
                let _ = Command::new("kill")
                    .arg("-KILL")
                    .arg(pid.to_string())
                    .output();
                wait_for_death(pid, ORPHAN_TERM_WAIT);
            }
            tracing::info!("seat orphan reaped at boot: student={safe} pid={pid}");
            reaped += 1;
        } else if pid_alive(pid) {
            // A live pid whose comm is NOT ours: the pidfile is stale and
            // the slot was reused — never kill; just drop the stale file.
            tracing::info!(
                "seat pidfile pid {pid} reused by a foreign process — pidfile dropped, process untouched"
            );
        }
        // The pidfile's process is gone or foreign — either way the file
        // is stale: drop it so a fresh start records a clean one.
        let _ = std::fs::remove_file(&pidfile);
        if preview {
            // Preview orphan: nothing student-specific survives the tier
            // (T-215) — wipe the scratch dirs. Stub info carries only the
            // fields wipe_preview_scratch reads.
            let info = SeatInfo {
                student_id: safe,
                port: 0,
                pid,
                started_at: Instant::now(),
                gpu: false,
                password: String::new(),
                token: String::new(),
                kiosk_level: 0,
                preview: true,
                sync: false,
            };
            wipe_preview_scratch(&info, runtime_root);
        }
    }
    reaped
}

/// Seat collection dir — mirrors the seat-side Anki base layout
/// ({collection_root}/{student_id}) without importing its private sanitizer.
fn collection_dir_for(safe_id: &str, preview: bool) -> PathBuf {
    let root = std::env::var("ANKITOV_COLLECTION_ROOT")
        .unwrap_or_else(|_| "./data/collections".to_string());
    if preview {
        // Preview (drill) seats get a scratch collection under preview/ —
        // wiped on stop/reap (T-215).
        PathBuf::from(root).join("preview").join(safe_id)
    } else {
        PathBuf::from(root).join(safe_id)
    }
}

/// Remove a preview seat's scratch collection + staged service tree
/// (T-215): the whole point of a preview seat is that NOTHING student
/// specific survives the session. No-op for full-tier seats.
fn wipe_preview_scratch(info: &SeatInfo, runtime_root: &std::path::Path) {
    if !info.preview {
        return;
    }
    let collection = collection_dir_for(&info.student_id, true);
    if collection.exists() {
        let _ = std::fs::remove_dir_all(&collection);
    }
    let svc = runtime_root.join(&info.student_id);
    if svc.exists() {
        let _ = std::fs::remove_dir_all(&svc);
    }
}

/// Allow only [A-Za-z0-9._-], reject "." / ".." / traversal — this guard
/// applies before any SQLite path use.
fn sanitize_student_id(student_id: &str) -> Option<String> {
    if student_id.is_empty()
        || student_id.len() > 64
        || student_id == "."
        || student_id == ".."
        || !student_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return None;
    }
    Some(student_id.to_string())
}

/// T-327: the sync account a launch actually gets — none for a preview
/// (drill) seat, whatever the caller passed.
fn effective_sync(preview: bool, launch: &SeatLaunch) -> Option<&SeatSync> {
    if preview {
        None
    } else {
        launch.sync.as_ref()
    }
}

/// The ticker loop behind [`SeatManager::spawn_ticker`]. Passes never
/// overlap (each awaits the previous; a slow pass delays, not stacks, the
/// next), and a concurrent `start_seat` reaper cannot double-sync a seat:
/// `sync_idle_seats` claims due seats under the lock first.
async fn run_ticker<F>(period: Duration, manager: F)
where
    F: Fn() -> Option<&'static SeatManager> + Send + 'static,
{
    let mut every = tokio::time::interval(period);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if let Some(m) = manager() {
            m.tick().await;
        }
    }
}

/// `POST /sync` on the seat's session-driver port (stream port + 500). Any
/// transport error or non-JSON answer is a failed outcome, never a panic.
async fn post_seat_sync(port: u16) -> SeatSyncOutcome {
    let fail = |e: String| SeatSyncOutcome {
        ok: false,
        action: "none".into(),
        error: Some(e),
    };
    let url = format!("http://127.0.0.1:{}/sync", u32::from(port) + 500);
    let client = match reqwest::Client::builder()
        .timeout(SEAT_SYNC_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => return fail(format!("client: {e}")),
    };
    let body: serde_json::Value = match client.post(&url).body("{}").send().await {
        Ok(r) => match r.json().await {
            Ok(v) => v,
            Err(e) => return fail(format!("bad answer: {e}")),
        },
        Err(e) => return fail(format!("unreachable: {e}")),
    };
    SeatSyncOutcome {
        ok: body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
        action: body
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("none")
            .to_string(),
        error: body
            .get("error")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    fn sanitize_blocks_traversal() {
        assert!(sanitize_student_id("../../etc").is_none());
        assert!(sanitize_student_id("").is_none());
        assert!(sanitize_student_id("..").is_none());
        assert!(sanitize_student_id("talmid-1").is_some());
        assert!(sanitize_student_id("a.b_c-9").is_some());
    }

    /// A manager wired to temp paths, for tests that exercise table/policy
    /// logic and never spawn a sandbox. `pid: 1` seats are "alive" on every
    /// target (init/launchd), so the dead-pid branch never interferes.
    fn test_manager(
        max_seats: usize,
        reserve: usize,
        idle_secs: u64,
        root: &std::path::Path,
    ) -> SeatManager {
        SeatManager {
            rootfs: root.join("rootfs"),
            runtime_root: root.join("runtime"),
            bwrap: "bwrap".into(),
            base_port: 8100,
            max_seats,
            preview_max: 4,
            reserve,
            idle_timeout: Duration::from_secs(idle_secs),
            backend_url: "http://127.0.0.1:5150".into(),
            seats: Mutex::new(HashMap::new()),
            starting: Mutex::new(std::collections::HashSet::new()),
        }
    }

    fn seat_record(id: &str, port: u16, idle_ago: u64, budget_secs: u64) -> SeatRecord {
        SeatRecord {
            info: SeatInfo {
                student_id: id.into(),
                port,
                // pid 1 is alive on every target — the idle branch decides.
                pid: 1,
                started_at: Instant::now() - Duration::from_secs(idle_ago),
                gpu: false,
                password: "p".into(),
                token: format!("tok-{id}"),
                kiosk_level: 1,
                preview: false,
                sync: false,
            },
            last_activity: Instant::now() - Duration::from_secs(idle_ago),
            idle_timeout: Duration::from_secs(budget_secs),
            synced_at: None,
            sync_attempted_at: None,
        }
    }

    #[test]
    fn free_port_skips_used() {
        let tmp = std::env::temp_dir().join("ankitov-seat-freeport-test");
        let mgr = test_manager(64, 2, 900, &tmp);
        let mut seats = HashMap::new();
        let mk = |port: u16| SeatRecord {
            info: SeatInfo {
                student_id: "x".into(),
                port,
                pid: 1,
                started_at: Instant::now(),
                gpu: false,
                password: "test-pass".into(),
                token: "test-token".into(),
                kiosk_level: 0,
                preview: false,
                sync: false,
            },
            last_activity: Instant::now(),
            idle_timeout: Duration::from_secs(300),
            synced_at: None,
            sync_attempted_at: None,
        };
        seats.insert("a".into(), mk(8100));
        seats.insert("b".into(), mk(8101));
        assert_eq!(mgr.free_port(&seats), 8102);
    }

    /// Drill seat ids (`drill-<id8>-<rand4>`, T-215) must pass the sanitizer.
    /// rand_suffix is alnum-only, so real ids never contain dots; the
    /// rejection arm proves traversal characters are refused.
    #[test]
    fn drill_seat_ids_pass_sanitize() {
        assert!(sanitize_student_id("drill-abc12345-Xy3z").is_some());
        assert!(sanitize_student_id("drill-../escape").is_none());
    }

    /// Preview scratch dirs are wiped; full-tier seats are untouched.
    #[test]
    #[serial]
    fn wipe_preview_scratch_only_touches_preview() {
        let tmp = std::env::temp_dir().join("ankitov-seat-wipe-test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("preview/drill-abc12345-x1")).unwrap();
        std::fs::create_dir_all(tmp.join("drill-abc12345-x1")).unwrap();
        std::fs::create_dir_all(tmp.join("runtime/drill-abc12345-x1")).unwrap();
        // collection_dir_for reads ANKITOV_COLLECTION_ROOT — point it at the
        // fixture (nextest isolates per test; same pattern as the caps test).
        std::env::set_var("ANKITOV_COLLECTION_ROOT", &tmp);

        let preview = SeatInfo {
            student_id: "drill-abc12345-x1".into(),
            port: 8100,
            pid: 1,
            started_at: Instant::now(),
            gpu: false,
            password: "p".into(),
            token: "t".into(),
            kiosk_level: 0,
            preview: true,
            sync: false,
        };
        wipe_preview_scratch(&preview, &tmp.join("runtime"));
        assert!(!tmp.join("preview/drill-abc12345-x1").exists());
        assert!(!tmp.join("runtime/drill-abc12345-x1").exists());
        // The full-tier collection dir under the same root is untouched.
        assert!(tmp.join("drill-abc12345-x1").exists());

        let full = SeatInfo {
            preview: false,
            sync: false,
            ..preview
        };
        wipe_preview_scratch(&full, &tmp.join("runtime"));
        assert!(tmp.join("drill-abc12345-x1").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Reap honors EACH seat's own idle budget: a preview seat idle past
    /// 120 s goes while a full seat idle the same time stays (300 s budget),
    /// and the reaped preview seat's scratch dirs are wiped.
    #[test]
    #[serial]
    fn reap_locked_uses_per_seat_idle_and_wipes_preview() {
        let tmp = std::env::temp_dir().join("ankitov-seat-reap-test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("preview/drill-abc12345-x1")).unwrap();
        std::fs::create_dir_all(tmp.join("runtime/drill-abc12345-x1")).unwrap();
        // wipe_preview_scratch resolves the collection root from the env —
        // point it at the fixture (nextest isolates per test).
        std::env::set_var("ANKITOV_COLLECTION_ROOT", &tmp);

        let ago = |secs: u64| Instant::now() - Duration::from_secs(secs);
        let mut seats = HashMap::new();
        seats.insert(
            "drill-abc12345-x1".to_string(),
            SeatRecord {
                info: SeatInfo {
                    student_id: "drill-abc12345-x1".into(),
                    port: 8100,
                    // pid 1 is alive on every target (launchd/init) — the
                    // dead-pid branch must not fire; the idle branch does.
                    pid: 1,
                    started_at: ago(400),
                    gpu: false,
                    password: "p".into(),
                    token: "t".into(),
                    kiosk_level: 0,
                    preview: true,
                    sync: false,
                },
                last_activity: ago(200),
                idle_timeout: PREVIEW_IDLE,
                synced_at: None,
                sync_attempted_at: None,
            },
        );
        seats.insert(
            "student-1".to_string(),
            SeatRecord {
                info: SeatInfo {
                    student_id: "student-1".into(),
                    port: 8101,
                    pid: 1,
                    started_at: ago(400),
                    gpu: false,
                    password: "p".into(),
                    token: "t".into(),
                    kiosk_level: 1,
                    preview: false,
                    sync: false,
                },
                last_activity: ago(200),
                idle_timeout: Duration::from_secs(300),
                synced_at: None,
                sync_attempted_at: None,
            },
        );

        SeatManager::reap_locked(&mut seats, &tmp.join("runtime"));
        assert!(
            !seats.contains_key("drill-abc12345-x1"),
            "preview seat idle 200s > 120s budget must be reaped"
        );
        assert!(
            seats.contains_key("student-1"),
            "full seat idle 200s < 300s budget must stay"
        );
        assert!(!tmp.join("preview/drill-abc12345-x1").exists());
        assert!(!tmp.join("runtime/drill-abc12345-x1").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Caps trip BEFORE any filesystem/spawn work: with the caps at zero,
    /// both tiers fail with CapReached and no collection dir is created.
    /// Runs first-touch on `SeatManager::global()` in this process, so the
    /// env must be set before the first `global()` call (nextest isolates
    /// per test; this file's other tests never touch `global()`).
    #[tokio::test]
    async fn caps_trip_before_spawn() {
        std::env::set_var("ANKITOV_SEAT_PREVIEW_MAX", "0");
        std::env::set_var("ANKITOV_SEAT_MAX", "0");
        let mgr = SeatManager::global();
        let preview = SeatLaunch {
            tier: SeatTier::Preview,
            kiosk_level: 0,
            student_email: Some("drill-test@drill.local".into()),
            deck: Some("D".into()),
            packs: Some("p.apkg".into()),
            idle_secs: None,
            sync: None,
        };
        match mgr.start_seat("drill-captest-aa01", &preview).await {
            Err(SeatError::CapReached) => {}
            other => panic!("preview cap must trip before spawn, got {other:?}"),
        }
        let full = SeatLaunch {
            tier: SeatTier::Full,
            kiosk_level: 1,
            ..SeatLaunch::default()
        };
        match mgr.start_seat("student-captest", &full).await {
            Err(SeatError::CapReached) => {}
            other => panic!("global cap must trip before spawn, got {other:?}"),
        }
        // Nothing was created for either attempt.
        assert!(!std::path::Path::new("data/collections/drill-captest-aa01").exists());
        assert!(!std::path::Path::new("data/collections/student-captest").exists());
    }

    // ── T-220 boot-time orphan reconcile ────────────────────────────────

    #[test]
    fn parse_pidfile_roundtrip() {
        assert_eq!(parse_pidfile("123 1\n"), Some((123, true)));
        assert_eq!(parse_pidfile("456 0"), Some((456, false)));
        assert_eq!(parse_pidfile("789"), Some((789, false)));
        assert_eq!(parse_pidfile(""), None);
        assert_eq!(parse_pidfile("x 1"), None);
    }

    /// A pidfile recording a LIVE seat-like process gets reaped: TERM'd,
    /// pidfile dropped, full-tier runtime dir preserved for restaging.
    /// `sleep` has a stable kernel command name ("sleep") on macOS dev and
    /// Linux CI alike, so it stands in for bwrap with expected_comm="sleep".
    #[test]
    fn reconcile_orphans_live_orphan_killed() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let tmp = std::env::temp_dir().join("ankitov-seat-reconcile-live");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("talmid-1")).unwrap();
        std::fs::write(tmp.join("talmid-1/seat.pid"), format!("{pid} 0\n")).unwrap();

        reconcile_orphans(&tmp, "sleep");

        // try_wait also reaps the zombie, so pid_alive goes false.
        let deadline = Instant::now() + Duration::from_secs(5);
        let exited = loop {
            match child.try_wait() {
                Ok(Some(_)) => break true,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                _ => break false,
            }
        };
        assert!(exited, "live orphan must be reaped by the reconcile");
        assert!(
            !tmp.join("talmid-1/seat.pid").exists(),
            "pidfile must be dropped after reap"
        );
        assert!(
            tmp.join("talmid-1").exists(),
            "full-tier runtime dir is preserved (restaged on next start)"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A pidfile recording a DEAD pid is cleaned without any kill, and a
    /// preview-tier orphan additionally gets its scratch dirs wiped
    /// (nothing student-specific survives the tier, T-215).
    #[test]
    #[serial]
    fn reconcile_orphans_dead_pid_and_preview_wiped() {
        let tmp = std::env::temp_dir().join("ankitov-seat-reconcile-dead");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("runtime/drill-abc12345-x1")).unwrap();
        std::fs::create_dir_all(tmp.join("preview/drill-abc12345-x1")).unwrap();
        std::fs::write(
            tmp.join("runtime/drill-abc12345-x1/seat.pid"),
            "999999999 1\n",
        )
        .unwrap();
        // wipe_preview_scratch resolves the collection root from the env —
        // point it at the fixture (nextest isolates per test).
        std::env::set_var("ANKITOV_COLLECTION_ROOT", &tmp);

        reconcile_orphans(&tmp.join("runtime"), "sleep");

        assert!(!tmp.join("runtime/drill-abc12345-x1/seat.pid").exists());
        assert!(
            !tmp.join("preview/drill-abc12345-x1").exists(),
            "preview orphan scratch collection must be wiped"
        );
        assert!(
            !tmp.join("runtime/drill-abc12345-x1").exists(),
            "preview runtime scratch dir is wiped with it"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A pidfile whose pid was REUSED by a foreign process (comm != ours)
    /// must never be killed — the stale pidfile is dropped, the foreign
    /// process keeps running (headscale-on-8080 lesson).
    #[test]
    fn reconcile_orphans_foreign_pid_untouched() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let tmp = std::env::temp_dir().join("ankitov-seat-reconcile-foreign");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("talmid-2")).unwrap();
        std::fs::write(tmp.join("talmid-2/seat.pid"), format!("{pid} 0\n")).unwrap();

        // Expected comm "bwrap" != the spawned sleep — the identity check
        // must refuse to kill.
        reconcile_orphans(&tmp, "bwrap");

        std::thread::sleep(Duration::from_millis(200));
        match child.try_wait() {
            Ok(Some(_)) => panic!("foreign process must NOT be killed"),
            Ok(None) => {}
            Err(e) => panic!("try_wait failed: {e}"),
        }
        assert!(
            !tmp.join("talmid-2/seat.pid").exists(),
            "stale pidfile must still be dropped"
        );
        assert!(tmp.join("talmid-2").exists());
        // Cleanup the sleeper so the test leaks nothing.
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ── E1 durable-seat flow: idempotent start ──────────────────────────

    /// E1: starting a student who already has a live seat returns THAT seat
    /// — same port, pid and stream token — instead of an error, and counts
    /// the request as activity so a just-signed-in student is not reaped
    /// under them. No sandbox is spawned on this path (the fixture rootfs
    /// does not exist; a spawn attempt would fail with Spawn, not Ok).
    #[tokio::test]
    #[serial]
    async fn start_seat_returns_the_live_seat_instead_of_erroring() {
        let tmp = std::env::temp_dir().join("ankitov-seat-idempotent-start");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let mgr = test_manager(64, 2, 900, &tmp);
        // Idle 600 s with a 900 s budget: must survive the pre-start reap.
        mgr.lock()
            .insert("student-1".into(), seat_record("student-1", 8107, 600, 900));

        let launch = SeatLaunch {
            tier: SeatTier::Full,
            kiosk_level: 2,
            ..SeatLaunch::default()
        };
        let info = mgr
            .start_seat("student-1", &launch)
            .await
            .expect("a live seat must be returned, not refused");
        assert_eq!(info.port, 8107, "same seat port");
        assert_eq!(info.pid, 1, "same sandbox pid");
        assert_eq!(info.token, "tok-student-1", "same current stream token");

        // The start counts as activity: the idle clock was reset.
        let seats = mgr.lock();
        let rec = seats.get("student-1").expect("seat still registered");
        assert!(
            rec.last_activity.elapsed() < Duration::from_secs(5),
            "start must touch the seat (activity reset)"
        );
        assert_eq!(
            seats.len(),
            1,
            "no second record — start is idempotent, not additive"
        );
        drop(seats);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// E1 guard: while one request is staging a student's seat, a second
    /// concurrent request is told to retry (`Starting`) instead of racing a
    /// duplicate sandbox into existence.
    #[tokio::test]
    #[serial]
    async fn start_seat_rejects_a_concurrent_start_while_staging() {
        let tmp = std::env::temp_dir().join("ankitov-seat-starting-guard");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let mgr = test_manager(64, 2, 900, &tmp);
        // Simulate the first request being mid-stage.
        mgr.starting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert("student-2".into());

        match mgr.start_seat("student-2", &SeatLaunch::default()).await {
            Err(SeatError::Starting) => {}
            other => panic!("concurrent start must be retryable, got {other:?}"),
        }
        // The failed attempt must NOT release the in-flight reservation
        // held by the first request.
        assert!(mgr
            .starting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains("student-2"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// E3: preview tier always reaps at 120 s; a full seat honors a
    /// per-class override, ignores `Some(0)`, and otherwise falls back to
    /// the 900 s default.
    #[test]
    fn effective_idle_honours_per_class_override() {
        let default = Duration::from_secs(900);
        assert_eq!(effective_idle(true, Some(60), default), PREVIEW_IDLE);
        assert_eq!(effective_idle(false, None, default), default);
        assert_eq!(
            effective_idle(false, Some(0), default),
            default,
            "a zero override must never reap a seat on the next tick"
        );
        assert_eq!(
            effective_idle(false, Some(1200), default),
            Duration::from_secs(1200)
        );
    }

    // ── E4 capacity-pressure LRU (§3.3) ────────────────────────────────

    /// At low load nothing reaps before its full budget, and past the full
    /// budget the seat goes (the classic path stays intact).
    #[tokio::test]
    #[serial]
    async fn reap_idle_low_load_keeps_seats_until_full_budget() {
        let tmp = std::env::temp_dir().join("ankitov-seat-reap-lowload");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let mgr = test_manager(64, 2, 900, &tmp);
        mgr.lock()
            .insert("student-a".into(), seat_record("student-a", 8100, 800, 900));
        assert_eq!(
            mgr.reap_idle().await,
            0,
            "800 s idle with 63 free slots must NOT reap"
        );
        assert!(mgr.lock().contains_key("student-a"));

        // Same seat, now past its 900 s budget.
        mgr.lock().insert(
            "student-a".into(),
            seat_record("student-a", 8100, 1000, 900),
        );
        assert_eq!(mgr.reap_idle().await, 1, "past the full budget it reaps");
        assert!(!mgr.lock().contains_key("student-a"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Under capacity pressure (free ≤ reserve) an idle >120 s full seat
    /// yields — oldest activity first — and only until the reserve is
    /// restored; a fresh seat is never taken.
    #[tokio::test]
    #[serial]
    async fn reap_idle_pressure_yields_oldest_full_seat_only() {
        let tmp = std::env::temp_dir().join("ankitov-seat-reap-pressure");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        // cap 4 − 2 live = 2 free ≤ reserve 2 → pressure. One yield makes
        // free 3 > reserve, which must stop the loop.
        let mgr = test_manager(4, 2, 900, &tmp);
        {
            let mut seats = mgr.lock();
            // Oldest is yield-eligible (>120 s, under its 900 s budget).
            seats.insert(
                "student-old".into(),
                seat_record("student-old", 8100, 400, 900),
            );
            // A fresh seat is NOT yield-eligible — it must survive even
            // while the reserve is short.
            seats.insert(
                "student-fresh".into(),
                seat_record("student-fresh", 8101, 10, 900),
            );
        }
        assert_eq!(
            mgr.reap_idle().await,
            1,
            "one yield restores free to 3 > reserve 2"
        );
        {
            let seats = mgr.lock();
            assert!(
                !seats.contains_key("student-old"),
                "the only yield-eligible seat must go"
            );
            assert!(
                seats.contains_key("student-fresh"),
                "a seat idle 10 s is never yield-eligible"
            );
            drop(seats);
        }

        // Still short after the first yield: two yield-eligible seats at
        // cap 4 must BOTH go before free (4−1=3) exceeds reserve 2.
        std::fs::create_dir_all(&tmp).unwrap();
        {
            let mut seats = mgr.lock();
            seats.insert(
                "student-old".into(),
                seat_record("student-old", 8100, 400, 900),
            );
            seats.insert(
                "student-new".into(),
                seat_record("student-new", 8102, 200, 900),
            );
            seats.insert(
                "student-fresh".into(),
                seat_record("student-fresh", 8103, 10, 900),
            );
        }
        assert_eq!(
            mgr.reap_idle().await,
            2,
            "the loop reaps until free exceeds the reserve, not just once"
        );
        let seats = mgr.lock();
        assert!(!seats.contains_key("student-old"), "oldest goes first");
        assert!(
            !seats.contains_key("student-new"),
            "second yield-eligible seat goes because one yield left free == reserve"
        );
        assert!(seats.contains_key("student-fresh"));
        drop(seats);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Build the sandbox command against a dummy manager (no spawn).
    fn built_bwrap(
        mgr: &SeatManager,
        deck: Option<&str>,
        packs: Option<&str>,
    ) -> std::process::Command {
        mgr.build_bwrap_command(
            "talmid-1",
            std::path::Path::new("/tmp/col"),
            std::path::Path::new("/tmp/svc"),
            8100,
            false,
            "seat-pass",
            "seat-token",
            1,
            Some("talmid@class.local"),
            deck,
            packs,
            None,
            None,
        )
    }

    fn sample_sync() -> SeatSync {
        SeatSync {
            endpoint: "http://127.0.0.1:27701/".into(),
            username: "s42".into(),
            hkey: "test-hkey-not-a-secret".into(),
        }
    }

    /// T-327: a drill (preview) launch never carries sync credentials, even
    /// when a caller wrongly passes one; a full launch keeps its own.
    #[test]
    fn preview_seat_gets_no_sync_env() {
        let launch = SeatLaunch {
            tier: SeatTier::Preview,
            sync: Some(sample_sync()),
            ..SeatLaunch::default()
        };
        assert_eq!(effective_sync(true, &launch), None);
        assert_eq!(effective_sync(false, &launch), Some(&sample_sync()));
    }

    #[test]
    #[serial]
    fn full_seat_gets_sync_env_when_configured() {
        let tmp = std::env::temp_dir().join("ankitov-seat-sync-env-test");
        let mgr = test_manager(64, 2, 900, &tmp);
        let sync = sample_sync();
        let cmd = mgr.build_bwrap_command(
            "talmid-1",
            std::path::Path::new("/tmp/col"),
            std::path::Path::new("/tmp/svc"),
            8100,
            false,
            "seat-pass",
            "seat-token",
            1,
            None,
            None,
            None,
            None,
            Some(&sync),
        );
        let env = cmd_env_map(&cmd);
        assert_eq!(
            env.get("ANKITOV_SYNC_ENDPOINT").map(String::as_str),
            Some("http://127.0.0.1:27701/")
        );
        assert_eq!(
            env.get("ANKITOV_SYNC_USERNAME").map(String::as_str),
            Some("s42")
        );
        assert_eq!(
            env.get("ANKITOV_SYNC_HKEY").map(String::as_str),
            Some(sync.hkey.as_str())
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[serial]
    fn full_seat_no_sync_env_when_unconfigured() {
        let tmp = std::env::temp_dir().join("ankitov-seat-nosync-env-test");
        let mgr = test_manager(64, 2, 900, &tmp);
        // A parent value must never leak in: the vars are per launch only.
        std::env::set_var("ANKITOV_SYNC_HKEY", "parent-hkey-sentinel");
        let env = cmd_env_map(&built_bwrap(&mgr, None, None));
        std::env::remove_var("ANKITOV_SYNC_HKEY");
        for k in [
            "ANKITOV_SYNC_ENDPOINT",
            "ANKITOV_SYNC_USERNAME",
            "ANKITOV_SYNC_HKEY",
        ] {
            assert!(
                !env.contains_key(k),
                "{k} must be absent without a sync account"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn seat_sync_debug_redacts_hkey() {
        let shown = format!("{:?}", sample_sync());
        assert!(shown.contains("s42"));
        assert!(!shown.contains("test-hkey-not-a-secret"), "{shown}");
    }

    #[tokio::test]
    async fn sync_seat_without_live_seat_is_not_found() {
        let tmp = std::env::temp_dir().join("ankitov-seat-sync-nf-test");
        let mgr = test_manager(64, 2, 900, &tmp);
        assert!(matches!(
            mgr.sync_seat("nobody").await,
            Err(SeatError::NotFound)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Only idle, sync-enabled, not-yet-synced full seats are due; the call
    /// to an unreachable driver fails cleanly (no panic, no lock held).
    #[tokio::test]
    async fn sync_idle_seats_selects_only_due_full_seats() {
        let tmp = std::env::temp_dir().join("ankitov-seat-sync-idle-test");
        let mgr = test_manager(64, 2, 900, &tmp);
        {
            let mut seats = mgr.lock();
            let mut due = seat_record("due", 9001, 300, 900);
            due.info.sync = true;
            seats.insert("due".into(), due);
            let mut fresh = seat_record("fresh", 9002, 10, 900);
            fresh.info.sync = true;
            seats.insert("fresh".into(), fresh);
            seats.insert("nosync".into(), seat_record("nosync", 9003, 300, 900));
            let mut done = seat_record("done", 9004, 300, 900);
            done.info.sync = true;
            done.synced_at = Some(Instant::now());
            seats.insert("done".into(), done);
            // A per-class budget shorter than SEAT_SYNC_IDLE still syncs
            // before its own reap.
            let mut short = seat_record("short", 9005, 70, 60);
            short.info.sync = true;
            seats.insert("short".into(), short);
        }
        assert_eq!(
            mgr.sync_idle_seats().await,
            2,
            "only `due` and `short` are asked"
        );
        {
            let seats = mgr.lock();
            assert!(
                seats["due"].synced_at.is_none(),
                "a failed sync is not recorded as synced"
            );
        }
        assert_eq!(
            mgr.sync_idle_seats().await,
            0,
            "one attempt per idle period: a failing seat is not retried every tick"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A fake session driver on 127.0.0.1: answers every request with a
    /// sync success and counts them. Returns (seat stream port, counter).
    async fn fake_driver() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let driver_port = listener.local_addr().unwrap().port();
        assert!(driver_port > 500, "ephemeral port {driver_port}");
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                counted.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"ok": true, "action": "normal", "required": 0}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (driver_port - 500, hits)
    }

    /// The hetzner-trial bug: an abandoned seat (no successor `start_seat`)
    /// must still be synced — by the background ticker alone. An active seat
    /// is left alone, and an empty table is a no-op.
    #[tokio::test]
    async fn ticker_syncs_an_abandoned_seat_without_any_start() {
        let tmp = std::env::temp_dir().join("ankitov-seat-ticker-test");
        let mgr: &'static SeatManager = Box::leak(Box::new(test_manager(64, 2, 900, &tmp)));
        assert_eq!(mgr.tick().await, 0, "empty table");
        let (idle_port, idle_hits) = fake_driver().await;
        let (busy_port, busy_hits) = fake_driver().await;
        {
            let mut seats = mgr.lock();
            let mut idle = seat_record("left", idle_port, 300, 900);
            idle.info.sync = true;
            seats.insert("left".into(), idle);
            let mut busy = seat_record("busy", busy_port, 5, 900);
            busy.info.sync = true;
            seats.insert("busy".into(), busy);
        }
        let ticker = tokio::spawn(run_ticker(Duration::from_millis(20), move || Some(mgr)));
        let deadline = Instant::now() + Duration::from_secs(10);
        while mgr.lock()["left"].synced_at.is_none() {
            assert!(
                Instant::now() < deadline,
                "ticker never synced the abandoned seat"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Several more passes: still exactly one sync for the idle period,
        // none for the active seat, and nothing reaped before its budget.
        tokio::time::sleep(Duration::from_millis(200)).await;
        ticker.abort();
        assert_eq!(
            idle_hits.load(Ordering::SeqCst),
            1,
            "one sync per idle period"
        );
        assert_eq!(
            busy_hits.load(Ordering::SeqCst),
            0,
            "an active seat is not synced"
        );
        assert_eq!(mgr.lock().len(), 2, "no reap before the idle budget");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn cmd_env_map(cmd: &std::process::Command) -> HashMap<String, String> {
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            })
            .collect()
    }

    #[test]
    #[serial]
    fn bwrap_command_env_is_allowlisted_and_wayland_locked() {
        let tmp = std::env::temp_dir().join("ankitov-seat-env-test");
        let mgr = test_manager(64, 2, 900, &tmp);
        let keys = [
            "ANKITOV_JWT_SECRET",
            "ANKITOV_SEAT_PASSWD",
            "DATABASE_URL",
            "SELKIES_TURN_PASSWORD",
            "SELKIES_WAYLAND_X11_FALLBACK",
            "SELKIES_ENABLE_DUAL_MODE",
            "QT_QPA_PLATFORM",
            "ANKITOV_SEAT_DECK",
            "ANKITOV_SEAT_PACKS",
            "SELKIES_FRAMERATE",
        ];
        for k in keys {
            std::env::remove_var(k);
        }
        // Hostile/ambient parent env: must not reach the sandbox.
        std::env::set_var("ANKITOV_JWT_SECRET", "jwt-sentinel");
        std::env::set_var("ANKITOV_SEAT_PASSWD", "op-pass-sentinel");
        std::env::set_var("DATABASE_URL", "sqlite://host.db");
        std::env::set_var("SELKIES_TURN_PASSWORD", "turn-sentinel");
        std::env::set_var("SELKIES_WAYLAND_X11_FALLBACK", "true");
        std::env::set_var("SELKIES_ENABLE_DUAL_MODE", "true");
        std::env::set_var("QT_QPA_PLATFORM", "xcb");
        std::env::set_var("SELKIES_FRAMERATE", "30,8-30");
        std::env::set_var("ANKITOV_SEAT_DECK", "parent-deck");
        std::env::set_var("ANKITOV_SEAT_PACKS", "parent-pack.apkg");

        // Explicit launch values win; parent fallback applies only when the
        // launch value is absent.
        let cmd = built_bwrap(&mgr, None, Some("drill-pack.apkg"));
        let env = cmd_env_map(&cmd);
        for leak in [
            "ANKITOV_JWT_SECRET",
            "ANKITOV_SEAT_PASSWD",
            "DATABASE_URL",
            "SELKIES_TURN_PASSWORD",
        ] {
            assert!(!env.contains_key(leak), "{leak} leaked into seat env");
        }
        assert_eq!(env.get("PATH").map(String::as_str), Some(SEAT_PATH));
        assert_eq!(
            env.get("SELKIES_FRAMERATE").map(String::as_str),
            Some("30,8-30")
        );
        assert_eq!(
            env.get("ANKITOV_SEAT_DECK").map(String::as_str),
            Some("parent-deck")
        );
        assert_eq!(
            env.get("ANKITOV_SEAT_PACKS").map(String::as_str),
            Some("drill-pack.apkg")
        );

        // Wayland is forced regardless of parent env.
        assert_eq!(env.get("SELKIES_WAYLAND").map(String::as_str), Some("true"));
        assert_eq!(
            env.get("SELKIES_WAYLAND_X11_FALLBACK").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            env.get("QT_QPA_PLATFORM").map(String::as_str),
            Some("wayland")
        );
        assert_eq!(env.get("ANKI_WAYLAND").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("XDG_SESSION_TYPE").map(String::as_str),
            Some("wayland")
        );
        assert_eq!(
            env.get("SELKIES_WAYLAND_RENDERER").map(String::as_str),
            Some("pixman")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_DUAL_MODE").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_INTERNAL_TURN").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            env.get("ANKITOV_SEAT_TOKEN").map(String::as_str),
            Some("seat-token")
        );
        assert_eq!(env.get("PASSWD").map(String::as_str), Some("seat-pass"));

        // Explicit launch deck overrides the parent fallback; explicit
        // packs override too.
        let cmd2 = built_bwrap(&mgr, Some("drill-deck"), Some("other.apkg"));
        let env2 = cmd_env_map(&cmd2);
        assert_eq!(
            env2.get("ANKITOV_SEAT_DECK").map(String::as_str),
            Some("drill-deck")
        );
        assert_eq!(
            env2.get("ANKITOV_SEAT_PACKS").map(String::as_str),
            Some("other.apkg")
        );

        for k in keys {
            std::env::remove_var(k);
        }
    }

    #[test]
    fn bwrap_command_is_unprivileged_namespaced_and_loopback_safe() {
        let tmp = std::env::temp_dir().join("ankitov-seat-args-test");
        let mgr = test_manager(64, 2, 900, &tmp);
        let cmd = built_bwrap(&mgr, None, None);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .unwrap_or_else(|| panic!("missing bwrap flag {flag}: {args:?}"))
        };
        // Unprivileged user namespace with root mapped inside + nested
        // userns disabled, new session, existing isolation flags kept.
        let u = pos("--unshare-user");
        assert_eq!(args.get(u + 1).map(String::as_str), Some("--uid"));
        assert_eq!(args.get(u + 2).map(String::as_str), Some("0"));
        assert_eq!(args.get(u + 3).map(String::as_str), Some("--gid"));
        assert_eq!(args.get(u + 4).map(String::as_str), Some("0"));
        assert_eq!(
            args.get(u + 5).map(String::as_str),
            Some("--disable-userns")
        );
        assert_eq!(args.get(u + 6).map(String::as_str), Some("--new-session"));
        for flag in [
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--die-with-parent",
            "--ro-bind",
            "--proc",
            "--dev",
        ] {
            pos(flag);
        }
        assert!(!args.iter().any(|a| a == "--unshare-net"));
        assert!(!args.iter().any(|a| a == "--public"));
        assert_eq!(args.first().map(String::as_str), Some("--ro-bind"));
        assert_eq!(
            args.get(1).map(String::as_str),
            Some(mgr.rootfs.to_str().unwrap())
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("/stream/start-seat.sh")
        );
    }
}
