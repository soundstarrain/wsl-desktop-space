"""Run one nested KWin and Plasma session inside WSLg."""

from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable
import configparser
import ctypes
from dataclasses import dataclass
import errno
import json
import math
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys

try:
    import fcntl
except ImportError:  # The wire and profile tests also run on Windows.
    fcntl = None

from clipboard_bridge import ClipboardBridge
from clipboard_wayland import ExtDataControlEndpoint
from clipboard_x11 import X11XFixesEndpoint
from plasma_input import (
    InputEnvironment, activate_shortcut, prepare_session_input, probe_shortcuts, shortcut_enabled,
    stage_kwin_config, user_config_dir, validate_xkb,
)
from session_gate import write_json_atomic
from wsldesk_agent import (
    ClipboardStatus, DisplayUpdate, ExitReason, INVALID_STATE, PREFLIGHT_BLOCKED, RpcFault, SESSION_CONFLICT,
    SessionEvents, SessionExit, SessionOptions, SessionRuntime, SessionSpec, ShortcutAction, window_token,
)

from . import CheckItem, CheckStatus, DisplayMetrics, SessionContext


WSLG_ROOT = Path("/mnt/wslg")
OUTER_WAYLAND_SOCKET = WSLG_ROOT / "runtime-dir" / "wayland-0"
OUTER_X_SOCKET = WSLG_ROOT / ".X11-unix" / "X0"
PULSE_SOCKET = WSLG_ROOT / "PulseServer"
INNER_WAYLAND_DISPLAY = "wayland-wsldesk-0"
_LINUX_DIR = Path(__file__).resolve().parents[1]
_NS_EXEC, _GATE, _X11_WINDOW = (_LINUX_DIR / name for name in ("ns_exec.py", "session_gate.py", "x11_window.py"))
_DISPLAY_KEY = re.compile(r":[1-9][0-9]*(?:\.[0-9]+)?")
_TOKEN = re.compile(r"[a-zA-Z0-9_-]{1,64}")
_ANSI = re.compile(r"\x1b\[[0-9;]*m")
_WSLG_WAIT = 12.0
_RUNTIME_WAIT = 5.0
_PULSE_WAIT = 2.5
_DISPLAY_WAIT = 4.0
_POLL = 0.1
_INHERITED_SESSION_KEYS = {
    "DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY",
    "XAUTHLOCALHOSTNAME", "DBUS_SESSION_BUS_ADDRESS", "DBUS_SESSION_BUS_PID",
    "DBUS_SESSION_BUS_WINDOWID", "DBUS_STARTER_ADDRESS", "DBUS_STARTER_BUS_TYPE",
    "XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP",
    "XDG_SESSION_ID", "XDG_SEAT", "XDG_VTNR", "DESKTOP_SESSION", "KDE_FULL_SESSION", "KDE_SESSION_VERSION",
    "GDK_BACKEND", "QT_QPA_PLATFORM", "SDL_VIDEODRIVER",
    "GDK_SCALE", "GDK_DPI_SCALE", "QT_SCALE_FACTOR", "QT_SCREEN_SCALE_FACTORS",
    "QT_AUTO_SCREEN_SCALE_FACTOR", "QT_ENABLE_HIGHDPI_SCALING", "QT_FONT_DPI", "WSL_GUI_APPS_SCALE",
    "GTK_IM_MODULE", "QT_IM_MODULE", "QT_IM_MODULES", "SDL_IM_MODULE", "XMODIFIERS",
    "NOTIFY_SOCKET", "LISTEN_PID", "LISTEN_FDS", "LISTEN_FDNAMES",
}
_ACTIVATION_KEYS = (
    "PATH", "WAYLAND_DISPLAY", "DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE", "XDG_SESSION_DESKTOP", "XDG_CURRENT_DESKTOP", "KDE_FULL_SESSION",
    "KDE_SESSION_VERSION", "XDG_CONFIG_HOME", "XDG_CONFIG_DIRS", "XKB_CONFIG_EXTRA_PATH",
    "GALLIUM_DRIVER", "PULSE_SERVER", "XMODIFIERS", "QT_IM_MODULES", "SDL_IM_MODULE",
)


def _is_type(path: Path, predicate: Callable[[int], bool]) -> bool:
    try:
        return predicate(path.stat().st_mode)
    except OSError:
        return False


def user_runtime_dir() -> Path:
    getuid = getattr(os, "getuid", None)
    if getuid is None:
        raise RuntimeError("an isolated XDG_RUNTIME_DIR is required")
    return Path("/run/user") / str(getuid())


def _runtime_exists(path: Path) -> bool:
    try:
        info = path.lstat()
        return stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o077
    except (AttributeError, OSError):
        return False


def _unavailable_runtime() -> CheckItem:
    return _check(
        "user_runtime_dir", False, "The private /run/user/<uid> runtime directory is unavailable.",
        "Enable linger for the desktop user with loginctl enable-linger, then restart the WSL distro.",
    )


def _systemd_detail() -> tuple[bool, str]:
    config = configparser.ConfigParser(interpolation=None, strict=False)
    configured = "unset"
    try:
        config.read("/etc/wsl.conf", encoding="utf-8")
        configured = config.get("boot", "systemd", fallback="unset").strip()
    except (OSError, ValueError, configparser.Error):
        configured = "unreadable"
    try:
        process = Path("/proc/1/comm").read_text(encoding="utf-8").strip()
    except OSError:
        process = "unavailable"
    return process == "systemd", f"PID 1 is {process}. /etc/wsl.conf systemd={configured}."


def _package_installed(name: str) -> bool:
    dpkg = shutil.which("dpkg-query")
    if dpkg is None:
        return False
    try:
        query = subprocess.run(
            [dpkg, "-W", "-f=${db:Status-Status}", name],
            capture_output=True, text=True, check=False, timeout=3,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    return query.returncode == 0 and query.stdout.strip() == "installed"


def _check(
    name: str, found: bool, description: str, remedy: str, *, optional: bool = False,
) -> CheckItem:
    status: CheckStatus = "ok" if found else ("missing_optional" if optional else "missing_required")
    return CheckItem(name, status, description, None if found else remedy)


def _command_check(name: str, package: str, *, optional: bool = False) -> CheckItem:
    executable = shutil.which(name)
    message = f"{name} is available at {executable}." if executable else f"{name} is missing from PATH."
    return _check(name, executable is not None, message, f"Install Ubuntu package {package}.", optional=optional)


def _clean_env() -> dict[str, str]:
    return {
        key: value for key, value in os.environ.items()
        if key not in _INHERITED_SESSION_KEYS and not key.startswith("WSLDESK_")
    }


def _manager_env(runtime_dir: Path) -> dict[str, str]:
    return dict(
        _clean_env(), XDG_RUNTIME_DIR=str(runtime_dir),
        DBUS_SESSION_BUS_ADDRESS=f"unix:path={runtime_dir / 'bus'}",
    )


async def _capture(
    argv: list[str], *, env: dict[str, str] | None = None, timeout: float = 2.0,
) -> subprocess.CompletedProcess[str] | None:
    if timeout <= 0:
        return None
    command = [*_exec_prefix(), *argv] if sys.platform == "linux" else argv
    launch = asyncio.create_task(asyncio.create_subprocess_exec(
        *command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ))
    try:
        process = await asyncio.shield(launch)
    except OSError:
        return None
    except asyncio.CancelledError:
        result, = await asyncio.gather(launch, return_exceptions=True)
        if isinstance(result, asyncio.subprocess.Process):
            await _kill_capture(result)
        raise
    try:
        stdout, stderr = await asyncio.wait_for(process.communicate(), timeout)
    except asyncio.TimeoutError:
        await _kill_capture(process)
        return None
    except asyncio.CancelledError:
        await _kill_capture(process)
        raise
    return subprocess.CompletedProcess(
        argv, process.returncode, stdout.decode("utf-8", "replace"), stderr.decode("utf-8", "replace"),
    )


async def _kill_capture(process: asyncio.subprocess.Process) -> None:
    if process.returncode is None:
        try:
            process.kill()
        except ProcessLookupError:
            pass
    await process.communicate()


async def _wait_until(predicate: Callable[[], bool], seconds: float) -> bool:
    clock = asyncio.get_running_loop().time
    deadline = clock() + seconds
    while not predicate():
        remaining = deadline - clock()
        if remaining <= 0:
            return False
        await asyncio.sleep(min(_POLL, remaining))
    return True


def _exec_prefix(*, split: bool = False, scope: tuple[str, str] | None = None) -> list[str]:
    prefix = [sys.executable, str(_NS_EXEC), "--parent", str(os.getpid())]
    if split:
        prefix.append("--split")
    if scope:
        prefix.extend(("--scope", *scope))
    return prefix + ["--"]


async def _supports_xwayland_fd() -> bool:
    result = await _capture(["kwin_wayland", "--help"], env=_clean_env())
    return bool(result and result.returncode == 0 and all(
        re.search(rf"(?<!\S){option}(?![\w-])", result.stdout)
        for option in ("--xwayland-fd", "--xwayland-display", "--xwayland-xauthority")
    ))


async def _wslg_checks() -> tuple[bool, bool]:
    clock = asyncio.get_running_loop().time
    deadline = clock() + _WSLG_WAIT
    wayland = x11 = False
    while True:
        wayland = _is_type(OUTER_WAYLAND_SOCKET, stat.S_ISSOCK)
        if not x11 and _is_type(OUTER_X_SOCKET, stat.S_ISSOCK):
            result = await _capture(
                [sys.executable, str(_X11_WINDOW), "--probe"], env=_clean_env(),
                timeout=min(0.75, deadline - clock()),
            )
            x11 = result is not None and result.returncode == 0
        if (wayland and x11) or clock() >= deadline:
            return wayland, x11
        await asyncio.sleep(min(_POLL, max(0, deadline - clock())))


async def _user_services(runtime_dir: Path, runtime_available: bool) -> tuple[bool, bool]:
    env = _manager_env(runtime_dir)

    async def manager() -> bool:
        if runtime_available and all(shutil.which(name) for name in ("systemd-run", "systemctl", "busctl")):
            result = await _capture(["systemctl", "--user", "show", "-p", "Version", "--value"], env=env)
            return bool(result and result.returncode == 0 and result.stdout.strip())
        return False

    check_linger = _capture(["loginctl", "show-user", str(os.getuid()), "-p", "Linger", "--value"], env=env)
    manager_ready, linger = await asyncio.gather(manager(), check_linger)
    return manager_ready, bool(linger and linger.returncode == 0 and linger.stdout.strip() == "yes")


def _lib_available(name: str) -> bool:
    try:
        ctypes.CDLL(name)
    except OSError:
        return False
    return True


def _clipboard_enabled(options: SessionOptions) -> bool:
    return options.bidirectional_clipboard and options.clipboard_fallback != "off"


def _preflight_result(profile: str, checks: list[CheckItem]) -> dict[str, object]:
    return {
        "profile": profile, "ready": all(check.status != "missing_required" for check in checks),
        "checks": [check.to_wire() for check in checks],
    }


def _activation_command(env: dict[str, str]) -> list[str]:
    return ["dbus-update-activation-environment", *(key for key in _ACTIVATION_KEYS if key in env)]


def _process_starttime(pid: int) -> int | None:
    try:
        fields = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace").rpartition(")")[2].split()
        if fields[0] != "Z":
            return int(fields[19])
    except (OSError, IndexError, ValueError):
        pass
    return None


def _run_kwin_wrapper() -> int:
    try:
        env = dict(os.environ)
        address = env["DBUS_SESSION_BUS_ADDRESS"]
        if not re.fullmatch(r"unix:path=/run/user/[0-9]+/wsldesk/session-[A-Za-z0-9_-]{1,64}/bus", address):
            raise ValueError("the Plasma wrapper requires the private session bus")
        pid = int(env.pop("WSLDESK_PRIMARY_KWIN_PID"))
        start = int(env.pop("WSLDESK_PRIMARY_KWIN_STARTTIME"))
        if pid <= 1 or _process_starttime(pid) != start:
            return 0
        subprocess.run(_activation_command(env), env=env, check=True, timeout=3, stdout=subprocess.DEVNULL)

        # RequestName must stay owned by a live connection after the call returns.
        dbus = ctypes.CDLL("libdbus-1.so.3")
        ptr, integer = ctypes.c_void_p, ctypes.c_int
        declarations = (
            ("dbus_connection_open_private", ptr, [ctypes.c_char_p, ptr]),
            ("dbus_connection_set_exit_on_disconnect", None, [ptr, integer]),
            ("dbus_bus_register", integer, [ptr, ptr]),
            ("dbus_bus_request_name", integer, [ptr, ctypes.c_char_p, ctypes.c_uint, ptr]),
            ("dbus_connection_read_write_dispatch", integer, [ptr, integer]),
            ("dbus_connection_close", None, [ptr]),
            ("dbus_connection_unref", None, [ptr]),
        )
        for name, restype, argtypes in declarations:
            function = getattr(dbus, name)
            function.argtypes, function.restype = argtypes, restype
        connection = dbus.dbus_connection_open_private(os.fsencode(address), None)
        if not connection:
            raise OSError("could not open the private session bus")

        stopping = False

        def stop(_number: int, _frame: object) -> None:
            nonlocal stopping
            stopping = True

        signal.signal(signal.SIGTERM, stop)
        signal.signal(signal.SIGINT, stop)
        try:
            dbus.dbus_connection_set_exit_on_disconnect(connection, 0)
            if not dbus.dbus_bus_register(connection, None):
                raise OSError("could not register on the private session bus")
            if dbus.dbus_bus_request_name(connection, b"org.kde.KWinWrapper", 4, None) != 1:
                raise OSError("could not claim org.kde.KWinWrapper")
            while not stopping and _process_starttime(pid) == start:
                if not dbus.dbus_connection_read_write_dispatch(connection, 150):
                    break
        finally:
            dbus.dbus_connection_close(connection)
            dbus.dbus_connection_unref(connection)
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"kwin_wayland_wrapper: {error}", file=sys.stderr, flush=True)
        return 1
    return 0


class PlasmaWaylandProfile:
    name = "plasma_wayland"
    available = True

    @property
    def session_runtime(self) -> SessionRuntime:
        return self

    def create_session(self, spec: SessionSpec) -> PlasmaSession:
        return PlasmaSession(self, spec)

    async def preflight(self, options: SessionOptions = SessionOptions()) -> list[CheckItem]:
        linux = sys.platform == "linux"
        root = not linux or os.getuid() == 0
        runtime = user_runtime_dir() if linux else Path("/run/user/0")
        libs_x11, libs_xfixes = _lib_available("libX11.so.6"), _lib_available("libXfixes.so.3")

        async def services() -> tuple[bool, bool, bool]:
            present = await _wait_until(lambda: _runtime_exists(runtime), _RUNTIME_WAIT)
            manager, linger = await _user_services(runtime, present)
            return present, manager, linger

        async def namespace() -> bool:
            if await _supports_xwayland_fd():
                return True
            result = await _capture([*_exec_prefix(split=True)[:-1], "--probe"])
            return bool(result and result.returncode == 0)

        async def ime_configured() -> bool:
            if options.linux_ime != "fcitx5":
                return True
            config = user_config_dir(os.environ) / "kwinrc"
            if not config.is_file():
                return False
            ime = await _capture(["kreadconfig6", "--file", str(config), "--group", "Wayland", "--key", "InputMethod"])
            return bool(ime and ime.returncode == 0 and "fcitx" in ime.stdout.casefold())

        async def input_available() -> bool:
            symbols = []
            if options.input.super_key == "f24":
                symbols.append("wsldesk:f24_to_super")
            if options.input.alt_tab in ("f19", "f14"):
                symbols.append(f"wsldesk:{options.input.alt_tab}")
            if options.input.super_key == "launcher_dbus" or options.input.alt_tab == "kglobalaccel":
                if not shutil.which("busctl"):
                    return False
            return not symbols or await asyncio.to_thread(validate_xkb, options=symbols)

        async def environment() -> tuple[tuple[bool, bool], tuple[bool, bool, bool], bool]:
            if root:
                return (False, False), (False, False, False), False
            outer, services_status, mount = await asyncio.gather(_wslg_checks(), services(), namespace())
            return outer, services_status, mount

        checks, status, ime, shortcuts = await asyncio.gather(
            asyncio.to_thread(self._base_checks), environment(), ime_configured(), input_available(),
        )
        (wayland, x11), (runtime_ready, manager, linger), mounts = status
        checks.insert(0, _check(
            "wslg_wayland", wayland, f"WSLg Wayland socket at {OUTER_WAYLAND_SOCKET}.",
            "Check the WSLg runtime mount and run wsl --version on Windows.",
        ))
        clipboard = _clipboard_enabled(options)
        dbus = _lib_available("libdbus-1.so.3") and bool(shutil.which("dbus-update-activation-environment"))
        checks.extend([
            _check("non_root_user", not root, "Nested KWin and Plasma require a Linux desktop user.",
                   "Select a non-root WSL account with wsl.user."),
            _check("wslg_x11", x11, "WSLg X11 connection on :0.",
                   "Check /mnt/wslg/.X11-unix/X0 and WSLg on Windows."),
            CheckItem("user_runtime_dir", "ok", f"Private runtime directory at {runtime}.")
            if runtime_ready else _unavailable_runtime(),
            _check("user_manager", manager, "systemd user manager for the transient session scope.",
                   "Enable systemd and linger for the desktop user, then restart WSL."),
            _check("linger", linger, "Linger for the desktop user.",
                   "Enable linger if the user runtime directory is missing on cold boot.", optional=True),
            _check("mount_namespace", mounts, "KWin inherited Xwayland socket or private X11 mount is available.",
                   "Use a KWin build with --xwayland-fd or enable the identity-mapped namespace fallback."),
            _check("libx11", libs_x11, "64-bit Xlib for the :0 window tracker.", "Install Ubuntu package libx11-6."),
            _check("libxfixes", libs_xfixes, "XFixes for the WSLg clipboard endpoint.",
                   "Install Ubuntu package libxfixes3.", optional=not clipboard),
            _check("plasma_session", os.access("/usr/bin/plasma_session", os.X_OK),
                   "Plasma session executable at /usr/bin/plasma_session.", "Install Ubuntu package plasma-workspace."),
            _check("dbus_activation", dbus, "Private D-Bus activation and KWin wrapper name registration.",
                   "Install dbus and its session utilities."),
            _check("clipboard_endpoint", not clipboard or (libs_x11 and libs_xfixes and x11),
                   "WSLg XFixes and nested Wayland data-control clipboard bridge."
                   if clipboard else "Clipboard bridge disabled by session options.",
                   "Install Xlib and XFixes and check the outer :0 endpoint."),
            _check("kwin_ime_config", ime, "KWin Wayland InputMethod configuration.",
                   "Select Fcitx 5 under KWin's Virtual Keyboard settings.", optional=True),
            _check("input_shortcuts", shortcuts, "Session-local XKB or private D-Bus shortcut route.",
                   "Check the deployed XKB assets and KGlobalAccel dependencies.", optional=True),
        ])
        return checks

    def _base_checks(self) -> list[CheckItem]:
        gpu = Path("/dev/dxg")
        systemd, systemd_detail = _systemd_detail()
        checks = [
            _check("dxg", _is_type(gpu, stat.S_ISCHR) and os.access(gpu, os.R_OK | os.W_OK),
                   "WSL GPU device /dev/dxg.",
                   "Check WSL2 GPU support and the Windows graphics driver."),
            _check("pulse_server", _is_type(PULSE_SOCKET, stat.S_ISSOCK),
                   f"WSLg PulseAudio socket at {PULSE_SOCKET}.",
                   "Check the WSLg audio socket and runtime mount (initializes asynchronously on cold WSL boot).",
                   optional=True),
            _check("systemd", systemd, systemd_detail,
                   "Enable [boot] systemd=true via setup, then restart WSL from Windows."),
        ]
        checks.extend(
            _command_check(binary, package, optional=optional) for binary, package, optional in [
                ("kwin_wayland", "kwin-wayland", False),
                ("startplasma-wayland", "plasma-workspace", False),
                ("dbus-daemon", "dbus", False),
                ("dbus-run-session", "dbus", False),
                ("wl-copy", "wl-clipboard", True),
                ("wl-paste", "wl-clipboard", True),
                ("kscreen-doctor", "kscreen", False),
            ]
        )
        checks.append(_command_check("fcitx5", "fcitx5", optional=True))
        for package in ("fcitx5-chinese-addons", "fonts-noto-cjk"):
            installed = _package_installed(package)
            message = f"{package} is installed." if installed else f"{package} is missing."
            checks.append(_check(package, installed, message, f"Install Ubuntu package {package}.", optional=True))
        return checks

    def _session_env(self, ctx: SessionContext) -> dict[str, str]:
        if not ctx.runtime_dir.is_absolute() or ctx.runtime_dir.resolve().is_relative_to(WSLG_ROOT):
            raise ValueError("the inner runtime directory must be absolute and outside /mnt/wslg")
        env = dict(
            _clean_env(), XDG_RUNTIME_DIR=str(ctx.runtime_dir),
            PULSE_SERVER=f"unix:{PULSE_SOCKET.as_posix()}", GALLIUM_DRIVER="d3d12",
        )
        bus = ctx.runtime_dir / "bus"
        if _is_type(bus, stat.S_ISSOCK):
            env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={bus}"
        return env

    def build_compositor_env(self, ctx: SessionContext) -> dict[str, str]:
        """Expose the legacy Wayland-backend environment for profile callers."""
        env = self._session_env(ctx)
        env["WAYLAND_DISPLAY"] = str(OUTER_WAYLAND_SOCKET)
        return env

    def build_env(self, ctx: SessionContext) -> dict[str, str]:
        """Environment for the Plasma side of the nested session."""
        env = self._session_env(ctx)
        env.update({
            "WAYLAND_DISPLAY": INNER_WAYLAND_DISPLAY,
            "XDG_SESSION_TYPE": "wayland",
            "XDG_SESSION_DESKTOP": "KDE",
            "XDG_CURRENT_DESKTOP": "KDE",
            "KDE_FULL_SESSION": "true",
            "KDE_SESSION_VERSION": "6",
        })
        if ctx.inner_x11_display is not None:
            display = ctx.inner_x11_display
            outer_number = os.environ.get("DISPLAY", "").rsplit(":", 1)[-1].partition(".")[0]
            if not _DISPLAY_KEY.fullmatch(display) or display[1:].partition(".")[0] == outer_number:
                raise ValueError("inner DISPLAY must be a dedicated, local Xwayland display other than :0")
            env["DISPLAY"] = display
            if ctx.inner_xauthority is not None:
                env["XAUTHORITY"] = str(ctx.inner_xauthority)
        if ctx.linux_ime == "fcitx5":
            env.update(XMODIFIERS="@im=fcitx", QT_IM_MODULES="wayland;fcitx", SDL_IM_MODULE="fcitx")
        elif ctx.linux_ime == "ibus":
            env["XMODIFIERS"] = "@im=ibus"
        return env

    def build_command(self, ctx: SessionContext) -> list[str]:
        return [
            "kwin_wayland", "--x11-display", ":0", "--socket", INNER_WAYLAND_DISPLAY, "--xwayland",
            "--no-lockscreen", "--width", str(ctx.display.physical_width),
            "--height", str(ctx.display.physical_height), "--scale", "1",
        ]

    def verify_ready(self, ctx: SessionContext) -> bool:
        socket = ctx.runtime_dir / INNER_WAYLAND_DISPLAY
        return not socket.is_symlink() and _is_type(socket, stat.S_ISSOCK)

    def graceful_shutdown(self, ctx: SessionContext) -> None:
        # The live handle owns asynchronous teardown.
        pass


def reserve_xwayland_socket() -> tuple[str, socket.socket]:
    """Reserve the first available local X display for KWin to inherit."""
    for number in range(1, 100):
        pathname = f"/tmp/.X11-unix/X{number}"
        lock = f"/tmp/.X{number}-lock"
        if os.path.lexists(pathname) or os.path.lexists(lock):
            continue
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            listener.bind("\0" + pathname)
            listener.listen(128)
            os.set_inheritable(listener.fileno(), True)
        except OSError as error:
            listener.close()
            if error.errno == errno.EADDRINUSE:
                continue
            raise
        return f":{number}", listener
    raise OSError("no available nested Xwayland display from :1 through :99")


def write_xauthority(path: Path, display: str) -> None:
    if not re.fullmatch(r":[1-9][0-9]*", display):
        raise ValueError("Xauthority requires a dedicated display number")
    fields = (
        os.fsencode(socket.gethostname()), display[1:].encode("ascii"),
        b"MIT-MAGIC-COOKIE-1", secrets.token_bytes(16),
    )
    record = struct.pack("!H", 256) + b"".join(struct.pack("!H", len(field)) + field for field in fields)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as file:
        if hasattr(os, "fchmod"):
            os.fchmod(file.fileno(), 0o600)
        file.write(record)


@dataclass(frozen=True)
class _Output:
    id: int
    active_mode: tuple[int, int] | None
    modes: tuple[tuple[int | None, int, int], ...]
    geometry: tuple[int, int, int, int] | None
    scale: float | None


def _parse_outputs(report: str) -> list[_Output]:
    outputs = []
    sections = re.split(r"(?m)^[ \t]*Output:[ \t]+(\d+)[ \t]+", _ANSI.sub("", report))
    for output_id, section in zip(sections[1::2], sections[2::2]):
        lines = section.splitlines()
        if not lines or {"disabled", "disconnected"}.intersection(" ".join(lines[:4]).split()):
            continue
        modes_line = re.search(r"(?m)^\s*Modes:\s*(.*)$", section)
        mode_tokens = re.findall(
            r"(?:(\d+):)?(\d+)x(\d+)@[\d.]+([*!]*)", modes_line[1] if modes_line else "",
        )
        modes = tuple((int(mode_id) if mode_id else None, int(w), int(h)) for mode_id, w, h, _ in mode_tokens)
        active = next(((int(w), int(h)) for _, w, h, flags in mode_tokens if "*" in flags), None)
        geometry = re.search(r"(?m)^\s*Geometry:\s*(-?\d+),(-?\d+)\s+(\d+)x(\d+)", section)
        scale = re.search(r"(?m)^\s*Scale:\s*(\d+(?:\.\d+)?)\s*$", section)
        outputs.append(_Output(
            int(output_id), active, modes,
            tuple(map(int, geometry.groups())) if geometry else None,
            float(scale[1]) if scale else None,
        ))
    return outputs


@dataclass(frozen=True)
class _Ledger:
    boot_id: str
    token: str
    unit: str
    pid: int
    starttime: int

    @classmethod
    def read(cls, path: Path) -> _Ledger | None:
        try:
            entry = cls(**json.loads(path.read_text(encoding="utf-8")))
        except FileNotFoundError:
            return None
        except (TypeError, ValueError) as error:
            raise RpcFault(SESSION_CONFLICT, "Invalid Plasma session scope ledger") from error
        if (
            not isinstance(entry.boot_id, str) or not isinstance(entry.token, str)
            or not _TOKEN.fullmatch(entry.token) or entry.unit != f"wsldesk-{entry.token}.scope"
            or type(entry.pid) is not int or entry.pid <= 1
            or type(entry.starttime) is not int or entry.starttime <= 0
        ):
            raise RpcFault(SESSION_CONFLICT, "Invalid Plasma session scope ledger")
        return entry


async def _scope_inactive(unit: str, env: dict[str, str], timeout: float) -> bool:
    result = await _capture(
        ["systemctl", "--user", "show", "-p", "ActiveState", "-p", "ControlGroup", unit],
        env=env, timeout=timeout,
    )
    if result is None or result.returncode:
        return False
    values = dict(line.split("=", 1) for line in result.stdout.splitlines() if "=" in line)
    if values.get("ActiveState") not in ("inactive", "failed"):
        return False
    group = values.get("ControlGroup")
    if group:
        try:
            cgroup = Path("/sys/fs/cgroup") / group.lstrip("/") / "cgroup.events"
            return "populated 0" in cgroup.read_text(encoding="ascii").splitlines()
        except FileNotFoundError:
            pass
    return True


async def _stop_scope(unit: str, env: dict[str, str]) -> bool:
    clock = asyncio.get_running_loop().time
    deadline = clock() + 1.5
    await _capture(["systemctl", "--user", "stop", unit], env=env, timeout=0.85)
    if await _scope_inactive(unit, env, 0.2):
        return True
    await _capture(
        ["systemctl", "--user", "kill", "--signal=SIGKILL", unit], env=env, timeout=0.2,
    )
    while clock() < deadline:
        if await _scope_inactive(unit, env, deadline - clock()):
            return True
        await asyncio.sleep(min(0.05, max(0, deadline - clock())))
    return False


def _signal_process(process: asyncio.subprocess.Process, signum: signal.Signals, *, group: bool = False) -> None:
    try:
        if group:
            os.killpg(process.pid, signum)
        elif process.returncode is None:
            process.send_signal(signum)
    except ProcessLookupError:
        pass


async def _stop_process(
    process: asyncio.subprocess.Process | None, timeout: float, *, group: bool = False, graceful: bool = False,
) -> None:
    if process is None:
        return
    if not graceful:
        _signal_process(process, signal.SIGTERM, group=group)
    if not await _wait_until(lambda: process.returncode is not None, timeout - 0.15):
        _signal_process(process, signal.SIGKILL, group=group)
        await _wait_until(lambda: process.returncode is not None, 0.15)


class PlasmaSession:
    wayland_display = INNER_WAYLAND_DISPLAY

    def __init__(self, profile: PlasmaWaylandProfile, spec: SessionSpec) -> None:
        self.profile, self.spec = profile, spec
        self.token = window_token(spec.window_token)
        self.unit = f"wsldesk-{self.token}.scope"
        self._lock_fd: int | None = None
        self._fifo_fd: int | None = None
        self._prepared = self._stopping = self._use_scope = self._scope_started = False
        self._owns_dir = self._owns_ledger = self._owns_wayland = False
        self._processes: dict[str, asyncio.subprocess.Process] = {}
        self._monitors: list[asyncio.Task] = []
        self._drains: list[asyncio.Task] = []
        self._admission: asyncio.Task[None] | None = None
        self._startup: asyncio.Task | None = None
        self._cleanup: asyncio.Task | None = None
        self._child_exit: asyncio.Future[tuple[str, int]] | None = None
        self._clipboard: ClipboardBridge | None = None
        self._events: SessionEvents | None = None
        self._inner_env: dict[str, str] | None = None
        self._ready = False
        self._display_revision = spec.display_revision
        self._physical_size = spec.display.physical_width, spec.display.physical_height
        self._display_lock = asyncio.Lock()
        self._prepare_lock = asyncio.Lock()

    async def prepare(self, *, preflight_checks: list[CheckItem] | None = None) -> None:
        async with self._prepare_lock:
            if self._stopping:
                raise RpcFault(INVALID_STATE, "Session is stopping")
            if self._prepared:
                return
            self._admission = asyncio.create_task(self._prepare(preflight_checks))
            try:
                await self._admission
            finally:
                self._admission = None

    async def _prepare(self, preflight_checks: list[CheckItem] | None) -> None:
        runtime = user_runtime_dir() if sys.platform == "linux" else None
        if runtime is None or not await _wait_until(lambda: _runtime_exists(runtime), _RUNTIME_WAIT):
            raise self._preflight_blocked([_unavailable_runtime()])
        self.runtime_dir = runtime
        self.runtime_state = runtime / "wsldesk"
        self.session_dir = self.runtime_state / f"session-{self.token}"
        self.ledger_path = self.runtime_state / "scope.json"
        self.bus_path = self.session_dir / "bus"
        self.bus_address = f"unix:path={self.bus_path}"
        self.manager_env = _manager_env(runtime)
        self.runtime_state.mkdir(mode=0o700, exist_ok=True)
        self._acquire_lock()
        try:
            self.boot_id = Path("/proc/sys/kernel/random/boot_id").read_text(encoding="ascii").strip()
            await self._recover_stale_scope()
            checks = preflight_checks
            if checks is None:
                checks = await self.profile.preflight(self.spec.options)
            if any(check.status == "missing_required" for check in checks):
                raise self._preflight_blocked(checks)
            self._use_scope = any(check.id == "user_manager" and check.status == "ok" for check in checks)
            if self.session_dir.exists() or any(os.path.lexists(path) for path in self._wayland_paths()):
                raise RpcFault(SESSION_CONFLICT, "Session directory or Wayland endpoint is already in use")
            self._prepared = True
        except BaseException:
            self._release_lock()
            raise

    def _preflight_blocked(self, checks: list[CheckItem]) -> RpcFault:
        return RpcFault(
            PREFLIGHT_BLOCKED, "Required preflight checks are missing", _preflight_result(self.profile.name, checks),
        )

    def _acquire_lock(self) -> None:
        assert fcntl is not None
        lock = os.open(self.runtime_state / "agent.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as error:
            os.close(lock)
            if error.errno in (errno.EACCES, errno.EAGAIN):
                raise RpcFault(SESSION_CONFLICT, "Another wsldesk session holds agent.lock") from None
            raise
        self._lock_fd = lock

    def _release_lock(self) -> None:
        if self._lock_fd is not None:
            lock, self._lock_fd = self._lock_fd, None
            os.close(lock)

    def _wayland_paths(self) -> tuple[Path, Path]:
        socket_path = self.runtime_dir / self.wayland_display
        return socket_path, socket_path.with_name(f"{socket_path.name}.lock")

    async def _recover_stale_scope(self) -> None:
        entry = _Ledger.read(self.ledger_path)
        if entry is None:
            return
        if entry.boot_id == self.boot_id:
            if _process_starttime(entry.pid) == entry.starttime:
                raise RpcFault(SESSION_CONFLICT, "The previous session supervisor still owns its scope")
            if not await _stop_scope(entry.unit, self.manager_env):
                raise RpcFault(SESSION_CONFLICT, "The previous session scope could not be reaped")
        stale_dir = self.runtime_state / f"session-{entry.token}"
        if stale_dir.is_dir():
            shutil.rmtree(stale_dir)
        for path in self._wayland_paths():
            path.unlink(missing_ok=True)
        self.ledger_path.unlink()

    async def _spawn(
        self, name: str, command: list[str], env: dict[str, str], *,
        stdin: int = subprocess.DEVNULL, stdout: int = subprocess.DEVNULL, pass_fds: tuple[int, ...] = (),
    ) -> asyncio.subprocess.Process:
        launch = asyncio.create_task(asyncio.create_subprocess_exec(
            *command, env=env, stdin=stdin, stdout=stdout, stderr=subprocess.PIPE,
            pass_fds=pass_fds, start_new_session=True,
        ))

        def own(process: asyncio.subprocess.Process) -> asyncio.subprocess.Process:
            self._processes[name] = process
            assert self._events is not None and process.stderr is not None
            self._drains.append(asyncio.create_task(self._events.drain_stderr(process.stderr)))
            self._monitors.append(asyncio.create_task(self._watch_child(name, process)))
            return process

        try:
            return own(await asyncio.shield(launch))
        except asyncio.CancelledError:
            result, = await asyncio.gather(launch, return_exceptions=True)
            if isinstance(result, asyncio.subprocess.Process):
                own(result)
            raise

    async def _watch_child(self, name: str, process: asyncio.subprocess.Process) -> None:
        while process.returncode is None:
            await asyncio.sleep(_POLL)
        if self._child_exit is not None and not self._child_exit.done():
            self._child_exit.set_result((name, process.returncode))

    def _scoped_prefix(self, *, split: bool = False) -> list[str]:
        scope = (self.unit, self.manager_env["DBUS_SESSION_BUS_ADDRESS"]) if self._use_scope else None
        return _exec_prefix(split=split, scope=scope)

    async def _record_scope(self) -> None:
        if not await _scope_inactive(self.unit, self.manager_env, 1.0):
            raise RuntimeError("The requested scope is already active or the user manager is unavailable")
        pid = os.getpid()
        starttime = _process_starttime(pid)
        if starttime is None:
            raise RuntimeError("could not read the supervisor's process identity")
        write_json_atomic(self.ledger_path, {
            "boot_id": self.boot_id, "token": self.token, "unit": self.unit, "pid": pid, "starttime": starttime,
        })
        self._owns_ledger = True

    async def _start_dbus(self, env: dict[str, str]) -> None:
        command = [
            *_exec_prefix(), "dbus-daemon", "--session", "--nofork", "--nopidfile", f"--address={self.bus_address}",
        ]
        if self._use_scope:
            self._scope_started = True
            # systemd-run uses the outer manager to create the scope and execs the daemon in it.
            command = [
                "systemd-run", "--user", "--scope", "--quiet", "--collect", f"--unit={self.unit}",
                "--property=Delegate=yes", "--property=TimeoutStopSec=600ms",
                f"--setenv=DBUS_SESSION_BUS_ADDRESS={self.bus_address}", "--", *command,
            ]
            env = dict(env, DBUS_SESSION_BUS_ADDRESS=self.manager_env["DBUS_SESSION_BUS_ADDRESS"])
        await self._spawn("dbus", command, env)
        if not await _wait_until(lambda: _is_type(self.bus_path, stat.S_ISSOCK), 3.0):
            raise RuntimeError("The private session bus did not start")

    def _prepare_overlay(self) -> InputEnvironment:
        input_env = prepare_session_input(self.session_dir, self.spec.options.input)
        defaults_dir = stage_kwin_config(input_env.overlay)
        # Keep rendering defaults below user and system settings, including live edits.
        for env in (input_env.session_env, input_env.kwin_env):
            env["XDG_CONFIG_DIRS"] += os.pathsep + str(defaults_dir)
        # These session settings also apply when a user startkderc is present.
        (input_env.overlay / "startkderc").write_text(
            "[General]\nsystemdBoot[$i]=false\n\n[WaitForDrKonqi]\nEnabled[$i]=false\n",
            encoding="utf-8", newline="\n",
        )
        return input_env

    def _stage_scripts(self) -> tuple[Path, Path, Path]:
        gate = self.session_dir / "session_gate.py"
        shutil.copyfile(_GATE, gate)
        gate.chmod(0o700)
        fifo = self.session_dir / "gate.fifo"
        os.mkfifo(fifo, 0o600)
        self._fifo_fd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK | os.O_NOFOLLOW)
        shim_dir = self.session_dir / "shim-bin"
        shim_dir.mkdir(mode=0o700)
        shim = shim_dir / "kwin_wayland_wrapper"
        shim.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "sys.dont_write_bytecode = True\n"
            f"sys.path.insert(0, {str(_LINUX_DIR)!r})\n"
            "from profiles.plasma_wayland import _run_kwin_wrapper\n"
            "sys.exit(_run_kwin_wrapper())\n",
            encoding="utf-8", newline="\n",
        )
        shim.chmod(0o700)
        return gate, fifo, shim_dir

    async def _start_kwin(
        self, context: SessionContext, env: dict[str, str], gate: Path,
    ) -> tuple[asyncio.subprocess.Process, str | None, Path | None]:
        primary = await _supports_xwayland_fd()
        command = [*self._scoped_prefix(split=not primary), *self.profile.build_command(context),
                   "--exit-with-session", str(gate)]
        self._owns_wayland = True
        if not primary:
            return await self._spawn("kwin", command, env), None, None
        display, listener = reserve_xwayland_socket()
        with listener:
            authority = self.session_dir / "Xauthority"
            write_xauthority(authority, display)
            fd = listener.fileno()
            command.extend((
                "--xwayland-display", display, "--xwayland-fd", str(fd), "--xwayland-xauthority", str(authority),
            ))
            kwin = await self._spawn("kwin", command, env, pass_fds=(fd,))
        return kwin, display, authority

    def _read_gate(self, path: Path, display: str | None, authority: Path | None) -> tuple[str, Path | None]:
        gate = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(gate, dict):
            raise RuntimeError("Invalid KWin session gate report")
        x11, xauth = gate.get("DISPLAY"), gate.get("XAUTHORITY")
        if (
            gate.get("WAYLAND_DISPLAY") != self.wayland_display or gate.get("uid") != os.getuid()
            or type(gate.get("pid")) is not int or gate["pid"] <= 1
            or not isinstance(x11, str) or not _DISPLAY_KEY.fullmatch(x11)
            or not isinstance(xauth, str) or (xauth and not Path(xauth).is_absolute())
            or (display is not None and x11 != display) or (authority is not None and Path(xauth) != authority)
        ):
            raise RuntimeError("KWin session gate returned mismatched display endpoints")
        return x11, Path(xauth) if xauth else None

    async def _start(self, events: SessionEvents) -> None:
        await events.phase_progress("checking_env", "Preparing the private Plasma session")
        if self._use_scope:
            await self._record_scope()
        self.session_dir.mkdir(mode=0o700)
        self._owns_dir = True
        input_env = self._prepare_overlay()
        gate, fifo, shim_dir = self._stage_scripts()
        gate_out = self.session_dir / "gate.json"
        context = SessionContext(
            self.token, self.spec.display, self.runtime_dir, self.spec.options.bidirectional_clipboard,
            self.spec.options.clipboard_fallback, self.spec.options.linux_ime,
        )
        base_env = dict(
            self.profile._session_env(context), **input_env.session_env, DBUS_SESSION_BUS_ADDRESS=self.bus_address,
        )
        await events.phase_progress("waiting_wslg", "Waiting for WSLg audio")
        if not await _wait_until(lambda: _is_type(PULSE_SOCKET, stat.S_ISSOCK), _PULSE_WAIT):
            events.diagnostic("WSLg PulseServer is unavailable; audio may start later")
        await events.phase_progress("starting_dbus", "Starting the private session bus")
        await self._start_dbus(base_env)
        await events.phase_progress("launching_kwin", "Starting the nested KWin compositor")
        tagger = await self._spawn(
            "tagger", [*_exec_prefix(), sys.executable, str(_X11_WINDOW), "--title", context.window_marker],
            _clean_env(), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        )
        assert tagger.stdin is not None and tagger.stdout is not None
        if await asyncio.wait_for(tagger.stdout.readline(), 3.0) != b"snapshot\n":
            raise RuntimeError("Could not snapshot WSLg windows")
        kwin_env = dict(
            base_env, **input_env.kwin_env, WSLDESK_GATE_OUT=str(gate_out), WSLDESK_GATE_FIFO=str(fifo),
        )
        kwin, display, authority = await self._start_kwin(context, kwin_env, gate)
        tagger.stdin.write(f"{kwin.pid}\n".encode("ascii"))
        await tagger.stdin.drain()
        tagger.stdin.close()
        if not await _wait_until(gate_out.is_file, 12.0):
            raise RuntimeError("KWin did not report its session display endpoints")
        inner_display, inner_auth = self._read_gate(gate_out, display, authority)
        if await asyncio.wait_for(tagger.stdout.readline(), 3.0) != b"tagged\n":
            raise RuntimeError("Could not verify the KWin title on WSLg")
        if not self.profile.verify_ready(context):
            raise RuntimeError("The private KWin Wayland socket is unavailable")
        await events.compositor_spawned(inner_display)

        inner_context = SessionContext(
            self.token, self.spec.display, self.runtime_dir, linux_ime=self.spec.options.linux_ime,
            inner_x11_display=inner_display, inner_xauthority=inner_auth,
        )
        env = dict(
            self.profile.build_env(inner_context), **input_env.session_env, DBUS_SESSION_BUS_ADDRESS=self.bus_address,
        )
        if inner_auth is None:
            # Older KWin's private Xwayland socket has no session Xauthority file.
            env["XAUTHORITY"] = ""
        env["PATH"] = f"{shim_dir}:{env.get('PATH', os.defpath)}"
        self._inner_env = env
        result = await _capture(_activation_command(env), env=env)
        if result is None or result.returncode:
            raise RuntimeError("Could not set the private D-Bus activation environment")
        await events.phase_progress("configuring_display", "Applying the Windows display scale")
        if not (await self._configure_display(self.spec.display)).applied:
            raise RuntimeError("KWin display scale did not converge")
        await events.phase_progress("starting_plasma", "Starting Plasma on the private Wayland session")
        starttime = _process_starttime(kwin.pid)
        if starttime is None:
            raise RuntimeError("KWin exited before Plasma startup")
        plasma_env = dict(env, WSLDESK_PRIMARY_KWIN_PID=str(kwin.pid), WSLDESK_PRIMARY_KWIN_STARTTIME=str(starttime))
        await self._spawn("plasma", [*self._scoped_prefix(), "/usr/bin/plasma_session"], plasma_env)
        await events.phase_progress("starting_clipboard", "Connecting the clipboard endpoints")

        async def report_clipboard(status: ClipboardStatus, reason: str | None) -> None:
            if not self._stopping:
                await events.clipboard_status(status, reason)

        self._clipboard = ClipboardBridge(
            X11XFixesEndpoint(":0"), ExtDataControlEndpoint(self.wayland_display, runtime_dir=self.runtime_dir),
            on_status=report_clipboard, enabled=_clipboard_enabled(self.spec.options),
        )
        await self._clipboard.start()
        await events.phase_progress("waiting_plasma", "Waiting for the Plasma shell")
        if not await self._wait_for_plasma():
            raise RuntimeError("Plasma did not own org.kde.plasmashell on the private bus")
        if any(shortcut_enabled(self.spec.options.input, action) for action in ("launcher_activate", "task_switch_next")):
            available = await asyncio.to_thread(probe_shortcuts, self.bus_address)
            wanted = {
                action for action in ("launcher_activate", "task_switch_next", "task_switch_previous")
                if shortcut_enabled(self.spec.options.input, action)
            }
            if wanted - available:
                events.diagnostic("Some private KGlobalAccel shortcut routes are unavailable")
        if not (await self._configure_display(self.spec.display)).applied:
            raise RuntimeError("KWin display dimensions or scale did not match after Plasma initialized")
        self._ready = True
        await events.session_ready(self.spec.display_revision, self.spec.options.input)

    async def _wait_for_plasma(self) -> bool:
        clock = asyncio.get_running_loop().time
        deadline = clock() + 14
        while clock() < deadline:
            result = await _capture([
                "busctl", f"--address={self.bus_address}", "call", "org.freedesktop.DBus",
                "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", "s", "org.kde.plasmashell",
            ], env=self._inner_env, timeout=min(1.0, deadline - clock()))
            if result and result.returncode == 0 and result.stdout.strip() == "b true":
                return True
            await asyncio.sleep(_POLL)
        return False

    async def _configure_display(self, display: DisplayMetrics, *, resize: bool = False) -> DisplayUpdate:
        assert self._inner_env is not None
        env = dict(self._inner_env, LC_ALL="C.UTF-8")
        size = display.physical_width, display.physical_height
        clock = asyncio.get_running_loop().time
        deadline = clock() + _DISPLAY_WAIT
        mode_sent = scale_sent = mode_matches = False
        while not self._stopping and clock() < deadline:
            result = await _capture(["kscreen-doctor", "-o"], env=env, timeout=deadline - clock())
            if result and result.returncode == 0:
                outputs = _parse_outputs(result.stdout)
                output = next((o for o in outputs if o.active_mode == size), None)
                mode_matches = output is not None
                if output is not None:
                    if output.scale is not None and math.isclose(output.scale, display.scale_factor, abs_tol=0.001):
                        return DisplayUpdate(True)
                    if not scale_sent:
                        setting = f"output.{output.id}.scale.{display.scale_factor:.8g}"
                        changed = await _capture(["kscreen-doctor", setting], env=env, timeout=deadline - clock())
                        if changed is None or changed.returncode:
                            return DisplayUpdate(False)
                        scale_sent = True
                elif resize and not mode_sent:
                    mode = next((
                        (output.id, mode_id) for output in outputs for mode_id, width, height in output.modes
                        if mode_id is not None and (width, height) == size
                    ), None)
                    if mode is not None:
                        output_id, mode_id = mode
                        await _capture(
                            ["kscreen-doctor", f"output.{output_id}.mode.{mode_id}"], env=env, timeout=deadline - clock(),
                        )
                        mode_sent = True
            await asyncio.sleep(min(_POLL, max(0, deadline - clock())))
        # On WSLg the windowed backend often offers only the current native mode.
        return DisplayUpdate(False, requires_restart=resize and not mode_matches and not self._stopping)

    async def update_display(self, revision: int, display: DisplayMetrics) -> DisplayUpdate:
        async with self._display_lock:
            if not self._ready or self._stopping or revision <= self._display_revision:
                return DisplayUpdate(False)
            self._display_revision = revision
            size = display.physical_width, display.physical_height
            result = await self._configure_display(display, resize=size != self._physical_size)
            if result.applied:
                self._physical_size = size
            return result

    async def activate_shortcut(self, action: ShortcutAction) -> bool:
        if not self._ready or self._stopping or not shortcut_enabled(self.spec.options.input, action):
            return False
        return await asyncio.to_thread(activate_shortcut, self.token, self.token, action, self.bus_address, True)

    async def _classify_exit(self, name: str, code: int) -> SessionExit:
        kwin = self._processes.get("kwin")
        if kwin is not None:
            if name == "plasma" and code == 0 and kwin.returncode is None and not self._stopping:
                await _wait_until(lambda: kwin.returncode is not None, 1.5)
            if kwin.returncode == 0 and not self._stopping:
                return SessionExit("logout", 0)
        if name == "kwin":
            reason: ExitReason = "kwin"
        elif name == "plasma":
            reason = "plasma"
        else:
            reason = "kwin" if self._ready else "bootstrap"
        return SessionExit(reason, code)

    async def run(self, events: SessionEvents) -> SessionExit:
        if not self._prepared or self._stopping or self._startup is not None:
            raise RpcFault(INVALID_STATE, "Session must be prepared before it can run")
        self._events = events
        self._child_exit = asyncio.get_running_loop().create_future()
        self._startup = asyncio.create_task(self._start(events))
        try:
            finished, _ = await asyncio.wait((self._startup, self._child_exit), return_when=asyncio.FIRST_COMPLETED)
            if self._startup in finished and not self._stopping and not self._child_exit.done():
                self._startup.result()
            outcome = await self._classify_exit(*(await self._child_exit))
        except asyncio.CancelledError:
            self._begin_shutdown()
            raise
        except (OSError, RuntimeError, ValueError, asyncio.TimeoutError) as error:
            events.diagnostic(f"Plasma startup failed: {error}")
            outcome = SessionExit("bootstrap" if not self._ready else "kwin")
        await self.shutdown()
        return outcome

    def _begin_shutdown(self) -> asyncio.Task:
        if self._cleanup is None:
            self._stopping = True
            self._cleanup = asyncio.create_task(self._teardown())
        return self._cleanup

    async def shutdown(self) -> None:
        await asyncio.shield(self._begin_shutdown())

    def _close_gate(self) -> None:
        if self._fifo_fd is not None:
            fifo, self._fifo_fd = self._fifo_fd, None
            os.close(fifo)

    async def _teardown(self) -> None:
        failure = None
        clipboard_stop = None
        try:
            pending = [task for task in (self._admission, self._startup) if task is not None]
            for task in pending:
                if not task.done():
                    task.cancel()
            await asyncio.gather(*pending, return_exceptions=True)
            if self._clipboard is not None:
                clipboard_stop = asyncio.create_task(self._clipboard.stop())
                await asyncio.wait((clipboard_stop,), timeout=0.5)
            self._close_gate()
            await asyncio.gather(
                _stop_process(self._processes.get("plasma"), 2.0, group=True),
                _stop_process(self._processes.get("kwin"), 2.0, group=True, graceful=True),
                _stop_process(self._processes.get("tagger"), 0.5),
            )
            await _stop_process(self._processes.get("dbus"), 0.5)
            if self._scope_started and not await _stop_scope(self.unit, self.manager_env):
                failure = RuntimeError("The session scope could not be reaped")
        finally:
            if self._child_exit is not None and not self._child_exit.done():
                self._child_exit.set_result(("kwin", -signal.SIGTERM))
            # Give endpoint close its own kill fallback while the process scope is stopping.
            if clipboard_stop is not None:
                done, _ = await asyncio.wait((clipboard_stop,), timeout=0.2)
                if not done:
                    clipboard_stop.cancel()
                await asyncio.gather(clipboard_stop, return_exceptions=True)
            children = self._monitors + self._drains
            for task in children:
                if not task.done():
                    task.cancel()
            try:
                await asyncio.gather(*children, return_exceptions=True)
                if self._owns_wayland:
                    for path in self._wayland_paths():
                        path.unlink(missing_ok=True)
                if self._owns_dir:
                    shutil.rmtree(self.session_dir)
                if self._owns_ledger and failure is None:
                    self.ledger_path.unlink(missing_ok=True)
            finally:
                self._release_lock()
        if failure is not None:
            raise failure


PROFILE = PlasmaWaylandProfile()
