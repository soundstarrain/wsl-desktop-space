"""Wayland data-control clipboard client for the private compositor socket."""

import array
import asyncio
import os
import secrets
from collections import deque
from collections.abc import Coroutine
from dataclasses import dataclass
from pathlib import Path
import socket
import struct
from typing import Any, TypeVar

from clipboard_bridge import ClipboardEndpointError, EndpointErrorCallback, SelectionCallback
from clipboard_image import MAX_INPUT_BYTES


_EXT_MANAGER = "ext_data_control_manager_v1"
_WLR_MANAGER = "zwlr_data_control_manager_v1"
_HEADER = struct.Struct("=II")
_UINT = struct.Struct("=I")
_FD_SIZE = array.array("i").itemsize
_MAX_QUEUED = 256 * 1024
_MAX_MIMES = 4096
_BLOCK = 64 * 1024
_T = TypeVar("_T")


def _string(value: str) -> bytes:
    encoded = value.encode("utf-8") + b"\0"
    return _UINT.pack(len(encoded)) + encoded + b"\0" * (-len(encoded) % 4)


def _read_string(body: bytes, offset: int = 0) -> tuple[str, int]:
    size, = _UINT.unpack_from(body, offset)
    start = offset + 4
    end = start + ((size + 3) & ~3)
    if size == 0 or end > len(body) or body[start + size - 1] != 0:
        raise ClipboardEndpointError("invalid Wayland string")
    value = body[start:start + size - 1]
    if b"\0" in value:
        raise ClipboardEndpointError("embedded NUL in Wayland string")
    return value.decode("utf-8"), end


def _message(object_id: int, opcode: int, payload: bytes = b"") -> bytes:
    size = _HEADER.size + len(payload)
    if size > 0xffff:
        raise ClipboardEndpointError("oversized Wayland request")
    return _HEADER.pack(object_id, (size << 16) | opcode) + payload


@dataclass
class _Outgoing:
    data: memoryview
    fd: int | None


@dataclass(frozen=True)
class _Source:
    marker: str
    offers: dict[str, bytes]


async def _wait_fd(fd: int, *, write: bool = False) -> None:
    loop = asyncio.get_running_loop()
    ready = loop.create_future()

    def wake() -> None:
        if not ready.done():
            ready.set_result(None)

    add = loop.add_writer if write else loop.add_reader
    remove = loop.remove_writer if write else loop.remove_reader
    add(fd, wake)
    try:
        await ready
    finally:
        remove(fd)


class ExtDataControlEndpoint:
    """Use ext-data-control v1, falling back to wlr-data-control v1 on the same socket."""

    def __init__(
        self, display: str | os.PathLike[str] | None = None, *,
        runtime_dir: str | os.PathLike[str] | None = None, timeout: float = 5.0,
    ) -> None:
        self._display = display
        self._runtime_dir = runtime_dir
        self._timeout = timeout
        self.protocol: str | None = None
        self._socket: socket.socket | None = None
        self._loop: asyncio.AbstractEventLoop
        self._on_change: SelectionCallback | None = None
        self._on_error: EndpointErrorCallback | None = None
        self._reset_objects()
        self._reads: set[asyncio.Task] = set()
        self._writes: set[asyncio.Task] = set()

    def _reset_objects(self) -> None:
        self._next_id = 2
        self._free_ids: list[int] = []
        self._callbacks: dict[int, asyncio.Future] = {}
        self._globals: dict[int, str] = {}
        self._registry = self._manager = self._device = 0
        self._bound_globals: set[int] = set()
        self._offers: dict[int, dict[str, None]] = {}
        self._sources: dict[int, _Source] = {}
        self._selection = 0
        self._input = bytearray()
        self._input_fds: deque[int] = deque()
        self._output: deque[_Outgoing] = deque()
        self._queued = 0

    def _allocate(self) -> int:
        if self._free_ids:
            return self._free_ids.pop()
        object_id = self._next_id
        self._next_id += 1
        return object_id

    def _socket_path(self) -> Path:
        display = Path(self._display or os.environ.get("WAYLAND_DISPLAY") or "wayland-wsldesk-0")
        if display.is_absolute():
            return display
        runtime_dir = Path(self._runtime_dir or os.environ.get("XDG_RUNTIME_DIR", ""))
        if not runtime_dir.is_absolute():
            raise ClipboardEndpointError("Wayland runtime directory must be absolute")
        return runtime_dir / display

    async def start(
        self, on_change: SelectionCallback, *, on_error: EndpointErrorCallback | None = None
    ) -> None:
        if self._socket is not None:
            return
        if not hasattr(socket.socket, "sendmsg"):
            raise ClipboardEndpointError("Wayland clipboard requires Unix file descriptor passing")
        self._loop = asyncio.get_running_loop()
        self._reset_objects()
        self._on_change, self._on_error = on_change, on_error
        self._socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._socket.setblocking(False)
        try:
            await asyncio.wait_for(self._connect(), self._timeout)
        except BaseException:
            await self.close()
            raise

    async def _connect(self) -> None:
        sock = self._socket
        await self._loop.sock_connect(sock, str(self._socket_path()))
        self._loop.add_reader(sock.fileno(), self._read_ready)
        self._registry = self._allocate()
        self._send(_message(1, 1, _UINT.pack(self._registry)))  # wl_display.get_registry
        await self._roundtrip()
        advertised = {interface: name for name, interface in self._globals.items()}
        protocol = _EXT_MANAGER if _EXT_MANAGER in advertised else _WLR_MANAGER
        if protocol not in advertised or "wl_seat" not in advertised:
            raise ClipboardEndpointError("Wayland compositor has no data-control seat")

        seat = self._bind(advertised["wl_seat"], "wl_seat")
        self._manager = self._bind(advertised[protocol], protocol)
        self._device = self._allocate()
        self._send(_message(self._manager, 1, struct.pack("=II", self._device, seat)))
        await self._roundtrip()
        self.protocol = protocol

    def _bind(self, name: int, interface: str) -> int:
        object_id = self._allocate()
        self._bound_globals.add(name)
        # Both data-control protocols use the same clipboard opcodes at version 1.
        body = _UINT.pack(name) + _string(interface) + struct.pack("=II", 1, object_id)
        self._send(_message(self._registry, 0, body))
        return object_id

    async def _roundtrip(self) -> None:
        callback = self._allocate()
        future = self._loop.create_future()
        self._callbacks[callback] = future
        self._send(_message(1, 0, _UINT.pack(callback)))  # wl_display.sync
        await future

    def _send(self, data: bytes, fd: int | None = None) -> None:
        if self._socket is None or self._queued + len(data) > _MAX_QUEUED:
            if fd is not None:
                os.close(fd)
            self._disconnect(failed=True)
            raise ClipboardEndpointError("Wayland request queue unavailable")
        self._output.append(_Outgoing(memoryview(data), fd))
        self._queued += len(data)
        self._write_ready()
        if self._socket is None:
            raise ClipboardEndpointError("Wayland connection lost")

    def _write_ready(self) -> None:
        sock = self._socket
        if sock is None:
            return
        try:
            while self._output:
                frame = self._output[0]
                if frame.fd is None:
                    sent = sock.send(frame.data)
                else:
                    rights = array.array("i", [frame.fd])
                    sent = sock.sendmsg([frame.data], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, rights)])
                if not sent:
                    raise ClipboardEndpointError("short Wayland socket write")
                if frame.fd is not None:
                    # Ancillary data belongs to the first byte, even on a partial write.
                    os.close(frame.fd)
                    frame.fd = None
                self._queued -= sent
                frame.data = frame.data[sent:]
                if not frame.data:
                    self._output.popleft()
            self._loop.remove_writer(sock.fileno())
        except BlockingIOError:
            self._loop.add_writer(sock.fileno(), self._write_ready)
        except (OSError, ClipboardEndpointError):
            self._disconnect(failed=True)

    def _read_ready(self) -> None:
        try:
            sock = self._socket
            if sock is None:
                return
            data, ancillary, flags, _ = sock.recvmsg(
                _BLOCK, socket.CMSG_SPACE(64 * _FD_SIZE), socket.MSG_CMSG_CLOEXEC,
            )
            for level, kind, raw in ancillary:
                if level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS:
                    fds = array.array("i")
                    fds.frombytes(raw[:len(raw) // _FD_SIZE * _FD_SIZE])
                    self._input_fds.extend(fds)
            if not data or flags & socket.MSG_CTRUNC or len(self._input_fds) > 256:
                raise ClipboardEndpointError("Wayland connection closed or ancillary data truncated")

            self._input.extend(data)
            offset = 0
            while len(self._input) - offset >= _HEADER.size:
                object_id, word = _HEADER.unpack_from(self._input, offset)
                size, opcode = word >> 16, word & 0xffff
                if size < _HEADER.size or size % 4:
                    raise ClipboardEndpointError("invalid Wayland message size")
                end = offset + size
                if end > len(self._input):
                    break
                # SCM_RIGHTS is ordered independently of the message bytes.
                if object_id in self._sources and opcode == 0 and not self._input_fds:
                    break
                self._event(object_id, opcode, bytes(self._input[offset + _HEADER.size:end]))
                offset = end
            del self._input[:offset]
            if len(self._input) > _MAX_QUEUED:
                raise ClipboardEndpointError("incomplete Wayland event queue")
        except BlockingIOError:
            return
        except (OSError, ClipboardEndpointError, struct.error, UnicodeError):
            self._disconnect(failed=True)

    def _event(self, object_id: int, opcode: int, body: bytes) -> None:
        if object_id == 1:
            if opcode == 0:  # wl_display.error
                raise ClipboardEndpointError("Wayland protocol error")
            if opcode == 1:  # wl_display.delete_id
                self._free_ids.append(_UINT.unpack(body)[0])
        elif object_id == self._registry:
            if opcode == 0:
                name, = _UINT.unpack_from(body)
                interface, _ = _read_string(body, 4)
                if interface in ("wl_seat", _EXT_MANAGER, _WLR_MANAGER):
                    self._globals[name] = interface
            elif opcode == 1:
                name, = _UINT.unpack(body)
                self._globals.pop(name, None)
                if name in self._bound_globals:
                    raise ClipboardEndpointError("Wayland data-control global removed")
        elif object_id in self._callbacks:
            future = self._callbacks.pop(object_id)
            if not future.done():
                future.set_result(None)
        elif object_id == self._device:
            self._device_event(opcode, body)
        elif object_id in self._offers and opcode == 0:
            mimes = self._offers[object_id]
            mime, _ = _read_string(body)
            if len(mimes) >= _MAX_MIMES:
                raise ClipboardEndpointError("too many Wayland clipboard MIME types")
            mimes[mime] = None
        elif object_id in self._sources:
            self._source_event(object_id, opcode, body)

    def _device_event(self, opcode: int, body: bytes) -> None:
        if opcode == 0:  # data_offer
            offer, = _UINT.unpack(body)
            self._offers[offer] = {}
        elif opcode == 1:  # selection
            offer, = _UINT.unpack(body)
            if offer == self._selection:
                return
            self._destroy_offer(self._selection)
            if offer and offer not in self._offers:
                raise ClipboardEndpointError("Wayland selection has no data offer")
            self._selection = offer
            mimes = self._offers.get(offer, ())
            if self._on_change is not None and not any(
                source.marker in mimes for source in self._sources.values()
            ):
                self._on_change(tuple(mimes))
        elif opcode == 2:  # finished
            raise ClipboardEndpointError("Wayland data-control device finished")
        elif opcode == 3:  # primary_selection
            self._destroy_offer(_UINT.unpack(body)[0])

    def _destroy_offer(self, offer: int) -> None:
        if offer in self._offers:
            del self._offers[offer]
            self._send(_message(offer, 1))

    def _source_event(self, source: int, opcode: int, body: bytes) -> None:
        if opcode == 0:  # send
            mime, _ = _read_string(body)
            fd = self._input_fds.popleft()
            data = self._sources[source].offers.get(mime)
            if data is None or len(self._writes) >= 8:
                os.close(fd)
                return
            self._transfer(self._serve_pipe(fd, data), fd, self._writes)
        elif opcode == 1:  # cancelled
            del self._sources[source]
            self._send(_message(source, 1))

    def _transfer(
        self, operation: Coroutine[Any, Any, _T], fd: int, tasks: set[asyncio.Task],
    ) -> asyncio.Task[_T]:
        task = self._loop.create_task(operation)
        tasks.add(task)

        def done(completed: asyncio.Task) -> None:
            # Also closes the descriptor when cancelled before the coroutine starts.
            os.close(fd)
            tasks.discard(completed)

        task.add_done_callback(done)
        return task

    async def fetch(self, mime: str) -> bytes | None:
        offer = self._selection
        if mime not in self._offers.get(offer, ()):
            return None
        read_fd, write_fd = os.pipe()
        try:
            os.set_blocking(read_fd, False)
            request = _message(offer, 0, _string(mime))
        except BaseException:
            os.close(read_fd)
            os.close(write_fd)
            raise
        try:
            self._send(request, write_fd)
        except BaseException:
            os.close(read_fd)
            raise
        task = self._transfer(self._read_pipe(read_fd), read_fd, self._reads)
        data = await asyncio.wait_for(task, self._timeout)
        return data if offer == self._selection else None

    async def _read_pipe(self, fd: int) -> bytes:
        data = bytearray()
        while True:
            try:
                block = os.read(fd, min(_BLOCK, MAX_INPUT_BYTES - len(data) + 1))
            except BlockingIOError:
                await _wait_fd(fd)
                continue
            if not block:
                return bytes(data)
            data.extend(block)
            if len(data) > MAX_INPUT_BYTES:
                raise ClipboardEndpointError("Wayland clipboard payload exceeds 24 MiB")

    async def publish(self, offers: dict[str, bytes]) -> None:
        if not self._device or self._socket is None:
            raise ClipboardEndpointError("Wayland clipboard is not connected")
        if any(len(data) > MAX_INPUT_BYTES for data in offers.values()):
            raise ClipboardEndpointError("Wayland clipboard payload exceeds 24 MiB")
        source = self._allocate()
        # The data-control event carries an offer ID instead of the source ID.
        # Recognize our own offers without comparing an unrelated client's MIME list.
        marker = "application/x-wsldesk-owner-" + secrets.token_hex(16)
        formats = {**offers, marker: b""}
        messages = [_message(self._manager, 0, _UINT.pack(source))]
        messages.extend(_message(source, 0, _string(mime)) for mime in formats)
        messages.append(_message(self._device, 0, _UINT.pack(source)))
        self._sources[source] = _Source(marker, formats)
        self._send(b"".join(messages))

    async def _write_pipe(self, fd: int, data: bytes) -> None:
        os.set_blocking(fd, False)
        remaining = memoryview(data)
        while remaining:
            try:
                remaining = remaining[os.write(fd, remaining[:_BLOCK]):]
            except BlockingIOError:
                await _wait_fd(fd, write=True)

    async def _serve_pipe(self, fd: int, data: bytes) -> None:
        try:
            await asyncio.wait_for(self._write_pipe(fd, data), self._timeout)
        except (OSError, asyncio.TimeoutError):
            # The requesting client can close its pipe before consuming the offer.
            return

    def _disconnect(self, *, failed: bool) -> None:
        sock, self._socket = self._socket, None
        if sock is None:
            return
        self._loop.remove_reader(sock.fileno())
        self._loop.remove_writer(sock.fileno())
        sock.close()
        for fd in self._input_fds:
            os.close(fd)
        for frame in self._output:
            if frame.fd is not None:
                os.close(frame.fd)
        for future in self._callbacks.values():
            if not future.done():
                future.set_exception(ClipboardEndpointError("Wayland connection lost"))
        for task in self._reads | self._writes:
            task.cancel()
        self._reset_objects()
        self.protocol = None
        if failed and self._on_error is not None:
            self._on_error()

    async def close(self) -> None:
        self._disconnect(failed=False)
        await asyncio.gather(*self._reads, *self._writes, return_exceptions=True)
        self._on_change = self._on_error = None
