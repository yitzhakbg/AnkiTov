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

"""Input-activity heartbeat for durable seats (durable seat flow, 2026-12-09).

Behaviour (specs/design/2026-12-09-durable-seat-flow.md §3.2, task E5): a
seat must stay alive while the student is *interacting* with it, not merely
while the stream page happens to be open. `SeatManager` extends a seat's
idle deadline whenever `GET /api/v1/seats/heartbeat?port=<port>` arrives
with the seat's own stream token; something inside the seat has to send it.

Why an in-process event filter, not the spec's xdotool sketch
-------------------------------------------------------------
The spec's mechanism A samples `xdotool getmouselocation` from the s6
service tree. That cannot observe a Wayland-native client, and Wayland-native
Anki is how seats actually run in production (`SELKIES_WAYLAND` defaults to
true in `stream/seat-rootfs/start-seat.sh`; `stream/selkies-anki/README.md`
§5 spells out that xdotool/wmctrl/xwininfo do not apply there). Mechanism B
in the spec ("an equivalent in-seat activity source") is therefore used:
this module installs a Qt event filter that counts the input events the
student generates *in Anki* — mouse move/press/release, key press/release,
wheel — and a QTimer asks the sampler every `HEARTBEAT_INTERVAL_MS` how many
arrived since the previous tick. Only a non-zero delta is reported, so an
untouched tab sends nothing and the seat still ages out on schedule.

Authentication is the per-seat stream token the sandbox was started with
(`ANKITOV_SEAT_TOKEN`, exported by `SeatManager`) presented in the same
`X-Seat-Token` header the stream proxy accepts. The watcher learns nothing
about the student: it sends a port and a token.

Inertness is the contract: outside a seat neither `ANKITOV_SEAT_TOKEN` nor
`ANKITOV_SEAT_PORT` is set, so `setup_activity_heartbeat()` installs nothing
at all. Inside a seat every failure is swallowed and logged — a heartbeat
must never be able to disturb the student's session.
"""

import os
import threading
import urllib.request
from typing import Dict, FrozenSet, Optional, Tuple

try:  # Present in every Anki build; absent under plain-python unit tests.
    from aqt.qt import QEvent, QObject, QTimer
except Exception:  # noqa: BLE001 — degraded mode: pure helpers stay importable
    QEvent = None  # type: ignore[assignment]
    QObject = None  # type: ignore[assignment]
    QTimer = None  # type: ignore[assignment]


# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

#: How often the sampler is drained. Matches the spec's 30 s cadence and is
#: well under the seat's 900 s idle budget, so a few missed ticks are safe.
HEARTBEAT_INTERVAL_MS = 30_000

#: Socket timeout for one heartbeat (seconds). The send runs on a daemon
#: thread, so a slow backend can never stall Anki's UI.
HTTP_TIMEOUT = 5

DEFAULT_BACKEND_URL = "http://localhost:5150"
HEARTBEAT_PATH = "/api/v1/seats/heartbeat"
SEAT_TOKEN_HEADER = "X-Seat-Token"

#: Qt event types that mean "the student did something". Excludes
#: NonClientAreaMouseMove, which fires on window-manager churn the student
#: did not produce.
_ACTIVITY_EVENT_NAMES = (
    "MouseMove",
    "MouseButtonPress",
    "MouseButtonRelease",
    "KeyPress",
    "KeyRelease",
    "Wheel",
)

#: Qt 6 numbering, used only when QEvent is unavailable (unit tests).
_FALLBACK_EVENT_TYPE_IDS = frozenset({2, 3, 5, 6, 7, 31})

#: Strong references to the installed Qt objects — a QTimer with no live
#: reference is garbage collected and silently stops ticking.
_state: Dict[str, object] = {"timer": None, "guard": None, "port": None}


# ---------------------------------------------------------------------------
# Pure helpers (tested without Qt)
# ---------------------------------------------------------------------------

class ActivitySampler:
    """Counts input events between samples. Thread-safe.

    `bump()` is called from the Qt event filter (UI thread); `take()` from
    the QTimer tick (also UI thread) — but the lock keeps it correct if a
    future caller samples from another thread.
    """

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._total = 0
        self._pending = 0

    def bump(self, n: int = 1) -> None:
        """Record ``n`` input events."""
        with self._lock:
            self._total += n
            self._pending += n

    def take(self) -> int:
        """Return how many events arrived since the previous call (and reset)."""
        with self._lock:
            n = self._pending
            self._pending = 0
            return n

    @property
    def total(self) -> int:
        """Total events seen since construction (never reset)."""
        with self._lock:
            return self._total


def resolve_seat(
    env: Optional[Dict[str, str]] = None,
) -> Optional[Tuple[str, int, str]]:
    """Return ``(backend_url, port, token)`` for this seat, or None.

    None means "not inside a seat, or the seat env is unusable" — the caller
    installs nothing. Never raises: this runs during add-on import.
    """
    source = os.environ if env is None else env
    token = (source.get("ANKITOV_SEAT_TOKEN") or "").strip()
    raw_port = (source.get("ANKITOV_SEAT_PORT") or "").strip()
    if not token or not raw_port:
        return None
    try:
        port = int(raw_port)
    except (TypeError, ValueError):
        return None
    if not 0 < port < 65536:
        return None
    backend = (source.get("ANKITOV_BACKEND_URL") or "").strip()
    return (backend or DEFAULT_BACKEND_URL).rstrip("/"), port, token


def heartbeat_url(backend_url: str, port: int) -> str:
    """Absolute URL of the seat heartbeat endpoint for ``port``."""
    base = (backend_url or DEFAULT_BACKEND_URL).rstrip("/")
    return f"{base}{HEARTBEAT_PATH}?port={int(port)}"


def heartbeat_request(
    backend_url: str, port: int, token: str
) -> Tuple[str, Dict[str, str]]:
    """Return ``(url, headers)`` for one heartbeat — pure, no I/O."""
    return heartbeat_url(backend_url, port), {SEAT_TOKEN_HEADER: token}


def activity_event_type_ids() -> FrozenSet[int]:
    """Integer ids of the Qt event types counted as student activity."""
    ids = set()
    types = getattr(QEvent, "Type", None) if QEvent is not None else None
    if types is not None:
        for name in _ACTIVITY_EVENT_NAMES:
            member = getattr(types, name, None)
            if member is None:
                continue
            raw = getattr(member, "value", member)
            if isinstance(raw, int):
                ids.add(raw)
    return frozenset(ids) if ids else _FALLBACK_EVENT_TYPE_IDS


def event_type_id(event: object) -> Optional[int]:
    """Best-effort integer type of a Qt event object, or None."""
    try:
        qtype = event.type()
    except Exception:  # noqa: BLE001 — not a Qt event
        return None
    raw = getattr(qtype, "value", qtype)
    if isinstance(raw, int):
        return raw
    try:
        return int(raw)
    except (TypeError, ValueError):
        return None


def send_heartbeat(backend_url: str, port: int, token: str) -> bool:
    """Send one heartbeat once. Blocking — call off the UI thread.

    Returns True on a 2xx, False otherwise. Never raises: the seat's session
    must survive a backend hiccup, a spent token, or a stopped seat.
    """
    url, headers = heartbeat_request(backend_url, port, token)
    try:
        req = urllib.request.Request(url, headers=headers, method="GET")
        with urllib.request.urlopen(req, timeout=HTTP_TIMEOUT) as resp:
            status = getattr(resp, "status", 0) or resp.getcode() or 0
            if 200 <= int(status) < 300:
                return True
            print(
                f"[ankitov-heartbeat] backend answered {status} for port {port}"
            )
            return False
    except Exception as e:  # noqa: BLE001 — best-effort by design
        print(f"[ankitov-heartbeat] heartbeat failed (non-fatal): {e}")
        return False


# ---------------------------------------------------------------------------
# Qt wiring
# ---------------------------------------------------------------------------

def _qapp():
    """The running QApplication, or None before the app exists."""
    try:
        from aqt.qt import QApplication

        return QApplication.instance()
    except Exception:  # noqa: BLE001
        return None


def _make_filter(sampler: ActivitySampler):
    """Build the Qt event filter bound to ``sampler``.

    Defined inside a function so this module imports without Qt (unit tests),
    and so the QObject subclass always sees a real base class at creation.
    """
    type_ids = activity_event_type_ids()

    class _ActivityFilter(QObject):  # type: ignore[misc, valid-type]
        """Counts input events; never consumes them (always returns False)."""

        def eventFilter(self, _obj, event):  # noqa: N802 — Qt override name
            try:
                if event_type_id(event) in type_ids:
                    sampler.bump()
            except Exception:  # noqa: BLE001 — never disturb input handling
                pass
            return False

    return _ActivityFilter()


def _install(resolved: Tuple[str, int, str], interval_ms: int) -> bool:
    """Install filter + timer once. Returns True when installed."""
    if _state["timer"] is not None:
        return True
    if QObject is None or QTimer is None:
        print("[ankitov-heartbeat] Qt unavailable — heartbeat not installed")
        return False
    app = _qapp()
    if app is None:
        return False

    backend_url, port, token = resolved
    sampler = ActivitySampler()
    guard = _make_filter(sampler)
    app.installEventFilter(guard)

    timer = QTimer()
    timer.setInterval(interval_ms)

    def _on_tick() -> None:
        # Only an interval in which the student actually touched the seat
        # refreshes the deadline; idleness must still age the seat out.
        if sampler.take() <= 0:
            return
        threading.Thread(
            target=send_heartbeat,
            args=(backend_url, port, token),
            name="ankitov-heartbeat",
            daemon=True,
        ).start()

    timer.timeout.connect(_on_tick)
    timer.start()

    _state.update({"timer": timer, "guard": guard, "port": port})
    print(
        f"[ankitov-heartbeat] installed — reporting input activity on port "
        f"{port} every {interval_ms} ms (backend {backend_url})"
    )
    return True


def setup_activity_heartbeat(
    env: Optional[Dict[str, str]] = None,
    interval_ms: int = HEARTBEAT_INTERVAL_MS,
) -> bool:
    """Install the activity heartbeat when this process is a seat.

    Returns True when installed (or already installed), False when inert.
    If the add-on loads before the QApplication exists, installation is
    retried on the next profile open.
    """
    resolved = resolve_seat(env)
    if resolved is None:
        return False

    if _install(resolved, interval_ms):
        return True

    # QApplication not up yet (add-on import can precede the main window).
    # Retry on profile open; the guard inside _install makes it a no-op if a
    # later hook fires after a successful install.
    try:
        from aqt import gui_hooks

        gui_hooks.profile_did_open.append(
            lambda: _install(resolved, interval_ms)
        )
    except Exception as e:  # noqa: BLE001
        print(f"[ankitov-heartbeat] could not defer install (non-fatal): {e}")
    return False
