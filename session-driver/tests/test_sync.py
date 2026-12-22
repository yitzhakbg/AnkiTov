"""T-327 — seat-side sync (seat_sync.py).

The policy tests are pure. The integration test drives a REAL
`anki-sync-server` with the real `anki` library (the same rslib sync client
the seat's Anki uses); it is skipped unless both are available:

    ANKI_SYNC_SERVER_BIN=~/.cargo/bin/anki-sync-server \
      /tmp/t327-venv/bin/python -m pytest addons/ankitov_session_driver/tests/test_sync.py

`seat_sync.py` is loaded by path, not through the package, because the
package __init__ needs a running Anki (aqt).
"""

import importlib.util
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from types import SimpleNamespace

import pytest

HERE = Path(__file__).resolve().parent.parent
_spec = importlib.util.spec_from_file_location("seat_sync", HERE / "seat_sync.py")
seat_sync = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(seat_sync)


# ── policy ──────────────────────────────────────────────────────────────────

@pytest.mark.parametrize(
    "required,hint,expected",
    [
        (seat_sync.NO_CHANGES, "open", None),
        (seat_sync.NORMAL_SYNC, "close", None),
        (seat_sync.FULL_UPLOAD, "open", True),
        (seat_sync.FULL_UPLOAD, "close", True),
        (seat_sync.FULL_DOWNLOAD, "open", False),
        (seat_sync.FULL_DOWNLOAD, "close", False),
        (seat_sync.FULL_SYNC, "open", False),   # server wins at open
        (seat_sync.FULL_SYNC, "close", True),   # seat wins at session end
    ],
)
def test_full_sync_resolution_policy(required, hint, expected):
    assert seat_sync.full_sync_direction(required, hint) is expected


def test_noop_without_env():
    assert seat_sync.config_from_env({}) is None
    partial = {seat_sync.ENV_ENDPOINT: "http://127.0.0.1:1/", seat_sync.ENV_USERNAME: "s1"}
    assert seat_sync.config_from_env(partial) is None, "no hkey → no sync"
    full = dict(partial, **{seat_sync.ENV_HKEY: "k"})
    assert seat_sync.config_from_env(full)["hkey"] == "k"


def test_sync_failure_is_reported_not_raised():
    class Boom:
        def sync_collection(self, *a, **k):
            raise RuntimeError("network down")

    pytest.importorskip("anki")
    cfg = {"endpoint": "http://127.0.0.1:1/", "username": "s1", "hkey": "k"}
    out = seat_sync.sync_collection(Boom(), cfg, "close")
    assert out["ok"] is False and "network down" in out["error"]


def test_cli_without_account_is_a_noop(tmp_path):
    env = {k: v for k, v in os.environ.items() if not k.startswith("ANKITOV_SYNC_")}
    col = tmp_path / "collection.anki2"
    r = subprocess.run(
        [sys.executable, str(HERE / "seat_sync.py"), "open", str(col)],
        env=env, capture_output=True, text=True, timeout=60,
    )
    assert r.returncode == 0
    assert "skipped" in r.stderr
    assert not col.exists(), "no account → the collection is not even opened"


def test_run_script_open_sync_keeps_pythonpath(tmp_path):
    """The seat python finds `anki` only via PYTHONPATH (/opt/anki/app_packages).
    `-I`/`-E` drop it: every live open-sync died with ModuleNotFoundError
    (hetzner 2026-12-22). Pin the flags the run script uses and prove they keep
    PYTHONPATH while not putting the add-on dir first on sys.path."""
    import re
    import shlex

    run = (HERE.parent.parent / "stream/selkies-anki/svc/anki/run").read_text()
    assert re.search(r"^export PYTHONPATH=.*/opt/anki/app_packages", run, re.M)
    line = next(l for l in run.splitlines() if "seat_sync.py" in l and "python3" in l)
    argv = shlex.split(line.replace("\\", ""))
    flags = argv[1 : argv.index(next(a for a in argv if a.endswith("seat_sync.py")))]
    for bad in ("-I", "-E"):
        assert bad not in flags, f"{bad} drops PYTHONPATH: {line.strip()}"

    pp = tmp_path / "pp"
    pp.mkdir()
    (pp / "t327_pp_probe.py").write_text("OK = 1\n")
    script_dir = tmp_path / "addon"
    script_dir.mkdir()
    (script_dir / "t327_pp_probe.py").write_text("raise SystemExit('add-on dir shadowed PYTHONPATH')\n")
    probe = script_dir / "probe.py"
    probe.write_text("import t327_pp_probe, sys; assert t327_pp_probe.OK == 1; print('ok')\n")
    r = subprocess.run(
        [sys.executable, *flags, str(probe)],
        env={**os.environ, "PYTHONPATH": str(pp)}, capture_output=True, text=True, timeout=60,
    )
    assert r.returncode == 0 and r.stdout.strip() == "ok", r.stderr


# ── integration: real server + real client ──────────────────────────────────

SERVER = os.environ.get("ANKI_SYNC_SERVER_BIN", "")


def _free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.fixture
def server(tmp_path):
    pytest.importorskip("anki")
    if not SERVER or not Path(SERVER).exists():
        pytest.skip("set ANKI_SYNC_SERVER_BIN to a real anki-sync-server")
    import hashlib

    port = _free_port()
    user, pw = "s7", "t327-test-pass"
    env = dict(os.environ, SYNC_USER1=f"{user}:{pw}", SYNC_BASE=str(tmp_path / "base"),
               SYNC_HOST="127.0.0.1", SYNC_PORT=str(port))
    env.pop("PASSWORDS_HASHED", None)
    proc = subprocess.Popen([SERVER], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.time() + 15
    while time.time() < deadline:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.5).close()
            break
        except OSError:
            time.sleep(0.2)
    # Plaintext mode: hkey = sha1("user:password") (upstream derive_hkey).
    hkey = hashlib.sha1(f"{user}:{pw}".encode()).hexdigest()
    yield {"endpoint": f"http://127.0.0.1:{port}/", "username": user, "hkey": hkey}
    proc.terminate()
    proc.wait(timeout=10)


def _col(path):
    from anki.collection import Collection

    return Collection(str(path))


def _add(col, front):
    note = col.new_note(col.models.by_name("Basic"))
    note["Front"], note["Back"] = front, "x"
    col.add_note(note, col.decks.id("Default"))


def _fronts(col):
    return sorted(col.get_note(n)["Front"] for n in col.find_notes(""))


def test_open_and_close_round_trip_with_conflicts(server, tmp_path):
    seat = _col(tmp_path / "seat.anki2")
    _add(seat, "seat-1")
    r = seat_sync.sync_collection(seat, server, "close")
    assert r["ok"] and r["action"] == "upload", r  # remote empty → upload

    phone = _col(tmp_path / "phone.anki2")
    r = seat_sync.sync_collection(phone, server, "open")
    assert r["ok"] and r["action"] == "download", r  # local empty → download
    assert _fronts(phone) == ["seat-1"]

    # Normal two-way sync: a review-ish change on the phone reaches the seat.
    _add(phone, "phone-1")
    assert seat_sync.sync_collection(phone, server, "close")["ok"]
    r = seat_sync.sync_collection(seat, server, "open")
    assert r["ok"] and r["action"] == "normal", r  # changes came down
    assert _fronts(seat) == ["phone-1", "seat-1"]
    # Nothing new on either side: an honest "none".
    r = seat_sync.sync_collection(seat, server, "close")
    assert r["ok"] and r["action"] == "none", r

    # Schema change on the seat (a pack import adding a field) → FULL_SYNC.
    # At session end the SEAT wins.
    m = seat.models.by_name("Basic")
    seat.models.add_field(m, seat.models.new_field("Extra"))
    seat.models.update_dict(m)
    _add(seat, "seat-2")
    # Collection `mod` is in ms, and the sync handshake reports "no changes"
    # when both sides' mod is equal (checked before the schema). Two edits
    # back to back often land in the same ms, so keep them apart.
    time.sleep(0.05)
    _add(phone, "phone-lost")  # unsynced phone work that the seat overrides
    r = seat_sync.sync_collection(seat, server, "close")
    assert r["ok"] and r["action"] == "upload", r

    # The phone now has a conflicting schema-older copy: at OPEN the SERVER
    # wins (download), so the phone shows exactly the seat's session.
    r = seat_sync.sync_collection(phone, server, "open")
    assert r["ok"] and r["action"] == "download", r
    assert _fronts(phone) == ["phone-1", "seat-1", "seat-2"]
    seat.close()
    phone.close()


def test_cli_open_sync_downloads_before_first_launch(server, tmp_path):
    src = _col(tmp_path / "src.anki2")
    _add(src, "from-server")
    assert seat_sync.sync_collection(src, server, "close")["ok"]
    src.close()

    col = tmp_path / "User 1" / "collection.anki2"
    col.parent.mkdir()
    env = dict(os.environ, ANKITOV_SYNC_ENDPOINT=server["endpoint"],
               ANKITOV_SYNC_USERNAME=server["username"], ANKITOV_SYNC_HKEY=server["hkey"])
    r = subprocess.run([sys.executable, str(HERE / "seat_sync.py"), "open", str(col)],
                       env=env, capture_output=True, text=True, timeout=120)
    assert r.returncode == 0, r.stderr
    assert server["hkey"] not in r.stderr + r.stdout, "hkey never printed"
    line = [l for l in r.stderr.splitlines() if l.startswith("[seat-sync] open:")][0]
    assert json.loads(line.split(":", 1)[1])["action"] == "download"
    c = _col(col)
    assert _fronts(c) == ["from-server"]
    c.close()


# ── session driver route: POST /sync ────────────────────────────────────────

def _post_sync(server_mod):
    srv = SimpleNamespace(session_manager=None)
    raw = b"POST /sync HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}"
    resp = server_mod.WebServer._handle(srv, raw).decode()
    head, body = resp.split("\r\n\r\n", 1)
    return head.split("\r\n", 1)[0], json.loads(body)


def test_sync_route_returns_result(monkeypatch):
    """`POST /sync` on the session driver: no account → a clean refusal;
    with an account → the seat_sync result for the OPEN collection with the
    `close` hint (seat wins), passed through as JSON."""
    pytest.importorskip("aqt")
    server_mod = pytest.importorskip("ankitov_session_driver.server")
    import aqt

    from ankitov_session_driver import seat_sync as pkg_seat_sync

    for k in (seat_sync.ENV_ENDPOINT, seat_sync.ENV_USERNAME, seat_sync.ENV_HKEY):
        monkeypatch.delenv(k, raising=False)
    status, body = _post_sync(server_mod)
    assert "200" in status
    assert body == {"ok": False, "action": "none", "error": "no sync account"}

    monkeypatch.setenv(seat_sync.ENV_ENDPOINT, "http://127.0.0.1:27701/")
    monkeypatch.setenv(seat_sync.ENV_USERNAME, "s7")
    monkeypatch.setenv(seat_sync.ENV_HKEY, "k" * 40)
    monkeypatch.setattr(aqt, "mw", None, raising=False)
    status, body = _post_sync(server_mod)
    assert body["error"] == "no collection open"

    col = object()
    monkeypatch.setattr(aqt, "mw", SimpleNamespace(col=col), raising=False)
    seen = {}

    def fake_sync(c, cfg, hint, before_full=None, after_full=None):
        seen.update(col=c, hint=hint, user=cfg["username"],
                    hooks=callable(before_full) and callable(after_full))
        return {"ok": True, "action": "upload", "required": 2, "media": "ok"}

    monkeypatch.setattr(pkg_seat_sync, "sync_collection", fake_sync)
    status, body = _post_sync(server_mod)
    assert "200" in status
    assert body == {"ok": True, "action": "upload", "required": 2, "media": "ok"}
    assert seen == {"col": col, "hint": "close", "user": "s7", "hooks": True}
