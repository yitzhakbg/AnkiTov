#!/bin/sh
# Assemble AnkiTov Phase-1 distribution artifacts (T-123).
#
# Usage:
#   assemble.sh <macos|linux|windows> --arch <aarch64|x86_64> --version <X.Y.Z> \
#               --backend <path-to-built-binary> --out <dist-dir>
#
# Outputs (into --out):
#   macos   → ankitov-<v>-macos-<arch>.dmg   (AnkiTov.app: launcher + backend,
#                                             ad-hoc signed)
#   linux   → ankitov-<v>-linux-<arch>.deb   (/opt/ankitov + .desktop entry)
#             ankitov-<v>-linux-<arch>.AppImage  (x86_64 only — appimagetool is
#                                             x86_64-only upstream; skipped with
#                                             a warning elsewhere)
#             ankitov-<v>-linux-<arch>.tar.gz    (fallback, always produced)
#   windows → ankitov-<v>-windows-<arch>.zip (backend.exe + start-ankitov.bat)
#
# Tooling notes:
#   * macOS needs hdiutil + codesign (present on macOS runners and hosts).
#   * Linux .deb needs dpkg-deb (present on Debian/Ubuntu runners); if absent
#     the .deb is skipped with a warning and the tarball still ships.
#   * AppImage needs appimagetool on PATH (CI downloads it); skipped otherwise.
#   * Windows zip uses PowerShell Compress-Archive (present on Windows runners;
#     the script itself runs under git-bash).
set -eu

usage() {
  echo "usage: $0 <macos|linux|windows> --arch <aarch64|x86_64> --version <X.Y.Z> --backend <binary> --out <dir> [--sync-server <dir>]" >&2
  exit 1
}

[ $# -ge 1 ] || usage
OS=$1
shift

ARCH="" VERSION="" BACKEND="" OUT="" SYNC_DIR=""
while [ $# -gt 0 ]; do
  case "$1" in
    --arch)    ARCH=${2:?}; shift 2 ;;
    --version) VERSION=${2:?}; shift 2 ;;
    --backend) BACKEND=${2:?}; shift 2 ;;
    --out)     OUT=${2:?}; shift 2 ;;
    --sync-server) SYNC_DIR=${2:?}; shift 2 ;;   # dir from packaging/build-anki-sync-server.sh (T-327)
    *) usage ;;
  esac
done
[ -n "$ARCH" ] && [ -n "$VERSION" ] && [ -n "$BACKEND" ] && [ -n "$OUT" ] || usage
[ -f "$BACKEND" ] || { echo "assemble: backend binary not found: $BACKEND" >&2; exit 1; }

PKG_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd -- "$PKG_DIR/.." && pwd)
mkdir -p "$OUT"

note() { printf 'assemble: %s\n' "$1"; }
warn() { printf 'assemble: WARNING: %s\n' "$1" >&2; }

# Seed deck packs (content/seed/packages/*.apkg) ship inside every artifact so
# the Solo Web Reviewer's import-seed endpoint works with zero external setup
# (~1.3MB, no media). $1 = stage dir that should contain content/seed (the
# launcher's APP_DIR).
copy_seed_packs() {
  if [ -d "$REPO_ROOT/content/seed/packages" ]; then
    mkdir -p "$1/content/seed"
    cp -R "$REPO_ROOT/content/seed/packages" "$1/content/seed/packages"
  else
    warn "no seed packs at $REPO_ROOT/content/seed/packages; artifact ships without them"
  fi
}

# ---------------------------------------------------------------------------
# macOS: AnkiTov.app + .dmg
# ---------------------------------------------------------------------------
assemble_macos() {
  STAGE="$OUT/stage-macos-$ARCH"
  APP="$STAGE/AnkiTov.app"
  rm -rf "$STAGE"
  mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

  sed "s/@VERSION@/$VERSION/g" "$PKG_DIR/macos/Info.plist" > "$APP/Contents/Info.plist"
  cp "$PKG_DIR/launch/ankitov-launch.sh" "$APP/Contents/MacOS/ankitov-launch"
  cp "$BACKEND" "$APP/Contents/MacOS/backend"
  chmod +x "$APP/Contents/MacOS/ankitov-launch" "$APP/Contents/MacOS/backend"
  # Loco resolves config/ relative to CWD; the launcher cds to the data dir and
  # bootstraps its config copy from this bundled one on first run.
  mkdir -p "$APP/Contents/MacOS/config"
  cp "$REPO_ROOT/backend/config/production.yaml" "$APP/Contents/MacOS/config/production.yaml"
  copy_seed_packs "$APP/Contents/MacOS"

  # Phase 1 signing: ad-hoc (no Developer ID yet). Gatekeeper guidance lives in
  # the download page; Developer ID + notarytool is Phase 2.
  if command -v codesign >/dev/null 2>&1; then
    codesign --force --deep -s - "$APP" 2>/dev/null || warn "ad-hoc codesign failed (continuing)"
  else
    warn "codesign not found; shipping unsigned .app"
  fi

  DMG_STAGE="$OUT/dmg-macos-$ARCH"
  rm -rf "$DMG_STAGE"
  mkdir -p "$DMG_STAGE"
  cp -R "$APP" "$DMG_STAGE/"
  ln -s /Applications "$DMG_STAGE/Applications"
  DMG="$OUT/ankitov-$VERSION-macos-$ARCH.dmg"
  hdiutil create -volname "AnkiTov $VERSION" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG" >/dev/null
  rm -rf "$DMG_STAGE" "$STAGE"
  note "built $DMG"
}

# ---------------------------------------------------------------------------
# Linux: .deb + optional .AppImage + .tar.gz fallback
# ---------------------------------------------------------------------------
assemble_linux() {
  case "$ARCH" in
    x86_64) DEB_ARCH=amd64 ;;
    aarch64) DEB_ARCH=arm64 ;;
    *) echo "assemble: unsupported linux arch $ARCH" >&2; exit 1 ;;
  esac

  # --- .deb ---
  # Control deps: the backend is a static musl binary (no library deps);
  # ca-certificates is the only hard runtime need (outbound HTTPS). bubblewrap
  # is recommended because SeatManager spawns Selkies+Anki student seats
  # through it (the seat-rootfs bundle is a separate release asset).
  # NOTE: no # comments INSIDE the control stanza — dpkg-deb rejects them.
  ROOT="$OUT/deb-$ARCH"
  rm -rf "$ROOT"
  mkdir -p "$ROOT/DEBIAN" "$ROOT/opt/ankitov" \
           "$ROOT/usr/lib/systemd/system" \
           "$ROOT/usr/share/applications" "$ROOT/usr/share/doc/ankitov"
  cat > "$ROOT/DEBIAN/control" <<EOF
Package: ankitov
Version: $VERSION
Section: education
Priority: optional
Architecture: $DEB_ARCH
Maintainer: AnkiTov <yitzhakbargeva@gmail.com>
Depends: ca-certificates, openssl, acl
Recommends: bubblewrap
Description: AnkiTov — classroom spaced-repetition practice server
 Local AnkiTov backend (dashboard + API + SQLite). Installs a systemd
 service that auto-starts and survives reboots (data in /var/lib/ankitov,
 secret in /etc/ankitov). The desktop launcher (/opt/ankitov/ankitov-launch)
 remains available; pick another port if the service already holds 5150.
Homepage: https://github.com/yitzhakbg/AnkiTov
EOF
  cp "$PKG_DIR/launch/ankitov-launch.sh" "$ROOT/opt/ankitov/ankitov-launch"
  cp "$BACKEND" "$ROOT/opt/ankitov/backend"
  chmod +x "$ROOT/opt/ankitov/ankitov-launch" "$ROOT/opt/ankitov/backend"
  mkdir -p "$ROOT/opt/ankitov/config"
  cp "$REPO_ROOT/backend/config/production.yaml" "$ROOT/opt/ankitov/config/production.yaml"
  # T-207 one-step commissioning: systemd unit + shared deb/rpm maintainer
  # scripts. The unit lands in /usr/lib/systemd/system (merged-usr Debian 12 +
  # Fedora alike); postinst doubles as the rpm %post via fpm --after-install.
  cp "$PKG_DIR/linux/ankitov.service" "$ROOT/usr/lib/systemd/system/ankitov.service"
  # Seat-host support (2026-12-20): additive drop-in (extra ReadWritePaths only
  # — the base hardening stays on because bwrap seats are unprivileged) plus the
  # udev ACL rule that lets the ankitov user open /dev/dri/* inside its userns.
  mkdir -p "$ROOT/usr/lib/systemd/system/ankitov.service.d" \
           "$ROOT/usr/lib/udev/rules.d"
  cp "$PKG_DIR/linux/seat-host.conf" \
     "$ROOT/usr/lib/systemd/system/ankitov.service.d/seat-host.conf"
  chmod 644 "$ROOT/usr/lib/systemd/system/ankitov.service.d/seat-host.conf"
  cp "$PKG_DIR/linux/70-ankitov-seat-gpu.rules" \
     "$ROOT/usr/lib/udev/rules.d/70-ankitov-seat-gpu.rules"
  chmod 644 "$ROOT/usr/lib/udev/rules.d/70-ankitov-seat-gpu.rules"
  # T-327 self-hosted Anki sync server: upstream anki-sync-server (unmodified,
  # static musl, AGPL — source offer in LICENSES/), its ExecStart wrapper and
  # three units. The units are always shipped; without the binary the server
  # unit is skipped by ConditionPathExists (dev builds without docker).
  mkdir -p "$ROOT/opt/ankitov/sync"
  cp "$PKG_DIR/linux/ankitov-sync-run" "$ROOT/opt/ankitov/sync/ankitov-sync-run"
  chmod 755 "$ROOT/opt/ankitov/sync/ankitov-sync-run"
  for u in ankitov-sync.service ankitov-sync-reload.path ankitov-sync-reload.service; do
    cp "$PKG_DIR/linux/$u" "$ROOT/usr/lib/systemd/system/$u"
    chmod 644 "$ROOT/usr/lib/systemd/system/$u"
  done
  if [ -n "$SYNC_DIR" ]; then
    [ -x "$SYNC_DIR/anki-sync-server" ] || { echo "assemble: --sync-server $SYNC_DIR has no executable anki-sync-server" >&2; exit 1; }
    cp "$SYNC_DIR/anki-sync-server" "$ROOT/opt/ankitov/sync/anki-sync-server"
    chmod 755 "$ROOT/opt/ankitov/sync/anki-sync-server"
    mkdir -p "$ROOT/usr/share/doc/ankitov/LICENSES"
    cp "$SYNC_DIR/anki-sync-server.SOURCE" "$ROOT/usr/share/doc/ankitov/LICENSES/anki-sync-server.SOURCE" 2>/dev/null || true
  else
    warn "no --sync-server dir: the package ships without anki-sync-server (ankitov-sync stays skipped)"
  fi
  cp "$PKG_DIR/linux/postinst" "$ROOT/DEBIAN/postinst"
  cp "$PKG_DIR/linux/prerm" "$ROOT/DEBIAN/prerm"
  cp "$PKG_DIR/linux/postrm" "$ROOT/DEBIAN/postrm"
  chmod 755 "$ROOT/DEBIAN/postinst" "$ROOT/DEBIAN/prerm" "$ROOT/DEBIAN/postrm"
  copy_seed_packs "$ROOT/opt/ankitov"
  sed "s|@EXEC@|/opt/ankitov/ankitov-launch start|" "$PKG_DIR/linux/ankitov.desktop" \
    > "$ROOT/usr/share/applications/ankitov.desktop"
  # License set: FSL-1.1-ALv2 (AnkiTov) + third-party notices (Anki AGPL,
  # Selkies MPL-2.0, bwrap LGPL). The FSL text lives in scripts/oss-templates/
  # (the same file the public mirror is stamped with at export).
  TPL_DIR="$REPO_ROOT/scripts/oss-templates"
  # Fallback chain: oss-templates (private repo) → repo-root LICENSE (mirror
  # builds — the mirror has no scripts/ but its root LICENSE is the stamped
  # FSL text). Skipped silently if neither exists (deb still builds).
  LICENSE_SRC="$TPL_DIR/LICENSE"
  [ -f "$LICENSE_SRC" ] || LICENSE_SRC="$REPO_ROOT/LICENSE"
  if [ -f "$LICENSE_SRC" ]; then
    cp "$LICENSE_SRC" "$ROOT/usr/share/doc/ankitov/LICENSE"
  fi
  mkdir -p "$ROOT/usr/share/doc/ankitov/LICENSES"
  cp "$REPO_ROOT/packaging/LICENSES/"* "$ROOT/usr/share/doc/ankitov/LICENSES/" 2>/dev/null || true
  if command -v dpkg-deb >/dev/null 2>&1; then
    DEB="$OUT/ankitov-$VERSION-linux-$ARCH.deb"
    dpkg-deb --build --root-owner-group "$ROOT" "$DEB" >/dev/null
    note "built $DEB"
  else
    warn "dpkg-deb not found; skipping .deb (tarball still produced)"
  fi

  # --- .rpm (same staged payload as the .deb; best-effort — fpm on PATH) ---
  # 2026-11-21: .rpm replaces the retired .flatpak as the non-apt distro path
  # (Fedora/RHEL/Rocky/Alma/openSUSE). Built from the identical ROOT staging so
  # deb/rpm payloads can never drift apart.
  if command -v fpm >/dev/null 2>&1; then
    case "$DEB_ARCH" in
      amd64) RPM_ARCH=x86_64 ;;
      arm64) RPM_ARCH=aarch64 ;;
      *)     RPM_ARCH=noarch ;;
    esac
    # -p pins the output path: without it fpm drops the .rpm in the CWD
    # (repo root), so the upload-artifact glob never saw it (v0.7.0 shipped
    # no .rpm even though this branch logged "built ...").
    RPM_OUT="$OUT/ankitov-$VERSION-linux-$ARCH.rpm"
    rm -f "$RPM_OUT"
    if fpm -s dir -t rpm -C "$ROOT" \
        -p "$RPM_OUT" \
        -n ankitov -v "$VERSION" --iteration 1 \
        --architecture "$RPM_ARCH" \
        --license "FSL-1.1-ALv2" \
        --vendor "AnkiTov" \
        --maintainer "AnkiTov <yitzhakbargeva@gmail.com>" \
        --url "https://github.com/yitzhakbg/AnkiTov" \
        --description "AnkiTov — classroom spaced-repetition practice server" \
        --after-install "$PKG_DIR/linux/postinst" \
        --before-remove "$PKG_DIR/linux/prerm" \
        --directories /opt/ankitov \
        opt usr >/dev/null; then
      if [ -s "$RPM_OUT" ]; then
        note "built $RPM_OUT ($(wc -c < "$RPM_OUT" | tr -d ' ') bytes)"
      else
        warn "fpm returned success but $RPM_OUT is missing/empty — no .rpm produced"
      fi
    else
      warn "fpm failed; skipping .rpm (tarball still produced)"
    fi
  else
    note "fpm not found on PATH; skipping .rpm (tarball still produced)"
  fi

  rm -rf "$ROOT"

  # --- .AppImage (x86_64 only; appimagetool is x86_64-only upstream) ---
  if [ "$ARCH" = "x86_64" ] && command -v appimagetool >/dev/null 2>&1; then
    APPDIR="$OUT/AppDir"
    rm -rf "$APPDIR"
    mkdir -p "$APPDIR/usr/bin"
    cp "$PKG_DIR/launch/ankitov-launch.sh" "$APPDIR/usr/bin/ankitov-launch"
    cp "$BACKEND" "$APPDIR/usr/bin/backend"
    chmod +x "$APPDIR/usr/bin/ankitov-launch" "$APPDIR/usr/bin/backend"
    mkdir -p "$APPDIR/usr/bin/config"
    cp "$REPO_ROOT/backend/config/production.yaml" "$APPDIR/usr/bin/config/production.yaml"
    copy_seed_packs "$APPDIR/usr/bin"
    sed "s|@EXEC@|ankitov-launch start|" "$PKG_DIR/linux/ankitov.desktop" \
      > "$APPDIR/ankitov.desktop"
    printf '#!/bin/sh\nexec "$APPDIR/usr/bin/ankitov-launch" "$@"\n' > "$APPDIR/AppRun"
    chmod +x "$APPDIR/AppRun"
    APPIMAGE="$OUT/ankitov-$VERSION-linux-$ARCH.AppImage"
    if ARCH="$ARCH" appimagetool --appimage-extract-and-run "$APPDIR" "$APPIMAGE" >/dev/null 2>&1; then
      note "built $APPIMAGE"
    else
      warn "appimagetool failed; skipping .AppImage (tarball still produced)"
    fi
    rm -rf "$APPDIR"
  elif [ "$ARCH" != "x86_64" ]; then
    note "no .AppImage for $ARCH (appimagetool is x86_64-only upstream); tarball covers it"
  else
    note "appimagetool not found on PATH; skipping .AppImage (tarball still produced)"
  fi

  # --- .tar.gz fallback (always) ---
  TARBALL_STAGE="$OUT/tarball-linux-$ARCH"
  rm -rf "$TARBALL_STAGE"
  mkdir -p "$TARBALL_STAGE/ankitov-$VERSION"
  cp "$PKG_DIR/launch/ankitov-launch.sh" "$TARBALL_STAGE/ankitov-$VERSION/ankitov-launch"
  cp "$BACKEND" "$TARBALL_STAGE/ankitov-$VERSION/backend"
  chmod +x "$TARBALL_STAGE/ankitov-$VERSION/ankitov-launch" "$TARBALL_STAGE/ankitov-$VERSION/backend"
  mkdir -p "$TARBALL_STAGE/ankitov-$VERSION/config"
  cp "$REPO_ROOT/backend/config/production.yaml" "$TARBALL_STAGE/ankitov-$VERSION/config/production.yaml"
  copy_seed_packs "$TARBALL_STAGE/ankitov-$VERSION"
  # License set (FSL-1.1-ALv2 + third-party notices) — also consumed by the
  # server Docker image build (packaging/docker/Dockerfile.server).
  TPL_DIR="$REPO_ROOT/scripts/oss-templates"
  [ -f "$TPL_DIR/LICENSE" ] && cp "$TPL_DIR/LICENSE" "$TARBALL_STAGE/ankitov-$VERSION/LICENSE"
  mkdir -p "$TARBALL_STAGE/ankitov-$VERSION/LICENSES"
  cp "$REPO_ROOT/packaging/LICENSES/"* "$TARBALL_STAGE/ankitov-$VERSION/LICENSES/" 2>/dev/null || true
  TAR="$OUT/ankitov-$VERSION-linux-$ARCH.tar.gz"
  tar -czf "$TAR" -C "$TARBALL_STAGE" "ankitov-$VERSION"
  rm -rf "$TARBALL_STAGE"
  note "built $TAR"
}

# ---------------------------------------------------------------------------
# Windows: .zip (backend.exe + start-ankitov.bat)
# ---------------------------------------------------------------------------
assemble_windows() {
  STAGE="$OUT/ankitov-$VERSION-windows-$ARCH"
  rm -rf "$STAGE"
  mkdir -p "$STAGE"
  cp "$BACKEND" "$STAGE/backend.exe"
  cp "$PKG_DIR/launch/start-ankitov.bat" "$STAGE/start-ankitov.bat"
  mkdir -p "$STAGE/config"
  cp "$REPO_ROOT/backend/config/production.yaml" "$STAGE/config/production.yaml"
  copy_seed_packs "$STAGE"
  cat > "$STAGE/README.txt" <<EOF
AnkiTov $VERSION (Windows)

1. Double-click start-ankitov.bat
2. A console window opens and the dashboard opens in your browser
   (http://localhost:5150)
3. Keep the console window open while using AnkiTov; close it to stop.

Data lives in %LOCALAPPDATA%\AnkiTov (database + generated secret).
Windows may show a SmartScreen warning for unsigned apps: click
"More info" -> "Run anyway".
EOF
  ZIP="$OUT/ankitov-$VERSION-windows-$ARCH.zip"
  if command -v powershell.exe >/dev/null 2>&1; then
    powershell.exe -NoProfile -Command "Compress-Archive -Path '$STAGE/*' -DestinationPath '$ZIP' -Force" >/dev/null
  elif command -v zip >/dev/null 2>&1; then
    (cd "$OUT" && zip -qr "$(basename "$ZIP")" "$(basename "$STAGE")")
  else
    warn "neither powershell.exe nor zip found; leaving staged dir at $STAGE"
    return 0
  fi
  rm -rf "$STAGE"
  note "built $ZIP"
}

case "$OS" in
  macos)   assemble_macos ;;
  linux)   assemble_linux ;;
  windows) assemble_windows ;;
  *) usage ;;
esac
