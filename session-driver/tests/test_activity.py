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

"""Tests for activity.py — the durable-seat input-activity heartbeat (E5).

Deliberately ANKI-FREE: the module is loaded straight from its path so these
run under a plain ``pytest`` (no Anki install, no Qt, no QApplication). That
is the same degraded mode the module itself degrades into, which is what
makes "inert outside a seat" testable.

Run it like this (pytest's default import mode would import the parent
package's ``__init__.py``, which needs Anki):

    cd addons/ankitov_session_driver/tests
    uv run --with pytest --python 3.12 python -m pytest test_activity.py \
        --import-mode=importlib --rootdir .
"""

import importlib.util
import pathlib
import socket

import pytest


_MODULE_PATH = (
    pathlib.Path(__file__).resolve().parents[1] / "activity.py"
)


def _load_activity():
    spec = importlib.util.spec_from_file_location(
        "ankitov_activity_under_test", _MODULE_PATH
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.fixture
def activity():
    return _load_activity()


# ---------------------------------------------------------------------------
# resolve_seat — the inertness contract
# ---------------------------------------------------------------------------

class TestResolveSeat:
    def test_empty_env_is_not_a_seat(self, activity):
        assert activity.resolve_seat({}) is None

    def test_token_alone_is_not_a_seat(self, activity):
        assert activity.resolve_seat({"ANKITOV_SEAT_TOKEN": "tok"}) is None

    def test_port_alone_is_not_a_seat(self, activity):
        assert activity.resolve_seat({"ANKITOV_SEAT_PORT": "8100"}) is None

    @pytest.mark.parametrize("bad_port", ["", "  ", "eighty", "0", "-1", "70000"])
    def test_unusable_port_is_not_a_seat(self, activity, bad_port):
        env = {"ANKITOV_SEAT_TOKEN": "tok", "ANKITOV_SEAT_PORT": bad_port}
        assert activity.resolve_seat(env) is None

    def test_seat_env_resolves(self, activity):
        env = {
            "ANKITOV_SEAT_TOKEN": "  tok-123  ",
            "ANKITOV_SEAT_PORT": "8100",
            "ANKITOV_BACKEND_URL": "http://backend.example:5150/",
        }
        assert activity.resolve_seat(env) == (
            "http://backend.example:5150",
            8100,
            "tok-123",
        )

    def test_backend_url_defaults(self, activity):
        env = {"ANKITOV_SEAT_TOKEN": "tok", "ANKITOV_SEAT_PORT": "8100"}
        backend, port, token = activity.resolve_seat(env)
        assert backend == activity.DEFAULT_BACKEND_URL
        assert (port, token) == (8100, "tok")


# ---------------------------------------------------------------------------
# Request shape — what the backend's forward_auth sibling validates
# ---------------------------------------------------------------------------

class TestRequestShape:
    def test_url_carries_port_once(self, activity):
        url = activity.heartbeat_url("http://b:5150/", 8100)
        assert url == "http://b:5150/api/v1/seats/heartbeat?port=8100"

    def test_url_defaults_backend_when_empty(self, activity):
        assert activity.heartbeat_url("", 8106).startswith(
            activity.DEFAULT_BACKEND_URL
        )

    def test_request_sets_seat_token_header(self, activity):
        url, headers = activity.heartbeat_request("http://b:5150", 8100, "tok")
        assert url.endswith("/api/v1/seats/heartbeat?port=8100")
        assert headers == {"X-Seat-Token": "tok"}


# ---------------------------------------------------------------------------
# Sampler — only real input in the interval counts
# ---------------------------------------------------------------------------

class TestSampler:
    def test_take_is_zero_without_activity(self, activity):
        sampler = activity.ActivitySampler()
        assert sampler.take() == 0
        assert sampler.take() == 0

    def test_take_returns_and_clears_the_delta(self, activity):
        sampler = activity.ActivitySampler()
        sampler.bump()
        sampler.bump(4)
        assert sampler.take() == 5
        assert sampler.take() == 0

    def test_total_is_cumulative(self, activity):
        sampler = activity.ActivitySampler()
        sampler.bump(3)
        assert sampler.take() == 3
        sampler.bump(2)
        assert sampler.take() == 2
        assert sampler.total == 5


# ---------------------------------------------------------------------------
# Event types and the send path
# ---------------------------------------------------------------------------

class TestEventTypes:
    def test_core_input_types_are_counted(self, activity):
        ids = activity.activity_event_type_ids()
        # Qt 6: press=2, release=3, move=5, key press=6, key release=7, wheel=31
        for expected in (2, 3, 5, 6, 7, 31):
            assert expected in ids

    def test_double_click_and_non_client_moves_are_not_counted(self, activity):
        ids = activity.activity_event_type_ids()
        assert 4 not in ids  # MouseButtonDblClick — already covered by press
        assert 177 not in ids  # NonClientAreaMouseMove — window manager churn

    def test_event_type_id_reads_qt_style_enums(self, activity):
        class _E:
            def type(self):
                class _T:
                    value = 6

                return _T()

        assert activity.event_type_id(_E()) == 6

    def test_event_type_id_is_none_for_non_events(self, activity):
        assert activity.event_type_id(object()) is None


class TestSendHeartbeat:
    def test_failure_is_swallowed_not_raised(self, activity):
        # A port that is bound and immediately released refuses connections.
        probe = socket.socket()
        probe.bind(("127.0.0.1", 0))
        dead_port = probe.getsockname()[1]
        probe.close()

        assert (
            activity.send_heartbeat(f"http://127.0.0.1:{dead_port}", 8100, "tok")
            is False
        )


class TestSetupInertness:
    def test_setup_outside_a_seat_installs_nothing(self, activity):
        assert activity.setup_activity_heartbeat(env={}) is False
        assert activity._state["timer"] is None

    def test_install_without_qt_is_a_no_op(self, activity):
        assert (
            activity._install(("http://b:5150", 8100, "tok"), 30_000) is False
        )
        assert activity._state["timer"] is None
