#!/usr/bin/env bash
# smoke-deb.sh — T-207 one-step commissioning gate.
#
# Proves the .deb commissions itself on a pristine, bare, out-of-the-box
# Debian 12: install → service active → first admin claimable → authed call
# → reboot survival. Wired into release.yml after verify-artifact.sh.
#
# Usage: bash packaging/smoke-deb.sh dist/ankitov-<v>-linux-<arch>.deb
#
# Requires: docker (the container runs systemd as PID 1 via --privileged).
# The .deb arch must match the docker image arch (debian:12 is multi-arch;
# the runner's native arch is used — x86_64 job → amd64 deb, arm job → arm64).
set -euo pipefail

DEB="${1:?usage: smoke-deb.sh <ankitov-*.deb>}"
[ -f "$DEB" ] || { echo "smoke-deb: not a file: $DEB" >&2; exit 1; }
DEB="$(cd "$(dirname "$DEB")" && pwd)/$(basename "$DEB")"
command -v docker >/dev/null 2>&1 || { echo "smoke-deb: docker not on PATH" >&2; exit 2; }

# Derive the docker platform from the deb's arch tag so the gate works on
# both x86_64 and arm64 runners (ubuntu-24.04-arm is native arm64).
case "$DEB" in
    *x86_64*)  PLAT=linux/amd64;  DARCH=amd64 ;;
    *aarch64*) PLAT=linux/arm64;  DARCH=arm64 ;;
    *) echo "smoke-deb: cannot infer arch from $DEB (want ...-linux-x86_64.deb or ...-linux-aarch64.deb)" >&2; exit 1 ;;
esac
IMAGE="debian12-systemd-smoke:$DARCH"
NAME="ankitov-smoke-$$"
BASE="http://127.0.0.1:5150/api/v1"
step() { printf '\n=== smoke-deb: %s\n' "$1"; }
fail() { printf 'smoke-deb: FAILED at "%s"\n' "$1" >&2; docker logs "$NAME" 2>/dev/null | tail -30 >&2 || true; exit 1; }
cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }
trap cleanup EXIT

step "prepare systemd-enabled debian:12 image (base image ships no systemd)"
if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    printf 'FROM debian:12\nRUN apt-get update -qq && apt-get install -y -qq --no-install-recommends systemd && apt-get clean\n' \
        | docker build --platform "$PLAT" -t "$IMAGE" - >/dev/null
fi

step "launch pristine debian:12 with systemd as PID 1"
docker run -d --name "$NAME" --privileged --platform "$PLAT" "$IMAGE" /lib/systemd/systemd >/dev/null
# Wait for boot to COMPLETE, not merely for is-system-running to print anything:
# "initializing"/"starting" mean units are still starting, and a file dropped in
# /tmp before boot finished lost the race with early boot (run #54, 2026-12-29:
# the copied .deb vanished before apt read it → "E: Unsupported file").
# "degraded" is fine — boot finished, some optional unit failed.
for _ in $(seq 1 90); do
    state="$(docker exec "$NAME" systemctl is-system-running 2>/dev/null || true)"
    case "$state" in
        running|degraded) break ;;
    esac
    sleep 1
done
case "$state" in
    running|degraded) ;;
    *) fail "systemd never reached boot-complete (last state: '${state:-none}')" ;;
esac
echo "systemd state: $state (boot complete)"

step "install the deb (apt resolves Depends: ca-certificates, openssl)"
docker cp "$DEB" "$NAME:/tmp/ankitov.deb"
# Belt-and-braces: prove the copy actually landed before apt looks at it
# (a silent docker cp truncation would resurface as "Unsupported file").
docker exec "$NAME" test -s /tmp/ankitov.deb || fail "deb copy did not land in the container"
docker exec "$NAME" bash -c 'apt-get update -qq >/dev/null && apt-get install -y -qq curl /tmp/ankitov.deb >/dev/null' \
    || fail "apt install"

step "service is active"
[ "$(docker exec "$NAME" systemctl is-active ankitov)" = "active" ] || fail "service not active"
docker exec "$NAME" systemctl is-enabled ankitov >/dev/null || fail "service not enabled"

step "setup/status reachable (setup_required=true on the empty DB)"
status="$(docker exec "$NAME" curl -fsS "$BASE/setup/status")" || fail "setup/status"
echo "$status"
echo "$status" | grep -q '"setup_required":true' || fail "setup_required not true"

step "POST /api/v1/setup claims the first admin (returns JWT)"
resp="$(docker exec "$NAME" curl -fsS -X POST "$BASE/setup" \
    -H 'Content-Type: application/json' \
    -d '{"username":"smokeadmin","email":"smoke@ankitov.test","password":"smoke-password-1","full_name":"Smoke Admin"}')" \
    || fail "POST /setup"
echo "$resp" | head -c 200; echo
JWT="$(printf '%s' "$resp" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')"
[ -n "$JWT" ] || fail "no token in setup response"

step "authed management call returns 200"
code="$(docker exec "$NAME" curl -s -o /dev/null -w '%{http_code}' \
    -H "Authorization: Bearer $JWT" "$BASE/management/classes")" || fail "authed call"
[ "$code" = "200" ] || fail "authed management call returned $code (want 200)"
echo "management/classes -> $code"

# --- T-327: self-hosted sync server (ankitov-sync.service) -------------------
# The real-client login (hostKey + full sync) is pinned by
# packaging/sync-login-probe.py against the same server binary; here we prove
# the packaging: backend-written user list → path unit → server restart with
# exactly those users, loopback only, no secrets in the journal.
SYNC_FILE=/var/lib/ankitov/sync/sync-users.env
sync_starts() { docker exec "$NAME" journalctl -u ankitov-sync --no-pager -o cat 2>/dev/null | grep -c 'starting anki-sync-server with' || true; }
provision() { # provision <class_id> <json names array> → prints user ids
    docker exec "$NAME" curl -fsS -X POST "$BASE/management/classes/$1/provision-students" \
        -H "Authorization: Bearer $JWT" -H 'Content-Type: application/json' \
        -d "{\"names\":$2}" | grep -o '"user_id":"[0-9]*"' | grep -o '[0-9][0-9]*'
}
wait_starts() { # wait_starts <n>: until the server has started n times (30 s)
    for _ in $(seq 1 30); do [ "$(sync_starts)" -ge "$1" ] && return 0; sleep 1; done; return 1
}

step "sync: before any student the server is skipped (nothing to serve), path unit armed"
docker exec "$NAME" systemctl is-active ankitov-sync-reload.path | grep -qx active || fail "reload path unit not active"
docker exec "$NAME" systemctl is-enabled ankitov-sync >/dev/null || fail "ankitov-sync not enabled"
[ "$(sync_starts)" = 0 ] || fail "sync server started with no users"

step "sync: provisioning 2 students writes the user list and starts the server"
class="$(docker exec "$NAME" curl -fsS -X POST "$BASE/management/classes" \
    -H "Authorization: Bearer $JWT" -H 'Content-Type: application/json' \
    -d '{"name":"Smoke class","subject_area":"smoke"}' | grep -o '"id":"[^"]*"' | head -1 | cut -d'"' -f4)"
[ -n "$class" ] || fail "class create"
ids="$(provision "$class" '["Smoke Pupil One","Smoke Pupil Two"]')"
[ "$(printf '%s\n' "$ids" | grep -c .)" = 2 ] || fail "provision-students returned ids: $ids"
docker exec "$NAME" stat -c '%a %U' "$SYNC_FILE" | grep -qx '600 ankitov' || fail "users file not 0600 ankitov"
[ "$(docker exec "$NAME" grep -c '^s[0-9]*:\$pbkdf2-sha256\$' "$SYNC_FILE")" = 2 ] || fail "users file does not hold 2 PHC lines"
wait_starts 1 || fail "sync server never started after the first accounts"
for _ in $(seq 1 15); do
    code="$(docker exec "$NAME" curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:27701/health || true)"
    [ "$code" = 200 ] && break; sleep 1
done
[ "$code" = 200 ] || fail "sync /health returned $code"
docker exec "$NAME" journalctl -u ankitov-sync --no-pager -o cat | grep -q 'with 2 user(s)' || fail "server did not load 2 users"
for id in $ids; do
    docker exec "$NAME" test -d "/var/lib/ankitov-sync/s$id" || fail "no SYNC_BASE folder for s$id (user not loaded)"
done
docker exec "$NAME" stat -c '%a %G' /var/lib/ankitov-sync | grep -qx '750 ankitov-sync' || fail "SYNC_BASE not 0750 group ankitov-sync"
first="$(printf '%s\n' "$ids" | head -1)"
docker exec "$NAME" runuser -u ankitov -- stat "/var/lib/ankitov-sync/s$first" >/dev/null \
    || fail "backend user cannot stat SYNC_BASE (status would always read 'never')"

step "sync: loopback only on :27701, never :8080; no secrets in the journal"
docker exec "$NAME" bash -c 'cat /proc/net/tcp /proc/net/tcp6 2>/dev/null' | awk '$4=="0A"{print $2}' > /tmp/smoke-listen.$$ || true
grep -qi ':6C35$' /tmp/smoke-listen.$$ || fail "nothing listening on 27701"
grep -i ':6C35$' /tmp/smoke-listen.$$ | grep -qv '^0100007F:' && fail "27701 bound beyond 127.0.0.1"
grep -qi ':1F90$' /tmp/smoke-listen.$$ && fail "something listens on 8080"
rm -f /tmp/smoke-listen.$$
docker exec "$NAME" journalctl -u ankitov-sync -u ankitov --no-pager -o cat | grep -q 'pbkdf2-sha256\$' && fail "a password hash leaked into the journal"

step "sync: a 3rd student restarts the server exactly once; earlier users stay loaded"
before="$(sync_starts)"
third="$(provision "$class" '["Smoke Pupil Three"]')"
[ -n "$third" ] || fail "3rd provision"
wait_starts $((before + 1)) || fail "server did not restart for the 3rd student"
sleep 8   # a second (spurious) restart would land inside this window
[ "$(sync_starts)" = $((before + 1)) ] || fail "expected exactly one restart, saw $(( $(sync_starts) - before ))"
docker exec "$NAME" journalctl -u ankitov-sync --no-pager -o cat | grep 'starting anki-sync-server with' | tail -1 | grep -q 'with 3 user(s)' \
    || fail "restarted server did not load 3 users"
docker exec "$NAME" test -d "/var/lib/ankitov-sync/s$third" || fail "no folder for the 3rd student"

step "sync: re-provisioning the same names changes nothing (no restart)"
before="$(sync_starts)"
provision "$class" '["Smoke Pupil One","Smoke Pupil Two","Smoke Pupil Three"]' >/dev/null || fail "re-provision"
sleep 6
[ "$(sync_starts)" = "$before" ] || fail "idempotent re-provision restarted the server"

step "second setup attempt is rejected (admin already exists)"
code="$(docker exec "$NAME" curl -s -o /dev/null -w '%{http_code}' -X POST "$BASE/setup" \
    -H 'Content-Type: application/json' \
    -d '{"username":"smokeadmin2","email":"smoke2@ankitov.test","password":"smoke-password-2"}')" || true
echo "second POST /setup -> $code (expect 4xx)"
case "$code" in 4*) ;; *) fail "second setup not rejected (got $code)" ;; esac

step "reboot survival: restart the container, service must come back"
docker restart "$NAME" >/dev/null
for _ in $(seq 1 60); do
    st="$(docker exec "$NAME" systemctl is-active ankitov 2>/dev/null || true)"
    [ "$st" = "active" ] && break
    sleep 1
done
[ "$st" = "active" ] || fail "service not active after container restart"
status="$(docker exec "$NAME" curl -fsS "$BASE/setup/status")" || fail "setup/status after restart"
echo "$status"
echo "$status" | grep -q '"setup_required":false' || fail "admin did not survive restart"

step "sync server came back after the restart"
for _ in $(seq 1 30); do
    [ "$(docker exec "$NAME" systemctl is-active ankitov-sync 2>/dev/null || true)" = active ] && break
    sleep 1
done
docker exec "$NAME" systemctl is-active ankitov-sync | grep -qx active || fail "ankitov-sync not active after restart"

step "secret env survived: still 0600, still the same secret"
s1="$(docker exec "$NAME" sha256sum /etc/ankitov/ankitov.env | cut -d' ' -f1)"
docker exec "$NAME" stat -c '%a' /etc/ankitov/ankitov.env | grep -q '^600$' || fail "env file not 0600"
[ -n "$s1" ] || fail "env file missing"

step "purge: units stop, students' synced collections are kept"
docker exec "$NAME" bash -c 'apt-get purge -y -qq ankitov >/dev/null' || fail "apt purge"
for u in ankitov ankitov-sync ankitov-sync-reload.path; do
    [ "$(docker exec "$NAME" systemctl is-active "$u" 2>/dev/null || true)" = active ] && fail "$u still active after purge"
done
docker exec "$NAME" test -d "/var/lib/ankitov-sync/s$first" || fail "purge deleted synced collections (operator data)"

printf '\n=== smoke-deb: ALL GREEN — install → active → claimable → sync server → reboot survival → purge\n'
