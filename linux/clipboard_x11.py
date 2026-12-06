"""XFixes clipboard endpoint for the outer Xwayland server."""

import asyncio
import ctypes as C
import json
import os
from pathlib import Path
import struct
import sys
from collections.abc import Callable, Sequence
from dataclasses import dataclass, field

from clipboard_bridge import (
    ClipboardEndpointError, ClipboardSelectionChanged, EndpointErrorCallback, SelectionCallback,
)
from clipboard_image import MAX_INPUT_BYTES


_XID = C.c_ulong
_DISPLAY = C.c_void_p
_BYTES = C.POINTER(C.c_ubyte)
_HEADER = struct.Struct("!I")
# An X owner can offer 4096 names of up to 255 bytes each. The private
# control frame allows room for JSON escaping of those names.
_MAX_FRAME = 8 * 1024 * 1024
_MAX_TARGETS = 4096
_MAX_TRANSFERS = 16
_PROPERTY_CHANGE = 1 << 22
_STRUCTURE_NOTIFY = 1 << 17
_PROPERTY_NOTIFY, _DESTROY_NOTIFY, _SELECTION_REQUEST, _SELECTION_NOTIFY = 28, 17, 30, 31
_PROPERTY_NEW, _PROPERTY_DELETE = 0, 1

_EVENT_HEAD = [
    ("type", C.c_int), ("serial", C.c_ulong), ("send_event", C.c_int), ("display", _DISPLAY),
]
_SELECTION_FIELDS = [(name, _XID) for name in ("requestor", "selection", "target", "property", "time")]


class _SelectionEvent(C.Structure):
    _fields_ = _EVENT_HEAD + _SELECTION_FIELDS


class _SelectionRequest(C.Structure):
    _fields_ = _EVENT_HEAD + [("owner", _XID)] + _SELECTION_FIELDS


class _PropertyEvent(C.Structure):
    _fields_ = _EVENT_HEAD + [(name, _XID) for name in ("window", "atom", "time")] + [("state", C.c_int)]


class _DestroyEvent(C.Structure):
    _fields_ = _EVENT_HEAD + [("event", _XID), ("window", _XID)]


class _FixesEvent(C.Structure):
    _fields_ = _EVENT_HEAD + [
        ("window", _XID), ("subtype", C.c_int), ("owner", _XID),
        ("selection", _XID), ("timestamp", _XID), ("selection_timestamp", _XID),
    ]


class _XError(C.Structure):
    _fields_ = [
        ("type", C.c_int), ("display", _DISPLAY), ("resourceid", _XID), ("serial", C.c_ulong),
        ("error_code", C.c_ubyte), ("request_code", C.c_ubyte), ("minor_code", C.c_ubyte),
    ]


class _Event(C.Union):
    _fields_ = [
        ("type", C.c_int), ("selection", _SelectionEvent), ("request", _SelectionRequest),
        ("property", _PropertyEvent), ("destroy", _DestroyEvent), ("fixes", _FixesEvent),
        ("pad", C.c_long * 24),
    ]


_ErrorHandler = C.CFUNCTYPE(C.c_int, _DISPLAY, C.POINTER(_XError))


def _load_xlib():
    x11 = C.CDLL("libX11.so.6")
    fixes = C.CDLL("libXfixes.so.3")
    for library, functions in (
        (x11, {
            "XOpenDisplay": (_DISPLAY, C.c_char_p),
            "XCloseDisplay": (C.c_int, _DISPLAY),
            "XConnectionNumber": (C.c_int, _DISPLAY),
            "XDefaultRootWindow": (_XID, _DISPLAY),
            "XMaxRequestSize": (C.c_long, _DISPLAY),
            "XCreateWindow": (
                _XID, _DISPLAY, _XID, C.c_int, C.c_int, C.c_uint, C.c_uint, C.c_uint,
                C.c_int, C.c_uint, C.c_void_p, C.c_ulong, C.c_void_p,
            ),
            "XDestroyWindow": (C.c_int, _DISPLAY, _XID),
            "XSelectInput": (C.c_int, _DISPLAY, _XID, C.c_long),
            "XInternAtom": (_XID, _DISPLAY, C.c_char_p, C.c_int),
            "XGetAtomName": (C.c_void_p, _DISPLAY, _XID),
            "XFree": (C.c_int, C.c_void_p),
            "XSetErrorHandler": (_ErrorHandler, _ErrorHandler),
            "XFlush": (C.c_int, _DISPLAY),
            "XSync": (C.c_int, _DISPLAY, C.c_int),
            "XPending": (C.c_int, _DISPLAY),
            "XNextEvent": (C.c_int, _DISPLAY, C.POINTER(_Event)),
            "XGetSelectionOwner": (_XID, _DISPLAY, _XID),
            "XSetSelectionOwner": (C.c_int, _DISPLAY, _XID, _XID, _XID),
            "XConvertSelection": (C.c_int, _DISPLAY, _XID, _XID, _XID, _XID, _XID),
            "XGetWindowProperty": (
                C.c_int, _DISPLAY, _XID, _XID, C.c_long, C.c_long, C.c_int, _XID,
                C.POINTER(_XID), C.POINTER(C.c_int), C.POINTER(C.c_ulong), C.POINTER(C.c_ulong),
                C.POINTER(_BYTES),
            ),
            "XChangeProperty": (C.c_int, _DISPLAY, _XID, _XID, _XID, C.c_int, C.c_int, _BYTES, C.c_int),
            "XSendEvent": (C.c_int, _DISPLAY, _XID, C.c_int, C.c_long, C.POINTER(_Event)),
        }),
        (fixes, {
            "XFixesQueryExtension": (C.c_int, _DISPLAY, C.POINTER(C.c_int), C.POINTER(C.c_int)),
            "XFixesQueryVersion": (C.c_int, _DISPLAY, C.POINTER(C.c_int), C.POINTER(C.c_int)),
            "XFixesSelectSelectionInput": (None, _DISPLAY, _XID, _XID, C.c_ulong),
        }),
    ):
        for name, (result, *args) in functions.items():
            function = getattr(library, name)
            function.restype, function.argtypes = result, args
    return x11, fixes


@dataclass
class _Property:
    type: int
    format: int
    data: bytes | tuple[int, ...]


@dataclass
class _Receive:
    target: int
    limit: int
    result: asyncio.Future
    incremental: bool = False
    type: int = 0
    format: int = 0
    size: int = 0
    chunks: list | bytearray = field(default_factory=bytearray)


@dataclass
class _Send:
    target: int
    data: bytes
    timer: asyncio.TimerHandle
    offset: int = 0


class _X11Selection:
    """Own the Xlib display and callbacks on the worker's only thread."""

    def __init__(
        self, display: str, timeout: float, changed: Callable[[list], None],
    ) -> None:
        self.x, self.fixes = _load_xlib()
        self.loop = asyncio.get_running_loop()
        self.timeout = timeout
        self.changed = changed
        self.dpy = self.x.XOpenDisplay(os.fsencode(display))
        if not self.dpy:
            raise ClipboardEndpointError("could not open outer X11 display")
        self.window, self.fd = 0, None
        self.owner = self.timestamp = self.generation = 0
        self.targets: dict[str, int] = {}
        self.offers: dict[int, bytes] = {}
        self.receiving: dict[int, _Receive] = {}
        self.sending: dict[tuple[int, int], _Send] = {}
        self.target_task: asyncio.Task | None = None
        self.clock: asyncio.Future | None = None
        self._error_code = 0
        # libX11's process-wide error handler can run during any Xlib round trip.
        self._error_handler = _ErrorHandler(self._x_error)
        self.x.XSetErrorHandler(self._error_handler)
        try:
            self._start()
        except BaseException:
            self.close()
            raise

    def _x_error(self, display, error) -> int:
        self._error_code = error.contents.error_code
        return 0

    def _start(self) -> None:
        event_base, error_base, major, minor = (C.c_int() for _ in range(4))
        if (not self.fixes.XFixesQueryExtension(self.dpy, C.byref(event_base), C.byref(error_base))
                or not self.fixes.XFixesQueryVersion(self.dpy, C.byref(major), C.byref(minor))
                or major.value < 2):
            raise ClipboardEndpointError("XFixes selection notifications unavailable")
        self.event_base = event_base.value
        self.root = self.x.XDefaultRootWindow(self.dpy)
        self.window = self._window()
        self.atoms = {name: self._atom(name) for name in (
            "CLIPBOARD", "TARGETS", "TIMESTAMP", "MULTIPLE", "ATOM", "ATOM_PAIR", "INTEGER", "INCR",
            "_WSLDESK_CLIPBOARD_DATA", "_WSLDESK_CLIPBOARD_CLOCK",
        )}
        self.clipboard = self.atoms["CLIPBOARD"]
        self.property = self.atoms["_WSLDESK_CLIPBOARD_DATA"]
        self.clock_property = self.atoms["_WSLDESK_CLIPBOARD_CLOCK"]
        self.chunk = min(64 * 1024, (self.x.XMaxRequestSize(self.dpy) - 32) * 4)
        self.fixes.XFixesSelectSelectionInput(self.dpy, self.window, self.clipboard, 7)
        self.x.XSync(self.dpy, 0)
        if self._error_code:
            raise ClipboardEndpointError("could not subscribe to XFixes selection events")
        self.fd = self.x.XConnectionNumber(self.dpy)
        self.loop.add_reader(self.fd, self._pump)
        self._owner_changed(self.x.XGetSelectionOwner(self.dpy, self.clipboard))
        self._pump()

    def _atom(self, name: str) -> int:
        return self.x.XInternAtom(self.dpy, name.encode("utf-8"), 0)

    def _window(self) -> int:
        # CopyFromParent visual/depth and InputOnly. No call maps these windows.
        window = self.x.XCreateWindow(self.dpy, self.root, 0, 0, 1, 1, 0, 0, 2, None, 0, None)
        self.x.XSelectInput(self.dpy, window, _PROPERTY_CHANGE)
        return window

    def _owner_changed(self, owner: int) -> None:
        if not owner and not self.owner:
            return
        self.owner = owner
        if owner == self.window:
            return
        self.generation += 1
        self.targets.clear()
        self.offers.clear()
        for transfer in self.receiving.values():
            if not transfer.result.done():
                transfer.result.set_result(None)
        if self.target_task is not None:
            self.target_task.cancel()
        # Record the copy immediately, before the current owner answers TARGETS.
        self.changed(["change", self.generation, bool(owner)])
        if owner:
            self.target_task = self.loop.create_task(self._read_targets(self.generation))

    async def _read_targets(self, generation: int) -> None:
        targets = {}
        try:
            reply = await self._convert(self.atoms["TARGETS"], _MAX_TARGETS * 4)
            if (generation == self.generation and reply is not None and reply.type == self.atoms["ATOM"]
                    and isinstance(reply.data, tuple)):
                for atom in dict.fromkeys(reply.data):
                    name = self.x.XGetAtomName(self.dpy, atom)
                    if not name:
                        continue
                    try:
                        raw = C.string_at(name)
                        if len(raw) <= 255:
                            targets[raw.decode("utf-8", errors="replace")] = atom
                    finally:
                        self.x.XFree(name)
                self._pump()
        except (ClipboardEndpointError, asyncio.TimeoutError):
            pass
        if generation == self.generation:
            self.targets = targets
            self.changed(["targets", generation, list(targets)])

    async def _convert(self, target: int, limit: int) -> _Property | None:
        if len(self.receiving) >= _MAX_TRANSFERS:
            raise ClipboardEndpointError("too many pending X11 transfers")
        # A fresh requestor ID keeps late SelectionNotify/INCR events from a failed
        # conversion away from the next conversion, even for identical targets.
        window = self._window()
        result = self.loop.create_future()
        self.receiving[window] = _Receive(target, limit, result)
        try:
            self.x.XConvertSelection(self.dpy, self.clipboard, target, self.property, window, 0)
            self.x.XFlush(self.dpy)
            self._pump()
            return await asyncio.wait_for(result, self.timeout)
        finally:
            self.receiving.pop(window, None)
            if self.dpy:
                self.x.XDestroyWindow(self.dpy, window)
                self.x.XFlush(self.dpy)

    async def fetch(self, mime: str, generation: int) -> bytes | None:
        if generation != self.generation or mime not in self.targets:
            return None
        reply = await self._convert(self.targets[mime], MAX_INPUT_BYTES)
        if generation == self.generation and reply is not None and isinstance(reply.data, bytes):
            return reply.data
        return None

    def _get_property(self, window: int, prop: int, limit: int, *, delete: bool) -> _Property:
        kind, fmt, nitems, extra, ptr = _XID(), C.c_int(), C.c_ulong(), C.c_ulong(), _BYTES()
        code = self.x.XGetWindowProperty(
            self.dpy, window, prop, 0, (limit + 3) // 4, delete, 0, C.byref(kind), C.byref(fmt),
            C.byref(nitems), C.byref(extra), C.byref(ptr),
        )
        try:
            if code or extra.value or nitems.value * (fmt.value // 8) > limit:
                raise ClipboardEndpointError("X11 clipboard property unavailable or oversized")
            if fmt.value == 8:
                return _Property(kind.value, 8, C.string_at(ptr, nitems.value))
            if fmt.value == 32:
                if nitems.value > _MAX_TARGETS:
                    raise ClipboardEndpointError("oversized format-32 X11 clipboard property")
                # Xlib returns format-32 atoms/integers in unsigned long slots.
                values = C.cast(ptr, C.POINTER(C.c_ulong))
                return _Property(kind.value, 32, tuple(values[i] & 0xffffffff for i in range(nitems.value)))
            raise ClipboardEndpointError("invalid X11 clipboard property format")
        finally:
            if ptr:
                self.x.XFree(ptr)

    def _receive(self, window: int, transfer: _Receive, *, initial: bool) -> None:
        if transfer.result.done():
            return
        try:
            limit = transfer.limit - transfer.size
            value = self._get_property(window, self.property, limit, delete=True)
            if initial:
                if value.type != self.atoms["INCR"]:
                    transfer.result.set_result(value)
                    return
                if value.format != 32 or len(value.data) != 1 or value.data[0] > transfer.limit:
                    raise ClipboardEndpointError("invalid X11 INCR size")
                transfer.incremental = True
                return
            if not transfer.format:
                transfer.format, transfer.type = value.format, value.type
                transfer.chunks = [] if value.format == 32 else bytearray()
            if (value.type, value.format) != (transfer.type, transfer.format):
                raise ClipboardEndpointError("X11 INCR type changed during transfer")
            if value.data:
                if value.format == 32 and len(transfer.chunks) + len(value.data) > _MAX_TARGETS:
                    raise ClipboardEndpointError("oversized format-32 X11 INCR transfer")
                transfer.chunks.extend(value.data)
                transfer.size += len(value.data) * (value.format // 8)
            else:
                data = tuple(transfer.chunks) if value.format == 32 else bytes(transfer.chunks)
                transfer.result.set_result(_Property(value.type, value.format, data))
        except ClipboardEndpointError as exc:
            transfer.result.set_exception(exc)

    def _pump(self) -> None:
        if not self.dpy:
            return
        event = _Event()
        for _ in range(128):
            if not self.x.XPending(self.dpy):
                return
            self.x.XNextEvent(self.dpy, C.byref(event))
            if event.type == self.event_base and event.fixes.selection == self.clipboard:
                self._owner_changed(event.fixes.owner)
            elif event.type == _SELECTION_NOTIFY:
                selection = event.selection
                transfer = self.receiving.get(selection.requestor)
                if (transfer and not transfer.result.done() and not transfer.incremental
                        and selection.selection == self.clipboard and selection.target == transfer.target):
                    if selection.property == self.property:
                        self._receive(selection.requestor, transfer, initial=True)
                    elif selection.property == 0:
                        transfer.result.set_result(None)
            elif event.type == _SELECTION_REQUEST:
                self._selection_request(event.request)
            elif event.type == _PROPERTY_NOTIFY:
                self._property_event(event.property)
            elif event.type == _DESTROY_NOTIFY:
                for key in list(self.sending):
                    if key[0] == event.destroy.window:
                        self._finish_send(key, destroyed=True)
        # A synchronous Xlib call may have buffered events after draining the fd.
        self.loop.call_soon(self._pump)

    def _property_event(self, event: _PropertyEvent) -> None:
        if event.state == _PROPERTY_NEW:
            if event.window == self.window and event.atom == self.clock_property:
                if self.clock is not None and not self.clock.done():
                    self.clock.set_result(event.time)
            elif event.atom == self.property:
                transfer = self.receiving.get(event.window)
                if transfer and transfer.incremental:
                    self._receive(event.window, transfer, initial=False)
        elif event.state == _PROPERTY_DELETE:
            key = event.window, event.atom
            transfer = self.sending.get(key)
            if transfer is not None:
                data = transfer.data[transfer.offset:transfer.offset + self.chunk]
                self._set_property(*key, transfer.target, data)
                if data:
                    transfer.offset += len(data)
                    transfer.timer.cancel()
                    transfer.timer = self.loop.call_later(self.timeout, self._finish_send, key)
                else:
                    self._finish_send(key)
                self.x.XFlush(self.dpy)

    def _set_property(self, window: int, prop: int, kind: int, data: bytes | tuple[int, ...]) -> None:
        if isinstance(data, bytes):
            values, fmt = C.c_char_p(data), 8
        else:
            values, fmt = (C.c_ulong * len(data))(*data), 32
        self.x.XChangeProperty(self.dpy, window, prop, kind, fmt, 0, C.cast(values, _BYTES), len(data))

    async def publish(self, offers: dict[str, bytes], generation: int) -> None:
        self._pump()
        if generation != self.generation:
            raise ClipboardSelectionChanged
        self.clock = self.loop.create_future()
        try:
            self._set_property(self.window, self.clock_property, self.atoms["INTEGER"], b"")
            self.x.XFlush(self.dpy)
            self._pump()
            timestamp = await asyncio.wait_for(self.clock, self.timeout)
        finally:
            self.clock = None
        atoms = {self._atom(mime): data for mime, data in offers.items()}
        self._pump()
        if generation != self.generation:
            raise ClipboardSelectionChanged
        self.x.XSetSelectionOwner(self.dpy, self.clipboard, self.window, timestamp)
        if self.x.XGetSelectionOwner(self.dpy, self.clipboard) != self.window:
            self._pump()
            raise ClipboardSelectionChanged
        self.owner, self.timestamp, self.offers = self.window, timestamp, atoms
        self.targets.clear()
        self._pump()

    def _selection_request(self, request: _SelectionRequest) -> None:
        prop = request.property or request.target
        older = request.time and ((request.time - self.timestamp) & 0xffffffff) >= 0x80000000
        ok = request.selection == self.clipboard and self.owner == self.window and not older
        if ok and request.target == self.atoms["MULTIPLE"]:
            ok = bool(request.property) and self._serve_multiple(request.requestor, prop)
        elif ok:
            ok = self._serve(request.requestor, request.target, prop)

        reply = _Event()
        reply.selection = _SelectionEvent(
            _SELECTION_NOTIFY, 0, 0, self.dpy, request.requestor, request.selection,
            request.target, prop if ok else 0, request.time,
        )
        self.x.XSendEvent(self.dpy, request.requestor, 0, 0, C.byref(reply))
        self.x.XFlush(self.dpy)

    def _serve_multiple(self, window: int, prop: int) -> bool:
        try:
            value = self._get_property(window, prop, _MAX_TARGETS * 4, delete=False)
        except ClipboardEndpointError:
            return False
        if (value.type not in (self.atoms["ATOM_PAIR"], self.atoms["ATOM"])
                or not isinstance(value.data, tuple) or len(value.data) % 2):
            return False
        pairs = list(value.data)
        used = {prop, 0}
        for i in range(0, len(pairs), 2):
            target, property_id = pairs[i:i + 2]
            if property_id in used or not self._serve(window, target, property_id):
                pairs[i + 1] = 0
            else:
                used.add(property_id)
        self._set_property(window, prop, value.type, tuple(pairs))
        return True

    def _serve(self, window: int, target: int, prop: int) -> bool:
        key = window, prop
        if key in self.sending:
            return False
        if target == self.atoms["TARGETS"]:
            supported = tuple(self.atoms[name] for name in ("TARGETS", "TIMESTAMP", "MULTIPLE"))
            self._set_property(window, prop, self.atoms["ATOM"], supported + tuple(self.offers))
        elif target == self.atoms["TIMESTAMP"]:
            self._set_property(window, prop, self.atoms["INTEGER"], (self.timestamp,))
        elif target in self.offers:
            data = self.offers[target]
            if len(data) <= self.chunk:
                self._set_property(window, prop, target, data)
            elif len(self.sending) < _MAX_TRANSFERS:
                self.x.XSelectInput(self.dpy, window, _PROPERTY_CHANGE | _STRUCTURE_NOTIFY)
                timer = self.loop.call_later(self.timeout, self._finish_send, key)
                self.sending[key] = _Send(target, data, timer)
                self._set_property(window, prop, self.atoms["INCR"], (len(data),))
            else:
                return False
        else:
            return False
        return True

    def _finish_send(self, key: tuple[int, int], *, destroyed: bool = False) -> None:
        transfer = self.sending.pop(key, None)
        if transfer is not None:
            transfer.timer.cancel()
        window = key[0]
        if self.dpy and not destroyed and window != self.window and all(
            other[0] != window for other in self.sending
        ):
            self.x.XSelectInput(self.dpy, window, 0)
            self.x.XFlush(self.dpy)

    def close(self) -> None:
        if not self.dpy:
            return
        if self.fd is not None:
            self.loop.remove_reader(self.fd)
        if self.target_task is not None:
            self.target_task.cancel()
        for transfer in self.receiving.values():
            transfer.result.cancel()
        for transfer in self.sending.values():
            transfer.timer.cancel()
        self.receiving.clear()
        self.sending.clear()
        self.offers.clear()
        if self.window:
            self.x.XDestroyWindow(self.dpy, self.window)
        self.x.XCloseDisplay(self.dpy)
        self.dpy = None


def _frame(header: list) -> bytes:
    data = json.dumps(header, ensure_ascii=True, separators=(",", ":")).encode("ascii")
    if len(data) > _MAX_FRAME:
        raise ClipboardEndpointError("oversized X11 worker header")
    return _HEADER.pack(len(data)) + data


async def _read_frame(stream: asyncio.StreamReader) -> list:
    size, = _HEADER.unpack(await stream.readexactly(_HEADER.size))
    if not 0 < size <= _MAX_FRAME:
        raise ClipboardEndpointError("invalid X11 worker frame")
    return json.loads(await stream.readexactly(size))


async def _read_data(stream: asyncio.StreamReader, size: int) -> bytes:
    if not 0 <= size <= MAX_INPUT_BYTES:
        raise ClipboardEndpointError("oversized X11 worker payload")
    return await stream.readexactly(size)


async def _worker(display: str, timeout: float) -> None:
    reader = asyncio.StreamReader()
    pipe, _ = await asyncio.get_running_loop().connect_read_pipe(
        lambda: asyncio.StreamReaderProtocol(reader), sys.stdin.buffer,
    )
    output = sys.stdout.buffer

    def reply(header: list, data: bytes = b"") -> None:
        output.write(_frame(header))
        output.write(data)
        output.flush()

    selection = None
    requests: set[asyncio.Task] = set()
    staged: tuple[int, int, dict[str, bytes]] | None = None

    async def fetch(request: int, generation: int, mime: str) -> None:
        try:
            data = await selection.fetch(mime, generation)
        except (ClipboardEndpointError, asyncio.TimeoutError):
            reply(["error", request])
        else:
            reply(["result", request, -1 if data is None else len(data)], data or b"")

    try:
        selection = _X11Selection(display, timeout, reply)
        reply(["ready"])
        while True:
            op, request, generation, value = await _read_frame(reader)
            if op == "fetch":
                task = asyncio.create_task(fetch(request, generation, value))
                requests.add(task)
                task.add_done_callback(requests.discard)
            elif op == "stage":
                offers = {mime: await _read_data(reader, size) for mime, size in value}
                staged = (request, generation, offers)
                reply(["result", request, -1])
            elif op == "publish":
                if staged is not None and staged[:2] == (value, generation):
                    offers, staged = staged[2], None
                    try:
                        await selection.publish(offers, generation)
                    except ClipboardSelectionChanged:
                        reply(["stale", request])
                        continue
                    except (ClipboardEndpointError, asyncio.TimeoutError):
                        reply(["error", request])
                        continue
                reply(["result", request, -1])
    except (asyncio.IncompleteReadError, BrokenPipeError):
        pass
    finally:
        for task in requests:
            task.cancel()
        await asyncio.gather(*requests, return_exceptions=True)
        if selection is not None:
            selection.close()
        pipe.close()


class X11XFixesEndpoint:
    """Watch and own X11 selections while isolating blocking/fatal Xlib I/O."""

    def __init__(self, display: str = ":0", *, timeout: float = 5.0) -> None:
        self._display = display
        self._timeout = timeout
        self._process: asyncio.subprocess.Process | None = None
        self._reader: asyncio.Task | None = None
        self._ready: asyncio.Future | None = None
        self._requests: dict[int, asyncio.Future] = {}
        self._targets: asyncio.Future | None = None
        self._request = self._generation = 0
        self._send_lock = asyncio.Lock()
        self._publish_lock = asyncio.Lock()
        self._closing = False

    async def start(
        self, on_change: SelectionCallback, *, on_error: EndpointErrorCallback | None = None
    ) -> None:
        if self._process is not None:
            return
        if sys.platform != "linux":
            raise ClipboardEndpointError("outer XFixes clipboard requires Linux")
        self._closing = False
        launch = asyncio.create_task(asyncio.create_subprocess_exec(
            sys.executable, str(Path(__file__).resolve()), self._display, str(self._timeout),
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL,
        ))
        try:
            self._process = await asyncio.shield(launch)
            self._ready = asyncio.get_running_loop().create_future()
            self._reader = asyncio.create_task(self._receive(on_change, on_error))
            await asyncio.wait_for(self._ready, self._timeout)
        except BaseException:
            if self._process is None and not launch.done():
                self._process = await launch
            elif self._process is None and not launch.cancelled() and launch.exception() is None:
                self._process = launch.result()
            await self.close()
            raise

    async def _receive(self, on_change: SelectionCallback, on_error: EndpointErrorCallback | None) -> None:
        stream = self._process.stdout
        try:
            while True:
                op, *values = await _read_frame(stream)
                if op == "ready":
                    if not self._ready.done():
                        self._ready.set_result(None)
                elif op == "change":
                    self._generation, pending = values
                    self._finish_targets(())
                    if pending:
                        self._targets = asyncio.get_running_loop().create_future()
                        on_change(self._targets)
                    else:
                        on_change(())
                elif op == "targets":
                    generation, mimes = values
                    if generation == self._generation:
                        self._finish_targets(mimes)
                elif op == "result":
                    request, size = values
                    data = await _read_data(stream, size) if size >= 0 else None
                    future = self._requests.get(request)
                    if future is not None and not future.done():
                        future.set_result(data)
                elif op in ("error", "stale"):
                    future = self._requests.get(values[0])
                    if future is not None and not future.done():
                        error = (ClipboardSelectionChanged() if op == "stale"
                                 else ClipboardEndpointError("X11 clipboard transfer failed"))
                        future.set_exception(error)
        except (OSError, asyncio.IncompleteReadError, ClipboardEndpointError, ValueError):
            self._finish_targets(())
            for future in (self._ready, *self._requests.values()):
                if future is not None and not future.done():
                    future.set_exception(ClipboardEndpointError("X11 clipboard worker disconnected"))
            if not self._closing and on_error is not None:
                on_error()

    def _finish_targets(self, mimes: Sequence[str]) -> None:
        future, self._targets = self._targets, None
        if future is not None and not future.done():
            future.set_result(tuple(mimes))

    def _next_request(self) -> int:
        self._request += 1
        return self._request

    async def _call(self, header: list, buffers: tuple[bytes, ...] = ()) -> bytes | None:
        if self._process is None or self._reader is None or self._reader.done() or self._closing:
            raise ClipboardEndpointError("X11 clipboard is not connected")
        request = header[1]
        future = asyncio.get_running_loop().create_future()
        self._requests[request] = future
        writer = self._process.stdin
        try:
            async with self._send_lock:
                await asyncio.wait_for(writer.drain(), self._timeout)
                # Enqueue a complete frame before yielding, so cancellation cannot
                # leave the worker waiting for the remainder of a binary payload.
                writer.write(_frame(header))
                for data in buffers:
                    writer.write(data)
            return await asyncio.wait_for(future, self._timeout + 1)
        finally:
            self._requests.pop(request, None)

    async def fetch(self, mime: str) -> bytes | None:
        return await self._call(["fetch", self._next_request(), self._generation, mime])

    async def publish(self, offers: dict[str, bytes]) -> None:
        if any(len(data) > MAX_INPUT_BYTES for data in offers.values()):
            raise ClipboardEndpointError("X11 clipboard payload exceeds 24 MiB")
        async with self._publish_lock:
            generation = self._generation
            stage = self._next_request()
            sizes = [(mime, len(data)) for mime, data in offers.items()]
            await self._call(["stage", stage, generation, sizes], tuple(offers.values()))
            if generation != self._generation:
                raise ClipboardSelectionChanged
            await self._call(["publish", self._next_request(), generation, stage])

    async def close(self) -> None:
        self._closing = True
        process, self._process = self._process, None
        if process is None:
            return
        # EOF normally closes the display cleanly. A wedged X server cannot delay teardown.
        process.stdin.close()
        try:
            await asyncio.wait_for(process.wait(), 0.5)
        except asyncio.TimeoutError:
            try:
                process.kill()
            except ProcessLookupError:
                pass
            await process.wait()
        if self._reader is not None:
            await asyncio.gather(self._reader, return_exceptions=True)
            self._reader = None
        self._ready = None


if __name__ == "__main__":
    try:
        asyncio.run(_worker(sys.argv[1], float(sys.argv[2])))
    except (ClipboardEndpointError, OSError):
        sys.exit(1)
