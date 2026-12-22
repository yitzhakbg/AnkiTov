# Copyright 2026 AnkiTov project owners
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Seat-side sync with the student's account on the school's sync server (T-327).

A full-tier seat gets three env vars from the backend (never a drill seat):

    ANKITOV_SYNC_ENDPOINT   loopback sync server URL (e.g. http://127.0.0.1:27701/)
    ANKITOV_SYNC_USERNAME   the student's sync username (s<id>) — logging only
    ANKITOV_SYNC_HKEY       the session key; the seat never sees the password

Two moments:

- **open** — the seat's run script calls ``python3 seat_sync.py open <col>``
  BEFORE Anki starts and before the pack import. On a full-sync conflict the
  SERVER wins (download): the student may have practiced on their phone.
- **close** — the session driver's ``POST /sync`` (session end, idle, or a
  teacher's trigger) syncs the open collection. On a conflict the SEAT wins
  (upload): this session is the newest work, e.g. after a pack import changed
  the schema.

Never a dialog: the kiosk cannot answer "upload or download?". Pure ``anki``
(no ``aqt``) so the run script can use it before the GUI exists; ``anki`` is
imported lazily so the policy is testable without it. Nothing here prints the
hkey.
"""

import json
import os
import sys
import time

ENV_ENDPOINT = "ANKITOV_SYNC_ENDPOINT"
ENV_USERNAME = "ANKITOV_SYNC_USERNAME"
ENV_HKEY = "ANKITOV_SYNC_HKEY"

# anki.sync_pb2.SyncCollectionResponse.ChangesRequired (stable proto values).
NO_CHANGES = 0
NORMAL_SYNC = 1
FULL_SYNC = 2
FULL_DOWNLOAD = 3  # local collection has no cards; upload not an option
FULL_UPLOAD = 4  # remote collection has no cards; download not an option

IO_TIMEOUT_SECS = 30
MEDIA_WAIT_SECS = 30


def config_from_env(environ=None):
    """The seat's sync account, or None when the seat has none (drill seat,
    or the school has not turned sync on)."""
    env = os.environ if environ is None else environ
    cfg = {
        "endpoint": (env.get(ENV_ENDPOINT) or "").strip(),
        "username": (env.get(ENV_USERNAME) or "").strip(),
        "hkey": (env.get(ENV_HKEY) or "").strip(),
    }
    return cfg if all(cfg.values()) else None


def _last_sync(col):
    """The collection's last-sync stamp (`col.ls`), or None if unreadable."""
    try:
        return col.db.scalar("select ls from col")
    except Exception:  # noqa: BLE001 — a label hint only, never fatal
        return None


def full_sync_direction(required, hint):
    """True = upload, False = download, None = no full sync needed.

    ``hint`` is ``"open"`` (server wins) or ``"close"`` (seat wins)."""
    if required == FULL_UPLOAD:
        return True
    if required == FULL_DOWNLOAD:
        return False
    if required == FULL_SYNC:
        return hint == "close"
    return None


def _wait_media(col, auth):
    """Media rides the same account (msync). Returns ok | timeout | error."""
    try:
        col.sync_media(auth)
        deadline = time.monotonic() + MEDIA_WAIT_SECS
        while time.monotonic() < deadline:
            if not col.media_sync_status().active:
                return "ok"
            time.sleep(0.25)
        return "timeout"
    except Exception as e:  # noqa: BLE001 — media must never fail the sync
        return "error: %s" % str(e)[:200]


def sync_collection(col, cfg, hint, before_full=None, after_full=None):
    """Sync ``col`` with the account in ``cfg``; resolve a full sync by policy.

    ``before_full`` / ``after_full`` let the in-Anki caller run aqt's own
    close/reopen hooks around a full upload/download; the defaults do the
    plain-collection equivalent. Returns a JSON-able dict, never raises."""
    try:
        from anki.sync_pb2 import SyncAuth

        auth = SyncAuth(
            hkey=cfg["hkey"], endpoint=cfg["endpoint"], io_timeout_secs=IO_TIMEOUT_SECS
        )
        last_sync = _last_sync(col)
        out = col.sync_collection(auth, False)
        if out.new_endpoint:
            auth.endpoint = out.new_endpoint
        if out.server_message:
            print("[seat-sync] server says: %s" % out.server_message[:200], file=sys.stderr)
        required = int(out.required)
        upload = full_sync_direction(required, hint)
        # A completed normal sync comes back as NO_CHANGES, so `required`
        # alone cannot tell "exchanged changes" from "nothing to do": the
        # collection's last-sync stamp (`col.ls`) moves only when a sync ran.
        moved = last_sync is not None and _last_sync(col) not in (None, last_sync)
        action = "normal" if required == NORMAL_SYNC or moved else "none"
        if upload is not None:
            (before_full or (lambda: None))()
            col.close_for_full_sync()
            try:
                col.full_upload_or_download(
                    auth=auth, server_usn=out.server_media_usn, upload=upload
                )
            finally:
                if after_full is not None:
                    after_full()
                else:
                    col.reopen(after_full_sync=True)
            action = "upload" if upload else "download"
        media = _wait_media(col, auth)
        return {"ok": True, "action": action, "required": required, "media": media}
    except Exception as e:  # noqa: BLE001 — report, never crash the seat
        return {"ok": False, "action": "none", "error": str(e)[:300]}


def main(argv):
    """``seat_sync.py open <collection.anki2>`` — the run script's open-sync.
    Always exits 0: a seat must start even when sync cannot."""
    if len(argv) != 3 or argv[1] != "open":
        print("usage: seat_sync.py open <collection.anki2>", file=sys.stderr)
        return 2
    cfg = config_from_env()
    if cfg is None:
        print("[seat-sync] no sync account for this seat; skipped", file=sys.stderr)
        return 0
    from anki.collection import Collection

    col = Collection(argv[2])
    try:
        result = sync_collection(col, cfg, "open")
    finally:
        try:
            col.close()
        except Exception:  # noqa: BLE001
            pass
    result["user"] = cfg["username"]
    print("[seat-sync] open: %s" % json.dumps(result), file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
