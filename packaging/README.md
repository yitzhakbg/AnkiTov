# packaging/ — T-123 Phase 1 native artifacts

Everything needed to turn a built `backend` binary into a downloadable,
double-clickable AnkiTov artifact. The CI pipeline (`.github/workflows/release.yml`)
runs this end-to-end on tag pushes; locally you can drive the same steps by hand.

## Layout

| Path | Purpose |
|------|---------|
| `launch/ankitov-launch.sh` | POSIX launcher used by macOS/Linux artifacts (`start`/`run`/`stop`/`status`) |
| `launch/start-ankitov.bat` | Windows launcher (foreground console run; `stop`/`status` subcommands) |
| `macos/Info.plist` | Minimal `.app` bundle metadata (`@VERSION@` substituted at assemble time) |
| `linux/ankitov.desktop` | Desktop entry template (`@EXEC@` substituted per install layout) |
| `linux/ankitov.service` | systemd unit (hardened base; runs as the unprivileged `ankitov` user) |
| `linux/seat-host.conf` | additive systemd drop-in for seat hosts (installed as `/usr/lib/systemd/system/ankitov.service.d/seat-host.conf`) |
| `linux/70-ankitov-seat-gpu.rules` | udev rule granting the `ankitov` user a GPU ACL on `/dev/dri/*` (installed to `/usr/lib/udev/rules.d/`) |
| `linux/postinst` / `linux/postrm` | Shared .deb postinst / rpm `%post` commissioning scripts |
| `flatpak/` | Flatpak lane: `org.ankitov.AnkiTov.json` manifest, `build-flatpak.sh`, desktop entry, appdata, entry script |
| `assemble.sh` | Builds the artifacts: `macos` (.app → .dmg), `linux` (.deb/.AppImage/.tar.gz), `windows` (.zip) |
| `smoke.sh` / `smoke.ps1` | Per-artifact gate: boot the binary cold, require `GET /` 200 + `register` 200 |

## Local end-to-end (macOS, arm64)

```bash
cargo build --release -p backend
bash packaging/smoke.sh target/release/backend
bash packaging/assemble.sh macos --arch aarch64 --version 1.0.0 \
  --backend target/release/backend --out /tmp/ankitov-dist
# Mount the dmg, copy AnkiTov.app somewhere, launch it:
ANKITOV_NO_BROWSER=1 /path/to/AnkiTov.app/Contents/MacOS/ankitov-launch start
curl -s http://localhost:5150/ -o /dev/null -w '%{http_code}\n'   # 200
ANKITOV_NO_BROWSER=1 /path/to/AnkiTov.app/Contents/MacOS/ankitov-launch stop
```

## Local end-to-end (Flatpak, on a Linux host with flatpak)

```bash
bash packaging/assemble.sh linux --arch x86_64 --version 1.1.0 \
  --backend target/x86_64-unknown-linux-musl/release/backend --out /tmp/ankitov-dist
mkdir -p /tmp/stage && tar -xzf /tmp/ankitov-dist/ankitov-*-linux-x86_64.tar.gz -C /tmp/stage --strip-components=1
bash packaging/flatpak/build-flatpak.sh --arch x86_64 --version 1.1.0 \
  --stage /tmp/stage --out /tmp/ankitov-dist
flatpak install -y /tmp/ankitov-dist/ankitov-1.1.0-linux-x86_64.flatpak
flatpak run org.ankitov.AnkiTov          # foreground; Ctrl-C stops
```

## Design notes

- **Relative SQLite URL.** The launcher `cd`s into the data directory and sets
  `DATABASE_URL=sqlite://ankitov.db?mode=rwc`. A relative URL sidesteps two
  real bugs: macOS paths with spaces (`Application Support`) breaking URL
  parsing, and Windows drive letters (`C:\...`) being read as URL schemes.
- **Secret management.** First run generates a 32-byte random secret
  (`openssl rand -hex 32`, `od` fallback; PowerShell RNG on Windows), persisted
  with owner-only permissions so logins survive restarts.
- **No Dock icon on macOS** (`LSUIElement`): AnkiTov is a background server
  whose UI is the browser; the launcher opens it automatically.
- **Ad-hoc signing on macOS** (`codesign -s -`): required for the binary to
  pass Gatekeeper's structure checks; notarization is a later phase.
- **Static musl on Linux**: the stack is rustls-only (no OpenSSL), so Linux
  artifacts have no glibc floor and run on any distro.
- **AppImage is x86_64-only** because appimagetool is x86_64-only upstream;
  aarch64 Linux ships `.deb` + `.tar.gz`.
- **Flatpak is the no-apt lane.** A `.deb` needs dpkg, so Fedora, Arch, openSUSE, NixOS and
  immutable distros have no path in; a `.flatpak` bundle installs on any distro with flatpak,
  no root, no package manager. App id `org.ankitov.AnkiTov` (reverse DNS of ankitov.org — the
  domain the project controls, which is what Flathub requires). The static musl binary is
  *copied*, not compiled inside the sandbox, so the runtime is only the sandbox shell; a Flathub
  submission would need a source-building module instead (cargo cannot fetch crates inside the
  build sandbox). The entry point runs in the **foreground** (`ankitov-run` → `ankitov-launch
  run`): a backgrounded launcher would exit and bubblewrap tears the sandbox down with its main
  process. The launcher honours `XDG_DATA_HOME`, which flatpak points at
  `~/.var/app/org.ankitov.AnkiTov/data`, so no filesystem permissions are needed;
  `--share=network` shares the host network namespace, so the host browser still reaches
  `http://localhost:5150`. `xdg-open` inside the sandbox may not reach the host browser, so the
  launcher prints the URL as well.
- **Windows ships unsigned** in Phase 1 with SmartScreen guidance in the zip's
  README; Authenticode signing is a later phase.

## Seat-host drop-in

A **seat host** is a Linux machine that serves live student practice seats
(real Anki + Selkies streamed from the browser). The backend's `SeatManager`
spawns one bubblewrap sandbox per seat. Since 2026-12-20 those sandboxes run
**unprivileged as the `ankitov` service user** (`bwrap --unshare-user --uid 0
--gid 0 --disable-userns`): no root, no `CAP_SYS_ADMIN`, no
`NoNewPrivileges=false`. The base unit's systemd sandboxing therefore stays on
for seats too, and the .deb/.rpm ships the seat-host bits already wired:

| Installed path | What it does |
|------|---------|
| `/usr/lib/systemd/system/ankitov.service.d/seat-host.conf` | additive drop-in: adds `ReadWritePaths=-/srv/ankitov-seat/runtime` (per-seat s6 service trees, staged packs, `seat.pid`) |
| `/usr/lib/udev/rules.d/70-ankitov-seat-gpu.rules` | grants the `ankitov` user `rw` ACL on `/dev/dri/card*` and `/dev/dri/renderD*` via `setfacl` (`acl` is a package dependency; postinst reloads + re-triggers udev) |
| `postinst` | when `/srv/ankitov-seat` exists: creates `runtime/` owned by `ankitov`; reloads udev rules |

### Why the GPU ACL (not group membership)

A user namespace maps only the **primary** gid; the service user's supplemental
`video`/`render` groups are unmapped (appear as `nogroup`) inside the seat, so
`/dev/dri/renderD128` opens `EACCES`. The udev rule adds a POSIX ACL for the
`ankitov` user on the DRM nodes. To apply immediately without replugging:

```bash
sudo setfacl -m u:ankitov:rw /dev/dri/card0 /dev/dri/renderD128
sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=drm --action=change
```

### Seat-host prerequisites

- **Rootfs**: `stream/seat-rootfs/build-rootfs.sh --out /srv/ankitov-seat/rootfs`
  (on the host or copied there). `verify-rootfs.sh` gates the hardening: the
  entrypoint must bind Selkies to `127.0.0.1` (`--addr=127.0.0.1`, never
  `--public`) and `start-seat.sh` must lock `SELKIES_WAYLAND=true`,
  `SELKIES_WAYLAND_X11_FALLBACK=false`, `SELKIES_ENABLE_DUAL_MODE=false`.
- **Runtime dir**: `mkdir -p /srv/ankitov-seat/runtime && chown ankitov:ankitov
  /srv/ankitov-seat/runtime` (postinst does this once `/srv/ankitov-seat`
  exists).
- **Kernel user namespaces**: unprivileged userns must be allowed for
  `bwrap` (Ubuntu's AppArmor profile `bwrap-userns-restrict` permits it;
  `sysctl kernel.unprivileged_userns_clone=1` on distros that gate it).
- **Env file** (`/etc/ankitov/ankitov.env`): remove any
  `SELKIES_WAYLAND_X11_FALLBACK=true` — Wayland is enforced by the backend
  anyway, but the env file should not contradict it. `SELKIES_ENABLE_DUAL_MODE`
  must stay `false` (the image default is `true` and starts coturn even when
  `SELKIES_ENABLE_INTERNAL_TURN=false`). Secrets in that file stay in the
  backend process only: seats are spawned with `env_clear()` + an explicit
  allowlist.

### Do NOT recreate the old override

The pre-2026-12-20 production box carried an untracked
`/etc/systemd/system/ankitov.service.d/seats.conf` that forced `User=root`,
`Group=root`, `NoNewPrivileges=false`, `ProtectSystem=no`, `PrivateTmp=no`,
`ProtectHome=no`, `ReadWritePaths=`. That shape is **retired** — with the
unprivileged bwrap path it is unnecessary and re-opens the service sandbox.
Listed in `seat-host.conf` are the systemd directives that are **incompatible**
with bwrap seats (`ProtectKernelTunables`, `ProtectKernelLogs`,
`ProtectHostname`, `RestrictNamespaces`, `ProcSubset=pid`, `PrivateDevices`,
`RestrictSUIDSGID`, `MemoryDenyWriteExecute`) — do not add them to the unit
or any drop-in.

### Docker server image

`docker/Dockerfile.server` runs the backend in the foreground. bwrap inside a
container still needs the container to permit `unshare` (default Docker seccomp
may require `--security-opt seccomp=unconfined`) and access to `/dev/dri` with
an ACL for the in-container user (or the legacy `--cap-add SYS_ADMIN` +
unconfined seccomp). The host-installed .deb/.rpm is the supported seat-host
shape.

## CI

`.github/workflows/release.yml` builds all five targets, smoke-gates each
binary, assembles artifacts, generates `sha256sums.txt`, and publishes the
GitHub Release on `v*` tags. The Flatpak job reuses the Linux build artifacts
(it copies files rather than compiling) and is best-effort: a runner without
user namespaces, or a flathub fetch failure, warns and exits 0 so the release
still publishes — but then the download page's `.flatpak` link 404s for that
release, so a skipped build is a signal, not a silent no-op. Jobs run only on the public mirror
(`yitzhakbg/AnkiTov`) — the private repo's Actions minutes are exhausted until
2026-11-01, and the guard makes a stray private-repo tag a no-op instead of a
quota burn. `workflow_dispatch` runs the full build + smoke as a rehearsal but
does not publish.
