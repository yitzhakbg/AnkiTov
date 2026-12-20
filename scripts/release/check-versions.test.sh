#!/usr/bin/env bash
# check-versions.test.sh — T-258 self-test for scripts/release/check-versions.sh.
#
# Satisfies the card gate "fails when any one number is bumped alone": builds a
# throwaway tree from the real version-bearing files, proves the clean tree
# passes, then bumps exactly one source at a time and proves the gate fails.
#
# Run: bash scripts/release/check-versions.test.sh
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
GATE="$HERE/check-versions.sh"

# The self-test follows the repo VERSION so it does not rot on every bump.
CUR="$(tr -d '[:space:]' < "$REPO/VERSION")"
NEXT="$(awk -F. '{printf "%s.%s.%d", $1, $2, $3 + 1}' <<<"$CUR")"

FILES=(
  VERSION
  Cargo.toml
  backend/Cargo.toml
  ankitov-budget-gate/Cargo.toml
  crates/cardforge-core/Cargo.toml
  crates/cardforge-qa/Cargo.toml
  crates/cardforge-cli/Cargo.toml
  scripts/oss-templates/Cargo.toml
  addons/ankitov_session_driver/manifest.json
  packaging/flatpak/flathub/org.ankitov.AnkiTov.metainfo.xml
  packaging/flatpak/org.ankitov.AnkiTov.appdata.xml
  packaging/macos/Info.plist
  packaging/assemble.sh
  CHANGELOG.md
)

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

PRISTINE="$TMP/pristine"
mkdir -p "$PRISTINE"
for f in "${FILES[@]}"; do
  if [ ! -f "$REPO/$f" ]; then
    note_pass "fixture $f absent (exported/mirror tree) — its cases are skipped"
    continue
  fi
  mkdir -p "$PRISTINE/$(dirname "$f")"
  cp "$REPO/$f" "$PRISTINE/$f"
done

pass=0
fail=0
note_pass() { printf '  \u2714 %s\n' "$*"; pass=$((pass + 1)); }
note_fail() { printf '  \u2718 %s\n' "$*"; fail=$((fail + 1)); }

# fresh <name> → echoes a clean copy of the pristine tree
fresh() {
  local d="$TMP/$1"
  cp -R "$PRISTINE" "$d"
  printf '%s' "$d"
}

# have <repo-file> — in an exported (public-mirror) tree, private-only
# fixtures are absent; gate cases that depend on them are skipped, not failed.
have() {
  if [ ! -f "$REPO/$1" ]; then
    note_pass "$1 absent (exported/mirror tree) — case skipped"
    return 1
  fi
  return 0
}

# expect_exit <case> <tree> <wanted-exit> [<grep-needle>]
expect_exit() {
  local case_name="$1" tree="$2" want="$3" needle="${4:-}"
  local out rc
  out="$(bash "$GATE" --root "$tree" 2>&1)"
  rc=$?
  if [ "$rc" -ne "$want" ]; then
    note_fail "$case_name: exit $rc, wanted $want"
    printf '%s\n' "$out" | sed 's/^/      /'
    return
  fi
  if [ -n "$needle" ] && ! printf '%s' "$out" | grep -Fq -- "$needle"; then
    note_fail "$case_name: exit $want but output lacks '$needle'"
    printf '%s\n' "$out" | sed 's/^/      /'
    return
  fi
  note_pass "$case_name"
}

# Replace a literal in a file; fails loudly if the anchor is absent.
swap() {
  local file="$1" from="$2" to="$3"
  if ! grep -Fq -- "$from" "$file"; then
    note_fail "fixture: anchor '$from' not found in $file"
    return 1
  fi
  python3 - "$file" "$from" "$to" <<'PY'
import sys
path, old, new = sys.argv[1], sys.argv[2], sys.argv[3]
with open(path) as fh:
    body = fh.read()
with open(path, "w") as fh:
    fh.write(body.replace(old, new, 1))
PY
}

# Replace EVERY occurrence (placeholder files carry several @VERSION@ slots).
swap_all() {
  local file="$1" from="$2" to="$3"
  if ! grep -Fq -- "$from" "$file"; then
    note_fail "fixture: anchor '$from' not found in $file"
    return 1
  fi
  python3 - "$file" "$from" "$to" <<'PY'
import sys
path, old, new = sys.argv[1], sys.argv[2], sys.argv[3]
with open(path) as fh:
    body = fh.read()
with open(path, "w") as fh:
    fh.write(body.replace(old, new))
PY
}

printf 'check-versions.test: fixtures from %s\n\n' "$REPO"

# ── Baseline ────────────────────────────────────────────────────────────────
expect_exit "clean tree passes" "$(fresh clean)" 0 "sources agree on"

# ── Each source bumped alone must fail ──────────────────────────────────────
t="$(fresh version-alone)";      printf '%s\n' "$NEXT" > "$t/VERSION"
expect_exit "VERSION alone bumped" "$t" 1 "expected $NEXT"

t="$(fresh workspace-alone)";    swap "$t/Cargo.toml" "version = \"$CUR\"" "version = \"$NEXT\""
expect_exit "root [workspace.package] alone bumped" "$t" 1 "[workspace.package] version: found $NEXT"

t="$(fresh backend-explicit)";   swap "$t/backend/Cargo.toml" 'version.workspace = true' "version = \"$NEXT\""
expect_exit "backend explicit version bumped" "$t" 1 "states explicit version '$NEXT'"

t="$(fresh backend-drops-inherit)"; swap "$t/backend/Cargo.toml" 'version.workspace = true' "version = \"$CUR\""
expect_exit "backend stops inheriting (equal but not derived)" "$t" 1 "use version.workspace = true"

t="$(fresh oss-template)"
have scripts/oss-templates/Cargo.toml && {
  swap "$t/scripts/oss-templates/Cargo.toml" "version = \"$CUR\"" 'version = "0.1.0"'
  expect_exit "oss-template alone bumped" "$t" 1 "oss-templates/Cargo.toml [workspace.package] version: found 0.1.0"
}

t="$(fresh addon-manifest)"
have addons/ankitov_session_driver/manifest.json && {
  swap "$t/addons/ankitov_session_driver/manifest.json" '"version": "'"$CUR"'"' '"version": "1.0.0"'
  expect_exit "add-on manifest alone bumped" "$t" 1 "manifest.json version: found 1.0.0"
}

t="$(fresh metainfo)";           swap "$t/packaging/flatpak/flathub/org.ankitov.AnkiTov.metainfo.xml" "<release version=\"$CUR\"" '<release version="9.9.9"'
expect_exit "flathub metainfo newest release bumped" "$t" 1 "newest <release version>: found 9.9.9"

t="$(fresh changelog)";          swap "$t/CHANGELOG.md" "## [$CUR]" '## [9.9.9]'
expect_exit "CHANGELOG newest heading bumped" "$t" 1 "CHANGELOG newest released heading: found 9.9.9"

# ── Unclassified new member forces a decision ───────────────────────────────
t="$(fresh new-member)"
swap "$t/Cargo.toml" '"backend",' '"backend",
    "newcrate",' >/dev/null
mkdir -p "$t/newcrate"
cat > "$t/newcrate/Cargo.toml" <<'TOML'
[package]
name = "newcrate"
version = "0.1.0"
edition = "2021"
TOML
expect_exit "unlisted new workspace member fails" "$t" 1 "explicit version '0.1.0'"

# ── Derived sources must stay derived ───────────────────────────────────────
t="$(fresh plist-hardcoded)";    swap_all "$t/packaging/macos/Info.plist" '@VERSION@' "$CUR"
expect_exit "Info.plist hardcoding the number fails" "$t" 1 "Info.plist: placeholder @VERSION@ gone"

t="$(fresh appdata-hardcoded)"
have packaging/flatpak/org.ankitov.AnkiTov.appdata.xml && {
  swap_all "$t/packaging/flatpak/org.ankitov.AnkiTov.appdata.xml" '@VERSION@' "$CUR"
  expect_exit "appdata.xml hardcoding the number fails" "$t" 1 "appdata.xml: placeholder @VERSION@ gone"
}

# ── Partial hardcoding is still a failure ──────────────────────────────────
t="$(fresh plist-partial)";      swap "$t/packaging/macos/Info.plist" '<string>@VERSION@</string>' "<string>$CUR</string>"
expect_exit "Info.plist with one slot hardcoded fails" "$t" 1 "contains the literal version '$CUR'"

# ── Carve-out must not false-fail ──────────────────────────────────────────
t="$(fresh allowlisted-bumped)"
have ankitov-budget-gate/Cargo.toml && {
  swap "$t/ankitov-budget-gate/Cargo.toml" 'version = "0.1.0"' 'version = "0.1.7"'
  expect_exit "allowlisted tooling crate may move independently" "$t" 0 "allowlisted tooling crate"
}

# ── Malformed VERSION is a config error, not a mismatch ────────────────────
t="$(fresh bad-version)";        printf 'v%s\n' "$CUR" > "$t/VERSION"
expect_exit "malformed VERSION exits 2" "$t" 2 "not MAJOR.MINOR.PATCH"

printf '\n'
if [ "$fail" -ne 0 ]; then
  printf '\u2718 %d failed, %d passed\n' "$fail" "$pass"
  exit 1
fi
printf '\u2714 %d checks passed\n' "$pass"
