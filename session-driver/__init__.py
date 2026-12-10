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
#
# This add-on runs inside Anki's Python interpreter (Anki is AGPL-3.0).
# It is deliberately licensed Apache-2.0 (AGPL-compatible) and talks to
# Anki only through public add-on hooks — Anki core files are never patched.

"""
AnkiTov Session Driver Addon.

Bridges server-side IMP capsules to Anki's reviewer inside the Selkies
container. Listens on 127.0.0.1:18765 for session commands from the
Loco.rs backend.

Configuration (environment variables):
    ANKITOV_CAPSULE_PORT     (default: 18765)  — HTTP listener port
    ANKITOV_BACKEND_URL      (required)         — backend origin; the addon posts per-card
                                                telemetry to /api/v1/telemetry/card-answer and
                                                session signals to /api/v1/telemetry/session-complete
                                                (T-180: the old /session/complete path never existed)

Startup: the HTTP server starts automatically when Anki loads this addon.
It runs on Qt's event loop via QTimer — no threads, no blocking.
"""

import os
from aqt import gui_hooks

from .server import start_server
from .session import SessionManager
from .cleanup import cleanup_on_collection_close, cleanup_stale_sessions

# Global session manager — initialized once per Anki process
session_manager = SessionManager()

# Start the HTTP session listener (socket + QTimer pattern)
port = int(os.environ.get("ANKITOV_CAPSULE_PORT", "18765"))
backend_url = os.environ.get(
    "ANKITOV_BACKEND_URL", "http://localhost:5150"
)
start_server(port, session_manager, backend_url)

# Register hooks
gui_hooks.reviewer_did_answer_card.append(session_manager.on_card_answered)
gui_hooks.reviewer_will_end.append(session_manager.on_reviewer_end)
gui_hooks.profile_will_close.append(cleanup_on_collection_close)


def _cleanup_stale_on_open() -> None:
    """Self-heal artifacts from an unclean shutdown (e.g. Anki killed before
    profile_will_close could run): remove stale session tags and the leftover
    `AnkiTov Capsule` filtered deck. No-op when the collection is clean."""
    from aqt import mw

    if mw.col is None:
        return
    try:
        stale = cleanup_stale_sessions(mw.col)
        if stale:
            print(
                f"[ankitov-session-driver] Open cleanup: "
                f"removed {len(stale)} stale session(s)"
            )
    except Exception as e:
        print(f"[ankitov-session-driver] Open cleanup failed (non-fatal): {e}")


gui_hooks.profile_did_open.append(_cleanup_stale_on_open)

# Seat kiosk (owner directive 2026-11-23): land the student directly in
# practice, lock the UI to the reviewer, level-gated. Inert outside seats
# (no ANKITOV_SEAT_STUDENT env) and while a capsule session owns the UI.
from .kiosk import setup_kiosk

setup_kiosk(session_manager)

# Input-activity heartbeat (durable seat flow, 2026-12-09, E5): keeps a seat
# alive while the student is actually interacting with Anki. Inert outside a
# seat — it needs ANKITOV_SEAT_TOKEN + ANKITOV_SEAT_PORT, both exported by
# SeatManager into the sandbox.
from .activity import setup_activity_heartbeat

setup_activity_heartbeat()

print(
    f"[ankitov-session-driver] Initialized — listening on 127.0.0.1:{port}"
)
print(f"[ankitov-session-driver] Backend URL: {backend_url}")