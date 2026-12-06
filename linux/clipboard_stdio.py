"""Bridge the private Wayland clipboard to the Windows host over binary stdio."""

import argparse
import asyncio
import json
import os
import select
import signal
import stat
import struct
import sys
import threading
from collections.abc import Callable
from typing import Any, BinaryIO

from clipboard_bridge import (
    ClipboardBridge,
    ClipboardBridgeStatus,
    ClipboardEndpoint,
    ClipboardEndpointError,
    EndpointErrorCallback,
    SelectionCallback,
)
from clipboard_image import MAX_INPUT_BYTES, ImageCodecError, bmp_to_png, png_to_bmp
from clipboard_wayland import ExtDataControlEndpoint
from ns_exec import _libc, set_parent_death_signal


MAX_HEADER_BYTES = 65_536
_LENGTHS = struct.Struct(">II")
_READ_CHUNK_BYTES = 65_536
_TEXT_MIMES = ("text/plain;charset=utf-8", "text/plain", "UTF8_STRING")
_IMAGE_MIMES = ("image/png", "image/bmp")


def _check_lengths(header_len: int, payload_len: int) -> None:
    if not 0 < header_len <= MAX_HEADER_BYTES:
        raise ClipboardEndpointError("invalid stdio clipboard header length")
    if payload_len > MAX_INPUT_BYTES:
        raise ClipboardEndpointError("stdio clipboard payload exceeds 24 MiB")


def _encode_frame(header: dict[str, Any], *payload: bytes) -> bytes:
    encoded = json.dumps(header, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")
    payload_len = sum(map(len, payload))
    _check_lengths(len(encoded), payload_len)
    return b"".join((_LENGTHS.pack(len(encoded), payload_len), encoded, *payload))


def _read_exact(read: Callable[[int], bytes], size: int, *, allow_eof: bool = False) -> bytes:
    if size == 0:
        return b""
    chunk = read(min(size, _READ_CHUNK_BYTES))
    if len(chunk) == size or (allow_eof and not chunk):
        return chunk
    data = bytearray(chunk)
    while len(data) < size:
        if not chunk:
            raise ClipboardEndpointError("truncated stdio clipboard frame")
        chunk = read(min(size - len(data), _READ_CHUNK_BYTES))
        data.extend(chunk)
    return bytes(data)


def _reject_json_constant(_value: str) -> None:
    raise ValueError("invalid JSON constant")


def _read_frame(read: Callable[[int], bytes]) -> tuple[dict[str, Any], bytes] | None:
    lengths = _read_exact(read, _LENGTHS.size, allow_eof=True)
    if not lengths:
        return None
    header_len, payload_len = _LENGTHS.unpack(lengths)
    _check_lengths(header_len, payload_len)
    encoded = _read_exact(read, header_len)
    try:
        header = json.loads(encoded.decode("utf-8"), parse_constant=_reject_json_constant)
    except (ValueError, RecursionError) as exc:
        raise ClipboardEndpointError("invalid stdio clipboard header JSON") from exc
    if not isinstance(header, dict):
        raise ClipboardEndpointError("stdio clipboard header must be a JSON object")
    return header, _read_exact(read, payload_len)


def _selection(header: dict[str, Any], payload: bytes) -> dict[str, bytes] | None:
    op = header.get("op")
    if op == "close" and not payload:
        return None
    seq = header.get("seq")
    if type(seq) is int and 0 <= seq < 2**64:
        if op == "clear" and not payload:
            return {}
        if op == "set" and header.get("kind") == "text":
            return {_TEXT_MIMES[0]: payload}
        if op == "set" and header.get("kind") == "image" and header.get("mime") in _IMAGE_MIMES:
            return {header["mime"]: payload}
    raise ClipboardEndpointError("invalid stdio clipboard message")


class _PipeOutput(asyncio.BaseProtocol):
    def __init__(self) -> None:
        self.drained = asyncio.Event()
        self.drained.set()
        self.closed = False

    def pause_writing(self) -> None:
        self.drained.clear()

    def resume_writing(self) -> None:
        self.drained.set()

    def connection_lost(self, _exc: Exception | None) -> None:
        self.closed = True
        self.drained.set()

    async def drain(self) -> None:
        await self.drained.wait()
        if self.closed:
            raise BrokenPipeError("stdio clipboard output closed")


class _FrameWriter:
    """Serialize status and selection frames for the lifetime of the process."""

    def __init__(self, stdout: BinaryIO) -> None:
        self._stdout = stdout
        self._lock = asyncio.Lock()
        self._seq = 0
        self._closed = False
        self._pipe: tuple[asyncio.WriteTransport, _PipeOutput] | None = None

    async def connect_pipe(self) -> None:
        if os.name != "posix":
            return
        try:
            fd = self._stdout.fileno()
        except (OSError, ValueError):
            return
        mode = os.fstat(fd).st_mode
        if stat.S_ISFIFO(mode) or stat.S_ISSOCK(mode):
            pipe = os.fdopen(os.dup(fd), "wb", buffering=0)
            try:
                self._pipe = await asyncio.get_running_loop().connect_write_pipe(_PipeOutput, pipe)
            except BaseException:
                pipe.close()
                raise
            self._pipe[0].set_write_buffer_limits(high=0)

    async def send(
        self, header: dict[str, Any], *payload: bytes,
        active: Callable[[], bool] | None = None, final_status: bool = False,
    ) -> None:
        async with self._lock:
            if self._closed:
                return
            if self._pipe is not None:
                transport, protocol = self._pipe
                if final_status and transport.get_write_buffer_size():
                    self.close()
                    return
                # A cancelled selection can leave an accepted frame draining in the pipe.
                await protocol.drain()
            if active is not None and not active():
                return
            if header["op"] == "set":
                header = {**header, "seq": self._seq + 1}
            frame = _encode_frame(header, *payload)
            if header["op"] == "set":
                self._seq += 1
            if self._pipe is not None:
                transport.write(frame)
                if transport.is_closing():
                    raise BrokenPipeError("stdio clipboard output closed")
                if final_status and transport.get_write_buffer_size():
                    # Shutdown must also finish when the host has stopped reading.
                    self.close()
                    return
                await protocol.drain()
            else:
                remaining = memoryview(frame)
                while remaining:
                    written = self._stdout.write(remaining)
                    if not written:
                        raise OSError("short stdio clipboard write")
                    remaining = remaining[written:]
                self._stdout.flush()

    def abort_pending(self) -> None:
        if self._pipe is not None and self._pipe[0].get_write_buffer_size():
            self.close()

    def close(self) -> None:
        self._closed = True
        if self._pipe is not None:
            self._pipe[0].abort()


class _ReaderStopped(Exception):
    pass


class StdioClipboardEndpoint:
    """Receive Windows selections and publish local selections as framed packets."""

    def __init__(self, stdin: BinaryIO, stdout: BinaryIO) -> None:
        # This endpoint owns stdin. Unbuffered reads leave no Python stream lock at exit.
        self._stdin = getattr(stdin, "raw", stdin)
        self._writer = _FrameWriter(stdout)
        self._selection: dict[str, bytes] = {}
        self._on_change: SelectionCallback | None = None
        self._on_error: EndpointErrorCallback | None = None
        self._reader: threading.Thread | None = None
        self._reader_stopped = threading.Event()
        self._selection_delivered = threading.Event()
        self._wake_writer: int | None = None
        self.stop_requested = asyncio.Event()
        self.closed = False

    async def start(
        self, on_change: SelectionCallback, *, on_error: EndpointErrorCallback | None = None,
    ) -> None:
        if self.closed:
            raise ClipboardEndpointError("stdio clipboard endpoint is closed")
        if self._reader is not None:
            return
        self._on_change, self._on_error = on_change, on_error
        loop = asyncio.get_running_loop()
        poller = None
        wake_reader = None
        if hasattr(select, "poll"):
            try:
                fd = self._stdin.fileno()
            except (OSError, ValueError):
                pass
            else:
                wake_reader, self._wake_writer = os.pipe()
                poller = select.poll()
                poller.register(fd, select.POLLIN)
                poller.register(wake_reader, select.POLLIN)
        reader = threading.Thread(
            target=self._read_stdin, args=(loop, poller, wake_reader),
            name="clipboard-stdin", daemon=True,
        )
        try:
            reader.start()
        except RuntimeError:
            if wake_reader is not None:
                os.close(wake_reader)
                os.close(self._wake_writer)
                self._wake_writer = None
            raise
        self._reader = reader

    def _read_stdin(self, loop: asyncio.AbstractEventLoop, poller, wake_reader: int | None) -> None:
        def read(size: int) -> bytes:
            if poller is not None:
                poller.poll()
            if self._reader_stopped.is_set():
                raise _ReaderStopped
            data = self._stdin.read(size)
            if data is None:
                raise OSError("stdio clipboard input did not return data")
            return data

        error = None
        try:
            while (frame := _read_frame(read)) is not None:
                offers = _selection(*frame)
                if offers is None:
                    break
                # Keep at most one unread selection queued on the event loop.
                self._selection_delivered.clear()
                if self._reader_stopped.is_set():
                    return
                loop.call_soon_threadsafe(self._receive, offers)
                self._selection_delivered.wait()
        except ClipboardEndpointError as exc:
            error = str(exc)
        except (_ReaderStopped, RuntimeError):
            return
        except (OSError, ValueError):
            error = "could not read stdio clipboard input"
        finally:
            if wake_reader is not None:
                os.close(wake_reader)
        if not self._reader_stopped.is_set():
            try:
                loop.call_soon_threadsafe(self._input_finished, error)
            except RuntimeError:
                pass  # The event loop has already closed.

    def _receive(self, offers: dict[str, bytes]) -> None:
        try:
            if not self.closed and self._on_change is not None:
                self._selection = offers
                self._on_change(tuple(offers))
        finally:
            self._selection_delivered.set()

    def _input_finished(self, error: str | None) -> None:
        if self.closed:
            return
        if error is not None:
            _diagnostic(error)
            if self._on_error is not None:
                self._on_error()
                return
        self.stop_requested.set()

    async def fetch(self, mime: str) -> bytes | None:
        return self._selection.get(mime)

    async def publish(self, offers: dict[str, bytes]) -> None:
        if self.closed:
            return
        bmp = offers.get("image/bmp")
        png = offers.get("image/png")
        if bmp is not None or png is not None:
            if bmp is None or not bmp.startswith(b"BM"):
                try:
                    source = png if png is not None else (await asyncio.to_thread(bmp_to_png, bmp))[0]
                    bmp, _ = await asyncio.to_thread(png_to_bmp, source)
                except ImageCodecError as exc:
                    raise ClipboardEndpointError("could not convert clipboard image to BMP") from exc
            if len(bmp) > MAX_INPUT_BYTES:
                raise ClipboardEndpointError("stdio clipboard BMP exceeds 24 MiB")
            png = png if png is not None and len(bmp) + len(png) <= MAX_INPUT_BYTES else b""
            header = {"op": "set", "kind": "image", "bmp_len": len(bmp), "png_len": len(png)}
            payload = (bmp, png)
        else:
            for mime in _TEXT_MIMES:
                if mime in offers:
                    break
            else:
                return
            header = {"op": "set", "kind": "text"}
            payload = (offers[mime],)
        try:
            await self._writer.send(header, *payload, active=lambda: not self.closed)
        except (OSError, ValueError) as exc:
            self._input_finished("could not write stdio clipboard output")
            raise ClipboardEndpointError("could not write stdio clipboard output") from exc

    async def close(self) -> None:
        if self.closed:
            return
        self.closed = True
        self._writer.abort_pending()
        self._selection.clear()
        self._on_change = self._on_error = None
        self._reader_stopped.set()
        self._selection_delivered.set()
        if self._wake_writer is not None:
            os.close(self._wake_writer)
            self._wake_writer = None
            await asyncio.to_thread(self._reader.join)


def _diagnostic(message: str) -> None:
    print(f"clipboard_stdio: {message}", file=sys.stderr, flush=True)


def _watch_parent() -> bool:
    if sys.platform != "linux":
        return True
    parent = os.getppid()
    try:
        set_parent_death_signal(_libc(), parent)
    except ProcessLookupError:
        return False
    except OSError as exc:
        _diagnostic(f"could not set parent-death signal: {exc}")
    return True


async def _serve(
    outer: StdioClipboardEndpoint, inner: ClipboardEndpoint, *, install_signals: bool = False,
) -> None:
    async def on_status(status: ClipboardBridgeStatus, reason: str | None) -> None:
        if reason == "outer X11 clipboard endpoint unavailable":
            reason = "Windows stdio clipboard endpoint unavailable"
        try:
            await outer._writer.send(
                {"op": "status", "status": status, "reason": reason}, final_status=outer.closed,
            )
        except (OSError, ValueError):
            outer._writer.close()
            outer.stop_requested.set()
        if status == "degraded" and outer.closed:
            outer.stop_requested.set()

    bridge = ClipboardBridge(outer, inner, on_status=on_status, enabled=True)
    loop = asyncio.get_running_loop()
    previous_handlers = {}

    def handle_signal(_signum: int, _frame: object) -> None:
        loop.call_soon_threadsafe(outer.stop_requested.set)

    try:
        if install_signals:
            for signum in (signal.SIGTERM, signal.SIGINT):
                previous_handlers[signum] = signal.signal(signum, handle_signal)
            if not _watch_parent():
                return
        await outer._writer.connect_pipe()
        startup = asyncio.create_task(bridge.start())
        shutdown = asyncio.create_task(outer.stop_requested.wait())
        try:
            done, _ = await asyncio.wait((startup, shutdown), return_when=asyncio.FIRST_COMPLETED)
            if startup in done and startup.result() == "ready":
                await shutdown
        finally:
            startup.cancel()
            shutdown.cancel()
            await asyncio.gather(startup, shutdown, return_exceptions=True)
            await bridge.stop()
    finally:
        outer._writer.close()
        for signum, handler in previous_handlers.items():
            signal.signal(signum, handler)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wayland-display", required=True)
    parser.add_argument("--runtime-dir")
    args = parser.parse_args()
    inner = ExtDataControlEndpoint(args.wayland_display, runtime_dir=args.runtime_dir)
    outer = StdioClipboardEndpoint(sys.stdin.buffer, sys.stdout.buffer)
    asyncio.run(_serve(outer, inner, install_signals=True))


if __name__ == "__main__":
    main()
