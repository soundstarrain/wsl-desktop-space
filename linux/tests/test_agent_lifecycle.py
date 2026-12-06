import asyncio
from pathlib import Path
import sys
import tempfile
from time import perf_counter
import unittest
from unittest.mock import AsyncMock, call, patch

from test_agent import (
    AgentHarness,
    DISPLAY,
    DisplayMetrics,
    FakeRuntime,
    FakeSession,
    HELLO,
    TOKEN,
    TestProfile,
    agent,
    request,
    start_params,
)
from profiles import CheckItem
from profiles import plasma_wayland as plasma


NOISY_COMPOSITOR = """
import os
import time

chunk = (b"KWin still starting " + b"." * 480 + b"\\n") * 16
for _ in range(64):
    os.write(2, chunk)
os.write(1, b"stderr flood started\\n")
while True:
    os.write(2, chunk)
    time.sleep(0.002)
"""


class NoisyStartupSession(FakeSession):
    def __init__(self, spec: agent.SessionSpec) -> None:
        super().__init__(spec)
        self.spawn: asyncio.Task[asyncio.subprocess.Process] | None = None
        self.stderr_drain: asyncio.Task[None] | None = None
        self.startup_cancelled = False

    async def run(self, events: agent.SessionEvents) -> agent.SessionExit:
        self.spawn = asyncio.create_task(asyncio.create_subprocess_exec(
            sys.executable, "-c", NOISY_COMPOSITOR,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        ))
        try:
            child = await asyncio.shield(self.spawn)
            assert child.stdout is not None and child.stderr is not None
            self.stderr_drain = asyncio.create_task(events.drain_stderr(child.stderr))
            if await child.stdout.readline() != b"stderr flood started\n":
                raise RuntimeError("The test compositor exited before flooding stderr")
            await events.phase_progress("launching_kwin", "Waiting for the compositor")
            return agent.SessionExit("bootstrap", await child.wait())
        except asyncio.CancelledError:
            self.startup_cancelled = True
            raise

    async def shutdown(self) -> None:
        await super().shutdown()
        await self.reap_child()

    async def reap_child(self) -> None:
        if self.spawn is None:
            return
        child = await self.spawn
        if child.returncode is None:
            try:
                child.kill()
            except ProcessLookupError:
                pass
        if self.stderr_drain is None:
            await child.communicate()
        else:
            await self.stderr_drain
            await child.wait()


class GatedDisplaySession(FakeSession):
    def __init__(self, spec: agent.SessionSpec) -> None:
        super().__init__(spec)
        self.allow_ready = asyncio.Event()
        self.update_started = asyncio.Event()
        self.allow_update = asyncio.Event()

    async def run(self, events: agent.SessionEvents) -> agent.SessionExit:
        await events.compositor_spawned()
        await self.allow_ready.wait()
        await events.session_ready(self.spec.display_revision, self.spec.options.input)
        return await self.exited

    async def update_display(self, revision: int, display: DisplayMetrics) -> agent.DisplayUpdate:
        self.display_updates.append((revision, display))
        self.update_started.set()
        await self.allow_update.wait()
        return agent.DisplayUpdate(applied=True)


def display_params(revision: int, width: int) -> agent.JsonObject:
    return {"window_token": TOKEN, "revision": revision, "display": dict(DISPLAY, physical_width=width)}


class AgentLifecycleTest(unittest.IsolatedAsyncioTestCase):
    @unittest.skipIf(plasma.fcntl is None, "requires Linux flock and /proc boot ID")
    async def test_start_session_reuses_preflight_checks_during_plasma_prepare(self) -> None:
        profile = plasma.PlasmaWaylandProfile()
        checks = [CheckItem("user_manager", "ok", "Transient scope available")]
        preflight = AsyncMock(return_value=checks)
        with (
            tempfile.TemporaryDirectory() as runtime,
            patch.object(profile, "preflight", preflight),
            patch.object(plasma, "_runtime_exists", return_value=True),
            patch.object(plasma.PlasmaSession, "_start", new=AsyncMock()),
        ):
            with patch.object(plasma, "user_runtime_dir", return_value=Path(runtime)):
                async with AgentHarness(profiles={profile.name: profile}) as host:
                    await host.rpc("hello", "hello", HELLO)
                    pre = await host.rpc("preflight", "preflight", {"profile": profile.name})
                    self.assertTrue(pre["result"]["ready"])
                    start = await host.rpc("start", "start_session", start_params(input={"alt_tab": "f14"}))
                    self.assertEqual(start["result"]["status"], "starting")
                    self.assertEqual((await host.rpc("stop", "shutdown"))["result"], {"stopped": True})
        self.assertEqual(preflight.await_args_list, [
            call(agent.SessionOptions()),
            call(agent.SessionOptions(input=agent.SessionInput("f14"))),
        ])

    async def test_ping_and_shutdown_during_startup_with_noisy_child_stderr(self) -> None:
        def create_session(spec: agent.SessionSpec) -> NoisyStartupSession:
            session = NoisyStartupSession(spec)
            self.addAsyncCleanup(session.reap_child)
            return session

        runtime = FakeRuntime(create_session)
        profile = TestProfile(runtime)
        async with AgentHarness(profiles={profile.name: profile}) as host:
            await host.rpc("hello", "hello", HELLO)
            start = await host.rpc("start", "start_session", start_params())
            self.assertEqual(start["result"], {
                "status": "starting", "window_token": TOKEN, "wayland_display": FakeSession.wayland_display,
            })
            phase = await host.receive()
            self.assertEqual(phase["method"], "phase_progress")
            self.assertEqual(phase["params"]["window_token"], TOKEN)
            session = runtime.sessions[0]
            child = session.spawn.result()
            self.assertIsNone(child.returncode)

            sent_at = perf_counter()
            ping = await host.rpc("ping", "ping")
            elapsed = perf_counter() - sent_at
            self.assertEqual(ping["result"], {"alive": True})
            self.assertLess(elapsed, 0.100, f"ping took {elapsed * 1000:.1f} ms while startup was blocked")

            shutdown = await host.rpc("stop", "shutdown")
            self.assertEqual(shutdown["result"], {"stopped": True})
            self.assertTrue(session.startup_cancelled)
            self.assertIsNotNone(child.returncode)
            self.assertTrue(session.stderr_drain.done())
            self.assertFalse(session.stderr_drain.cancelled())
            self.assertEqual(session.stop_count, 1)

        self.assertTrue(host.stdout.frames.empty())
        self.assertEqual(host.diagnostics()[-1]["reason"], "shutdown")

    async def test_display_updates_coalesce_before_ready_and_behind_an_in_flight_update(self) -> None:
        runtime = FakeRuntime(GatedDisplaySession)
        profile = TestProfile(runtime)
        async with AgentHarness(profiles={profile.name: profile}) as host:
            await host.rpc("hello", "hello", HELLO)
            await host.rpc("start", "start_session", start_params(display_revision=10))
            self.assertEqual((await host.receive())["method"], "compositor_spawned")
            session = runtime.sessions[0]

            for index, (revision, width) in enumerate(((11, 1920), (13, 1600), (12, 1440), (13, 1280))):
                params = display_params(revision, width)
                reply = await host.rpc(f"startup-{index}", "update_display", params)
                self.assertEqual(reply["result"], dict(params, applied=False, requires_restart=False))
            self.assertEqual(session.display_updates, [])

            session.allow_ready.set()
            ready = await host.receive()
            self.assertEqual(ready["method"], "session_ready")
            self.assertEqual(ready["params"]["display_revision"], 10)
            await asyncio.wait_for(session.update_started.wait(), 5)
            first_update = (13, DisplayMetrics(1600, 1600, 1.5))
            self.assertEqual(session.display_updates, [first_update])

            pending = {revision: display_params(revision, width) for revision, width in (
                (14, 1280), (15, 1440), (16, 1920),
            )}
            host.send(*(request(revision, "update_display", params) for revision, params in pending.items()))
            replies = [(await host.receive()) for _ in range(2)]
            self.assertEqual({reply["id"]: reply["result"] for reply in replies}, {
                revision: dict(pending[revision], applied=False, requires_restart=False) for revision in (14, 15)
            })
            self.assertEqual(session.display_updates, [first_update])

            session.allow_update.set()
            self.assertEqual(await host.receive(), {
                "jsonrpc": "2.0", "id": 16,
                "result": dict(pending[16], applied=True, requires_restart=False),
            })
            self.assertEqual(session.display_updates, [first_update, (16, DisplayMetrics(1920, 1600, 1.5))])

    async def test_activate_shortcut_checks_the_route_and_reports_runtime_result(self) -> None:
        runtime = FakeRuntime()
        profile = TestProfile(runtime)
        async with AgentHarness(profiles={profile.name: profile}) as host:
            await host.rpc("hello", "hello", HELLO)
            await host.rpc("start", "start_session", start_params(input={"alt_tab": "kglobalaccel"}))
            self.assertEqual((await host.receive())["method"], "compositor_spawned")
            self.assertEqual((await host.receive())["method"], "session_ready")
            session = runtime.sessions[0]

            launcher = await host.rpc("launcher", "activate_shortcut", {
                "window_token": TOKEN, "action": "launcher_activate",
            })
            self.assertEqual(launcher["error"]["code"], -32005)
            self.assertEqual(session.actions, [])

            next_task = await host.rpc("next", "activate_shortcut", {
                "window_token": TOKEN, "action": "task_switch_next",
            })
            self.assertEqual(next_task["result"], {"handled": True})

            session.shortcut_handled = False
            previous_task = await host.rpc("previous", "activate_shortcut", {
                "window_token": TOKEN, "action": "task_switch_previous",
            })
            self.assertEqual(previous_task["error"]["code"], -32005)
            self.assertEqual(session.actions, ["task_switch_next", "task_switch_previous"])

    async def test_exit_log_tail_keeps_the_last_30_sanitized_utf8_lines(self) -> None:
        runtime = FakeRuntime()
        profile = TestProfile(runtime)
        async with AgentHarness(profiles={profile.name: profile}) as host:
            await host.rpc("hello", "hello", HELLO)
            await host.rpc("start", "start_session", start_params())
            self.assertEqual((await host.receive())["method"], "compositor_spawned")
            self.assertEqual((await host.receive())["method"], "session_ready")
            session = runtime.sessions[0]

            for index in range(40):
                session.events.diagnostic(f"startup diagnostic {index}")
            session.events.diagnostic("begin\x00\r\n\t\x1b\x7f\x85\u2028\u2029end")
            session.events.diagnostic("x" * 513)
            session.events.diagnostic("界" * 200)
            sensitive = {
                "authorization": "fixture-credential-value",
                "clipboard_text": "fixture-clipboard-value",
                "keystrokes": "fixture-keystroke-value",
            }
            for label, value in sensitive.items():
                session.events.diagnostic(f"{label}: {value}")
            stream = asyncio.StreamReader()
            stream.feed_data(b"x" * (16 * 1024) + b"\nunterminated \xff")
            stream.feed_eof()
            await session.events.drain_stderr(stream)

            session.exited.set_result(agent.SessionExit("kwin", 7))
            notice = await host.receive()
            self.assertEqual(notice["method"], "compositor_exited")
            expected_tail = [
                *(f"startup diagnostic {index}" for index in range(18, 40)),
                "begin" + " " * 9 + "end", "x" * 512, "界" * 170,
                "[redacted]", "[redacted]", "[redacted]",
                "[oversized diagnostic omitted]", "unterminated \ufffd",
            ]
            self.assertEqual(notice["params"], {
                "window_token": TOKEN, "exit_code": 7, "reason": "kwin", "log_tail": expected_tail,
            })
            tail = notice["params"]["log_tail"]
            self.assertEqual(len(tail), 30)
            self.assertTrue(all(len(line.encode("utf-8")) <= 512 for line in tail))
            self.assertEqual(session.stop_count, 1)
            await host.rpc("stop", "shutdown")

        self.assertEqual(session.stop_count, 1)
        for value in sensitive.values():
            self.assertNotIn(value, host.stderr.getvalue())

    async def test_stdin_eof_cancels_pending_admission_and_cleans_up_once(self) -> None:
        preparing = asyncio.Event()

        class PendingAdmissionSession(FakeSession):
            async def prepare(self, *, preflight_checks=None) -> None:
                preparing.set()
                await self.exited

        runtime = FakeRuntime(PendingAdmissionSession)
        profile = TestProfile(runtime)
        async with AgentHarness(profiles={profile.name: profile}) as host:
            await host.rpc("hello", "hello", HELLO)
            host.send(request("start", "start_session", start_params()))
            await asyncio.wait_for(preparing.wait(), 5)
            session = runtime.sessions[0]

            conflict = await host.rpc("duplicate", "start_session", start_params(window_token="other"))
            self.assertEqual(conflict["error"]["code"], -32003)
            self.assertEqual(runtime.sessions, [session])
            host.client.close()
            await asyncio.wait_for(host.server, 5)

        self.assertTrue(session.exited.cancelled())
        self.assertEqual(session.stop_count, 1)
        self.assertTrue(host.stdout.frames.empty())
        self.assertEqual(host.diagnostics()[-1]["reason"], "stdin_eof")
