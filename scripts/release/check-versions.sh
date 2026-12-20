#!/usr/bin/env bash
# check-versions.sh — T-258: the repo-root `VERSION` file is the single source
# of truth for the product version. This gate proves every product version
# source agrees with it, and that derived/placeholder sources stay derived.
#
# Fails (exit 1) when any one number is bumped alone. Exit 2 = usage/config
# error (missing file, malformed VERSION).
#
# Run:   bash scripts/release/check-versions.sh [--root <repo-root>]
# Wired: .github/workflows/version-gate.yml (push/PR) and release.yml (tag).
#
# Tooling crates are deliberately NOT on the product line: ankitov-budget-gate,
# crates/cardforge-*, toolchains/* each keep their own 0.1.0 lifecycle. They are
# allowlisted below; a NEW workspace member that is neither allowed nor on the
# product line fails the gate, so adding a crate forces an explicit decision.
set -uo pipefail   # deliberately no -e: collect every mismatch, then report

usage() {
  sed -n '2,14p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
  exit 2
}

ROOT=""
while [ $# -gt 0 ]; do
  case "$1" in
    --root) ROOT="${2:-}"; [ -n "$ROOT" ] || usage; shift 2 ;;
    -h|--help) usage ;;
    *) echo "check-versions: unknown argument '$1'" >&2; usage ;;
  esac
done

if [ -z "$ROOT" ]; then
  ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fi
[ -d "$ROOT" ] || { echo "check-versions: no such directory: $ROOT" >&2; exit 2; }

# Private-only sources (the mirror never exports them). In an exported tree
# their absence is expected and skipped; in the private tree absence is an
# error, so the gate stays strict where the sources actually live.
MIRROR_MODE=0
[ -d "$ROOT/scripts/oss-templates" ] || MIRROR_MODE=1
mirror_absent() {  # mirror_absent <label> — private-only source absent
  if [ "$MIRROR_MODE" = 1 ]; then
    pass "$1: absent in exported (public-mirror) tree — skipped"
  else
    bad "$1: missing"
  fi
}

# Tooling crates that keep an independent version lifecycle (owner decision
# D13 / B-0069 memo, carve-out). Paths are repo-root relative.
ALLOWLIST=(
  "ankitov-budget-gate"
  "crates/cardforge-core"
  "crates/cardforge-qa"
  "crates/cardforge-cli"
  "toolchains/ankitov-harness"
  "toolchains/factory-harness"
)

ok=0
fail=0

pass() { printf '  \u2714 %s\n' "$*"; ok=$((ok + 1)); }
bad()  { printf '  \u2718 %s\n' "$*"; fail=$((fail + 1)); }

# compare <label> <found> <expected>
compare() {
  local label="$1" found="$2" expected="$3"
  if [ -z "$found" ]; then
    bad "$label: missing (expected $expected)"
  elif [ "$found" = "$expected" ]; then
    pass "$label: $found"
  else
    bad "$label: found $found, expected $expected"
  fi
}

# toml_section_value <file> <section-without-brackets> <key>
toml_section_value() {
  local file="$1" want="$2" key="$3"
  [ -f "$file" ] || return 1
  awk -v want="$want" -v key="$key" '
    /^[[:space:]]*\[/ {
      s = $0
      sub(/^[[:space:]]*\[/, "", s)
      sub(/\].*$/, "", s)
      ins = (s == want)
      next
    }
    ins && $0 ~ ("^[[:space:]]*" key "[[:space:]]*=") {
      v = $0
      sub(/^[^=]*=[[:space:]]*/, "", v)
      sub(/[[:space:]]+#.*$/, "", v)
      gsub(/"/, "", v)
      sub(/[[:space:]]+$/, "", v)
      print v
      exit
    }
  ' "$file"
}

# toml_package_has_version_workspace <file> → prints "true" when the package
# table opts into workspace inheritance.
toml_package_inherits() {
  local file="$1"
  awk '
    /^[[:space:]]*\[/ {
      s = $0; sub(/^[[:space:]]*\[/, "", s); sub(/\].*$/, "", s)
      ins = (s == "package"); next
    }
    ins && $0 ~ /^[[:space:]]*version\.workspace[[:space:]]*=[[:space:]]*true/ { print "true"; exit }
  ' "$file"
}

# workspace_members <root Cargo.toml> → one member path per line
workspace_members() {
  awk '
    /^[[:space:]]*members[[:space:]]*=/ { grab = 1 }
    grab {
      # Strip comments BEFORE looking for the closing bracket: a comment nearby
      # can legitimately contain "]" (e.g. members = ["backend"] in prose).
      line = $0
      sub(/#.*/, "", line)
      while (match(line, /"[^"]+"/)) {
        print substr(line, RSTART + 1, RLENGTH - 2)
        line = substr(line, RSTART + RLENGTH)
      }
      if (line ~ /\]/) grab = 0
    }
  ' "$1"
}

# is_allowlisted <member-path>
is_allowlisted() {
  local p="$1" a
  for a in "${ALLOWLIST[@]}"; do
    [ "$a" = "$p" ] && return 0
  done
  return 1
}

printf 'check-versions: root=%s\n' "$ROOT"

# ── 0. VERSION is the source of truth ───────────────────────────────────────
VERSION_FILE="$ROOT/VERSION"
if [ ! -f "$VERSION_FILE" ]; then
  echo "check-versions: missing $VERSION_FILE" >&2
  exit 2
fi
VERSION="$(tr -d '[:space:]' < "$VERSION_FILE")"
if ! printf '%s' "$VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'; then
  echo "check-versions: VERSION is not MAJOR.MINOR.PATCH: '$VERSION'" >&2
  exit 2
fi
printf 'check-versions: VERSION=%s\n\n' "$VERSION"

# ── 1. Root workspace manifest ──────────────────────────────────────────────
ROOT_CARGO="$ROOT/Cargo.toml"
if [ ! -f "$ROOT_CARGO" ]; then
  echo "check-versions: missing $ROOT_CARGO" >&2
  exit 2
fi
compare "Cargo.toml [workspace.package] version" \
  "$(toml_section_value "$ROOT_CARGO" "workspace.package" "version")" "$VERSION"

# ── 2. Every workspace member is classified and correct ─────────────────────
# Product crates either inherit (version.workspace = true) or state VERSION
# explicitly. Allowlisted tooling crates are skipped. Anything else fails.
members="$(workspace_members "$ROOT_CARGO")"
if [ -z "$members" ]; then
  bad "Cargo.toml: no [workspace] members parsed"
fi
while IFS= read -r m; do
  [ -n "$m" ] || continue
  mc="$ROOT/$m/Cargo.toml"
  if [ ! -f "$mc" ]; then
    bad "workspace member '$m': missing $m/Cargo.toml"
    continue
  fi
  if is_allowlisted "$m"; then
    pass "workspace member '$m': allowlisted tooling crate (independent version)"
    continue
  fi
  if [ "$(toml_package_inherits "$mc")" = "true" ]; then
    pass "workspace member '$m': inherits [workspace.package] version"
  else
    # Spec (T-258): product crates use `version.workspace = true` — a literal
    # version is a second copy even when it currently matches. Either inherit,
    # or get an explicit allowlist decision.
    local_v="$(toml_section_value "$mc" "package" "version")"
    if [ -n "$local_v" ]; then
      bad "workspace member '$m': not allowlisted and states explicit version '$local_v' — use version.workspace = true (or add it to ALLOWLIST with a decision)"
    else
      bad "workspace member '$m': no [package] version and no version.workspace inheritance"
    fi
  fi
done <<EOF
$members
EOF

# ── 3. Public-mirror export template ────────────────────────────────────────
OSS_CARGO="$ROOT/scripts/oss-templates/Cargo.toml"
if [ -f "$OSS_CARGO" ]; then
  compare "scripts/oss-templates/Cargo.toml [workspace.package] version" \
    "$(toml_section_value "$OSS_CARGO" "workspace.package" "version")" "$VERSION"
else
  mirror_absent "scripts/oss-templates/Cargo.toml [workspace.package] version"
fi

# ── 4. Anki add-on manifest ─────────────────────────────────────────────────
ADDON_MANIFEST="$ROOT/addons/ankitov_session_driver/manifest.json"
addon_version=""
if [ -f "$ADDON_MANIFEST" ]; then
  if command -v python3 >/dev/null 2>&1; then
    addon_version="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("version",""))' \
      "$ADDON_MANIFEST" 2>/dev/null)"
  fi
  if [ -z "$addon_version" ]; then
    addon_version="$(grep -oE '"version"[[:space:]]*:[[:space:]]*"[^"]+"' "$ADDON_MANIFEST" \
      | head -1 | sed -E 's/.*"([^"]+)"$/\1/')"
  fi
fi
if [ -f "$ADDON_MANIFEST" ]; then
  compare "addons/ankitov_session_driver/manifest.json version" "$addon_version" "$VERSION"
else
  mirror_absent "addons/ankitov_session_driver/manifest.json version"
fi

# ── 5. Flathub metainfo: newest <release> ───────────────────────────────────
METAINFO="$ROOT/packaging/flatpak/flathub/org.ankitov.AnkiTov.metainfo.xml"
metainfo_version="$(grep -oE '<release[[:space:]]+version="[^"]+"' "$METAINFO" 2>/dev/null \
  | head -1 | sed -E 's/.*"([^"]+)"$/\1/')"
compare "flathub metainfo newest <release version>" "$metainfo_version" "$VERSION"

# ── 6. CHANGELOG: newest released heading ───────────────────────────────────
CHANGELOG="$ROOT/CHANGELOG.md"
changelog_version="$(grep -m1 -oE '^## \[[0-9]+\.[0-9]+\.[0-9]+\]' "$CHANGELOG" 2>/dev/null \
  | sed -E 's/^## \[([^]]+)\]$/\1/')"
if [ -f "$CHANGELOG" ]; then
  compare "CHANGELOG newest released heading" "$changelog_version" "$VERSION"
else
  mirror_absent "CHANGELOG newest released heading"
fi

# ── 7. Derived sources must stay derived (placeholders, not literals) ───────
derived_guard() {
  local label="$1" file="$2"
  if [ ! -f "$file" ]; then
    if [ "$MIRROR_MODE" = 1 ]; then
      pass "$label: absent in exported (public-mirror) tree — skipped"
    else
      bad "$label: missing $file"
    fi
    return
  fi
  local rc=0
  if grep -qF '@VERSION@' "$file"; then
    pass "$label: still uses @VERSION@ placeholder"
  else
    bad "$label: placeholder @VERSION@ gone — the number was hardcoded"
    rc=1
  fi
  # Partial hardcoding still counts: no literal copy of VERSION may appear.
  if grep -qF -- "$VERSION" "$file"; then
    bad "$label: contains the literal version '$VERSION' — must stay derived"
    rc=1
  fi
  return $rc
}
derived_guard "packaging/macos/Info.plist" "$ROOT/packaging/macos/Info.plist"
derived_guard "packaging/flatpak/org.ankitov.AnkiTov.appdata.xml" \
  "$ROOT/packaging/flatpak/org.ankitov.AnkiTov.appdata.xml"

# Packaging must take the number from --version, never carry a literal.
ASSEMBLE="$ROOT/packaging/assemble.sh"
if [ ! -f "$ASSEMBLE" ]; then
  bad "packaging/assemble.sh: missing"
elif grep -qE -- '--version' "$ASSEMBLE"; then
  pass "packaging/assemble.sh: takes --version (derived)"
  # Comment lines are prose (they legitimately mention past versions);
  # strip them so only real code lines can trip the literal check.
  if grep -vE "^[[:space:]]*#" "$ASSEMBLE" | grep -qF -- "$VERSION"; then
    bad "packaging/assemble.sh: contains the literal version '$VERSION' — must stay derived"
  fi
else
  bad "packaging/assemble.sh: no --version argument found"
fi

# ── Verdict ─────────────────────────────────────────────────────────────────
printf '\n'
if [ "$fail" -ne 0 ]; then
  printf '\u2718 %d mismatch(es), %d source(s) OK (VERSION %s)\n' "$fail" "$ok" "$VERSION"
  exit 1
fi
printf '\u2714 %d sources agree on %s\n' "$ok" "$VERSION"
exit 0
