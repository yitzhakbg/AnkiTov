# Changelog

All notable changes to AnkiTov. The repo root `VERSION` file is the single
source of truth for the current release number and is **enforced**:
`scripts/release/check-versions.sh` (T-258) fails if any product version source
drifts from it. Tooling crates (private tooling + `toolchains/*`) keep
their own lifecycle by allowlist.

Format: [Keep a Changelog](https://keepachangelog.com/) · SemVer
`MAJOR.MINOR.PATCH` — pre-1.0 the MINOR bump is reserved for milestones the
owner explicitly declares; incremental work ships as PATCH
(`specs/plans/semver-policy.md` §1).

## [0.7.5] — 2027-01-01

Deck import from the internet + containerized-AnkiConnect support.

### Added
- **One-click deck import from the internet (T-371)**: `POST /api/v1/management/decks/from-url`
  fetches a deck from a pasted link — direct `.apkg` URLs or AnkiWeb share pages
  (`ankiweb.net/shared/decks/<key>` are translated to the package download) —
  and imports it through the same guarded path as file upload. SSRF-guarded
  (public hosts only, per-hop redirect re-check, size-capped, ZIP-magic-checked).
  The console Decks page gets an "Import from the internet" card.
- **`ANKICONNECT_HOST` configuration**: the AnkiConnect target host is now
  configurable (default `localhost`) for containerized deploys — point the
  Dockerized backend at the Docker host's Anki with
  `ANKICONNECT_HOST=host.docker.internal`.

### Fixed
- Deck upload no longer fails outright when Anki isn't running: the importer
  attempts the headless auto-launch once and retries before returning the
  503, and the failure message now names the actual remedy for the deploy
  shape (local vs containerized backend).
- S2d/S2e tenant-scoping meta-tests restored green (the 0.7.4-era deck routes
  had drifted from the scoping matrix); support knowledge base rebuilt.

## [0.7.4] — 2026-12-30

In-stack AI support chat for registered customers (T-346, slices 1–5).

### Added
- **Support chat backend**: RAG-over-KB answer lane (`services/support/`)
  grounded in the packaged knowledge base, session endpoint
  `GET /api/v1/support/session`, SSE-streamed chat
  `POST /api/v1/support/chat`, and escalation tickets
  (`POST /api/v1/support/escalate`) with a pluggable sink (SMTP email or
  capture). Registered-customer gate only: the session cookie or Bearer JWT
  authorizes; anonymous requests get 401 and the widget ships dark.
- **Feature gate**: `ANKITOV_SUPPORT_LLM` — unset (default) ships the feature
  completely dark (enabled:false, no LLM lane). `openai_compat` enables the
  LLM lane against an OpenAI-compatible endpoint
  (`ANKITOV_SUPPORT_LLM_BASE_URL`, `ANKITOV_SUPPORT_LLM_MODEL`, optional `ANKITOV_SUPPORT_LLM_API_KEY`).
- **Dashboard widget**: support bubble (`support-widget.js`) that boots only
  on a `200 enabled:true` session response and offers escalation to email
  tickets.
- **Rate limits**: chat 20 requests / 5 min, escalation 5 / hour per session.

## [0.7.3] — 2026-12-29

First-run experience, Google OAuth groundwork, seat-sync fixes, and site
polish since v0.7.2.

### Added
- **Google OAuth2 sign-in (T-345, slices 1–2)**: auth service, endpoints and
  migration for Google sign-in (server side; frontend wiring lands in a
  follow-up release).
- **deckctl CLI (T-334)**: `compile`→QA→storefront subcommand chains, `remove`
  subcommand, and storefront category in the deck yaml.
- **Textbook factory scaffold (T-169)**: notebook v1 validator, fleet registry,
  Cardwright harness, factory CLI.
- **Console first-run UX**: the sign-in card explains that AnkiTov has no
  default password, that the setup wizard creates the admin account, and the
  `ANKITOV_ADMIN_EMAILS` recovery path; when setup is still required the card
  swaps to a first-run call-to-action; the student-console notice is
  localized (13 locales).

### Fixed
- **Launcher**: re-running `ankitov run`/`classroom` while an instance holds
  the port now prints a friendly "already running" message (dual bind probe +
  HTTP check) instead of the raw `AddrInUse` error.
- **Seat sync (T-327 follow-ups)**: background seat ticker syncs (and reaps)
  idle seats without a successor `start_seat`; `/continue` Anki/AnkiDroid
  steps warn about AnkiWeb-styled labels; seat open-sync runs with `-P -s` so
  PYTHONPATH reaches the seat rootfs.
- **Anki-26 session driver (T-328)**: `moveToState` reviewer entry + note-id
  tag API.
- **Site**: downloads-footer line breaks in 13 locales; install-card commands
  fixed to the real CLI (`start`/`run`/`classroom`); i18n loader binds
  hyphens inside URLs; Windows-user Docker/WSL2 documentation; download links
  point at shipped release assets.
- **Trademark attribution**: Ankitects Pty Ltd + Anki Software, LLC corrected
  in the root README, oss templates, and 446 site footer pages.


## [0.7.2] — 2026-12-21

Classic Anki deck sync (self-hosted, no AnkiWeb), waiting-room class join,
hardened class-trial supervisor, and the first slice of the landing-gate data model.

### Added
- **Classic deck sync — self-hosted anki-sync-server (T-327)**: students sync
  their real Anki desktop/mobile collections through AnkiTov instead of AnkiWeb.
  - `sync_accounts` table + `services::sync_user` generate per-student sync
    credentials — 16-symbol random passwords stored only as PBKDF2-SHA256 PHC,
    stable `s<id>` usernames, DB-derived users file — hooked into CSV import and
    join approval (222bdb54c).
  - `.deb`/`.rpm` ship upstream `anki-sync-server` 26.09.2 (static musl) as
    `ankitov-sync.service`: own system user, loopback `:27701`,
    `SYNC_BASE=/var/lib/ankitov-sync`, plus `ankitov-sync-reload.path` for
    users-file rewrites; `release.yml` builds and caches the server per arch;
    the Docker sync-server shape is retired (29d988105).
  - New public `/continue` ("Continue on your device") page + `/api/v1/me/sync`
    (sync URL, username, one-time password reveal with `no-store`, 5/hour
    rotation limit) in en/he/ar, with per-OS setup steps (778c2e28f).
  - `/management/sync/*` returns real data: sync-server health probe + latency,
    per-student `last_sync` from the collection mtime, scoped to the caller's
    students (fixes an unscoped `/users` route), and a dashboard Sync page wired
    to those fields (8da07139f).
- **Waiting-room class join (T-326)**: migration, public join API, teacher
  Waiting Room endpoints, dashboard panel and tests (56227fc15).
- **Landing gates as data (T-312 slice A)**: `hive/landing-gates.tsv` is the
  single source the lander reads from main (`scripts/hive/landing_gates.py`),
  with tests (190e51b0c).
- **Almanac design tokens + OFL fonts (T-295)**: Hallmark Almanac token set and
  vendored fonts (Frank Ruhl Libre, Noto Naskh Arabic, Hanken Grotesk, Newsreader,
  IBM Plex Mono) under `specs/launch/site-org/fonts/` (9739b95d9).
- **Class-trial supervisor hardening (T-324)**: `ankitov-trials.service` runs as
  dedicated system user `ankitov-trials` under a systemd sandbox
  (`ProtectSystem=strict`, `ReadWritePaths` limited to state + `trials.d`, empty
  capability set); tracked deploy source at `deploy/hetzner/trials/` with an
  idempotent `deploy-trials.sh` (ea6f32142).
- **Trademark footer**: neutral "Anki Software, LLC" disclaimer across the
  remaining 194 .com/.org pages and the 3 public templates (c6763625e, 042594a29).
- **Site**: ankitov.com orphan-gate baseline cleared — `scripts/bind-fragile.py`
  build step, 0 findings on the full .com tree (0ba708e5a); teaser-he v10
  re-render + "See it in action" CTA across 13 locales (cc4280d0d).

### Fixed
- **Lander takes the land lock before candidate selection (T-321)** — no ledger
  write can happen without it (3fc04335d).
- **Version-gate literal check ignores comment lines** — a comment quoting an
  old version could trip the literal guard (0b5abb10f).

### Changed
- **Version line 0.7.1 → 0.7.2**: PATCH bump by owner ruling (2026-12-21):
  "don't advance semver so fast — 7.1 to 8.0 is too fast." MINOR bumps are
  reserved for milestones the owner explicitly declares. All version sources
  converged on `VERSION` = 0.7.2 (`check-versions.sh`: 13 sources agree).
- HyperFrames render caches under `specs/launch/video/**` gitignored (4778595e7).

## [0.7.1] — 2026-12-20

Re-release of v0.7.0 so Linux `.rpm` packages actually ship, plus the
reproducible slim seat rootfs profile.

### Fixed
- **`.rpm` packages missing from GitHub Releases (T-323)**: `packaging/assemble.sh`
  invoked `fpm -s dir -t rpm` without `-p`, so fpm wrote the `.rpm` into the
  current directory instead of `$OUT`; the build logged "built …rpm" and the
  upload step (`dist/ankitov-*`) never saw it. v0.7.0 therefore published only
  `.deb` + `.tar.gz`. fpm now gets `-p "$OUT/ankitov-$VERSION-linux-$ARCH.rpm"`
  and the success branch asserts the file exists and is non-empty (8e24d7487).
  v0.7.0 assets stay immutable; this release carries the fix.

### Added
- **Slim seat rootfs profile `slim-v1` (T-322)**: `stream/seat-rootfs/slim-rootfs.sh`
  + `build-rootfs.sh --slim` shrink the seat rootfs from 4.8 GB to 1.9 GB
  (−60 %) by swapping uutils/rust coreutils for GNU coreutils, purging an
  explicit package list behind an `apt-get -s` preflight, dropping the i386
  foreign architecture and emptying `resolv.conf`; marked via
  `/etc/ankitov-rootfs-profile`, gated by `verify-rootfs.sh`, idempotent on
  re-run. Live-verified on Hetzner 2026-12-20 (2889c791c).

## [0.7.0] — 2026-12-20

Seat sandbox hardening and Wayland-only seats, the Gemini Decisions grading
client, the T-315 trial bug sweep, and an optional Docker Hub publish lane.

### Added
- **Gemini Decisions API grading client (adopted 2026-12-17)**:
  `backend/src/services/decisions_client.rs` + `backend/src/controllers/management/decisions.rs`
  add `POST /api/v1/management/decisions/evaluate` and `.../decisions/grade`.
  Typed `choice` / `score` / `noul` primitives, trial-exact grading payloads,
  model `gemini-decision-1`. Off unless `ANKITOV_GRADING_PROVIDER=gemini_decisions`
  (key via `GEMINI_API_KEY` / `GOOGLE_API_KEY`). Grading only — card QA stays
  `llm_review.py`. Smoke: `backend/tests/decisions_client_smoke.rs` (5edcb91c5).
- **One version number — `VERSION` is now *enforced*, not just declared
  (T-258, card B-0072)**: `scripts/release/check-versions.sh` asserts that the
  root `[workspace.package]` version, every product crate, the public-mirror
  template, the Anki add-on manifest, the newest Flathub metainfo `<release>`
  and the newest released CHANGELOG heading all equal the repo-root `VERSION`,
  and that packaging placeholders stay placeholders. It prints every mismatch
  (not just the first) and exits 1; a new workspace member that neither
  inherits `version.workspace` nor is allowlisted fails, so adding a crate now
  forces an explicit decision. `scripts/release/check-versions.test.sh` proves
  the gate fails when any single number is bumped alone (15 cases).
  `release.yml` refuses to build when `v<tag> != VERSION`.

### Changed
- **Version sources converged on `VERSION` = 0.6.1 (T-258, card B-0072)**:
  root `[workspace.package]` 0.5.0 → 0.6.1, `backend` switched to
  `version.workspace = true` (so `GET /health`'s `version` and the app banner
  are derived, not a second copy), `scripts/oss-templates/Cargo.toml` 0.1.0 →
  0.6.1, `addons/ankitov_session_driver/manifest.json` 1.0.0 → 0.6.1, Flathub
  metainfo gained a `0.6.1` release (0.6.0 kept for history). Tooling crates
  (private tooling + `toolchains/*`) keep their independent
  0.1.0 line by allowlist. `specs/plans/semver-policy.md` §2 dropped the
  "crate versions may lag between releases" allowance, which had already let
  the Flathub metainfo drift to 0.6.0.

### Security
- **Seats run as an unprivileged bubblewrap sandbox, Wayland-only (T-320, T-238)**:
  `SeatManager` starts bwrap as the unprivileged service user with user-namespace
  mapping (`--unshare-user --uid 0 --gid 0 --disable-userns --new-session`),
  `env_clear` + an allowlist (no host secrets in the sandbox), and reaps bwrap
  children. The systemd unit is hardened (`NoNewPrivileges`, empty
  `CapabilityBoundingSet`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`)
  with an additive `seat-host.conf` drop-in for `ReadWritePaths=/srv/ankitov-seat/runtime`
  and a udev ACL rule granting `/dev/dri` to the service user. Seats are
  Wayland-only (`SELKIES_WAYLAND=true`, X11 fallback removed, `pixman` renderer
  locked, `SELKIES_ENABLE_DUAL_MODE=false` + `SELKIES_ENABLE_INTERNAL_TURN=false`
  so no per-seat coturn), and the Selkies entrypoint binds `127.0.0.1` instead of
  `--public` so every seat request passes Caddy seat-token forward-auth. labwc
  pins the Anki window maximized. `build-rootfs.sh` patches the entrypoint and
  installs the labwc `rc.xml`; `verify-rootfs.sh` gates both.
- **Chatbox deck and card totals follow the caller's deck scope (T-248
  S2f×S2d follow-up, card B-0076)**: `POST /management/ask` answered "how many
  decks/cards?" with a whole-table aggregate on `decks` — S2f wrote that while
  decks were still unscoped, and S2d then scoped `GET /management/decks` to
  `scope::deck_scope`. A teacher's chatbox therefore reported the size of every
  teacher's catalogue (deck count and total cards), contradicting their own
  Decks tab and leaking how much material each peer has. All three deck
  aggregates in `count_question` (`decks_total`, `cards_total`, and the "this
  month" `decks_new`) now filter through `scope::deck_scope(user)` — the exact
  filter the Decks tab uses — so the two surfaces can no longer disagree;
  admins stay school-wide. Regression suite:
  `ask_deck_totals_match_the_scoped_deck_list` (RED before the fix: teacher A's
  chatbox said 3 decks while the Decks tab listed 2) and the updated
  `ask_count_question_is_scoped_per_teacher` (teacher B now reports 0 decks /
  0 cards instead of inheriting teacher A's).
- **Deck-library import provenance — no cross-owner row adoption (T-248 S2d
  follow-up, card B-0075)**: `POST /management/decks/available/{name}/import`
  decided "this package is already in the shared collection" by matching
  *display text* — a row whose `description` contained the package filename, or
  whose `name` equalled the expected deck title — and then handed the caller
  that row as their own. Because the Anki collection itself is shared across
  teachers, that made **any** teacher's row adoptable, so teacher B importing a
  package teacher A had already imported received A's `card_count`,
  `file_size_bytes`, `checksum_sha256` and `name`, and never got a row of their
  own (a planted row with matching text was adopted verbatim). Rows now carry
  provenance: a nullable `decks.imported_package` (`m20261209`) written **only**
  by the deck-library import path and never taken from a request payload — the
  probe insert, the manual deck upload and producer-verified decks all write
  `NotSet` explicitly. Cross-owner adoption matches `imported_package ==
  <package>` alone, and the adopted row's facts are **derived** rather than
  copied (`name` from the manifest, `file_size_bytes` and `checksum_sha256`
  from reading the on-disk package with SHA-256, `card_count` from the
  manifest's `card_count` else `0`), so adoption still needs no Anki server.
  Own-row idempotency keeps a legacy fallback that only ever returns the
  caller's *own* row (`uploaded_by == owner && imported_package IS NULL`), and
  a legacy foreign row (pre-migration, provenance `NULL`) now falls through to
  the real `importPackage` path, which merges by note GUID and yields a
  genuinely self-derived row. The display-only `imported` flag in the library
  listing keeps the legacy text heuristic — it copies nothing. Regression
  suite: `deck_library_import_does_not_trust_a_planted_row` (RED before the
  fix: the planted `card_count: 9999` came back on B's import) and
  `decks_table_has_imported_package_column`.
- **Deck distribution recipient authorization (T-248 S2d follow-up, card
  B-0074)**: `POST /management/decks/{id}/distribute` authorised the *deck* but
  never the *recipient* — any teacher could write a distribution row pointing at
  another teacher's class, another teacher's student, or at nothing at all, and
  the id was only checked for UUID syntax (which also made a numeric student id
  impossible, even though `users.id` is `i64`). Targets are now resolved and
  authorised with the shared `services::scope` primitives: `class` →
  `require_class_owner` (admin: any existing class; teacher: only classes where
  `teacher_id` is theirs), `user` → `resolve_student_key` (numeric id or
  username, students only) + `require_student_visible` (teacher: an *active*
  enrollment in one of their own classes), and `group` fails closed — there is
  no group/cohort membership store (`users.subsection_id` is free text with no
  owner) so it cannot be authorised. A foreign and a missing target answer the
  *identical* `200 {"success": false, "message": "Target <type> <id> not
  found"}` and write no row, so the endpoint still leaks no existence oracle
  and the dashboard/black-box harnesses keep their `200 + success:false`
  contract. The stored `target_id` is now canonical (the class UUID, or the
  numeric student id), so a username-style `user` target is normalised on
  write. The dead UUID-syntax gate was removed.
- **Capsule-session ownership scoping (T-248 S2g, card B-0077)**: the
  capsule-session surface was unauthenticated *as a tenant object* even after
  the management gate landed — `GET /management/capsule-sessions` returned every
  session in the school, `GET /management/capsule-sessions/{id}` returned any
  session by id, `POST .../{id}/deliver` pushed any pending session to the
  addon (flipping its status to `in_progress`), and
  `POST /management/capsule-sessions/generate` forwarded the caller's
  `student_id` **and** `anki2_path` straight into the generator, so teacher B
  could generate capsules for teacher A's student and make the server open an
  arbitrary filesystem path. `capsule_session` has no owner column, so ownership
  is derived from its `student_id` (a decimal user id in text form) via the
  existing `services::scope` primitives: `list` filters through
  `student_scope(...).student_id_filter(Column::StudentId)` (a query parameter
  can only narrow that set, never widen it), `get` answers the *identical* `200
  {"success": false, "message": "Capsule session <id> not found"}` for a foreign
  session as for a missing one, `deliver` answers `404` for both and now checks
  visibility **before** the status field so a foreign session's state is never
  disclosed, and `generate` resolves the reference with
  `scope::resolve_student_key` (numeric id or username, students only) then
  `scope::require_student_visible`, answering `200 + {"success": false,
  "message": "Student <key> not found"}` for an unknown *and* a foreign student
  — the 404-never-403 anti-oracle rule adapted to this route family's existing
  house style (`imp_pipeline_test` pins non-404, the black-box harness accepts
  `200 + success:false`). Generation now **canonicalises** `student_id` to the
  resolved user id and **derives** the collection path as
  `$ANKIPLAYGROUND_PATH/<full_name|username>/collection.anki2` (the rule the
  batch generator already uses), ignoring the request's `anki2_path` entirely.
  Two error arms were sanitised at the same time: `GeneratorError::FsrsSort`
  and `Triage` used to echo the absolute server-side collection path through
  `Display` (`AUD-S2E-8` family) and now answer path-free messages. An
  unmapped `student_id` is never visible to a teacher, and an admin keeps
  reading legacy rows. Regression suite: the S2g block of
  `backend/tests/tenant_scoping_test.rs` (5 behavioural tests +
  `s2g_capsule_session_routes_match_scoping_matrix`); the three documented
  capsule routes moved out of `OTHER_MANAGEMENT_ROUTES` into
  `CAPSULE_SESSIONS_ROUTES`, so the S2e OpenAPI meta-test still pins **102**
  documented `/api/v1/management` routes (only the classification changed), and
  `deliver` — routed but absent from `ManagementOpenApi` — is recorded in
  `CAPSULE_SESSIONS_UNDOCUMENTED_ROUTES` so all four registered routes stay
  pinned to their scoping decision.
- **Track library, track profiles, profile assignments and drill-link
  ownership scoping (T-248 S2e)**: the remediation-library surface trusted the
  role gate alone, so any teacher could rewrite or delete **any** track or
  profile, `GET /management/profile-assignments` listed every teacher's
  assignments, `DELETE /management/profile-assignments/{id}` deleted any
  override on the instance, and `DELETE /management/drill-links/{id}` revoked
  anyone's public link while `create` would happily bind **another teacher's
  uploaded deck** into an anonymous drill link (`resolve_uploaded_package` took
  a deck id and never asked who owned it). Rows gained an owner column
  (`tracks`/`track_profiles`/`profile_assignments`/`generation_jobs.created_by`,
  additive migration `m20261202`), `drill_links.created_by` switched from the
  creator's email to their numeric user id, and every write now goes through
  `services::scope::can_write_owned` / `owned_scope` / `find_owned_deck`. The
  resulting contract: the **track and profile libraries stay global-read**
  (shared definitions are instance content) with **owner-or-admin writes**,
  while assignments, generation jobs and drill links are strictly **per-caller
  objects** (admins unscoped). Refusals are anti-oracle: a foreign track,
  profile or drill-link token answers the identical body a missing one does
  (`{"revoked": false}`, `{"status": "deleted"}`, `"Track/Profile {id} not
  found"`), a foreign uploaded deck and a missing one both answer `no uploaded
  deck with id {n}` — and `delete_track` now checks ownership *before* the
  "assigned to N profile(s)" message, which confirmed a foreign track existed.
  `generate-all` was the worst of the set: one teacher's click iterated **every**
  `role=student` user in the school and read their `AnkiPlayGround` collections;
  it now generates only for the caller's roster (`scope::student_scope`) and the
  job record is owner-stamped, so `generation-jobs/latest` no longer hands back
  another teacher's job (whose anomaly list embeds student names and absolute
  paths). The assignment upsert key became `(target_type, target_id,
  created_by)`, so two teachers may override the same target independently, and
  the legacy per-student profile resolver got a deterministic `ORDER BY` so that
  new multiplicity can never flip a capsule's profile between runs. The
  caller-supplied `assigned_by` label is **not** rewritten — it is display text,
  authorization reads `created_by` only. Regression suite: the S2e block of
  `backend/tests/tenant_scoping_test.rs` (13 behavioural tests) plus
  `s2e_every_management_route_is_in_the_scoping_matrix`, which parses the
  served OpenAPI document and asserts all **102** `/api/v1/management` routes are
  accounted for (and that none is double-prefixed). `capsule-sessions`
  list/get/`generate` were deliberately left unscoped in this slice and are
  closed by the capsule-session bullet above (S2g).
- **Deck, deck-library and Anki-ops ownership scoping (T-248 S2d)**: the
  management deck surface filtered by nothing, so `GET /management/decks`
  returned **every** teacher's decks, `GET`/`DELETE /management/decks/{id}`
  acted on any deck id, and `distribute` re-distributed another teacher's deck —
  a cross-tenant read/modify path on a table whose rows are per-teacher. Those
  routes now resolve the caller (`Extension<AuthUser>` + `ensure_role`) and go
  through `services::scope::deck_scope` / `find_owned_deck`, where the owner key
  is the row's `decks.uploaded_by` (lowercase numeric user id): an admin is
  unscoped, a teacher sees and mutates only their own rows, and a **foreign id
  is indistinguishable from a missing one** — byte-identical bodies, no
  `403`/`404` distinction, so the endpoints are not an existence oracle (an
  ownership check that answered differently from "absent" would turn the id
  space into an inventory). `delete` checks ownership *before* the
  active-distribution check, which previously leaked whether a foreign deck had
  live distributions. Upload dedupe became owner-scoped (a matching checksum
  owned by someone else no longer short-circuits your upload). The deck library
  stays **global-read** with per-caller imports: the shared Anki collection
  means a package another teacher imported is *adopted* into a caller-owned
  metadata row instead of returning the other owner's deck id, and
  `importPackage` is never run twice. Probe deck inserts now always record the
  authenticated caller as `uploaded_by` (the request field is gone: accepting it
  let one teacher plant rows in another teacher's catalogue, including a
  checksum slot their uploads would dedupe onto). `/management/anki` has **no**
  per-teacher rows — it drives one instance-global Anki collection — so its
  tenant boundary is the role gate, now applied to all 18 routes instead of 3.
  Deck targets of `distribute` are still not authorization-checked (target ids
  are UUIDs, users are `i64`); recorded as follow-up in the card evidence.
  Regression suite: the S2d block of `backend/tests/tenant_scoping_test.rs`
  (9 behavioural tests) plus `openapi_deck_routes_are_all_in_scoping_matrix`,
  which extends the OpenAPI meta-test to the ten `/management/decks` routes, and
  `anki_ops_routes_are_role_gated_globals` for the 18 `/management/anki`
  routes.
- **Enforcing hashed CSP for the dashboard (T-249b)**: the security header
  shipped in T-249 was report-only, so a stored-XSS payload that reached a
  teacher's console was blocked only in theory and reported as a console
  warning. The middleware now emits an **enforcing**
  `Content-Security-Policy` whose `script-src` is `'self'` plus a `sha256-…`
  hash for every inline `<script>` body and every inline handler *value* the
  four dashboard documents ship — computed once per process from the same
  `include_str!` sources the controllers serve, so a reflected payload can
  never hash itself into the policy and unknown inline code is blocked
  (fail-closed; a restart re-derives on HTML edits, no build step). Handler
  hashes are authorised by `'unsafe-hashes'`, which permits exactly the listed
  attribute texts and nothing else. Runtime-interpolated handler sites in
  `index.html` (3) and `imp-console.html` (8) became `data-*` attributes with
  delegated listeners, so no policy text ever depends on request data.
  `style-src` keeps `'unsafe-inline'` (380 static inline styles, 9 of them
  runtime-interpolated, styles cannot execute) and `img-src` gains `data:` for
  the inline SVG logos; `frame-ancestors 'none'` is retained from T-249 — the
  console the server actually serves (`imp-console.html`, registered at `/`,
  `/dashboard`, `/dashboard/` and `/imp-console`) frames nothing, so the
  strictest clickjacking answer costs nothing; only a future re-registration of
  `index.html` (which embeds `/imp-console` in a same-origin iframe) would need
  `'self'`. The
  same policy can be downgraded to `Content-Security-Policy-Report-Only` with
  `settings.csp.enforce: false` (documented in `development.yaml`) for one
  release. A Playwright leg proves an injected inline script and an injected
  `onclick` are **blocked** (not merely reported) while all ten console panels
  load without a violation.
- **Chatbox (`/management/ask`) ownership scoping (T-248 S2f)**: the Rig
  chatbox answered all six intents from unscoped queries, so any teacher could
  read every student's retention, sync and exception data school-wide. The
  handler now takes the caller, requires teacher/admin (`403` for students),
  computes `scope::student_scope` once per request and filters every
  student-data query in SQL; `count_question` scopes students and classes to
  the caller (teacher count = the caller; admins stay school-wide). Foreign
  classes or students yield the same empty answer as nonexistent ones (no
  existence oracle), and a classless teacher gets empty answers, never
  unscoped ones. Scoping is applied after intent parsing, so a hostile student
  nickname, class name or query text cannot widen it. Deck and card totals
  remain school-wide. Tests: nine `ask_*` cases plus the
  `openapi_ask_routes_are_all_in_scoping_matrix` meta-test in
  `backend/tests/tenant_scoping_test.rs`; the two legacy chatbox suites now
  seed real students, a class and enrollments keyed by numeric user id.
- **Auth hardening: login rate limits, DB-authoritative sessions, token
  revocation, HttpOnly cookie session (T-251 S5)**: `/api/v1/auth/login`,
  `/api/v1/auth/change-password` and `/api/v1/setup` are now behind a
  per-IP + per-account sliding window (the T-215 drill limiter extracted into
  `backend/src/services/rate_limit.rs`) and answer `429` with an integer
  `Retry-After`; every login failure returns one uniform
  `{"error":"invalid_credentials"}` body, so the endpoint is no enumeration
  oracle. bcrypt moved off the async runtime: `hash_password`/`verify_password`
  are wrapped by `hash_password_async`/`verify_password_async`
  (`tokio::task::spawn_blocking`), including the timing-pad dummy hash for
  unknown accounts. Sessions are now authoritative in the database:
  `users.token_version` (migration `m20261201_add_token_version`, plus the
  `users.is_active` column) is carried as a `tv` JWT claim, and the auth
  middleware loads the user row on every request — a token whose `tv` is stale,
  whose row is missing, or whose row is inactive is a `401`, and the request's
  role is read from the row, never from the claim. Logout and password change
  both bump `token_version`, so a stolen token dies at the next request.
  Authorization now distinguishes transport failures from permission failures:
  a missing or invalid credential on any `/api/v1/management/*` route is `401`
  and an authenticated non-teacher/admin is `403` (previously mixed).
  Per owner decision, the browser session moved off `localStorage` onto an
  HttpOnly `ankitov_session` cookie (`HttpOnly; SameSite=Strict; Path=/;
  Max-Age=86400`, `Secure` outside loopback http), set by register / login /
  setup / teacher first-login and cleared by logout; state-changing
  cookie-authenticated requests additionally get an Origin/Host same-origin
  check. `Authorization: Bearer` is still accepted for non-browser clients
  (Harness 2, packaging smoke tests, Rust suites) and the response body still
  carries `token`, so no existing caller breaks. A new static gate
  `scripts/check-no-localstorage-tokens.sh` (Harness 0b of
  `scripts/harness2/run_all.sh`) fails the build on any web-storage token API;
  `first-login.html` and `setup.html` no longer handle tokens at all.
  Regression suite `backend/tests/t251_auth_hardening_test.rs` (7 tests:
  management 401, login lockout + Retry-After range, logout revocation,
  immediate role-demotion effect, bcrypt off the runtime thread, cookie
  attributes, cross-origin cookie POST rejection).
- **Stored-XSS sink sweep, CSP report-only, XSS regression harness (T-249
  S3a–S3c)**: the live teacher console (`imp-console.html`) interpolated
  server- and user-controlled values (student `display_name`, class/deck
  names, invite URLs) straight into `innerHTML`, so a student display name of
  `<img src=x onerror=alert(1)>` executed in a teacher's session. Every
  dynamic interpolation in the shipped dashboards now goes through one shared
  `esc()` helper (`i18n.js`, escapes `& < > " '`) or a `textContent`
  assignment; 20 inline handlers that spliced values into JS string literals
  were converted to `data-*` + `this.dataset.*` (HTML-escaping alone does not
  protect a JS-string context). New stdlib-only linter
  `scripts/qa/check_html_sinks.py` fails the build on any unescaped sink
  interpolation or handler JS-string arg, and runs as Harness 0 of
  `scripts/harness2/run_all.sh`. HTML responses now carry
  `Content-Security-Policy-Report-Only: default-src 'self'; script-src 'self';
  object-src 'none'; base-uri 'none'; frame-ancestors 'none'` (middleware
  `backend/src/middleware/csp.rs`) — report-only by design until the inline
  scripts are hashed or split, so nothing breaks in the browser. Also a new
  black-box XSS suite in `scripts/harness2/run.py` (CSP headers + a Playwright
  probe that enrolls a hostile `display_name` and asserts the console renders
  it as text with no script execution). `index.html` (unrouted) is
  allowlisted in the linter and documented as dead code.
- **Per-teacher class ownership scoping (T-248 S2a)**: every
  `/api/v1/management/classes*` route now verifies the target class belongs
  to the calling teacher — previously any teacher could list, read, mutate,
  delete, enroll into, provision students for, or generate sessions for any
  other teacher's class, and reassign `teacher_id` at will. Foreign and
  missing class ids are indistinguishable (404, never 403 — no existence
  oracle); `teacher_id` reassignment is admin-only; the class list is
  ownership-filtered; `delete_class` no longer reports success for
  nonexistent ids. New `backend/src/services/scope.rs`
  (`class_scope` / `require_class_owner`); regression harness
  `backend/tests/tenant_scoping_test.rs` (9 tests incl. an OpenAPI↔matrix
  meta-test that caught the unregistered `/code/{code}` routes).
- **Students/enrollments ownership scoping (T-248 S2b)**: all six
  `/api/v1/management/students*` routes are now role-gated and ownership
  scoped — previously any teacher could list arbitrary server paths via
  `scan-playground`, create profile directories anywhere via
  `create-profiles`, bulk-enroll into any class, populate decks for any
  class, import rosters into any class, and set the kiosk level of any
  student. A teacher now reaches a student only through an active
  enrollment in one of their own classes (admins are unscoped);
  `scan-playground`/`create-profiles` explicit paths are clamped to the
  student-profiles root (absolute paths and `..` traversal → 400, admins
  included); bulk enrollment (`classes/{id}/students`,
  `students/bulk-enroll`) fails closed — any unknown or non-student key
  rejects the whole request (404) before any row is written, and roster
  rows store the canonical numeric user id. New scope primitives
  `require_student_visible` / `resolve_student_key`; regression harness
  extended to 16 tests in `backend/tests/tenant_scoping_test.rs`
  (including the students OpenAPI↔matrix meta-test).
- **Enrollment takeover rule (T-248 S2b addendum)**: bulk enrollment
  (`students/bulk-enroll`, `classes/{id}/students`) no longer accepts any
  existing student. A teacher may enroll a student only if the student is
  already actively enrolled in one of the teacher's own classes, or is not
  actively enrolled anywhere; a student actively enrolled only in another
  teacher's class is 404 — the same response as an unknown student, so
  enrollment routes expose no "which teacher holds this student" oracle
  (admins unscoped; inactive/transferred-out rows never bind a student to
  anyone; moving a student across the teacher's own classes stays allowed).
  New scope primitive `require_student_enrollable`; regression harness now
  18 tests in `backend/tests/tenant_scoping_test.rs`.
- **Stats/compliance aggregate ownership scoping (T-248 S2c)**: every
  `/api/v1/management/stats*` and `/api/v1/management/compliance*` route is
  now scoped to the students the caller may aggregate over — previously any
  teacher saw the whole school: `/stats` listed every unresolved retention
  exception and a global active-profile count, `/stats/exceptions` the same
  feed, `/compliance/weekly` every student's weekly rollup,
  `/compliance/students` every distinct student id in the school, and
  `/compliance/student/{id}` any student's full history (unknown ids answered
  200 with an empty array). A teacher now aggregates only over students
  actively enrolled in their own classes, so their dashboard numbers cannot
  move when another teacher's students work; `q` on the student list narrows
  within scope and never widens it; `/compliance/student/{id}` resolves a
  numeric id or username and answers 404 for a foreign student exactly as for
  an unknown one (no existence oracle); admins stay unscoped. New aggregate
  primitive `StudentScope` / `student_scope` in `backend/src/services/scope.rs`;
  the unrouted `stats::list_exceptions` legacy stub no longer forwards into
  the live handler (forwarding would have bypassed scoping). The compliance
  student-list route is now registered in the OpenAPI document, and a new
  bidirectional meta-test pins every `/stats*` and `/compliance*` route across
  documented ↔ matrix ↔ routed so neither a new route nor a documented-but-
  unrouted path can escape the matrix. Regression harness now 24 tests in
  `backend/tests/tenant_scoping_test.rs`.
- **Public self-registration mints students only**: `POST /api/v1/auth/register`
  now rejects `teacher`/`admin` (or any non-student role) with 400 and inserts no
  user row; setting `ANKITOV_ALLOW_SELF_SIGNUP` to `0|false|off|no` closes the
  public endpoint entirely (403). Teachers are enrolled via admin invites
  (`/api/v1/management/teachers`), admins via the setup wizard (T-247).

### Fixed
- **Trial bug sweep (T-315)**: per-caller deck `imported` flag (no global leak in
  `deck_library.rs`), `populate-decks` scoped to the caller’s students,
  case-insensitive admin check in `ask.rs`, Playwright `sync_api` probe in
  `run.py`, and kana/harakat classifier parity in the card QA vowel-mark drift
  check (bc7361948).
- Tests: order-dependent flakes under plain `cargo test` — env-var / locale-global
  mutating tests are now `#[serial]`; new `.config/nextest.toml` `ci` profile
  (no retries). Upload-helper diagnostics in `management_decks_test` for a rare
  full-suite flake (T-255).
- Backend builds warning-free under `-D warnings` and clippy; swallowed DB errors in
  `auth.rs` are now logged; JWT boot-guard messages no longer contain whitespace runs;
  `property_audit_trail_test` assertions now actually fail the test (results were
  discarded); undeclared `with-db` feature declared (T-257).

### Documentation
- Contributor friction (T-271): the README no longer presents Jujutsu as
  required — plain `git` is stated as fully supported (clone, branch, commit,
  push, PR) with `jj` as the maintainers' recommended path, and the identical
  wording now appears in `docs/src/contributing.md`,
  `docs/src/development/standards.md` and `docs/src/development/getting-started.md`.
  The dead Goose install URL (`github.com/Agentic-Infra/Goose/raw/main/install.sh`
  → 404) is replaced with the current upstream pair (`goose-docs.ai` install
  guide plus the `aaif-goose/goose` `download_cli.sh` one-liner). Twelve broken
  links across the README, `docs/src` and the OSS-export template README
  (`scripts/oss-templates/README.md`) were repaired — spurious `src/` segments,
  links to files outside their own directory, and a loopback dev-server URL that
  is now shown as code instead of a link. `lychee --no-progress README.md
  docs/src` and the same run with the template README added both report 0
  errors; the private and OSS-template READMEs now share the same site,
  documentation and license links.

## [0.6.1] — 2026-11-18

Classroom field-test fixes from the ybg-1/ybg-9 flatpak trial (found live
during the 2026-11-18 session).

### Security
- **Management API role gate**: `/api/v1/management/*` now requires the
  teacher/admin role at the middleware layer — previously any authenticated
  user (including students) could reach class rosters, stats, the deck
  library, playground scans, and mutation routes (create-profiles,
  bulk-enroll). The teacher console also rejects student logins and points
  them at `/reviewer`. (8bbe64b0)

### Fixed
- Launcher: flatpak per-sandbox PID namespaces reuse low pids, so the
  pidfile check false-positived "already running (pid 2)"; the pid is now
  verified via `/proc` comm (macOS keeps plain `kill -0`). GUI launches no
  longer die silently when the port is busy — they probe HTTP and open the
  dashboard instead, which also fixes the desktop-icon double-click no-op;
  stop/status print working `flatpak kill` hints. (93cbadf6, 7f3f31ab)
- Dashboard: the "no classes" flash right after creating the first class —
  CSS gated on `body[data-class-state]` while only `<html>` carried the
  attribute. (1edc10cb)
- Deck import inside the flatpak: seed packages are staged into a
  host-visible directory before AnkiConnect `importPackage` — the sandbox
  path `/app/bin/...` is invisible to host-side Anki. (5351c23a)
- Solo practice: the student reviewer serves the student's own collection
  (imported seed packs) when no capsule session exists, so "import a seed
  pack" actually leads to practice. (fa355d0e)

### Added
- Teacher-provisioned student accounts: the class wizard creates the
  student accounts + enrollments and shows a credentials slip (shared
  password = class code) — no manual per-student signup. (5351c23a)
- One-click classroom mode: binds an additional listener on the LAN IP
  serving the same app (join URL `http://<lan-ip>:5150/reviewer`) without a
  restart; toggle lives in Settings and on the wizard complete screen.
  (32240f0d)
- Flatpak: the backend can launch host-side headless Anki
  (`QT_QPA_PLATFORM=offscreen`) via `flatpak-spawn --host`; the manifest
  gains the `org.freedesktop.Flatpak` talk permission. (c95f8fa2)

## [0.6.0] — 2026-11-18

**Version-line correction (owner ruling 2026-11-17).** The public release
tags v1.0.0 and v1.1.0 (2026-10-29/30) jumped the version line from 0.5.0 to
1.x prematurely — the product is not near 1.0. Those GitHub tags/releases
remain as **tombstones** (not deleted; their release notes carry a
correction banner) and their content is real: under the corrected 0.x line
they correspond to the 0.5.x-line milestone work documented below and in
[1.0.0] (2026-09-02, internal milestone marker). The version line resumes at
**0.6.0** for the next release, which is expected to carry: Linux flatpak
assets (repackaged musl tar.gz, `specs/plans/2026-11-17-linux-flatpak.md`),
the B-0038/B-0039 BAR-1 parity harness, and the CardForge rescue outputs.

## [1.0.0] — 2026-09-02

Milestone: double-harness done-gate proven airtight; Phase 0 (auth) complete.

### Added
- Double-harness done-gate: `scripts/harness2/run_all.sh` — H1 (cargo nextest,
  white-box) + H2 (Python black-box over HTTP); combined 🟢 PASS
  (H1 164/164, H2 111 tests, 2 skipped).
- H2 endpoint coverage: 70 distinct `/api/v1` paths across 22 suites.
- H1 `backend/tests/endpoint_coverage_test.rs` — 6 white-box endpoint tests
  (anki 17-route shape sweep, probe deck-inserts, sync, locale incl. he→rtl
  invariant, capsule-sessions/generation-jobs, students bulk/populate/import).
- Phase 0 auth: JWT register/login/logout, session gate + idle timer in the
  IMP console, bcrypt cost 12, production secret boot guard.
- Dashboard i18n: 13 locales, 528 keys, RTL for ar/he.
- Repo version numbering: root `VERSION` + this changelog.

### Infrastructure
- Buzz agent roster expanded to 8 (content-author, launch-weaver,
  media-producer, outreach-scout added 2026-09-02) on glm-5.3-flash.
