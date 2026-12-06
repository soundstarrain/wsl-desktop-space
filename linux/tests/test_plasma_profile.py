from __future__ import annotations

import asyncio
from contextlib import redirect_stderr
import errno
import io
import json
import os
from pathlib import Path
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

LINUX = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(LINUX))
import ns_exec
import session_gate
from profiles import CheckItem, DisplayMetrics, SessionContext, get_profile
from profiles import plasma_wayland as plasma
from wsldesk_agent import DisplayUpdate, PREFLIGHT_BLOCKED, RpcFault, SESSION_CONFLICT, SessionExit, SessionOptions, SessionSpec


DISPLAY = DisplayMetrics(2560, 1600, 1.5)
TOKEN = "plasma-test"
LEGACY_CHECKS = {
    "wslg_wayland", "dxg", "pulse_server", "systemd", "kwin_wayland", "startplasma-wayland",
    "dbus-daemon", "dbus-run-session", "wl-copy", "wl-paste", "kscreen-doctor", "fcitx5",
    "fcitx5-chinese-addons", "fonts-noto-cjk",
}
EXTENDED_CHECKS = {
    "non_root_user", "wslg_x11", "user_runtime_dir", "user_manager", "linger", "mount_namespace",
    "libx11", "libxfixes", "plasma_session", "dbus_activation", "clipboard_endpoint",
    "kwin_ime_config", "input_shortcuts",
}


def _result(stdout="", code=0):
    return subprocess.CompletedProcess([], code, stdout, "")


def _kscreen(scale, mode="2560x1600"):
    return (
        "\x1b[01;34mOutput: \x1b[0m1 X11-0 enabled connected\n"
        f"\t\x1b[01;34mModes: \x1b[0;0m 7:\x1b[01;32m{mode}@60.00*\x1b[0;0m! 8:1920x1200@59.94\n"
        "\tGeometry: 0,0 1707x1067\n"
        f"\t\x1b[01;33mScale: \x1b[0;0m{scale}\n"
    )


def _session(directory, options=SessionOptions()):
    profile = get_profile("plasma_wayland")
    session = profile.create_session(SessionSpec(TOKEN, DISPLAY, 5, options))
    session.runtime_dir = directory
    session.runtime_state = directory / "wsldesk"
    session.session_dir = session.runtime_state / f"session-{TOKEN}"
    session.bus_path = session.session_dir / "bus"
    session.bus_address = f"unix:path={session.bus_path}"
    session.ledger_path = session.runtime_state / "scope.json"
    session.manager_env = plasma._manager_env(directory)
    return session


class NamespaceTests(unittest.TestCase):
    def test_arguments_allow_scope_and_only_the_required_split_probe(self):
        probe = ns_exec.parse_args(["--parent", "123", "--split", "--probe"])
        self.assertTrue(probe.probe)
        launch = ns_exec.parse_args([
            "--parent", "123", "--scope", "wsldesk-aa.scope", "unix:path=/run/user/1000/bus",
            "--split", "--", "kwin_wayland", "--x11-display", ":0",
        ])
        self.assertEqual(launch.command, ["kwin_wayland", "--x11-display", ":0"])
        self.assertEqual(launch.scope, ["wsldesk-aa.scope", "unix:path=/run/user/1000/bus"])
        for args in (
            ["--parent", "1", "--", "kwin_wayland"],
            ["--parent", "abc", "kwin_wayland"],
            ["--parent", "123"],
            ["--parent", "123", "--", "--invalid"],
            ["--parent", "123", "--probe"],
            ["--parent", "123", "--split", "--probe", "--", "kwin_wayland"],
            ["--parent", "123", "--scope", "unrelated.scope", "unix:path=/run/user/1000/bus", "kwin_wayland"],
            ["--parent", "123", "--scope", "wsldesk-aa.scope", "unix:path=/tmp/bus", "kwin_wayland"],
        ):
            with self.subTest(args=args), redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
                ns_exec.parse_args(args)
            self.assertEqual(error.exception.code, 2)

    def test_identity_maps_private_propagation_tmpfs_and_outer_x0_bind(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            x11 = root / "x11"
            x11.mkdir()
            outer_x0 = root / "outer-x0"
            outer_x0.touch()
            libc = MagicMock()
            libc.unshare.return_value = libc.prctl.return_value = libc.mount.return_value = 0
            original_open = os.open
            original_close = os.close
            opened = []

            def open_path(path, flags, *mode):
                if path == outer_x0:
                    fd = original_open(path, os.O_RDONLY)
                    opened.append((fd, path, flags))
                    return fd
                return original_open(path, flags, *mode)

            with (
                patch.object(ns_exec, "Path", return_value=root),
                patch.object(ns_exec, "X11_DIR", x11),
                patch.object(ns_exec, "OUTER_X0", outer_x0),
                patch.object(ns_exec.os, "getuid", return_value=1000, create=True),
                patch.object(ns_exec.os, "getgid", return_value=1001, create=True),
                patch.object(ns_exec.os, "getppid", return_value=123),
                patch.object(ns_exec.os, "O_PATH", 0x200000, create=True),
                patch.object(ns_exec.os, "open", side_effect=open_path),
                patch.object(ns_exec.os, "close", side_effect=original_close) as close,
            ):
                ns_exec.enter_split_namespace(libc, 123)
            (fd, path, flags), = opened
            self.assertEqual((path, flags), (outer_x0, 0x200000))
            close.assert_called_with(fd)
            self.assertEqual((root / "setgroups").read_text(), "deny")
            self.assertEqual((root / "uid_map").read_text(), "1000 1000 1\n")
            self.assertEqual((root / "gid_map").read_text(), "1001 1001 1\n")
            libc.unshare.assert_called_once_with(ns_exec.CLONE_NEWUSER | ns_exec.CLONE_NEWNS)
            libc.prctl.assert_called_once_with(ns_exec.PR_SET_PDEATHSIG, signal.SIGTERM, 0, 0, 0)
            self.assertEqual([call.args for call in libc.mount.call_args_list], [
                (None, b"/", None, ns_exec.MS_REC | ns_exec.MS_PRIVATE, None),
                (b"tmpfs", os.fsencode(x11), b"tmpfs", 0, b"mode=1777,size=4m"),
                (os.fsencode(f"/proc/self/fd/{fd}"), os.fsencode(x11 / "X0"), None, ns_exec.MS_BIND, None),
            ])

    def test_parent_death_registration_rejects_reparenting(self):
        libc = MagicMock()
        libc.prctl.return_value = 0
        with patch.object(ns_exec.os, "getppid", return_value=999):
            with self.assertRaises(ProcessLookupError):
                ns_exec.set_parent_death_signal(libc, 123)
        libc.prctl.assert_called_once_with(ns_exec.PR_SET_PDEATHSIG, signal.SIGTERM, 0, 0, 0)

    def test_main_joins_scope_then_execs_without_unshare_on_the_primary_path(self):
        sequence = []
        with (
            patch.object(ns_exec, "_libc", return_value=object()),
            patch.object(ns_exec, "set_parent_death_signal", side_effect=lambda *_: sequence.append("pdeathsig")),
            patch.object(ns_exec, "_attach", side_effect=lambda *_: sequence.append("attach")),
            patch.object(ns_exec, "enter_split_namespace") as split,
            patch.object(ns_exec.os, "execvp", side_effect=lambda *_: sequence.append("exec")) as execute,
        ):
            ns_exec.main(["--parent", "123", "--scope", "wsldesk-aa.scope", "unix:path=/run/user/1000/bus",
                          "--", "kwin_wayland", "--xwayland-fd", "4"])
            split.assert_not_called()
        execute.assert_called_once_with("kwin_wayland", ["kwin_wayland", "--xwayland-fd", "4"])
        self.assertEqual(sequence, ["pdeathsig", "attach", "exec"])


class GateAndAuthorityTests(unittest.IsolatedAsyncioTestCase):
    def test_gate_rejects_outer_and_remote_displays_and_records_fallback_auth(self):
        self.assertRaises(ValueError, session_gate.observed_environment, {})
        with patch.object(session_gate.os, "getuid", return_value=1000, create=True):
            env = {"WAYLAND_DISPLAY": "wayland-wsldesk-0", "DISPLAY": ":6", "XAUTHORITY": ""}
            self.assertEqual(session_gate.observed_environment(env), dict(env, pid=os.getpid(), uid=1000))
            for outer in (":0", ":0.0", "remote:9"):
                with self.subTest(display=outer), self.assertRaises(ValueError):
                    session_gate.observed_environment(dict(env, DISPLAY=outer))
            with self.assertRaises(ValueError):
                session_gate.observed_environment(dict(env, XAUTHORITY="relative"))

    @unittest.skipUnless(hasattr(os, "mkfifo"), "requires a Linux control FIFO and Unix signals")
    async def test_gate_atomically_reports_and_exits_zero_on_eof_or_signal(self):
        for stop_by_signal in (False, True):
            with self.subTest(stop_by_signal=stop_by_signal), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                fifo, output = root / "control", root / "observed.json"
                os.mkfifo(fifo, 0o600)
                fd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
                env = dict(
                    os.environ, WAYLAND_DISPLAY=plasma.INNER_WAYLAND_DISPLAY, DISPLAY=":91",
                    XAUTHORITY=str(root / "Xauthority"), WSLDESK_GATE_FIFO=str(fifo), WSLDESK_GATE_OUT=str(output),
                )
                gate = await asyncio.create_subprocess_exec(
                    sys.executable, str(LINUX / "session_gate.py"), env=env,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                )
                try:
                    self.assertTrue(await plasma._wait_until(output.is_file, 2))
                    data = json.loads(output.read_text())
                    self.assertEqual(data, {key: env[key] for key in ("WAYLAND_DISPLAY", "DISPLAY", "XAUTHORITY")} | {
                        "pid": gate.pid, "uid": os.getuid(),
                    })
                    self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o600)
                    self.assertCountEqual(root.iterdir(), [fifo, output])
                    if stop_by_signal:
                        gate.terminate()
                    else:
                        os.close(fd)
                        fd = None
                    self.assertEqual(await asyncio.wait_for(gate.communicate(), 2), (b"", b""))
                    self.assertEqual(gate.returncode, 0)
                finally:
                    if fd is not None:
                        os.close(fd)
                    if gate.returncode is None:
                        gate.kill()
                        await gate.wait()

    def test_authority_contains_family_local_display_and_random_16_byte_cookie(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "Xauthority"
            with (
                patch.object(socket, "gethostname", return_value="wsl-test"),
                patch.object(plasma.secrets, "token_bytes", return_value=bytes(range(16))) as cookie,
            ):
                plasma.write_xauthority(path, ":17")
            cookie.assert_called_once_with(16)
            record = path.read_bytes()
            self.assertEqual(struct.unpack_from("!H", record), (256,))
            position = 2
            fields = []
            for _ in range(4):
                length, = struct.unpack_from("!H", record, position)
                position += 2
                fields.append(record[position:position + length])
                position += length
            self.assertEqual(fields, [b"wsl-test", b"17", b"MIT-MAGIC-COOKIE-1", bytes(range(16))])
            self.assertEqual(position, len(record))
            if os.name == "posix":
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
            with self.assertRaises(FileExistsError):
                plasma.write_xauthority(path, ":17")
            with self.assertRaises(ValueError):
                plasma.write_xauthority(path, ":0")

    def test_listener_skips_the_existing_path_and_an_abstract_socket_collision(self):
        occupied, listener = MagicMock(), MagicMock()
        occupied.bind.side_effect = OSError(errno.EADDRINUSE, "already reserved")
        listener.fileno.return_value = 23
        with (
            patch.object(plasma.os.path, "lexists", side_effect=lambda path: path == "/tmp/.X1-lock"),
            patch.object(plasma.socket, "AF_UNIX", 1, create=True),
            patch.object(plasma.socket, "socket", side_effect=(occupied, listener)),
            patch.object(plasma.os, "set_inheritable") as inherit,
        ):
            self.assertEqual(plasma.reserve_xwayland_socket(), (":3", listener))
        occupied.bind.assert_called_once_with("\0/tmp/.X11-unix/X2")
        occupied.close.assert_called_once()
        listener.bind.assert_called_once_with("\0/tmp/.X11-unix/X3")
        listener.listen.assert_called_once_with(128)
        inherit.assert_called_once_with(23, True)

    def test_runtime_validates_that_gate_matches_the_reserved_display_and_authority(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(plasma.os, "getuid", return_value=1000, create=True):
            root = Path(tmp)
            session = _session(root)
            gate, auth = root / "gate.json", root / "Xauthority"
            report = {"WAYLAND_DISPLAY": session.wayland_display, "DISPLAY": ":2", "XAUTHORITY": str(auth),
                      "uid": 1000, "pid": 789}
            session_gate.write_json_atomic(gate, report)
            self.assertEqual(session._read_gate(gate, ":2", auth), (":2", auth))
            for changes in ({"DISPLAY": ":0"}, {"DISPLAY": ":3"}, {"XAUTHORITY": ""}, {"uid": 0}):
                with self.subTest(changes=changes), self.assertRaises(RuntimeError):
                    session_gate.write_json_atomic(gate, dict(report, **changes))
                    session._read_gate(gate, ":2", auth)
            session_gate.write_json_atomic(gate, dict(report, XAUTHORITY=""))
            self.assertEqual(session._read_gate(gate, None, None), (":2", None))


class KWinAndDisplayTests(unittest.IsolatedAsyncioTestCase):
    async def test_help_requires_all_inherited_socket_options(self):
        with patch.object(plasma, "_capture", new=AsyncMock(side_effect=[
            _result("--xwayland --xwayland-display arg\n --xwayland-xauthority arg"),
            _result("--xwayland-fd arg\n --xwayland-display arg\n --xwayland-xauthority arg"),
            _result("--xwayland-fds arg\n --xwayland-display arg\n --xwayland-xauthority arg"),
        ])):
            self.assertFalse(await plasma._supports_xwayland_fd())
            self.assertTrue(await plasma._supports_xwayland_fd())
            self.assertFalse(await plasma._supports_xwayland_fd())

    async def test_primary_and_fallback_commands_and_parent_fd_ownership(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            session = _session(root)
            session.session_dir.mkdir(parents=True)
            context = SessionContext(TOKEN, DISPLAY, root)
            gate = root / "session_gate.py"
            listener = MagicMock()
            listener.fileno.return_value = 9
            child = SimpleNamespace(pid=123)
            with (
                patch.object(plasma, "_supports_xwayland_fd", new=AsyncMock(side_effect=[True, False, True])),
                patch.object(plasma, "reserve_xwayland_socket", return_value=(":7", listener)),
                patch.object(plasma, "write_xauthority") as write,
                patch.object(session, "_spawn", new=AsyncMock(side_effect=[child, child, OSError("spawn failed")])) as spawn,
            ):
                primary = await session._start_kwin(context, {}, gate)
                fallback = await session._start_kwin(context, {}, gate)
                with self.assertRaises(OSError):
                    await session._start_kwin(context, {}, gate)
            authority = session.session_dir / "Xauthority"
            self.assertEqual(primary, (child, ":7", authority))
            self.assertEqual(fallback, (child, None, None))
            first, second, _ = spawn.await_args_list
            for call in (first, second):
                argv = call.args[1]
                self.assertEqual(argv[argv.index("--scale") + 1], "1")
                self.assertEqual(argv[argv.index("--width") + 1], "2560")
                self.assertEqual(argv[argv.index("--height") + 1], "1600")
                self.assertEqual(argv[argv.index("--exit-with-session") + 1], str(gate))
                self.assertEqual(argv[argv.index("--x11-display") + 1], ":0")
                self.assertNotIn("--fullscreen", argv)
            self.assertNotIn("--split", first.args[1])
            self.assertEqual(first.args[1][-6:], [
                "--xwayland-display", ":7", "--xwayland-fd", "9", "--xwayland-xauthority", str(authority),
            ])
            self.assertEqual(first.kwargs["pass_fds"], (9,))
            self.assertIn("--split", second.args[1])
            self.assertNotIn("--xwayland-fd", second.args[1])
            self.assertNotIn("pass_fds", second.kwargs)
            write.assert_called_with(authority, ":7")
            self.assertEqual(listener.__exit__.call_count, 2)

    def test_parses_actual_colored_kscreen_output_and_filters_disabled_output(self):
        output, = plasma._parse_outputs(
            "Output: 3 NO-OUTPUT disabled disconnected\n" + _kscreen(1.5),
        )
        self.assertEqual(output.id, 1)
        self.assertEqual(output.active_mode, (2560, 1600))
        self.assertEqual(output.modes, ((7, 2560, 1600), (8, 1920, 1200)))
        self.assertEqual(output.geometry, (0, 0, 1707, 1067))
        self.assertEqual(output.scale, 1.5)

    async def test_live_scale_uses_c_locale_and_confirms_readback(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = _session(Path(tmp))
            session._ready = True
            session._inner_env = {"DISPLAY": ":2", "XDG_RUNTIME_DIR": tmp, "LC_ALL": "zh_CN.UTF-8"}
            with patch.object(plasma, "_capture", new=AsyncMock(side_effect=[
                _result(_kscreen(1.5)), _result(), _result(_kscreen(1.25)),
            ])) as command:
                self.assertEqual(await session.update_display(6, DisplayMetrics(2560, 1600, 1.25)), DisplayUpdate(True))
                self.assertEqual(await session.update_display(6, DISPLAY), DisplayUpdate(False))
                self.assertEqual([call.args[0] for call in command.await_args_list], [
                    ["kscreen-doctor", "-o"], ["kscreen-doctor", "output.1.scale.1.25"], ["kscreen-doctor", "-o"],
                ])
                self.assertTrue(all(call.kwargs["env"]["LC_ALL"] == "C.UTF-8" for call in command.await_args_list))
                self.assertTrue(all(0 < call.kwargs["timeout"] <= 4 for call in command.await_args_list))

    async def test_successful_set_without_correct_readback_is_not_applied(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = _session(Path(tmp))
            session._inner_env = {}
            changed = []

            async def run(argv, **_kwargs):
                if argv[1] != "-o":
                    changed.append(argv[1])
                return _result(_kscreen(1.0))

            with (
                patch.object(plasma, "_capture", side_effect=run),
                patch.object(plasma, "_DISPLAY_WAIT", 0.025),
                patch.object(plasma, "_POLL", 0.005),
            ):
                self.assertEqual(await session._configure_display(DISPLAY), DisplayUpdate(False))
            self.assertEqual(changed, ["output.1.scale.1.5"])

    async def test_advertised_resolution_mode_is_set_and_then_verified_with_scale(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = _session(Path(tmp))
            session._ready, session._inner_env = True, {}
            with patch.object(plasma, "_capture", new=AsyncMock(side_effect=[
                _result(_kscreen(1.5)), _result(), _result(_kscreen(1.5, "1920x1200")),
                _result(), _result(_kscreen(1.25, "1920x1200")),
            ])) as command:
                self.assertEqual(await session.update_display(6, DisplayMetrics(1920, 1200, 1.25)), DisplayUpdate(True))
            self.assertEqual([call.args[0] for call in command.await_args_list], [
                ["kscreen-doctor", "-o"], ["kscreen-doctor", "output.1.mode.8"], ["kscreen-doctor", "-o"],
                ["kscreen-doctor", "output.1.scale.1.25"], ["kscreen-doctor", "-o"],
            ])
            self.assertEqual(session._physical_size, (1920, 1200))

    async def test_missing_live_resolution_returns_requires_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = _session(Path(tmp))
            session._ready, session._inner_env = True, {}
            with (
                patch.object(plasma, "_capture", new=AsyncMock(return_value=_result(_kscreen(1.5)))) as command,
                patch.object(plasma, "_DISPLAY_WAIT", 0.025),
                patch.object(plasma, "_POLL", 0.005),
            ):
                self.assertEqual(await session.update_display(6, DisplayMetrics(1280, 800, 1.25)),
                                 DisplayUpdate(False, requires_restart=True))
            self.assertTrue(all(call.args[0] == ["kscreen-doctor", "-o"] for call in command.await_args_list))


class PreflightAndEnvironmentTests(unittest.IsolatedAsyncioTestCase):
    async def test_preflight_keeps_legacy_names_and_gates_xfixes_on_options(self):
        profile = get_profile("plasma_wayland")
        self.assertIs(profile.session_runtime, profile)
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(plasma, "sys", SimpleNamespace(platform="linux")),
            patch.object(plasma.os, "getuid", return_value=1000, create=True),
        ):
            home = Path(tmp)
            with (
                patch.dict(os.environ, {"HOME": str(home), "XDG_CONFIG_HOME": str(home / "config")}),
                patch.object(plasma, "user_runtime_dir", return_value=home),
                patch.object(plasma, "_runtime_exists", return_value=True),
                patch.object(plasma, "_wslg_checks", new=AsyncMock(return_value=(True, True))),
                patch.object(plasma, "_user_services", new=AsyncMock(return_value=(True, True))),
                patch.object(plasma, "_supports_xwayland_fd", new=AsyncMock(return_value=True)),
                patch.object(plasma, "_lib_available", side_effect=lambda name: name != "libXfixes.so.3"),
                patch.object(plasma, "_package_installed", return_value=False),
                patch.object(plasma, "_is_type", return_value=False),
                patch.object(plasma, "validate_xkb", return_value=True),
                patch.object(plasma.shutil, "which", return_value=None),
            ):
                enabled = {check.id: check for check in await profile.preflight(SessionOptions())}
                disabled = {check.id: check for check in await profile.preflight(SessionOptions(clipboard_fallback="off"))}
            self.assertEqual(list(home.iterdir()), [])
        self.assertEqual(set(enabled), LEGACY_CHECKS | EXTENDED_CHECKS)
        self.assertEqual(len(enabled), 27)
        for key in ("wl-copy", "wl-paste", "pulse_server", "kwin_ime_config"):
            self.assertEqual(enabled[key].status, "missing_optional")
        self.assertEqual(enabled["libxfixes"].status, "missing_required")
        self.assertEqual(enabled["clipboard_endpoint"].status, "missing_required")
        self.assertEqual(disabled["libxfixes"].status, "missing_optional")
        self.assertEqual(disabled["clipboard_endpoint"].status, "ok")

    async def test_only_kwin_launches_with_the_overlay_as_config_home(self):
        for custom_home in (False, True):
            with self.subTest(custom_home=custom_home), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                home = root / "home"
                user_config = home / ("custom-config" if custom_home else ".config")
                user_config.mkdir(parents=True)
                original = b"[Wayland]\nInputMethod[$e]=/usr/share/applications/org.fcitx.Fcitx5.desktop\n"
                (user_config / "kwinrc").write_bytes(original)
                session = _session(root / "runtime")
                session.runtime_state.mkdir(parents=True)
                authority = root / "Xauthority"
                fake = {
                    "HOME": str(home),
                    "XDG_CONFIG_DIRS": str(root / "etc-xdg"), "XKB_CONFIG_EXTRA_PATH": "/outer/xkb",
                    "DISPLAY": ":0", "WAYLAND_DISPLAY": "wayland-0", "WAYLAND_SOCKET": "51",
                    "DBUS_SESSION_BUS_ADDRESS": "unix:path=/outer-bus", "XAUTHORITY": "/outer/auth",
                    "QT_SCALE_FACTOR": "2", "GDK_SCALE": "3", "WSL_GUI_APPS_SCALE": "3",
                    "QT_IM_MODULE": "ibus", "QT_IM_MODULES": "ibus", "GTK_IM_MODULE": "ibus", "SDL_IM_MODULE": "ibus",
                    "GALLIUM_DRIVER": "llvmpipe", "MESA_D3D12_DEFAULT_ADAPTER_NAME": "GPU", "PULSE_SERVER": "wrong",
                }
                if custom_home:
                    fake["XDG_CONFIG_HOME"] = str(user_config)
                tagger = SimpleNamespace(
                    stdin=MagicMock(drain=AsyncMock()),
                    stdout=SimpleNamespace(readline=AsyncMock(side_effect=[b"snapshot\n", b"tagged\n"])),
                )
                processes = {"kwin": SimpleNamespace(pid=123), "tagger": tagger}
                with (
                    patch.dict(os.environ, fake, clear=True),
                    patch.object(session, "_stage_scripts", return_value=(root / "gate", root / "fifo", root / "shim")),
                    patch.object(session, "_spawn", new=AsyncMock(side_effect=lambda role, *_a, **_k: processes.get(role))) as spawn,
                    patch.object(plasma, "_supports_xwayland_fd", new=AsyncMock(return_value=False)),
                    patch.object(plasma, "_wait_until", new=AsyncMock(return_value=True)),
                    patch.object(plasma, "_process_starttime", return_value=12),
                    patch.object(plasma, "_capture", new=AsyncMock(return_value=_result())) as capture,
                    patch.object(session, "_read_gate", return_value=(":7", authority)),
                    patch.object(session.profile, "verify_ready", return_value=True),
                    patch.object(session, "_wait_for_plasma", new=AsyncMock(return_value=True)),
                    patch.object(session, "_configure_display", new=AsyncMock(return_value=DisplayUpdate(True))),
                    patch.object(plasma, "ClipboardBridge", return_value=SimpleNamespace(start=AsyncMock())),
                ):
                    await session._start(SimpleNamespace(
                        phase_progress=AsyncMock(), compositor_spawned=AsyncMock(), session_ready=AsyncMock(),
                    ))

                commands = {call.args[0]: call.args[1:] for call in spawn.await_args_list}
                for role, program in (("dbus", "dbus-daemon"), ("kwin", "kwin_wayland"), ("plasma", "/usr/bin/plasma_session")):
                    self.assertIn(program, commands[role][0])
                dbus_env, kwin_env, plasma_env = (commands[role][1] for role in ("dbus", "kwin", "plasma"))
                activation = capture.await_args.args[0]
                self.assertEqual(activation[0], "dbus-update-activation-environment")
                self.assertIn("XDG_CONFIG_DIRS", activation)
                self.assertIn("XKB_CONFIG_EXTRA_PATH", activation)
                self.assertEqual("XDG_CONFIG_HOME" in activation, custom_home)

                overlay = session.session_dir.resolve() / "xdg-config"
                defaults_dir = overlay / "defaults"
                for env in (dbus_env, kwin_env, plasma_env, capture.await_args.kwargs["env"]):
                    for key in ("GTK_IM_MODULE", "QT_IM_MODULE", "QT_SCALE_FACTOR", "GDK_SCALE", "WSL_GUI_APPS_SCALE"):
                        self.assertNotIn(key, env)
                    self.assertEqual(env["GALLIUM_DRIVER"], "d3d12")
                    self.assertEqual(env["PULSE_SERVER"], "unix:/mnt/wslg/PulseServer")
                    self.assertEqual(env["MESA_D3D12_DEFAULT_ADAPTER_NAME"], "GPU")
                    self.assertEqual(env["DBUS_SESSION_BUS_ADDRESS"], session.bus_address)
                    self.assertEqual(Path(env["XKB_CONFIG_EXTRA_PATH"]), LINUX / "xkb")
                    config_dirs = [str(overlay), str(root / "etc-xdg"), str(defaults_dir)]
                    config_home = fake.get("XDG_CONFIG_HOME")
                    if env is kwin_env:
                        config_dirs.insert(1, str(user_config))
                        config_home = str(overlay)
                    self.assertEqual(env.get("XDG_CONFIG_HOME"), config_home)
                    self.assertEqual(env["XDG_CONFIG_DIRS"].split(os.pathsep), config_dirs)
                for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY"):
                    self.assertNotIn(key, dbus_env)
                self.assertEqual(plasma_env["WAYLAND_DISPLAY"], plasma.INNER_WAYLAND_DISPLAY)
                self.assertEqual(plasma_env["DISPLAY"], ":7")
                self.assertEqual(plasma_env["XAUTHORITY"], str(authority))
                self.assertEqual(plasma_env["XMODIFIERS"], "@im=fcitx")
                self.assertEqual(plasma_env["QT_IM_MODULES"], "wayland;fcitx")
                self.assertEqual(plasma_env["SDL_IM_MODULE"], "fcitx")
                for key in ("KWIN_COMPOSE", "KWIN_OPENGL_INTERFACE", "KWIN_USE_BUFFER_AGE", "KWIN_FORCE_SW_CURSOR"):
                    self.assertNotIn(key, kwin_env)
                self.assertEqual((overlay / "kwinrc").read_bytes(), original)
                self.assertFalse((overlay / "kdeglobals").exists())
                self.assertEqual((defaults_dir / "kdeglobals").read_bytes(),
                                 b"[KScreen]\nXwaylandClientsScale=true\n\n[KDE]\nAnimationDurationFactor=0.5\n")
                self.assertEqual((overlay / "startkderc").read_text(encoding="utf-8"),
                                 "[General]\nsystemdBoot[$i]=false\n\n[WaitForDrKonqi]\nEnabled[$i]=false\n")
                self.assertEqual((user_config / "kwinrc").read_bytes(), original)


class LifecycleTests(unittest.IsolatedAsyncioTestCase):
    @unittest.skipUnless(plasma.fcntl is not None, "requires Linux flock and /proc process identity")
    async def test_session_lock_contention_and_failed_admission_release(self):
        with tempfile.TemporaryDirectory() as tmp:
            runtime = Path(tmp)
            first, second = (_session(runtime) for _ in range(2))
            checks = AsyncMock(return_value=[])
            with patch.object(plasma, "user_runtime_dir", return_value=runtime), patch.object(first.profile, "preflight", checks):
                await first.prepare()
                with self.assertRaises(RpcFault) as conflict:
                    await second.prepare()
                self.assertEqual(conflict.exception.code, SESSION_CONFLICT)
                await first.shutdown()
                required = CheckItem("wslg_x11", "missing_required", "XOpenDisplay failed")
                checks.return_value = [required]
                with self.assertRaises(RpcFault) as blocked:
                    await second.prepare()
                self.assertEqual(blocked.exception.code, PREFLIGHT_BLOCKED)
                self.assertEqual(blocked.exception.data, {
                    "profile": "plasma_wayland", "ready": False, "checks": [required.to_wire()],
                })
                checks.return_value = []
                await second.prepare()
                await second.shutdown()
                self.assertTrue((second.runtime_state / "agent.lock").is_file())

    @unittest.skipUnless(plasma.fcntl is not None, "requires Linux flock and /proc process identity")
    async def test_shutdown_cancels_inflight_admission_and_releases_lock(self):
        with tempfile.TemporaryDirectory() as tmp:
            runtime = Path(tmp)
            first, second = (_session(runtime) for _ in range(2))
            started = asyncio.Event()

            async def preflight(_options):
                started.set()
                await asyncio.Future()

            with (
                patch.object(plasma, "user_runtime_dir", return_value=runtime),
                patch.object(first.profile, "preflight", side_effect=preflight),
            ):
                prepare = asyncio.create_task(first.prepare())
                await asyncio.wait_for(started.wait(), 1)
                self.assertIsNotNone(first._lock_fd)
                await asyncio.wait_for(first.shutdown(), 1)
                with self.assertRaises(asyncio.CancelledError):
                    await prepare
            self.assertIsNone(first._lock_fd)
            with (
                patch.object(plasma, "user_runtime_dir", return_value=runtime),
                patch.object(second.profile, "preflight", new=AsyncMock(return_value=[])),
            ):
                await second.prepare()
                await second.shutdown()

    @unittest.skipUnless(plasma.fcntl is not None, "requires Linux flock and /proc process identity")
    async def test_stale_ledger_distinguishes_reused_pid_and_cleans_previous_generation(self):
        with tempfile.TemporaryDirectory() as tmp:
            runtime = Path(tmp)
            session = _session(runtime)
            old = session.runtime_state / "session-previous"
            old.mkdir(parents=True)
            (old / "gate.json").touch()
            for file in session._wayland_paths():
                file.touch()
            pid = os.getpid()
            starttime = plasma._process_starttime(pid)
            boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
            entry = {"boot_id": boot, "token": "previous", "unit": "wsldesk-previous.scope",
                     "pid": pid, "starttime": starttime}
            plasma.write_json_atomic(session.ledger_path, entry)
            with (
                patch.object(plasma, "user_runtime_dir", return_value=runtime),
                patch.object(session.profile, "preflight", new=AsyncMock(return_value=[])),
                patch.object(plasma, "_stop_scope", new=AsyncMock(return_value=True)) as stop,
            ):
                with self.assertRaises(RpcFault) as error:
                    await session.prepare()
                self.assertEqual(error.exception.code, SESSION_CONFLICT)
                self.assertTrue(old.exists())
                stop.assert_not_called()
                plasma.write_json_atomic(session.ledger_path, dict(entry, starttime=starttime + 1))
                await session.prepare()
                stop.assert_awaited_once_with("wsldesk-previous.scope", session.manager_env)
                self.assertFalse(old.exists())
                self.assertFalse(session.ledger_path.exists())
                self.assertTrue(all(not path.exists() for path in session._wayland_paths()))
                await session.shutdown()

    async def test_stop_scope_retries_with_sigkill_after_failed_graceful_stop(self):
        with (
            patch.object(plasma, "_scope_inactive", new=AsyncMock(side_effect=[False, True])) as inactive,
            patch.object(plasma, "_capture", new=AsyncMock(side_effect=[None, _result()])) as command,
        ):
            self.assertTrue(await plasma._stop_scope("wsldesk-old.scope", {}))
        self.assertEqual([call.args[0] for call in command.await_args_list], [
            ["systemctl", "--user", "stop", "wsldesk-old.scope"],
            ["systemctl", "--user", "kill", "--signal=SIGKILL", "wsldesk-old.scope"],
        ])
        self.assertEqual(inactive.await_count, 2)

    async def test_scope_launch_uses_the_outer_manager_with_private_daemon_environment(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = _session(Path(tmp))
            session._use_scope = True
            env = {"DBUS_SESSION_BUS_ADDRESS": session.bus_address}
            with (
                patch.object(session, "_spawn", new=AsyncMock()) as spawn,
                patch.object(plasma, "_wait_until", new=AsyncMock(return_value=True)),
            ):
                await session._start_dbus(env)
            role, argv, env_at_exec = spawn.await_args.args
            self.assertEqual(role, "dbus")
            self.assertEqual(argv[:4], ["systemd-run", "--user", "--scope", "--quiet"])
            self.assertIn(f"--unit={session.unit}", argv)
            self.assertIn(f"--setenv=DBUS_SESSION_BUS_ADDRESS={session.bus_address}", argv)
            self.assertEqual(argv[-4:], ["--session", "--nofork", "--nopidfile", f"--address={session.bus_address}"])
            self.assertEqual(env_at_exec["DBUS_SESSION_BUS_ADDRESS"], session.manager_env["DBUS_SESSION_BUS_ADDRESS"])

    async def test_kde_logout_rc_zero_reaps_the_scope_once_and_host_shutdown_is_distinct(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = _session(Path(tmp))
            session._prepared = session._scope_started = True
            async def start(_events):
                session._processes["kwin"] = SimpleNamespace(pid=111, returncode=0)
                session._child_exit.set_result(("kwin", 0))
            with (
                patch.object(session, "_start", side_effect=start),
                patch.object(plasma, "_stop_scope", new=AsyncMock(return_value=True)) as stop,
            ):
                self.assertEqual(await session.run(SimpleNamespace()), SessionExit("logout", 0))
                self.assertEqual(await session._classify_exit("kwin", 0), SessionExit("kwin", 0))
                await session.shutdown()
            stop.assert_awaited_once_with(session.unit, session.manager_env)

    async def test_teardown_is_ordered_and_idempotent(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = _session(Path(tmp))
            session._scope_started = session._owns_dir = session._owns_wayland = session._owns_ledger = True
            session.session_dir.mkdir(parents=True)
            user_config = Path(tmp) / "home" / ".config"
            sentinel = user_config / "fcitx5" / "sentinel"
            sentinel.parent.mkdir(parents=True)
            sentinel.write_bytes(b"persistent Fcitx config\n")
            with patch.dict(os.environ, {"HOME": str(user_config.parent)}, clear=True):
                overlay = session._prepare_overlay().overlay
            self.assertEqual((overlay / "fcitx5" / sentinel.name).read_bytes(), sentinel.read_bytes())
            session.ledger_path.touch()
            for path in session._wayland_paths():
                path.touch()
            sequence = []
            session._clipboard = SimpleNamespace(stop=AsyncMock(side_effect=lambda: sequence.append("clipboard")))
            session._processes = {name: name for name in ("kwin", "plasma", "tagger", "dbus")}

            def release():
                self.assertFalse(session.session_dir.exists())
                self.assertFalse(session.ledger_path.exists())
                self.assertTrue(all(not path.exists() for path in session._wayland_paths()))
                sequence.append("release")

            with (
                patch.object(session, "_close_gate", side_effect=lambda: sequence.append("gate")),
                patch.object(session, "_release_lock", side_effect=release),
                patch.object(plasma, "_stop_process", new=AsyncMock(side_effect=lambda name, *_a, **_kw: sequence.append(name))),
                patch.object(plasma, "_stop_scope", new=AsyncMock(side_effect=lambda *_: sequence.append("scope") or True)),
            ):
                await asyncio.gather(session.shutdown(), session.shutdown())
            self.assertEqual(sentinel.read_bytes(), b"persistent Fcitx config\n")
            self.assertEqual(sequence, ["clipboard", "gate", "plasma", "kwin", "tagger", "dbus", "scope", "release"])


if __name__ == "__main__":
    unittest.main()
