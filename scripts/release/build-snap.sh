#!/usr/bin/env bash
# build-snap.sh — pack (and optionally publish) the AnkiTov SERVER snap.
# T-349 companion to packaging/snap/snapcraft.yaml: same staging the snapcraft
# test record (multipass Ubuntu 24.04, 2026-12-29) validated.
#
# Runs in CI (release.yml build-snap-amd64 / build-snap-arm64) for EVERY v* tag
# and workflow_dispatch rehearsal; `--upload` releases the fresh revision to
# the `edge` channel via snapcraft (SNAPCRAFT_STORE_CREDENTIALS must be set,
# or the upload step is skipped with a warning — never fail a release).
#
# Payload contract (mirrors the Docker image build, packaging/assemble.sh):
#   payload/opt/ankitov/{ankitov-launch,backend,config/,content/,LICENSES/}
#     ← extracted from ankitov-<v>-linux-<arch>.tar.gz (--strip-components=1)
#   payload/bin/ankitov-server-run      ← packaging/snap/ankitov-server-run
#   meta/gui/icon.png                   ← packaging/snap/meta/gui/icon.png
#
# Usage:
#   scripts/release/build-snap.sh --arch amd64 [--version 0.7.3] \
#     [--payload <tarball|dir>] [--out dist] [--upload] [--release edge] \
#     [--keep-stage]
#
#   --arch          amd64 | arm64          (default: x86_64→amd64, aarch64→arm64)
#   --version       snap version; default: the repo's VERSION file
#   --payload       release tarball OR a pre-extracted root dir; default: the
#                   newest ankitov-*linux-<arch>*.tar.gz in --out
#   --out           where the .snap lands (default: dist/)
#   --upload        snapcraft upload --release=<channel>; requires
#                   SNAPCRAFT_STORE_CREDENTIALS in the environment
#   --release       channel for --upload (default: edge); --release=edge
#                   (equals-joined) and "--release edge" both accepted
#   --keep-stage    leave the staging dir on failure (default: kept on failure
#                   for debugging, removed after a successful pack)
#
#   --docker        force pack + upload inside the canonical snapcraft Docker
#                   image (used by CI: snapcraft's LXD provider is flaky on
#                   GH runners; Linux hosts normally pack natively)
#
# Local cross-arch on macOS: snapcraft runs inside the canonical snapcraft
# Docker image (SNAPCRAFT_IMAGE overrides, --platform mapped from --arch;
# amd64-on-Apple-Silicon goes through Rosetta). On Linux it calls snapcraft
# directly (LXD provider assumed set up: `sudo lxd init --auto` + lxd group).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SNAP_DIR="$REPO_ROOT/packaging/snap"

ARCH="" VERSION="" PAYLOAD="" OUT="$REPO_ROOT/dist" UPLOAD=0 CHANNEL=edge
KEEP_STAGE=0
USE_DOCKER=0

note() { echo "build-snap: $*"; }
warn() { echo "build-snap: WARNING: $*" >&2; }
die()  { echo "build-snap: ERROR: $*" >&2; exit 1; }

# Normalize equals-joined args (--flag=value → --flag value) before the case
# parser: release.yml passes upload_args as "--upload --release=edge" — one
# equals-joined token per flag — and the bare case below only knew the
# space-separated form (run 52698763355 died on "--release=edge").
ARGS=()
for _arg in "$@"; do
  case "$_arg" in --*=*) ARGS+=("${_arg%%=*}" "${_arg#*=}") ;; *) ARGS+=("$_arg") ;; esac
done
set -- "${ARGS[@]}"

while [ $# -gt 0 ]; do
  case "$1" in
    --arch)      ARCH="${2:?}"; shift 2 ;;
    --version)   VERSION="${2:?}"; shift 2 ;;
    --payload)   PAYLOAD="${2:?}"; shift 2 ;;
    --out)       OUT="${2:?}"; shift 2 ;;
    --upload)    UPLOAD=1; shift ;;
    --release)   CHANNEL="${2:?}"; shift 2 ;;
    --keep-stage) KEEP_STAGE=1; shift ;;
    --docker)     USE_DOCKER=1; shift ;;
    *) die "unknown argument: $1 (see header for usage)" ;;
  esac
done

# Release-channel guard: catch a bad channel here instead of inside the
# snapcraft upload (tracks like "1.0/stable" stay legal).
case "$CHANNEL" in
  edge|beta|candidate|stable|*/edge|*/beta|*/candidate|*/stable) ;;
  *) die "bad release channel: '$CHANNEL' (edge | beta | candidate | stable)" ;;
esac

# --- arch normalize: tarball/assemble vocabulary → snap architecture ----------
case "${ARCH:-$(uname -m)}" in
  x86_64|amd64)        ARCH=amd64;  TARBALL_ARCH=x86_64  ;;
  aarch64|arm64)       ARCH=arm64;  TARBALL_ARCH=aarch64 ;;
  *) die "unsupported arch: ${ARCH:-$(uname -m)} (amd64 | arm64)" ;;
esac

[ -d "$SNAP_DIR" ] || die "$SNAP_DIR missing — run from the AnkiTov checkout"
[ -f "$SNAP_DIR/snapcraft.yaml" ] || die "snapcraft.yaml missing"
[ -f "$SNAP_DIR/ankitov-server-run" ] || die "ankitov-server-run wrapper missing"
[ -f "$SNAP_DIR/meta/gui/icon.png" ] || die "meta/gui/icon.png missing"

# Canonicalize OUT to an absolute path: pack_linux runs snapcraft from inside
# the staging dir, so a relative --out would land the .snap under the stage.
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

# --- version ------------------------------------------------------------------
if [ -z "$VERSION" ]; then
  [ -f "$REPO_ROOT/VERSION" ] || die "--version not given and no VERSION file found"
  VERSION="$(tr -d '[:space:]' < "$REPO_ROOT/VERSION")"
fi
# snapd-legal versions: alphanumerics plus . + - ~ (the CI rehearsal default
# "0.0.0-dispatch" carries a dash — release.yml workflow_dispatch.inputs.version
# default — so the class must accept it, run 54 lesson).
case "$VERSION" in *[!0-9A-Za-z.+~-]*|'') die "bad version: $VERSION" ;; esac

# --- payload resolution -------------------------------------------------------
mkdir -p "$OUT"
STAGE="$OUT/stage-snap-$ARCH"
rm -rf "$STAGE" 2>/dev/null || sudo -n rm -rf "$STAGE" 2>/dev/null || true
PAYLOAD_DIR="$STAGE/payload"

if [ -z "$PAYLOAD" ]; then
  # Stable alias first (Release assets: AnkiTov-linux-<arch>.tar.gz), then the
  # versioned name the assemble step produces.
  for cand in \
    "$OUT/AnkiTov-linux-$TARBALL_ARCH.tar.gz" \
    "$OUT"/ankitov-*-"linux-$TARBALL_ARCH.tar.gz"; do
    if [ -f "$cand" ]; then PAYLOAD="$cand"; break; fi
  done
  [ -n "$PAYLOAD" ] || die "no release tarball for $TARBALL_ARCH in $OUT — pass --payload <tarball-or-dir>"
fi

if [ -d "$PAYLOAD" ]; then
  # A pre-extracted server root (opt/ankitov already at top level).
  [ -x "$PAYLOAD/ankitov-launch" ] || die "--payload dir $PAYLOAD has no ankitov-launch at top level"
  note "payload: dir $PAYLOAD"
  PAYLOAD_SRC="$PAYLOAD"
else
  note "payload: $PAYLOAD"
  mkdir -p "$PAYLOAD_DIR/opt/ankitov"
  tar -xzf "$PAYLOAD" -C "$PAYLOAD_DIR/opt/ankitov" --strip-components=1
  [ -x "$PAYLOAD_DIR/opt/ankitov/ankitov-launch" ] || die "tarball extract produced no ankitov-launch (wrong tarball?)"
  PAYLOAD_SRC=""
fi

# --- snap root staging --------------------------------------------------------
mkdir -p "$STAGE/meta/gui"
if [ -n "$PAYLOAD_SRC" ]; then
  mkdir -p "$PAYLOAD_DIR/opt"
  cp -a "$PAYLOAD_SRC" "$PAYLOAD_DIR/opt/ankitov"
fi
mkdir -p "$PAYLOAD_DIR/bin"
cp "$SNAP_DIR/ankitov-server-run" "$PAYLOAD_DIR/bin/ankitov-server-run"
chmod +x "$PAYLOAD_DIR/bin/ankitov-server-run"
cp "$SNAP_DIR/meta/gui/icon.png" "$STAGE/meta/gui/icon.png"
cp "$SNAP_DIR/snapcraft.yaml" "$STAGE/snapcraft.yaml"

# snapcraft.yaml keeps a draft literal for local edits; CI/local packs derive
# the authoritative version from the repo VERSION file / the tag.
sed -i.bak "s|^version: .*|version: \"$VERSION\"|" "$STAGE/snapcraft.yaml"
rm -f "$STAGE/snapcraft.yaml.bak"

note "staged: $STAGE (version $VERSION, arch $ARCH)"

# --- pack ---------------------------------------------------------------------
SNAP_FILE="ankitov_${VERSION}_${ARCH}.snap"
rm -f "$OUT/$SNAP_FILE"

pack_linux() {
  (cd "$STAGE" && exec snapcraft pack --output "$OUT/$SNAP_FILE")
}

pack_docker() {
  local image="${SNAPCRAFT_IMAGE:-ghcr.io/canonical/snapcraft:9_core24}"
  local plat
  case "$ARCH" in amd64) plat=linux/amd64 ;; arm64) plat=linux/arm64 ;; esac
  # The image's entrypoint is `pebble enter --args snapcraft`; extra args
  # become the snapcraft command — do NOT repeat the snapcraft keyword.
  # The image convention mounts the snap project at /project, and pack's
  # --output must stay under the project dir (copy to /out afterwards).
  (cd "$STAGE" && exec docker run --rm --platform "$plat" \
    -v "$OUT:/out" -v "$STAGE:/project" \
    "$image" pack --output "/project/$SNAP_FILE") && \
  mv "$STAGE/$SNAP_FILE" "$OUT/$SNAP_FILE"
}

cleanup() {
  [ "$KEEP_STAGE" = 1 ] && return 0
  # snapcraft runs as root inside the container; on a Linux host the bind
  # mount keeps that root ownership, so a plain rm can be denied. Runners
  # have passwordless sudo; everywhere else best-effort.
  rm -rf "$STAGE" 2>/dev/null || sudo -n rm -rf "$STAGE" 2>/dev/null || \
    warn "could not remove $STAGE (root-owned container leftovers)"
  return 0
}
trap cleanup EXIT

if [ "$USE_DOCKER" = 1 ]; then
  # Forced containerized pack (Linux CI: snapcraft's LXD provider is flaky on
  # GH runners; the canonical snapcraft Docker image is deterministic).
  command -v docker >/dev/null 2>&1 || die "--docker: docker not on PATH"
  pack_docker
else
  case "$(uname -s)" in
    Linux)  command -v snapcraft >/dev/null 2>&1 || die "snapcraft not on PATH (Linux: sudo snap install snapcraft --classic)"; pack_linux ;;
    Darwin) command -v docker >/dev/null 2>&1 || die "docker not available for local snap packing (or run this script on a Linux host)"; pack_docker ;;
    *) die "unsupported host: $(uname -s)" ;;
  esac
fi

[ -f "$OUT/$SNAP_FILE" ] || die "pack claimed success but $OUT/$SNAP_FILE is missing"
note "packed $OUT/$SNAP_FILE ($(du -h "$OUT/$SNAP_FILE" | cut -f1))"

# --- optional publish ---------------------------------------------------------
if [ "$UPLOAD" = 1 ]; then
  if [ -z "${SNAPCRAFT_STORE_CREDENTIALS:-}" ]; then
    warn "SNAPCRAFT_STORE_CREDENTIALS is not set — skipping upload (the .snap stays local)"
  else
    note "uploading $SNAP_FILE → channel $CHANNEL"
    if [ "$USE_DOCKER" = 1 ] || [ "$(uname -s)" = "Darwin" ]; then
      (cd "$STAGE" && exec docker run --rm \
        -e SNAPCRAFT_STORE_CREDENTIALS -v "$OUT:/out" -v "$STAGE:/project" \
        "${SNAPCRAFT_IMAGE:-ghcr.io/canonical/snapcraft:9_core24}" \
        upload "/out/$SNAP_FILE" --release="$CHANNEL")
    else
      (cd "$STAGE" && exec snapcraft upload "$OUT/$SNAP_FILE" --release="$CHANNEL")
    fi
    note "released to $CHANNEL — check https://dashboard.snapcraft.io / snapcraft.io/ankitov"
  fi
fi

echo "$OUT/$SNAP_FILE"
