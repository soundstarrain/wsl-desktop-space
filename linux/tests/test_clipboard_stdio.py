import asyncio
import io
import os
import struct
import unittest
from unittest.mock import patch

from test_clipboard_bridge import FakeEndpoint
from test_clipboard_image import bmp_pixels, packed_dib, png_fixture

from clipboard_bridge import ClipboardBridge, ClipboardEndpointError
from clipboard_image import MAX_INPUT_BYTES, canonical_image_hash, png_to_bmp
from clipboard_stdio import (
    MAX_HEADER_BYTES, StdioClipboardEndpoint, _encode_frame, _read_frame, _selection, _serve,
)


_TEXT = "text/plain;charset=utf-8"
_TIMEOUT = 3


class FrameTests(unittest.TestCase):
    def test_round_trip_compact_json_and_fragmented_reads(self):
        class FragmentedInput(io.BytesIO):
            def read(self, size):
                return super().read(min(size, 3))

        header = {"op": "status", "status": "degraded", "reason": "测试"}
        encoded = b'{"op":"status","status":"degraded","reason":"' + "测试".encode() + b'"}'
        packet = _encode_frame(header)
        self.assertEqual(packet, struct.pack(">II", len(encoded), 0) + encoded)

        selection = {"op": "set", "kind": "image", "mime": "image/png", "seq": 17}
        payload = b"\x00\r\n\xff\x89\x00"
        stream = FragmentedInput(packet + _encode_frame(selection, payload))
        self.assertEqual(_read_frame(stream.read), (header, b""))
        self.assertEqual(_read_frame(stream.read), (selection, payload))
        self.assertIsNone(_read_frame(stream.read))

    def test_oversize_lengths_rejected_before_reading_body(self):
        for lengths in ((MAX_HEADER_BYTES + 1, 0), (2, MAX_INPUT_BYTES + 1), (0, 0)):
            with self.subTest(lengths=lengths):
                stream = io.BytesIO(struct.pack(">II", *lengths) + b"{}")
                with self.assertRaises(ClipboardEndpointError):
                    _read_frame(stream.read)
                self.assertEqual(stream.tell(), 8)

        with self.assertRaises(ClipboardEndpointError):
            _encode_frame({"reason": "x" * MAX_HEADER_BYTES})
        with self.assertRaises(ClipboardEndpointError):
            _encode_frame({"op": "set"}, b"x" * MAX_INPUT_BYTES, b"x")

    def test_sequence_matches_windows_unsigned_64_bit_field(self):
        for seq in (0, 2**64 - 1):
            self.assertEqual(_selection({"op": "clear", "seq": seq}, b""), {})
        for seq in (-1, 2**64, True, 0.0, "1"):
            with self.subTest(seq=seq):
                with self.assertRaises(ClipboardEndpointError):
                    _selection({"op": "clear", "seq": seq}, b"")

    def test_bad_json_and_truncated_frames_are_errors(self):
        invalid_headers = (b"{", b"[]", b'"string"', b'{"x":NaN}', b'{"x":"\xff"}')
        for invalid in invalid_headers:
            with self.subTest(invalid=invalid):
                stream = io.BytesIO(struct.pack(">II", len(invalid), 0) + invalid)
                with self.assertRaises(ClipboardEndpointError):
                    _read_frame(stream.read)

        packet = _encode_frame({"op": "set", "kind": "text", "seq": 1}, b"abc")
        for cut in (1, 8, 9, len(packet) - 1):
            with self.subTest(cut=cut):
                with self.assertRaisesRegex(ClipboardEndpointError, "truncated"):
                    _read_frame(io.BytesIO(packet[:cut]).read)


class _Output(io.BytesIO):
    def __init__(self):
        super().__init__()
        self.flushed = asyncio.Event()
        self.flushes = 0

    def flush(self):
        super().flush()
        self.flushes += 1
        self.flushed.set()

    def frames(self):
        read = io.BytesIO(self.getvalue()).read
        return list(iter(lambda: _read_frame(read), None))


class _ObservedEndpoint(StdioClipboardEndpoint):
    def __init__(self, stdin, stdout):
        super().__init__(stdin, stdout)
        self.received = asyncio.Queue()

    async def start(self, on_change, *, on_error=None):
        def changed(mimes):
            on_change(mimes)
            self.received.put_nowait((asyncio.get_running_loop(), tuple(mimes)))

        await super().start(changed, on_error=on_error)


class _PipeTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        read_fd, write_fd = os.pipe()
        self.stdin = os.fdopen(read_fd, "rb", buffering=0)
        self.host = os.fdopen(write_fd, "wb", buffering=0)
        self.output = _Output()
        self.outer = _ObservedEndpoint(self.stdin, self.output)
        self.inner = FakeEndpoint()
        self.addAsyncCleanup(self.close_pipe)

    async def close_pipe(self):
        self.host.close()
        await self.outer.close()
        if self.outer._reader is not None:
            await asyncio.to_thread(self.outer._reader.join, _TIMEOUT)
            self.assertFalse(self.outer._reader.is_alive())
        self.stdin.close()
        self.output.close()


class StdioBridgeTests(_PipeTests):
    async def asyncSetUp(self):
        await super().asyncSetUp()
        self.bridge = ClipboardBridge(self.outer, self.inner)
        self.addAsyncCleanup(self.bridge.stop)
        self.assertEqual(await self.bridge.start(), "ready")

    async def settle(self):
        await asyncio.wait_for(asyncio.gather(*self.bridge._tasks), _TIMEOUT)

    async def receive(self, header, data=b""):
        self.host.write(_encode_frame(header, data))
        loop, mimes = await asyncio.wait_for(self.outer.received.get(), _TIMEOUT)
        self.assertIs(loop, asyncio.get_running_loop())
        await self.settle()
        return mimes

    async def test_windows_chinese_multiline_empty_text_then_clear(self):
        values = ("Windows → Plasma 中文\n第二行\r\n第三行".encode(), b"")
        for seq, data in enumerate(values, start=1):
            header = {"op": "set", "kind": "text", "seq": seq}
            self.assertEqual(await self.receive(header, data), (_TEXT,))
            self.assertEqual(await self.outer.fetch(_TEXT), data)
            self.assertEqual(self.inner.published[-1], {_TEXT: data, "text/plain": data})
        self.assertEqual(await self.receive({"op": "clear", "seq": 3}), ())
        self.assertIsNone(await self.outer.fetch(_TEXT))
        self.assertEqual(len(self.inner.published), 2)
        self.assertEqual(self.output.frames(), [])

    async def test_windows_raw_dib_becomes_opaque_png_without_echo(self):
        rows = [[(5, 7, 11, 0), (23, 31, 47, 0)]]
        echo = png_fixture(2, 1, 2, b"\0\x05\x07\x0b\x17\x1f\x2f", level=0)
        for seq, dib_header in enumerate((40, 108, 124), start=1):
            with self.subTest(dib_header=dib_header):
                dib = packed_dib(rows, header=dib_header, file_header=False, bitfields=dib_header > 40)
                header = {"op": "set", "kind": "image", "mime": "image/bmp", "seq": seq}
                self.assertEqual(await self.receive(header, dib), ("image/bmp",))
                sent, = self.inner.published[-1].values()
                self.assertEqual(sent[24:26], b"\x08\x02")  # 8-bit RGB PNG
                self.assertEqual(bmp_pixels(png_to_bmp(sent)[0]), b"\x05\x07\x0b\xff\x17\x1f\x2f\xff")
                self.inner.change({"image/png": echo})
                await self.settle()
                self.assertEqual(self.output.frames(), [])
        self.assertEqual(len(self.inner.published), 3)

    async def test_plasma_png_reaches_windows_as_bmp_plus_png_without_echo(self):
        rgba = b"\x05\x07\x0b\x80\x17\x1f\x2f\xff"
        png = png_fixture(2, 1, 6, b"\0" + rgba)
        self.inner.change({"image/png": png, _TEXT: b"also offered"})
        await self.settle()
        (header, payload), = self.output.frames()
        self.assertEqual(header, {"op": "set", "kind": "image", "bmp_len": len(payload) - len(png),
                                  "png_len": len(png), "seq": 1})
        bmp = payload[:header["bmp_len"]]
        self.assertTrue(bmp.startswith(b"BM"))
        self.assertEqual(struct.unpack_from("<I", bmp, 2)[0], len(bmp))
        self.assertEqual(bmp_pixels(bmp), rgba)
        self.assertEqual(payload[header["bmp_len"]:], png)
        self.assertEqual(self.output.flushes, 1)

        # Windows may echo back CF_DIB with the BMP file header stripped.
        await self.receive({"op": "set", "kind": "image", "mime": "image/bmp", "seq": 8}, bmp[14:])
        self.assertEqual(self.inner.published, [])
        self.assertEqual(self.output.flushes, 1)

    async def test_plasma_text_round_trip_and_outgoing_sequence(self):
        for seq, data in enumerate(("Plasma → Windows 中文\n第二行".encode(), b""), start=1):
            self.inner.change({_TEXT: data})
            await self.settle()
            header = {"op": "set", "kind": "text", "seq": seq}
            self.assertEqual(self.output.frames()[-1], (header, data))
            await self.receive(header, data)
            self.assertEqual(self.inner.published, [])
        self.assertEqual(self.output.flushes, 2)

    async def test_direct_publish_uses_text_aliases_and_converts_png_only(self):
        for seq, mime in enumerate((_TEXT, "text/plain", "UTF8_STRING"), start=1):
            await self.outer.publish({mime: b""})
            self.assertEqual(self.output.frames()[-1], ({"op": "set", "kind": "text", "seq": seq}, b""))

        png = png_fixture(1, 1, 2, b"\0\x01\x02\x03")
        bmp, _ = png_to_bmp(png)
        await self.outer.publish({"image/png": png})
        self.assertEqual(self.output.frames()[-1], (
            {"op": "set", "kind": "image", "bmp_len": len(bmp), "png_len": len(png), "seq": 4}, bmp + png,
        ))

        with patch("clipboard_stdio.MAX_INPUT_BYTES", len(bmp)):
            # A fresh output stream keeps earlier packets above this test's small limit out of the decoder.
            self.output.seek(0)
            self.output.truncate()
            await self.outer.publish({"image/bmp": bmp, "image/png": png})
            self.assertEqual(self.output.frames(), [(
                {"op": "set", "kind": "image", "bmp_len": len(bmp), "png_len": 0, "seq": 5}, bmp,
            )])
        with patch("clipboard_stdio.MAX_INPUT_BYTES", len(bmp) - 1):
            with self.assertRaisesRegex(ClipboardEndpointError, "BMP exceeds"):
                await self.outer.publish({"image/bmp": bmp})
        self.assertEqual(self.output.flushes, 5)

    async def test_plasma_packed_dib_offer_becomes_bmp_file(self):
        dib = packed_dib([[(19, 41, 72, 0)]], file_header=False)
        self.inner.change({"image/bmp": dib})
        await self.settle()
        (header, payload), = self.output.frames()
        bmp = payload[:header["bmp_len"]]
        self.assertTrue(bmp.startswith(b"BM"))
        self.assertEqual(canonical_image_hash("image/bmp", bmp), canonical_image_hash("image/bmp", dib))

    async def test_password_hint_is_never_forwarded(self):
        self.inner.change({_TEXT: b"secret", "x-kde-passwordManagerHint": b""})
        await self.settle()
        self.assertEqual(self.inner.fetched, [])
        self.assertEqual(self.output.getvalue(), b"")


class StdioServiceTests(_PipeTests):
    async def asyncSetUp(self):
        await super().asyncSetUp()
        self.service = asyncio.create_task(_serve(self.outer, self.inner))
        self.addAsyncCleanup(self.stop_service)
        await asyncio.wait_for(self.output.flushed.wait(), _TIMEOUT)
        self.assertEqual(self.output.frames(), [self.status("ready")])

    def status(self, value, reason=None):
        return {"op": "status", "status": value, "reason": reason}, b""

    async def stop_service(self):
        self.host.close()
        await asyncio.wait_for(self.service, _TIMEOUT)

    async def check_stopped(self, *statuses):
        await asyncio.wait_for(self.service, _TIMEOUT)
        self.assertEqual(self.inner.closed, 1)
        self.assertTrue(self.outer.closed)
        self.assertEqual(self.output.frames(), [self.status("ready"), *statuses, self.status("disabled")])
        self.assertEqual(self.output.flushes, 2 + len(statuses))
        await self.outer.publish({_TEXT: b"after close"})
        self.assertEqual(self.output.flushes, 2 + len(statuses))

    async def test_close_frame_stops_service_while_pipe_stays_open(self):
        self.host.write(_encode_frame({"op": "close"}))
        await self.check_stopped()
        self.assertFalse(self.host.closed)

    async def test_stdin_eof_stops_service(self):
        self.host.close()
        await self.check_stopped()

    async def test_invalid_frame_reports_error_and_stops(self):
        with patch("sys.stderr", new_callable=io.StringIO) as stderr:
            self.host.write(struct.pack(">II", 1, 0) + b"{")
            await self.check_stopped(self.status("degraded", "Windows stdio clipboard endpoint unavailable"))
        self.assertIn("invalid stdio clipboard header JSON", stderr.getvalue())

    async def test_wayland_error_stops_stdin_reader_mid_frame(self):
        self.host.write(struct.pack(">II", 100, 0) + b"{")
        self.inner.on_error()
        await self.check_stopped(self.status("degraded", "inner Wayland data-control clipboard endpoint unavailable"))
        if os.name == "posix":
            self.assertFalse(self.outer._reader.is_alive())


if __name__ == "__main__":
    unittest.main()
