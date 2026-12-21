#!/usr/bin/env python3
"""Log in to an Anki sync server the way a real client does (T-327).

Uses the upstream `anki` Python package (same rslib sync client as Anki
desktop, AnkiDroid and AnkiMobile), so a PASS here means real clients can log
in and sync.

Usage (needs `pip install anki==<server version>` in the interpreter):

    sync-login-probe.py ENDPOINT USERNAME [--expect-hkey HKEY] [--upload]

The password is read from the env var T327_PASSWORD (never argv, so it does
not show in `ps`). Exit 0 = login OK (and hkey matches, and the optional
upload + re-sync round-trip worked); 1 = failure; 2 = usage error.

Checks:
  1. `sync_login` with the right password returns an hkey (== --expect-hkey).
  2. A wrong password is rejected.
  3. --upload: a fresh collection with one note full-uploads, then a second
     empty collection full-downloads it and sees the same note.
"""

import argparse
import os
import sys
import tempfile


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("endpoint", help="e.g. http://127.0.0.1:27701/ or https://sync.ankitov.com/")
    ap.add_argument("username")
    ap.add_argument("--expect-hkey")
    ap.add_argument("--upload", action="store_true")
    args = ap.parse_args()
    password = os.environ.get("T327_PASSWORD")
    if not password:
        print("usage: set T327_PASSWORD", file=sys.stderr)
        return 2

    from anki.collection import Collection
    from anki.sync_pb2 import SyncCollectionResponse

    endpoint = args.endpoint if args.endpoint.endswith("/") else args.endpoint + "/"
    with tempfile.TemporaryDirectory() as tmp:
        col = Collection(os.path.join(tmp, "a.anki2"))
        try:
            auth = col.sync_login(args.username, password, endpoint)
        except Exception as e:  # noqa: BLE001 — report any client error
            print(f"FAIL login: {e}")
            return 1
        print(f"PASS login (hkey {auth.hkey[:8]}…)")
        if args.expect_hkey and auth.hkey != args.expect_hkey:
            print("FAIL hkey differs from the backend's derive_hkey")
            return 1
        if args.expect_hkey:
            print("PASS hkey == backend derive_hkey")

        try:
            col.sync_login(args.username, password + "x", endpoint)
            print("FAIL wrong password was accepted")
            return 1
        except Exception:  # noqa: BLE001
            print("PASS wrong password rejected")

        if args.upload:
            note = col.new_note(col.models.by_name("Basic"))
            note["Front"] = "t327-probe"
            note["Back"] = "שלום"
            col.add_note(note, col.decks.id("Default"))
            out = col.sync_collection(auth, False)
            if out.required in (
                SyncCollectionResponse.FULL_UPLOAD,
                SyncCollectionResponse.FULL_SYNC,
            ):
                col.full_upload_or_download(
                    auth=auth, server_usn=out.server_media_usn, upload=True
                )
            print(f"PASS upload (required={out.required})")
            col.close()

            col2 = Collection(os.path.join(tmp, "b.anki2"))
            out2 = col2.sync_collection(auth, False)
            col2.full_upload_or_download(
                auth=auth, server_usn=out2.server_media_usn, upload=False
            )
            col2.close()
            col2 = Collection(os.path.join(tmp, "b.anki2"))
            found = col2.find_notes('"Front:t327-probe"')
            col2.close()
            if len(found) != 1:
                print(f"FAIL download: expected 1 probe note, got {len(found)}")
                return 1
            print("PASS download round-trip (same note on a second client)")
        else:
            col.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
