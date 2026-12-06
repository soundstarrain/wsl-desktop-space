import asyncio
import contextlib
from dataclasses import replace
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


LINUX_DIR = Path(__file__).resolve().parents[1]
FIXTURE = LINUX_DIR.parent / "crates/wsldesk-core/tests/fixtures/protocol.ndjson"
sys.path.insert(0, str(LINUX_DIR))

import wsldesk_agent as agent
from profiles import CheckItem, DisplayMetrics, PROFILES, SessionContext, get_profile
from profiles.plasma_wayland import INNER_WAYLAND_DISPLAY, OUTER_WAYLAND_SOCKET


DISPLAY = {"physical_width": 2560, "physical_height": 1600, "scale_factor": 1.5}
TOKEN = "wsldesk-test"
HELLO = {"protocol_version": 1, "session_id": "测试\n123"}
FALLBACK_INPUT = {"alt_tab": "kglobalaccel", "super_key": "launcher_dbus"}


def request(rpc_id, method, params=None):
    message = {"jsonrpc": "2.0", "id": rpc_id, "method": method}
    if params is not None:
        message["params"] = params
    return message


def ndjson(messages):
    return b"".join(agent.encode_line(message) for message in messages)


def start_params(profile="plasma_wayland", **fields):
    return {
        "profile": profile,
        "window_token": TOKEN,
        "display": DISPLAY,
        "clipboard": {},
        "ime": {},
        **fields,
    }


def fixture_frames():
    return [(line, agent.decode_line(line)) for line in FIXTURE.read_bytes().splitlines(keepends=True)]


class CaptureStdout:
    def __init__(self):
        self.frames = asyncio.Queue()
        self.pending = bytearray()
        self.broken = False

    def write(self, data):
        if self.broken:
            raise BrokenPipeError
        self.pending.extend(data)
        return len(data)

    def flush(self):
        self.frames.put_nowait(bytes(self.pending))
        self.pending.clear()


class AgentHarness:
    def __init__(self, *, profiles=PROFILES, install_signals=False):
        self.profiles = profiles
        self.install_signals = install_signals
        self.stdout = CaptureStdout()
        self.stderr = io.StringIO()

    async def __aenter__(self):
        read_fd, write_fd = os.pipe()
        self.stdin = os.fdopen(read_fd, "rb", buffering=0)
        self.client = os.fdopen(write_fd, "wb", buffering=0)
        self.redirect = contextlib.redirect_stderr(self.stderr)
        self.redirect.__enter__()
        self.server = asyncio.create_task(agent.serve_async(
            self.stdin, self.stdout, profile_lookup=self.profiles.__getitem__, install_signals=self.install_signals,
        ))
        return self

    async def __aexit__(self, *exc_info):
        self.client.close()
        try:
            await asyncio.wait_for(self.server, 5)
        finally:
            self.stdin.close()
            self.redirect.__exit__(*exc_info)

    def send(self, *messages):
        self.client.write(ndjson(messages))

    async def receive(self):
        wire = await asyncio.wait_for(self.stdout.frames.get(), 5)
        if not wire.endswith(b"\n") or wire.count(b"\n") != 1 or len(wire) > agent.MAX_FRAME_BYTES:
            raise AssertionError(f"Invalid frame ({len(wire)} bytes)")
        return agent.decode_line(wire)

    async def rpc(self, rpc_id, method, params=None):
        self.send(request(rpc_id, method, params))
        response = await self.receive()
        if response.get("id") != rpc_id:
            raise AssertionError(f"Unmatched response: {response}")
        return response

    def diagnostics(self):
        return [json.loads(line) for line in self.stderr.getvalue().splitlines()]


class FakeSession:
    wayland_display = "wayland-wsldesk-0"

    def __init__(self, spec):
        self.spec = spec
        self.preflight_checks = None
        self.events = None
        self.exited = asyncio.get_running_loop().create_future()
        self.stop_count = 0
        self.display_updates = []
        self.actions = []
        self.shortcut_handled = True

    async def prepare(self, *, preflight_checks=None):
        self.preflight_checks = preflight_checks

    async def run(self, events):
        self.events = events
        await events.compositor_spawned()
        await events.session_ready(self.spec.display_revision, self.spec.options.input)
        return await self.exited

    async def update_display(self, revision, display):
        self.display_updates.append((revision, display))
        return agent.DisplayUpdate(True)

    async def activate_shortcut(self, action):
        self.actions.append(action)
        return self.shortcut_handled

    async def shutdown(self):
        self.stop_count += 1


class FakeRuntime:
    def __init__(self, session_type=FakeSession):
        self.session_type = session_type
        self.sessions = []
        self.preflights = []
        self.checks = [CheckItem("non_root_user", "ok", "Running as a non-root user")]
        self.preflight_error = None

    async def preflight(self, options):
        self.preflights.append(options)
        if self.preflight_error is not None:
            raise self.preflight_error
        return self.checks

    def create_session(self, spec):
        session = self.session_type(spec)
        self.sessions.append(session)
        return session


class TestProfile:
    def __init__(self, session_runtime=None, name="plasma_wayland", available=True, checks=()):
        self.session_runtime = session_runtime
        self.name = name
        self.available = available
        self.checks = checks

    def preflight(self):
        return list(self.checks)


class FixtureSession(FakeSession):
    async def run(self, events):
        self.events = events
        if self.spec.window_token == "wsldesk-0123456789ab":
            await events.phase_progress("starting_plasma", "正在启动 Plasma")
            await events.compositor_spawned(":1")
            await events.clipboard_status("ready")
        else:
            await events.compositor_spawned()
            await events.clipboard_status("degraded", "Outer clipboard endpoint unavailable")
        await events.session_ready(self.spec.display_revision, self.spec.options.input)
        return await self.exited


class AgentFixtureTest(unittest.IsolatedAsyncioTestCase):
    async def test_every_request_success_and_notification_vector(self):
        runtime = FakeRuntime(FixtureSession)
        runtime.checks.append(CheckItem("pulse_server", "missing_optional", "WSLg audio socket is unavailable"))
        profile = TestProfile(runtime)
        exits = iter([
            (agent.SessionExit("kwin"), "KWin process exited"),
            (agent.SessionExit("logout", 0), "Plasma session logged out"),
        ])
        identity = {"uid": 1000, "username": "wsldesk", "systemd_running": True}
        with patch.object(agent, "_hello_diagnostics", return_value=identity):
            async with AgentHarness(profiles={profile.name: profile}) as host:
                for raw, expected in fixture_frames():
                    if "error" in expected:
                        continue
                    with self.subTest(frame=expected):
                        if "method" in expected and "id" in expected:
                            host.client.write(raw)
                            continue
                        if expected.get("method") == "compositor_exited":
                            exit, diagnostic = next(exits)
                            session = runtime.sessions[-1]
                            session.events.diagnostic(diagnostic)
                            session.exited.set_result(exit)
                        self.assertEqual(await host.receive(), expected)
        self.assertEqual([session.stop_count for session in runtime.sessions], [1, 1])
        self.assertEqual(runtime.sessions[1].actions, ["task_switch_next", "task_switch_previous", "launcher_activate"])
        self.assertEqual(runtime.sessions[0].display_updates, [(4294967297, DisplayMetrics(1920, 1200, 1.25))])
        self.assertEqual(runtime.preflights[0], agent.SessionOptions())
        self.assertEqual(runtime.sessions[1].spec.options, agent.SessionOptions(
            clipboard_fallback="always", input=agent.SessionInput("kglobalaccel", "launcher_dbus"),
        ))

    async def test_every_error_vector(self):
        runtime = FakeRuntime()
        plasma = TestProfile(runtime)
        sway = TestProfile(name="sway_wayland", available=False, checks=[
            CheckItem("profile", "unavailable", "Desktop profile is not yet available in this release"),
        ])
        errors = [frame for _, frame in fixture_frames() if "error" in frame]
        async with AgentHarness(profiles={plasma.name: plasma, sway.name: sway}) as host:
            await host.rpc("hello", "hello", HELLO)
            for expected in errors:
                rpc_id = expected["id"]
                code = expected["error"]["code"]
                with self.subTest(code=code):
                    if code == agent.PARSE_ERROR:
                        host.client.write(b"{\n")
                    elif code == agent.INVALID_REQUEST:
                        host.send([])
                    elif code == agent.METHOD_NOT_FOUND:
                        host.send(request(rpc_id, "unregistered"))
                    elif code == agent.INVALID_PARAMS:
                        host.send(request(rpc_id, "update_display", {
                            "window_token": TOKEN, "revision": 1, "display": dict(DISPLAY, physical_width=0),
                        }))
                    elif code == agent.INTERNAL_ERROR:
                        runtime.preflight_error = RuntimeError("clipboard_data: hidden")
                        host.send(request(rpc_id, "preflight", {"profile": plasma.name}))
                    elif code == agent.VERSION_MISMATCH:
                        host.send(request(rpc_id, "hello", dict(HELLO, protocol_version=99)))
                    elif code == agent.PREFLIGHT_BLOCKED:
                        runtime.checks = [CheckItem(
                            "non_root_user", "missing_required", "The desktop session requires a non-root user",
                            "Set wsl.user to a non-root account",
                        )]
                        host.send(request(rpc_id, "start_session", start_params()))
                    elif code == agent.PROFILE_UNAVAILABLE:
                        host.send(request(rpc_id, "start_session", start_params(sway.name)))
                    elif code == agent.SESSION_CONFLICT:
                        self.assertEqual((await host.rpc("active", "start_session", start_params()))["result"]["status"], "starting")
                        self.assertEqual((await host.receive())["method"], "compositor_spawned")
                        self.assertEqual((await host.receive())["method"], "session_ready")
                        host.send(request(rpc_id, "start_session", start_params(window_token="other")))
                    elif code == agent.INVALID_STATE:
                        host.send(request(rpc_id, "update_display", {
                            "window_token": "old-token", "revision": 1, "display": DISPLAY,
                        }))
                    elif code == agent.ACTION_UNAVAILABLE:
                        host.send(request(rpc_id, "activate_shortcut", {
                            "window_token": TOKEN, "action": "task_switch_next",
                        }))
                    else:
                        self.fail(f"Unhandled fixture error {code}")

                    self.assertEqual(await host.receive(), expected)
                    if code == agent.INTERNAL_ERROR:
                        runtime.preflight_error = None
                    if code == agent.PREFLIGHT_BLOCKED:
                        runtime.checks = []

            self.assertNotIn("hidden", host.stderr.getvalue())
            self.assertIn("rpc_failed", [entry["event"] for entry in host.diagnostics()])


class AgentWireTest(unittest.TestCase):
    def run_agent(self, wire):
        process = subprocess.run(
            [sys.executable, str(LINUX_DIR / "wsldesk_agent.py"), "--stdio"],
            input=wire, capture_output=True, timeout=15, check=True,
        )
        lines = process.stdout.splitlines(keepends=True)
        for line in lines:
            self.assertLessEqual(len(line), agent.MAX_FRAME_BYTES)
            self.assertTrue(line.endswith(b"\n"))
            self.assertNotIn(b"\r", line)
        return [agent.decode_line(line) for line in lines], [json.loads(line) for line in process.stderr.splitlines()]

    def test_round_trip_hello_ping_and_shutdown(self):
        responses, logs = self.run_agent(ndjson([
            request("hello-1", "hello", HELLO),
            request(2, "ping"),
            request(3, "unknown"),
            request(4, "shutdown", {}),
            request(5, "ping"),
        ]))
        self.assertEqual([response["id"] for response in responses], ["hello-1", 2, 3, 4])
        self.assertTrue(all(response["jsonrpc"] == "2.0" for response in responses))
        hello = responses[0]["result"]
        self.assertEqual(hello["protocol_version"], 1)
        self.assertEqual(hello["session_id"], HELLO["session_id"])
        self.assertEqual(hello["agent_version"], "0.1.0")
        self.assertIsInstance(hello["username"], str)
        self.assertIs(type(hello["systemd_running"]), bool)
        if hasattr(os, "getuid"):
            self.assertEqual(hello["uid"], os.getuid())
        self.assertEqual(responses[1]["result"], {"alive": True})
        self.assertEqual(responses[2]["error"]["code"], agent.METHOD_NOT_FOUND)
        self.assertEqual(responses[3]["result"], {"stopped": True})
        self.assertEqual(logs[0]["event"], "agent_started")
        self.assertEqual(logs[-1]["reason"], "shutdown")

    def test_invalid_utf8_json_envelopes_and_named_params(self):
        invalid_json = b'{\n\xff\n{"x":NaN}\n{"x":"\\ud800"}\n'
        responses, logs = self.run_agent(invalid_json + ndjson([
            {"jsonrpc": "1.0", "id": 1, "method": "ping"},
            request(True, "ping"),
            request(2**63, "ping"),
            request(2, "ping", []),
            request(3, "hello", dict(HELLO, protocol_version=True)),
            request(4, "hello", dict(HELLO, session_id="  ")),
            request(5, "start_session", start_params(window_token="WSLDESK_HOST::token")),
        ]))
        self.assertEqual([response["error"]["code"] for response in responses], [
            -32700, -32700, -32700, -32700, -32600, -32600, -32600, -32602, -32602, -32602, -32602,
        ])
        self.assertEqual([response["id"] for response in responses], [None] * 7 + [2, 3, 4, 5])
        self.assertEqual(logs[-1]["reason"], "stdin_eof")

    def test_notifications_and_batches_preserve_ids(self):
        notification = {"jsonrpc": "2.0", "method": "missing"}
        responses, _ = self.run_agent(ndjson([
            notification,
            [notification, request(None, "ping"), request(-(2**63), "ping"), request("batch", "ping")],
            [],
            [notification],
        ]))
        batch, empty_batch = responses
        self.assertEqual([response["id"] for response in batch], [None, -(2**63), "batch"])
        self.assertEqual(empty_batch["error"]["code"], agent.INVALID_REQUEST)

    def test_frame_limit_includes_lf_and_discards_remainder_before_reading_next_line(self):
        ping = agent.encode_line(request(1, "ping"))
        exact = b" " * (agent.MAX_FRAME_BYTES - len(ping)) + ping
        oversized = b" " * (agent.MAX_FRAME_BYTES * 2) + ping
        responses, _ = self.run_agent(exact + oversized + agent.encode_line(request(2, "ping")))
        self.assertEqual([response["id"] for response in responses], [1, None, 2])
        self.assertEqual(responses[1]["error"], {
            "code": agent.PARSE_ERROR, "message": "JSON-RPC frame exceeds 128 KiB",
        })
        self.assertEqual(responses[2]["result"], {"alive": True})

    def test_oversized_output_is_replaced_with_a_bounded_error(self):
        overhead = len(agent.encode_line(request(1, "hello", {"protocol_version": 1, "session_id": ""})))
        huge_id = "a" * (agent.MAX_FRAME_BYTES - overhead)
        responses, _ = self.run_agent(ndjson([
            request(1, "hello", {"protocol_version": 1, "session_id": huge_id}),
            request(2, "ping"),
        ]))
        self.assertEqual(responses[0], {
            "jsonrpc": "2.0", "id": 1,
            "error": {"code": agent.INTERNAL_ERROR, "message": "JSON-RPC frame exceeds 128 KiB"},
        })
        self.assertEqual(responses[1]["result"], {"alive": True})


class AgentParamsTest(unittest.IsolatedAsyncioTestCase):
    async def test_hello_required_for_session_methods(self):
        profile = TestProfile(FakeRuntime())
        async with AgentHarness(profiles={profile.name: profile}) as host:
            for rpc_id, method, params in [
                (1, "preflight", {"profile": profile.name}),
                (2, "start_session", start_params()),
                (3, "update_display", {"window_token": TOKEN, "revision": 0, "display": DISPLAY}),
                (4, "activate_shortcut", {"window_token": TOKEN, "action": "task_switch_next"}),
            ]:
                response = await host.rpc(rpc_id, method, params)
                self.assertEqual(response["error"]["code"], agent.INVALID_STATE)
            mismatch = await host.rpc(5, "hello", dict(HELLO, protocol_version=99))
            self.assertEqual(mismatch["error"]["data"], {"supported": 1})
            self.assertEqual((await host.rpc(6, "start_session", start_params()))["error"]["code"], agent.INVALID_STATE)
            self.assertEqual((await host.rpc(7, "ping"))["result"], {"alive": True})
            await host.rpc(8, "hello", HELLO)
            inactive = await host.rpc(9, "update_display", {"window_token": TOKEN, "revision": 0, "display": DISPLAY})
            self.assertEqual(inactive["error"]["code"], agent.INVALID_STATE)

    async def test_optional_options_default_and_invalid_values_are_rejected(self):
        runtime = FakeRuntime()
        profile = TestProfile(runtime)
        async with AgentHarness(profiles={profile.name: profile}) as host:
            await host.rpc("hello", "hello", HELLO)
            response = await host.rpc("pre", "preflight", {
                "profile": profile.name, "clipboard": None, "ime": None, "input": {"alt_tab": "f14"},
            })
            self.assertTrue(response["result"]["ready"])
            self.assertEqual(runtime.preflights[-1], agent.SessionOptions(input=agent.SessionInput("f14")))
            for field, value in [
                ("input", {"super_key": "unsupported"}),
                ("clipboard", {"bidirectional_sync": 1}),
                ("ime", {"linux_ime": "unsupported"}),
                ("display", dict(DISPLAY, physical_height=2**32)),
                ("display", dict(DISPLAY, scale_factor=-1)),
                ("display_revision", 2**64),
                ("display_revision", True),
                ("window_token", "中"),
            ]:
                with self.subTest(field=field, value=value):
                    result = await host.rpc("bad", "start_session", start_params(**{field: value}))
                    self.assertEqual(result["error"]["code"], agent.INVALID_PARAMS)
            self.assertEqual(runtime.sessions, [])
            start = await host.rpc("start", "start_session", start_params(input={"alt_tab": "f14"}))
            self.assertEqual(start["result"]["status"], "starting")
            self.assertIs(runtime.sessions[0].preflight_checks, runtime.checks)

    async def test_stub_preflight_explains_unavailable_runtime(self):
        profile = TestProfile(checks=[CheckItem("dep", "ok", "Ready.")])
        async with AgentHarness(profiles={profile.name: profile}) as host:
            await host.rpc(1, "hello", HELLO)
            result = (await host.rpc(2, "preflight", {"profile": profile.name}))["result"]
            self.assertFalse(result["ready"])
            self.assertEqual([check["id"] for check in result["checks"]], ["dep", "session_runtime"])
            blocked = (await host.rpc(3, "start_session", start_params()))["error"]
            self.assertEqual(blocked["code"], agent.PREFLIGHT_BLOCKED)
            self.assertEqual(blocked["data"], result)


class ProfilesTest(unittest.TestCase):
    def test_registry_has_one_v1_profile_and_three_stubs(self):
        self.assertEqual(set(PROFILES), {"plasma_wayland", "labwc_wayland", "sway_wayland", "xwayland_xfce"})
        self.assertTrue(PROFILES["plasma_wayland"].available)
        for name in set(PROFILES) - {"plasma_wayland"}:
            with self.subTest(profile=name):
                profile = get_profile(name)
                self.assertFalse(profile.available)
                self.assertEqual(profile.preflight()[0].status, "unavailable")

    def test_plasma_does_not_inherit_outer_wayland_x11_or_dbus(self):
        profile = get_profile("plasma_wayland")
        with tempfile.TemporaryDirectory() as runtime, patch.dict(os.environ, {
            "WAYLAND_DISPLAY": "wayland-0", "DISPLAY": ":0", "WAYLAND_SOCKET": "9",
            "XAUTHORITY": "/mnt/wslg/Xauthority", "XDG_RUNTIME_DIR": "/mnt/wslg/runtime-dir",
            "PULSE_SERVER": "unix:/mnt/wslg/PulseServer", "MESA_D3D12_DEFAULT_ADAPTER_NAME": "GPU",
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=/mnt/wslg/bus",
            "WSL_GUI_APPS_SCALE": "1", "QT_SCALE_FACTOR": "2",
        }):
            ctx = SessionContext("token", DisplayMetrics(**DISPLAY), Path(runtime))
            outer = profile.build_compositor_env(ctx)
            before_x11 = profile.build_env(ctx)
            inner = profile.build_env(replace(ctx, inner_x11_display=":17"))
            self.assertEqual(os.environ["WAYLAND_DISPLAY"], "wayland-0")
            self.assertEqual(os.environ["DISPLAY"], ":0")
        self.assertEqual(outer["WAYLAND_DISPLAY"], str(OUTER_WAYLAND_SOCKET))
        self.assertNotIn("DISPLAY", outer)
        self.assertNotIn("WAYLAND_SOCKET", outer)
        self.assertEqual(inner["WAYLAND_DISPLAY"], INNER_WAYLAND_DISPLAY)
        self.assertEqual(inner["DISPLAY"], ":17")
        self.assertNotIn("DISPLAY", before_x11)
        self.assertNotIn("XAUTHORITY", inner)
        self.assertNotIn("WAYLAND_SOCKET", inner)
        self.assertNotIn("DBUS_SESSION_BUS_ADDRESS", inner)
        self.assertNotIn("QT_SCALE_FACTOR", inner)
        self.assertNotIn("WSL_GUI_APPS_SCALE", inner)
        self.assertEqual(inner["XDG_RUNTIME_DIR"], runtime)
        self.assertEqual(inner["XDG_SESSION_TYPE"], "wayland")
        self.assertEqual(inner["PULSE_SERVER"], "unix:/mnt/wslg/PulseServer")
        self.assertEqual(inner["MESA_D3D12_DEFAULT_ADAPTER_NAME"], "GPU")
        self.assertEqual(ctx.window_marker, "WSLDESK_HOST::token")

    def test_plasma_rejects_reuse_of_outer_and_remote_x_displays(self):
        profile = get_profile("plasma_wayland")
        with tempfile.TemporaryDirectory() as runtime, patch.dict(os.environ, {"DISPLAY": ":4.0"}):
            ctx = SessionContext("token", DisplayMetrics(**DISPLAY), Path(runtime))
            for display in (":0", ":0.0", ":4", "remote:9", ":"):
                with self.subTest(display=display), self.assertRaises(ValueError):
                    profile.build_env(replace(ctx, inner_x11_display=display))


if __name__ == "__main__":
    unittest.main()
