#!/usr/bin/env bash
# build-anki-sync-server.sh — build the upstream Anki sync server, unmodified,
# as a static musl binary for the .deb/.rpm (T-327).
#
# Usage: packaging/build-anki-sync-server.sh <out-dir> [tag]
#   tag defaults to ANKI_SYNC_TAG (below): the upstream release matching the
#   seat Anki (hetzner rootfs: aqt-26.9.2 → tag 26.09.2). Bump both together.
#
# Builds inside rust:<ver>-alpine (native musl → static, runs on any glibc
# distro: Debian 12, Ubuntu 24.04, Fedora). Needs docker. The image arch is the
# host arch: x86_64 runner → x86_64 binary, arm runner/Apple Silicon → aarch64.
# Writes <out-dir>/anki-sync-server and <out-dir>/anki-sync-server.SOURCE
# (repo, tag, commit — the AGPL source offer shipped in the package).
#
# License: Anki is AGPL-3.0-or-later; packaging/LICENSES/anki-sync-server.txt.
set -euo pipefail

OUT="${1:?usage: build-anki-sync-server.sh <out-dir> [tag]}"
ANKI_SYNC_TAG="${2:-${ANKI_SYNC_TAG:-26.09.2}}"
RUST_IMAGE="${ANKI_SYNC_RUST_IMAGE:-rust:1.97.1-alpine}"   # upstream rust-toolchain.toml pin
REPO=https://github.com/ankitects/anki.git

command -v docker >/dev/null 2>&1 || { echo "build-anki-sync-server: docker not on PATH" >&2; exit 2; }
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

commit="$(git ls-remote "$REPO" "refs/tags/$ANKI_SYNC_TAG^{}" "refs/tags/$ANKI_SYNC_TAG" | awk 'NR==1{print $1}')"
[ -n "$commit" ] || { echo "build-anki-sync-server: tag $ANKI_SYNC_TAG not found upstream" >&2; exit 1; }

docker run --rm -v "$OUT:/out" "$RUST_IMAGE" sh -euc "
  apk add -q --no-cache musl-dev protobuf protobuf-dev git perl make >/dev/null
  cargo install --locked --git '$REPO' --tag '$ANKI_SYNC_TAG' anki-sync-server --root /tmp/inst
  install -m 0755 /tmp/inst/bin/anki-sync-server /out/anki-sync-server
"

printf 'anki-sync-server (upstream, unmodified)\nrepo: %s\ntag: %s\ncommit: %s\nlicense: AGPL-3.0-or-later\n' \
    "$REPO" "$ANKI_SYNC_TAG" "$commit" > "$OUT/anki-sync-server.SOURCE"
echo "build-anki-sync-server: built $OUT/anki-sync-server ($ANKI_SYNC_TAG @ ${commit:0:12})"
