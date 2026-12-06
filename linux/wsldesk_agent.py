#!/usr/bin/env python3
"""WSL desktop agent. Stdout carries only flushed UTF-8 JSON-RPC frames."""

from __future__ import annotations

import argparse
import asyncio
from collections import deque
from collections.abc import Callable, Iterator
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
from enum import Enum
import getpass
import json
import math
import os
from pathlib import Path
import re
import signal
import sys
import threading
from typing import Any, BinaryIO, Literal, NoReturn, Protocol, TYPE_CHECKING, cast

if TYPE_CHECKING:
    from profiles import CheckItem, DesktopProfile, DisplayMetrics


PROTOCOL_VERSION = 1
AGENT_VERSION = "0.1.0"
JSONRPC_VERSION = "2.0"
MAX_FRAME_BYTES = 128 * 1024
MAX_LOG_TAIL_LINES = 30
MAX_LOG_LINE_BYTES = 512
READ_CHUNK_BYTES = 8192
STDIN_QUEUE_SIZE = 32

PARSE_ERROR = -32700
INVALID_REQUEST = -32600
METHOD_NOT_FOUND = -32601
INVALID_PARAMS = -32602
INTERNAL_ERROR = -32603
VERSION_MISMATCH = -32000
PREFLIGHT_BLOCKED = -32001
PROFILE_UNAVAILABLE = -32002
SESSION_CONFLICT = -32003
INVALID_STATE = -32004
ACTION_UNAVAILABLE = -32005

RpcId = int | str | None
JsonObject = dict[str, Any]
AltTabRoute = Literal["f19", "f14", "kglobalaccel", "native"]
SuperKeyRoute = Literal["f24", "launcher_dbus", "native"]
ShortcutAction = Literal["task_switch_next", "task_switch_previous", "launcher_activate"]
ClipboardStatus = Literal["disabled", "ready", "degraded"]
ExitReason = Literal["bootstrap", "kwin", "xwayland", "plasma", "logout"]


@dataclass(frozen=True)
class SessionInput:
    alt_tab: AltTabRoute = "f19"
    super_key: SuperKeyRoute = "f24"


@dataclass(frozen=True)
class SessionOptions:
    bidirectional_clipboard: bool = True
    clipboard_fallback: str = "auto"
    linux_ime: str = "fcitx5"
    input: SessionInput = SessionInput()


@dataclass(frozen=True)
class SessionSpec:
    window_token: str
    display: DisplayMetrics
    display_revision: int
    options: SessionOptions


@dataclass(frozen=True)
class DisplayUpdate:
    applied: bool
    requires_restart: bool = False


@dataclass(frozen=True)
class SessionExit:
    reason: ExitReason
    exit_code: int | None = None


class SessionRuntime(Protocol):
    """Expose as DesktopProfile.session_runtime. The factory only builds an object."""

    async def preflight(self, options: SessionOptions) -> list[CheckItem]:
        """Run read-only checks with the normalized session options."""
        ...

    def create_session(self, spec: SessionSpec) -> SessionHandle: ...


class SessionHandle(Protocol):
    """One generation. Use asyncio for waits and keep resources owned across cancellation."""

    wayland_display: str

    async def prepare(self, *, preflight_checks: list[CheckItem] | None = None) -> None:
        """Reserve the external lock and perform pre-ack admission checks.

        If supplied, reuse the preflight checks run for this session's options.
        Raise RpcFault(SESSION_CONFLICT, ...) for a held lock or
        RpcFault(PREFLIGHT_BLOCKED, ..., preflight_result) for missing requirements.
        """
        ...

    async def run(self, events: SessionEvents) -> SessionExit:
        """Start and supervise the session after the RPC response is flushed."""
        ...

    async def update_display(self, revision: int, display: DisplayMetrics) -> DisplayUpdate:
        """Apply one revision and report the observed result."""
        ...

    async def activate_shortcut(self, action: ShortcutAction) -> bool: ...

    async def shutdown(self) -> None:
        """Reap partially acquired or running resources, including the scope and lock."""
        ...


class RpcFault(Exception):
    def __init__(self, code: int, message: str, data: JsonObject | None = None) -> None:
        super().__init__(message)
        self.code = code
        self.data = data


class FrameTooLarge(ValueError):
    def __init__(self) -> None:
        super().__init__("JSON-RPC frame exceeds 128 KiB")


def log(level: str, event: str, **fields: object) -> None:
    diagnostic = {
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "level": level,
        "event": event,
        **fields,
    }
    try:
        print(json.dumps(diagnostic, separators=(",", ":"), ensure_ascii=True), file=sys.stderr, flush=True)
    except OSError:
        pass


def error_response(rpc_id: RpcId, fault: RpcFault) -> JsonObject:
    error = {"code": fault.code, "message": str(fault)}
    if fault.data is not None:
        error["data"] = fault.data
    return {"jsonrpc": JSONRPC_VERSION, "id": rpc_id, "error": error}


def _invalid_constant(value: str) -> NoReturn:
    raise ValueError(f"{value} is not valid JSON")


def decode_line(raw: bytes) -> object:
    if len(raw) > MAX_FRAME_BYTES:
        raise FrameTooLarge()
    message = json.loads(raw.decode("utf-8"), parse_constant=_invalid_constant)
    if b"\\u" in raw:
        # json.loads accepts escaped lone surrogates, which are invalid UTF-8 strings.
        json.dumps(message, ensure_ascii=False).encode("utf-8")
    return message


def encode_line(message: object) -> bytes:
    wire = (json.dumps(message, ensure_ascii=False, separators=(",", ":"), allow_nan=False) + "\n").encode("utf-8")
    if len(wire) > MAX_FRAME_BYTES:
        raise FrameTooLarge()
    return wire


class _LineBuffer:
    """Split chunks into bounded lines. None represents one discarded oversize line."""

    def __init__(self, limit: int) -> None:
        self.limit = limit
        self.line = bytearray()
        self.discarding = False

    def feed(self, chunk: bytes) -> Iterator[bytes | None]:
        parts = chunk.split(b"\n")
        for index, part in enumerate(parts):
            ended = index < len(parts) - 1
            if not self.discarding:
                if len(self.line) + len(part) + ended > self.limit:
                    self.line.clear()
                    self.discarding = True
                    yield None
                else:
                    self.line.extend(part)
                    if ended:
                        self.line.append(10)
                        yield bytes(self.line)
                        self.line.clear()
            if ended:
                self.discarding = False


class _InputEnd(Enum):
    EOF = "stdin_eof"
    ERROR = "stdin_error"


def _read_stdin(
    stdin: BinaryIO, put: Callable[[bytes | None | _InputEnd], bool], stopped: threading.Event,
) -> None:
    buffer = _LineBuffer(MAX_FRAME_BYTES)
    read = getattr(stdin, "read1", stdin.read)
    try:
        while not stopped.is_set():
            chunk = read(READ_CHUNK_BYTES)
            if not chunk:
                if buffer.line and not put(bytes(buffer.line)):
                    return
                put(_InputEnd.EOF)
                return
            for line in buffer.feed(chunk):
                if not put(line):
                    return
    except (OSError, ValueError):
        put(_InputEnd.ERROR)


class _Writer:
    def __init__(self, stdout: BinaryIO) -> None:
        self.stdout = stdout
        self.lock = asyncio.Lock()

    async def write(self, message: object) -> None:
        wire = memoryview(encode_line(message))
        async with self.lock:
            while wire:
                written = self.stdout.write(wire)
                if not written:
                    raise BrokenPipeError("stdout stopped accepting bytes")
                wire = wire[written:]
            self.stdout.flush()


def checked_fields(
    params: object, required: tuple[str, ...] = (), optional: tuple[str, ...] = (),
) -> JsonObject:
    if not isinstance(params, dict):
        raise RpcFault(INVALID_PARAMS, "Named params must be a JSON object")
    if set(required) - params.keys() or params.keys() - set(required) - set(optional):
        raise RpcFault(INVALID_PARAMS, "Unexpected params fields")
    return params


def uint(value: object, field: str, bits: int = 32) -> int:
    if type(value) is not int or not 0 <= value < 2**bits:
        raise RpcFault(INVALID_PARAMS, f"{field} must be an unsigned {bits}-bit integer")
    return value


def display_metrics(value: object) -> DisplayMetrics:
    from profiles import DisplayMetrics

    fields = checked_fields(value, ("physical_width", "physical_height", "scale_factor"))
    width = uint(fields["physical_width"], "physical_width")
    height = uint(fields["physical_height"], "physical_height")
    if not width or not height:
        raise RpcFault(INVALID_PARAMS, "physical dimensions must be positive")
    try:
        scale = float(fields["scale_factor"]) if type(fields["scale_factor"]) in (int, float) else 0.0
    except OverflowError:
        scale = 0.0
    if not math.isfinite(scale) or scale <= 0:
        raise RpcFault(INVALID_PARAMS, "scale_factor must be finite and positive")
    return DisplayMetrics(width, height, scale)


def window_token(value: object) -> str:
    if not isinstance(value, str) or not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", value):
        raise RpcFault(INVALID_PARAMS, "window_token must have 1 to 64 ASCII letters, digits, hyphens or underscores")
    return value


def _session_options(clipboard: object, ime: object, input: object) -> SessionOptions:
    clipboard_fields = checked_fields(clipboard, optional=("bidirectional_sync", "fallback_bridge"))
    sync = clipboard_fields.get("bidirectional_sync", True)
    fallback = clipboard_fields.get("fallback_bridge", "auto")
    if type(sync) is not bool or fallback not in ("auto", "always", "off"):
        raise RpcFault(INVALID_PARAMS, "Invalid clipboard options")
    linux_ime = checked_fields(ime, optional=("linux_ime",)).get("linux_ime", "fcitx5")
    if linux_ime not in ("fcitx5", "ibus", "none"):
        raise RpcFault(INVALID_PARAMS, "Invalid Linux input method")
    input_fields = checked_fields({} if input is None else input, optional=("alt_tab", "super_key"))
    alt_tab = input_fields.get("alt_tab", "f19")
    super_key = input_fields.get("super_key", "f24")
    if alt_tab not in ("f19", "f14", "kglobalaccel", "native") or super_key not in ("f24", "launcher_dbus", "native"):
        raise RpcFault(INVALID_PARAMS, "Invalid input route")
    return SessionOptions(sync, fallback, linux_ime, SessionInput(alt_tab, super_key))


def _hello_diagnostics() -> JsonObject:
    diagnostics: JsonObject = {}
    if hasattr(os, "getuid"):
        diagnostics["uid"] = os.getuid()
    try:
        diagnostics["username"] = getpass.getuser()
    except (OSError, KeyError, ImportError):
        pass
    try:
        diagnostics["systemd_running"] = Path("/proc/1/comm").read_bytes().strip() == b"systemd"
    except OSError:
        diagnostics["systemd_running"] = False
    return diagnostics


def _profile_lookup(name: str) -> DesktopProfile:
    # Defer the registry import so profiles can import the runtime interface.
    from profiles import get_profile

    return get_profile(name)


_SENSITIVE_DIAGNOSTIC = re.compile(
    r"(?<![a-z0-9_-])(?:password|passwd|authorization|bearer|secret|token|api[_-]key|"
    r"access[_-]token|refresh[_-]token|cookie|private_key|clipboard_(?:data|text|content|payload)|"
    r"keystrokes)(?![a-z0-9_-])",
    re.ASCII | re.IGNORECASE,
)
_LOG_CONTROL = re.compile(r"[\x00-\x1f\x7f-\x9f\u2028\u2029]")


def _sanitize_log_line(line: str) -> str:
    sanitized = _LOG_CONTROL.sub(" ", line)
    if _SENSITIVE_DIAGNOSTIC.search(sanitized):
        return "[redacted]"
    return sanitized.encode("utf-8", "replace")[:MAX_LOG_LINE_BYTES].decode("utf-8", "ignore")


@dataclass
class _DisplayRequest:
    revision: int
    display: DisplayMetrics
    result: asyncio.Future[DisplayUpdate | RpcFault] | None

    def resolve(self, outcome: DisplayUpdate | RpcFault) -> None:
        if self.result is not None and not self.result.done():
            self.result.set_result(outcome)


@dataclass
class _Session:
    spec: SessionSpec
    latest_revision: int
    handle: SessionHandle | None = None
    admission: asyncio.Task[None] | None = None
    supervisor: asyncio.Task[None] | None = None
    cleanup: asyncio.Task[bool] | None = None
    input: SessionInput | None = None
    pending_display: _DisplayRequest | None = None
    display_worker: asyncio.Task[None] | None = None
    shortcuts: set[asyncio.Task[bool]] = field(default_factory=set)
    log_tail: deque[str] = field(default_factory=lambda: deque(maxlen=MAX_LOG_TAIL_LINES))


class SessionEvents:
    """Session callbacks. Pass only diagnostic text to the log methods."""

    def __init__(self, agent: Agent, session: _Session) -> None:
        self._agent = agent
        self._session = session

    async def phase_progress(self, phase: str, message: str) -> None:
        await self._agent._session_event(self._session, "phase_progress", phase=phase, message=message)

    async def compositor_spawned(self, x11_display: str | None = None) -> None:
        handle = self._session.handle
        assert handle is not None
        await self._agent._session_event(
            self._session, "compositor_spawned", wayland_display=handle.wayland_display, x11_display=x11_display,
        )

    async def session_ready(self, display_revision: int, input: SessionInput) -> None:
        if self._session.input is None and await self._agent._session_event(
            self._session, "session_ready", display_revision=display_revision, input=asdict(input),
        ):
            self._session.input = input
            self._agent._schedule_display(self._session)

    async def clipboard_status(self, status: ClipboardStatus, reason: str | None = None) -> None:
        fields = {"status": status}
        if reason is not None:
            fields["reason"] = reason
        await self._agent._session_event(self._session, "clipboard_status", **fields)

    def diagnostic(self, line: str) -> None:
        self._session.log_tail.append(_sanitize_log_line(line))

    async def drain_stderr(self, stream: asyncio.StreamReader) -> None:
        """Continuously drain a child's diagnostic-only PIPE into the bounded exit tail."""
        buffer = _LineBuffer(READ_CHUNK_BYTES)
        while chunk := await stream.read(READ_CHUNK_BYTES):
            for line in buffer.feed(chunk):
                if line is None:
                    self.diagnostic("[oversized diagnostic omitted]")
                else:
                    self.diagnostic(line.removesuffix(b"\n").decode("utf-8", "replace"))
            await asyncio.sleep(0)
        if buffer.line:
            self.diagnostic(buffer.line.decode("utf-8", "replace"))


class Agent:
    def __init__(
        self, stdout: BinaryIO, profile_lookup: Callable[[str], DesktopProfile] = _profile_lookup,
    ) -> None:
        self.writer = _Writer(stdout)
        self.profile_lookup = profile_lookup
        self.diagnostics = _hello_diagnostics()
        self.session_id: str | None = None
        self.session: _Session | None = None
        self.stop_requested = asyncio.Event()
        self.stop_reason: str | None = None
        self.shutdown_frame: asyncio.Task[None] | None = None
        self._legacy_preflights: dict[str, asyncio.Future[list[CheckItem] | Exception]] = {}

    def stop(self, reason: str) -> None:
        if not self.stop_requested.is_set():
            self.stop_reason = reason
            self.stop_requested.set()

    async def close(self) -> bool:
        if self.session is not None:
            return await asyncio.shield(self._begin_cleanup(self.session))
        return True

    async def handle_frame(self, raw: bytes | None) -> None:
        flushed = asyncio.get_running_loop().create_future()
        sent = False
        try:
            if raw is not None and not raw.strip() and len(raw) <= MAX_FRAME_BYTES:
                return
            try:
                if raw is None:
                    raise FrameTooLarge()
                message = decode_line(raw)
            except FrameTooLarge as error:
                response = error_response(None, RpcFault(PARSE_ERROR, str(error)))
            except (ValueError, RecursionError):
                response = error_response(None, RpcFault(PARSE_ERROR, "Parse error"))
            else:
                if isinstance(message, list) and message:
                    replies = [reply for item in message if (reply := await self._handle(item, flushed)) is not None]
                    response = replies or None
                else:
                    response = await self._handle(message, flushed)
            if response is not None:
                sent = await self._write_response(response)
        finally:
            flushed.set_result(sent)

    async def _write_response(self, response: JsonObject | list[JsonObject]) -> bool:
        try:
            return await self._write(response)
        except (TypeError, ValueError, RecursionError) as error:
            fault = RpcFault(INTERNAL_ERROR, str(error) if isinstance(error, FrameTooLarge) else "Internal error")
            rpc_id = response.get("id") if isinstance(response, dict) else None
            try:
                await self._write(error_response(rpc_id, fault))
            except FrameTooLarge:
                await self._write(error_response(None, fault))
            return False

    async def _write(self, message: object) -> bool:
        try:
            await self.writer.write(message)
        except OSError:
            self.stop("stdout_closed")
            return False
        return True

    async def _handle(self, request: object, flushed: asyncio.Future[bool]) -> JsonObject | None:
        if not isinstance(request, dict):
            return error_response(None, RpcFault(INVALID_REQUEST, "Invalid Request"))
        rpc_id = request.get("id")
        id_valid = (
            rpc_id is None or isinstance(rpc_id, str)
            or (type(rpc_id) is int and -(2**63) <= rpc_id < 2**63)
        )
        if (
            request.get("jsonrpc") != JSONRPC_VERSION
            or not isinstance(request.get("method"), str)
            or ("params" in request and not isinstance(request["params"], (dict, list)))
            or not id_valid
        ):
            return error_response(None, RpcFault(INVALID_REQUEST, "Invalid Request"))
        notification = "id" not in request
        method = request["method"]
        if notification and method == "start_session":
            # A session requires a response that can release its notification gate.
            return None
        try:
            result = await self._dispatch(method, request.get("params", {}), flushed)
        except RpcFault as fault:
            return None if notification else error_response(rpc_id, fault)
        except Exception as error:
            log("error", "rpc_failed", error_type=type(error).__name__)
            return None if notification else error_response(rpc_id, RpcFault(INTERNAL_ERROR, "Internal error"))
        return None if notification else {"jsonrpc": JSONRPC_VERSION, "id": rpc_id, "result": result}

    async def _dispatch(self, method: str, params: object, flushed: asyncio.Future[bool]) -> JsonObject:
        if method == "hello":
            fields = checked_fields(params, ("protocol_version", "session_id"))
            version = uint(fields["protocol_version"], "protocol_version")
            session_id = fields["session_id"]
            if not isinstance(session_id, str) or not session_id.strip():
                raise RpcFault(INVALID_PARAMS, "session_id must be nonempty")
            if version != PROTOCOL_VERSION:
                raise RpcFault(VERSION_MISMATCH, "Protocol version mismatch", {"supported": PROTOCOL_VERSION})
            self.session_id = session_id
            return {
                "protocol_version": PROTOCOL_VERSION, "session_id": session_id,
                "agent_version": AGENT_VERSION, **self.diagnostics,
            }
        if method == "ping":
            checked_fields(params)
            return {"alive": True}
        if method == "shutdown":
            checked_fields(params)
            if not self.stop_requested.is_set():
                self.shutdown_frame = asyncio.current_task()
                self.stop("shutdown")
            if not await self.close():
                raise RpcFault(INTERNAL_ERROR, "Session cleanup failed")
            return {"stopped": True}
        if method == "preflight":
            fields = checked_fields(params, ("profile",), ("clipboard", "ime", "input"))
            profile = self._profile(fields["profile"])
            options = _session_options(
                {} if fields.get("clipboard") is None else fields["clipboard"],
                {} if fields.get("ime") is None else fields["ime"], fields.get("input"),
            )
            self._require_hello()
            result, _ = await self._preflight(profile, getattr(profile, "session_runtime", None), options)
            return result
        if method == "start_session":
            fields = checked_fields(
                params, ("profile", "window_token", "display", "clipboard", "ime"), ("input", "display_revision"),
            )
            profile = self._profile(fields["profile"])
            spec = SessionSpec(
                window_token(fields["window_token"]), display_metrics(fields["display"]),
                uint(fields.get("display_revision", 0), "display_revision", 64),
                _session_options(fields["clipboard"], fields["ime"], fields.get("input")),
            )
            return await self._start_session(profile, spec, flushed)
        if method == "update_display":
            fields = checked_fields(params, ("window_token", "revision", "display"))
            token = window_token(fields["window_token"])
            revision = uint(fields["revision"], "revision", 64)
            display = display_metrics(fields["display"])
            return await self._update_display(self._active_session(token), revision, display)
        if method == "activate_shortcut":
            fields = checked_fields(params, ("window_token", "action"))
            token = window_token(fields["window_token"])
            action = fields["action"]
            if action not in ("task_switch_next", "task_switch_previous", "launcher_activate"):
                raise RpcFault(INVALID_PARAMS, "Unknown shortcut action")
            return await self._activate_shortcut(self._active_session(token), action)
        raise RpcFault(METHOD_NOT_FOUND, "Method not found")

    def _profile(self, name: object) -> DesktopProfile:
        if not isinstance(name, str):
            raise RpcFault(INVALID_PARAMS, "profile must be a registered profile name")
        try:
            return self.profile_lookup(name)
        except KeyError:
            raise RpcFault(INVALID_PARAMS, "Unknown profile") from None

    def _require_hello(self) -> None:
        if self.session_id is None:
            raise RpcFault(INVALID_STATE, "hello must be completed first")

    async def _legacy_checks(self, profile: DesktopProfile) -> list[CheckItem]:
        future = self._legacy_preflights.get(profile.name)
        if future is None or future.done():
            loop = asyncio.get_running_loop()
            future = loop.create_future()
            self._legacy_preflights[profile.name] = future

            def check() -> None:
                try:
                    result = profile.preflight()
                except Exception as error:
                    result = error
                try:
                    loop.call_soon_threadsafe(future.set_result, result)
                except RuntimeError:
                    pass  # The connection closed while a read-only check was running.

            threading.Thread(target=check, name="wsldesk-legacy-preflight", daemon=True).start()
        result = await asyncio.shield(future)
        if isinstance(result, Exception):
            raise result
        return result

    async def _preflight(
        self, profile: DesktopProfile, runtime: SessionRuntime | None, options: SessionOptions,
    ) -> tuple[JsonObject, list[CheckItem]]:
        checks = await self._legacy_checks(profile) if runtime is None else await runtime.preflight(options)
        items = [check.to_wire() for check in checks]
        ready = profile.available and all(check.status != "missing_required" for check in checks)
        if ready and runtime is None:
            items.append({
                "id": "session_runtime", "status": "missing_required",
                "message": "The live session runtime is unavailable.",
                "remedy": "Install the agent bundle with live profile support.",
            })
            ready = False
        return {"profile": profile.name, "ready": ready, "checks": items}, checks

    def _active_session(self, token: str) -> _Session:
        self._require_hello()
        session = self.session
        if session is None or session.cleanup is not None or self.stop_requested.is_set():
            raise RpcFault(INVALID_STATE, "No active session")
        if session.spec.window_token != token:
            raise RpcFault(INVALID_STATE, "Window token does not match the active session")
        return session

    async def _start_session(
        self, profile: DesktopProfile, spec: SessionSpec, flushed: asyncio.Future[bool],
    ) -> JsonObject:
        self._require_hello()
        if self.stop_requested.is_set():
            raise RpcFault(INVALID_STATE, "Agent is stopping")
        if self.session is not None:
            raise RpcFault(SESSION_CONFLICT, "A session is already active")

        session = _Session(spec, spec.display_revision)
        self.session = session
        session.admission = asyncio.create_task(self._admit(session, profile))
        try:
            await asyncio.shield(session.admission)
        except asyncio.CancelledError:
            self._begin_cleanup(session)
            if session.admission.cancelled():
                raise RpcFault(INVALID_STATE, "Session startup was cancelled") from None
            raise
        except Exception:
            await asyncio.shield(self._begin_cleanup(session))
            raise

        handle = session.handle
        assert handle is not None
        if session.cleanup is not None or self.stop_requested.is_set():
            raise RpcFault(INVALID_STATE, "Session startup was cancelled")
        session.supervisor = asyncio.create_task(self._supervise(session, flushed))
        return {"status": "starting", "window_token": spec.window_token, "wayland_display": handle.wayland_display}

    async def _admit(self, session: _Session, profile: DesktopProfile) -> None:
        runtime = getattr(profile, "session_runtime", None)
        preflight, checks = await self._preflight(profile, runtime, session.spec.options)
        if not profile.available:
            raise RpcFault(PROFILE_UNAVAILABLE, "Desktop profile is not yet available in this release", preflight)
        if not preflight["ready"]:
            raise RpcFault(PREFLIGHT_BLOCKED, "Required preflight checks are missing", preflight)
        assert runtime is not None
        session.handle = runtime.create_session(session.spec)
        await session.handle.prepare(preflight_checks=checks)

    async def _supervise(self, session: _Session, flushed: asyncio.Future[bool]) -> None:
        if not await asyncio.shield(flushed) or self.stop_requested.is_set():
            self._begin_cleanup(session)
            return
        assert session.handle is not None
        try:
            outcome = await session.handle.run(SessionEvents(self, session))
        except Exception as error:
            log("error", "session_failed", error_type=type(error).__name__)
            outcome = SessionExit("bootstrap" if session.input is None else "kwin")
        self._begin_cleanup(session, outcome)

    async def _session_event(self, session: _Session, method: str, **params: object) -> bool:
        if session is not self.session or session.cleanup is not None or self.stop_requested.is_set():
            return False
        return await self._notify(session, method, **params)

    async def _notify(self, session: _Session, method: str, **params: object) -> bool:
        try:
            return await self._write({
                "jsonrpc": JSONRPC_VERSION, "method": method,
                "params": {"window_token": session.spec.window_token, **params},
            })
        except (TypeError, ValueError, RecursionError):
            log("error", "notification_rejected", method=method)
            return False

    async def _update_display(self, session: _Session, revision: int, display: DisplayMetrics) -> JsonObject:
        outcome = DisplayUpdate(False)
        if revision > session.latest_revision:
            session.latest_revision = revision
            if session.pending_display is not None:
                session.pending_display.resolve(outcome)
            future = asyncio.get_running_loop().create_future() if session.input is not None else None
            session.pending_display = _DisplayRequest(revision, display, future)
            self._schedule_display(session)
            if future is not None:
                outcome = await future
                if isinstance(outcome, RpcFault):
                    raise outcome
        return {
            "window_token": session.spec.window_token, "revision": revision, "display": asdict(display),
            **asdict(outcome),
        }

    def _schedule_display(self, session: _Session) -> None:
        if (
            session.input is not None and session.pending_display is not None
            and session.cleanup is None and not self.stop_requested.is_set()
            and (session.display_worker is None or session.display_worker.done())
        ):
            session.display_worker = asyncio.create_task(self._apply_displays(session))

    async def _apply_displays(self, session: _Session) -> None:
        assert session.handle is not None
        while (request := session.pending_display) is not None:
            session.pending_display = None
            try:
                request.resolve(await session.handle.update_display(request.revision, request.display))
            except asyncio.CancelledError:
                request.resolve(RpcFault(INVALID_STATE, "Session is stopping"))
                raise
            except RpcFault as fault:
                request.resolve(fault)
            except Exception as error:
                log("error", "display_update_failed", error_type=type(error).__name__)
                request.resolve(RpcFault(INTERNAL_ERROR, "Internal error"))

    async def _activate_shortcut(self, session: _Session, action: ShortcutAction) -> JsonObject:
        if session.input is None:
            raise RpcFault(INVALID_STATE, "Session is not ready")
        enabled = (
            session.input.super_key == "launcher_dbus" if action == "launcher_activate"
            else session.input.alt_tab == "kglobalaccel"
        )
        if enabled:
            assert session.handle is not None
            task = asyncio.create_task(session.handle.activate_shortcut(action))
            session.shortcuts.add(task)
            try:
                if await task:
                    return {"handled": True}
            except asyncio.CancelledError:
                if session.cleanup is not None:
                    raise RpcFault(INVALID_STATE, "Session is stopping") from None
                raise
            finally:
                session.shortcuts.discard(task)
        raise RpcFault(ACTION_UNAVAILABLE, "Shortcut action is unavailable")

    def _begin_cleanup(self, session: _Session, outcome: SessionExit | None = None) -> asyncio.Task[bool]:
        if session.cleanup is None:
            session.cleanup = asyncio.create_task(self._teardown(session, outcome))
        return session.cleanup

    async def _teardown(self, session: _Session, outcome: SessionExit | None) -> bool:
        tasks = [task for task in (session.admission, session.supervisor, session.display_worker) if task is not None]
        tasks.extend(session.shortcuts)
        for task in tasks:
            if not task.done():
                task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        if session.pending_display is not None:
            session.pending_display.resolve(RpcFault(INVALID_STATE, "Session is stopping"))
            session.pending_display = None

        stopped = True
        try:
            if session.handle is not None:
                await session.handle.shutdown()
        except Exception as error:
            log("error", "session_cleanup_failed", error_type=type(error).__name__)
            stopped = False
        finally:
            if self.session is session:
                self.session = None

        if outcome is not None and not self.stop_requested.is_set():
            await self._notify(
                session, "compositor_exited", exit_code=outcome.exit_code, reason=outcome.reason,
                log_tail=list(session.log_tail),
            )
        return stopped


async def serve_async(
    stdin: BinaryIO, stdout: BinaryIO, *,
    profile_lookup: Callable[[str], DesktopProfile] = _profile_lookup, install_signals: bool = False,
) -> None:
    agent = Agent(stdout, profile_lookup)
    loop = asyncio.get_running_loop()
    inbox: asyncio.Queue[bytes | None | _InputEnd] = asyncio.Queue(STDIN_QUEUE_SIZE)
    slots = threading.Semaphore(inbox.maxsize)
    reader_stopped = threading.Event()
    frames: set[asyncio.Task[None]] = set()

    def put(frame: bytes | None | _InputEnd) -> bool:
        slots.acquire()
        if reader_stopped.is_set():
            return False
        loop.call_soon_threadsafe(inbox.put_nowait, frame)
        return True

    async def receive() -> None:
        while not agent.stop_requested.is_set():
            frame = await inbox.get()
            slots.release()
            if isinstance(frame, _InputEnd):
                agent.stop(frame.value)
                return
            task = asyncio.create_task(agent.handle_frame(frame))
            frames.add(task)
            task.add_done_callback(frames.discard)
            await asyncio.sleep(0)

    def handle_signal(signum: int, _frame: object) -> None:
        loop.call_soon_threadsafe(agent.stop, signal.Signals(signum).name)

    previous_handlers = {}
    if install_signals:
        for signum in (signal.SIGTERM, signal.SIGINT):
            previous_handlers[signum] = signal.signal(signum, handle_signal)

    log("info", "agent_started", protocol_version=PROTOCOL_VERSION)
    threading.Thread(target=_read_stdin, args=(stdin, put, reader_stopped), name="wsldesk-stdin", daemon=True).start()
    receiver = asyncio.create_task(receive())
    try:
        await agent.stop_requested.wait()
    finally:
        agent.stop("cancelled")
        reader_stopped.set()
        slots.release()
        receiver.cancel()
        for task in frames:
            if task is not agent.shutdown_frame:
                task.cancel()
        await agent.close()
        await asyncio.gather(receiver, *frames, return_exceptions=True)
        for signum, handler in previous_handlers.items():
            signal.signal(signum, handler)
        log("info", "agent_stopped", reason=agent.stop_reason)


def serve(stdin: BinaryIO, stdout: BinaryIO, *, install_signals: bool = False) -> None:
    asyncio.run(serve_async(stdin, stdout, install_signals=install_signals))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stdio", action="store_true", required=True, help="serve JSON-RPC on stdin/stdout")
    parser.parse_args()
    # Use raw pipes so a blocked daemon reader owns no buffered stdin lock at exit.
    stdin = sys.stdin.buffer
    stdout = sys.stdout.buffer
    serve(getattr(stdin, "raw", stdin), getattr(stdout, "raw", stdout), install_signals=True)


if __name__ == "__main__":
    # Profiles importing the interface see the same classes when launched as a script.
    sys.modules.setdefault("wsldesk_agent", sys.modules[__name__])
    main()
