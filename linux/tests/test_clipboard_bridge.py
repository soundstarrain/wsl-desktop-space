import asyncio
from pathlib import Path
import socket
import struct
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

from test_clipboard_image import packed_dib, png_fixture

from clipboard_bridge import ClipboardBridge, ClipboardEndpointError, _image_payload
from clipboard_image import bmp_to_png
from clipboard_wayland import ExtDataControlEndpoint


_TEXT = "text/plain;charset=utf-8"


class FakeEndpoint:
    def __init__(self):
        self.selection = {}
        self.fetched = []
        self.published = []
        self.owner = None
        self.on_change = self.on_error = None
        self.closed = 0

    async def start(self, on_change, *, on_error=None):
        self.on_change, self.on_error = on_change, on_error

    def change(self, offers):
        self.selection = offers
        self.on_change(tuple(offers))

    async def fetch(self, mime):
        self.fetched.append(mime)
        return self.selection.get(mime)

    async def publish(self, offers):
        self.published.append(offers)

    async def close(self):
        self.closed += 1
        self.on_change = self.on_error = None
        if self.owner is not None:
            self.owner.terminate()
            await self.owner.wait()


class ClipboardBridgeTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.outer, self.inner = FakeEndpoint(), FakeEndpoint()
        self.statuses = []

        async def status(state, reason):
            self.statuses.append((state, reason))

        self.bridge = ClipboardBridge(self.outer, self.inner, status)
        self.addAsyncCleanup(self.bridge.close)
        self.assertEqual(await self.bridge.start(), "ready")

    async def settle(self):
        await asyncio.wait_for(asyncio.gather(*self.bridge._tasks, return_exceptions=True), 3)

    async def test_feedback_suppressed_once_after_transcode(self):
        rgba = [[(5, 7, 11, 0), (23, 31, 47, 0)]]
        bmp = packed_dib(rgba)
        self.outer.change({"image/bmp": bmp})
        await self.settle()
        sent = self.inner.published[0]["image/png"]
        self.assertEqual(sent, bmp_to_png(bmp)[0])

        # Different IDAT bytes, same pixels. Only the first echo is suppressed.
        recoded = png_fixture(2, 1, 2, b"\0\x05\x07\x0b\x17\x1f\x2f", level=0)
        self.assertNotEqual(recoded, sent)
        self.inner.change({"image/png": recoded})
        await self.settle()
        self.assertEqual(self.outer.published, [])
        self.inner.change({"image/png": recoded})
        await self.settle()
        self.assertEqual(len(self.outer.published), 1)
        self.assertIn("image/bmp", self.outer.published[0])

        # The lossy STRING fallback has a different canonical text hash.
        self.inner.change({_TEXT: "剪贴板".encode()})
        await self.settle()
        self.outer.change({"STRING": self.outer.published[-1]["STRING"]})
        await self.settle()
        self.assertEqual(len(self.inner.published), 1)

    async def test_newer_copy_wins_when_decode_finishes_late(self):
        loop = asyncio.get_running_loop()
        decoding = asyncio.Event()
        finished = asyncio.Event()
        release = threading.Event()

        def slow_decode(*args):
            loop.call_soon_threadsafe(decoding.set)
            try:
                if not release.wait(3):
                    raise RuntimeError("test did not release the decoder")
                return _image_payload(*args)
            finally:
                loop.call_soon_threadsafe(finished.set)

        with patch("clipboard_bridge._image_payload", slow_decode):
            self.outer.change({"image/bmp": packed_dib([[(1, 2, 3, 0)]])})
            try:
                await asyncio.wait_for(decoding.wait(), 3)
                self.inner.change({_TEXT: b"newer selection"})
                await self.settle()
                self.assertEqual(self.outer.published[0][_TEXT], b"newer selection")
            finally:
                release.set()
            await asyncio.wait_for(finished.wait(), 3)
            await self.settle()
            self.assertEqual(self.inner.published, [])

    async def test_password_hint_skipped(self):
        for mime in ("x-kde-passwordManagerHint", "application/x-kde-passwordManagerHint"):
            self.inner.change({_TEXT: b"secret", mime: b"secret"})
            await self.settle()
            self.assertEqual(self.inner.fetched, [])
            self.assertEqual(self.outer.published, [])

    async def test_owner_reaped_on_close(self):
        self.inner.owner = await asyncio.create_subprocess_exec(
            sys.executable, "-c", "import time; time.sleep(60)",
        )
        self.addCleanup(lambda: self.inner.owner.kill() if self.inner.owner.returncode is None else None)
        await asyncio.wait_for(self.bridge.close(), 3)
        self.assertIsNotNone(self.inner.owner.returncode)
        self.assertEqual((self.outer.closed, self.inner.closed), (1, 1))
        self.assertEqual(self.statuses, [("ready", None), ("disabled", None)])
        await self.bridge.stop()
        self.assertEqual((self.outer.closed, self.inner.closed), (1, 1))

    async def test_late_x11_targets_keep_their_original_event_serial(self):
        targets = asyncio.get_running_loop().create_future()
        self.outer.selection = {_TEXT: b"old"}
        self.outer.on_change(targets)
        self.inner.change({_TEXT: b"new"})
        await self.settle()
        targets.set_result((_TEXT,))
        await self.settle()
        self.assertEqual(self.inner.published, [])
        self.assertEqual(self.outer.published[0][_TEXT], b"new")

    async def test_endpoint_failure_degrades_and_closes_both_owners(self):
        self.outer.on_error()
        await asyncio.wait_for(self.bridge._failure_task, 3)
        self.assertEqual(self.bridge.status, "degraded")
        self.assertEqual(self.statuses[-1], ("degraded", "outer X11 clipboard endpoint unavailable"))
        self.assertEqual((self.outer.closed, self.inner.closed), (1, 1))

    async def test_start_failure_and_disabled_status(self):
        self.inner.start = self._fail_start
        await self.bridge.stop()
        self.assertEqual(await self.bridge.start(), "degraded")
        self.assertIn("Wayland data-control", self.bridge.reason)
        self.bridge.enabled = False
        self.assertEqual(await self.bridge.start(), "disabled")

    @staticmethod
    async def _fail_start(on_change, *, on_error=None):
        raise ClipboardEndpointError("missing socket")


@unittest.skipUnless(hasattr(socket.socket, "sendmsg"), "requires Linux Wayland socket support")
class WaylandRegistryTests(unittest.IsolatedAsyncioTestCase):
    async def test_prefers_ext_and_falls_back_to_wlr_v1(self):
        ext = "ext_data_control_manager_v1"
        wlr = "zwlr_data_control_manager_v1"
        for protocols, expected in (((wlr,), wlr), ((wlr, ext), ext)):
            with self.subTest(protocols=protocols):
                await asyncio.wait_for(self.check_registry(protocols, expected), 3)

    async def check_registry(self, protocols, expected):
        def u32(*values):
            return struct.pack("=" + "I" * len(values), *values)

        def wire_string(value):
            data = value.encode() + b"\0"
            return u32(len(data)) + data + b"\0" * (-len(data) % 4)

        def event(object_id, opcode, data=b""):
            return u32(object_id, ((8 + len(data)) << 16) | opcode) + data

        with tempfile.TemporaryDirectory() as directory:
            address = str(Path(directory) / "wayland-test")
            connected = asyncio.get_running_loop().create_future()
            server = await asyncio.start_unix_server(
                lambda reader, writer: connected.set_result((reader, writer)), address,
            )
            endpoint = ExtDataControlEndpoint(address, timeout=1)
            startup = asyncio.create_task(endpoint.start(lambda mimes: None))
            async with server:
                reader, writer = await connected
                try:
                    async def request(object_id, opcode):
                        dest, header = struct.unpack("=II", await reader.readexactly(8))
                        self.assertEqual((dest, header & 0xffff), (object_id, opcode))
                        return await reader.readexactly((header >> 16) - 8)

                    registry, = struct.unpack("=I", await request(1, 1))
                    sync, = struct.unpack("=I", await request(1, 0))
                    names = ("wl_seat", *protocols)
                    for name, interface in enumerate(names, start=40):
                        writer.write(event(registry, 0, u32(name) + wire_string(interface) + u32(2)))
                    writer.write(event(sync, 0, u32(0)) + event(1, 1, u32(sync)))
                    await writer.drain()

                    seat = await request(registry, 0)
                    manager = await request(registry, 0)
                    self.assertEqual(seat[:-4], u32(40) + wire_string("wl_seat") + u32(1))
                    self.assertEqual(manager[:-4], u32(40 + names.index(expected)) + wire_string(expected) + u32(1))
                    manager_id, = struct.unpack("=I", manager[-4:])
                    device_id, seat_id = struct.unpack("=II", await request(manager_id, 1))
                    self.assertEqual(seat_id, struct.unpack("=I", seat[-4:])[0])
                    sync, = struct.unpack("=I", await request(1, 0))
                    writer.write(event(device_id, 1, u32(0)))
                    writer.write(event(sync, 0, u32(0)) + event(1, 1, u32(sync)))
                    await writer.drain()
                    await startup
                    self.assertEqual(endpoint.protocol, expected)
                finally:
                    if not startup.done():
                        startup.cancel()
                    await asyncio.gather(startup, return_exceptions=True)
                    await endpoint.close()
                    writer.close()
                    await writer.wait_closed()
