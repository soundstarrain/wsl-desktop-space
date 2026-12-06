import hashlib
from pathlib import Path
import struct
import sys
import unittest
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from clipboard_image import (
    MAX_INPUT_BYTES,
    MAX_PIXELS,
    PNG_SIGNATURE,
    ImageCodecError,
    bmp_to_png,
    canonical_image_hash,
    png_to_bmp,
)


def packed_dib(
    rows, *, header=40, file_header=True, top_down=False, bitfields=False, alpha_mask=0xff000000,
):
    """Build 32-bit Windows clipboard data from top-down RGBA tuples."""
    width, height = len(rows[0]), len(rows)
    pixels = bytes(value for row in (rows if top_down else reversed(rows))
                   for r, g, b, a in row for value in (b, g, r, a))
    dib = struct.pack("<IiiHHIIiiII", header, width, -height if top_down else height,
                      1, 32, 3 if bitfields else 0, len(pixels), 0, 0, 0, 0)
    if bitfields:
        dib += struct.pack("<IIII", 0x00ff0000, 0x0000ff00, 0x000000ff, alpha_mask)
    dib = dib.ljust(header, b"\0")
    if not file_header:
        return dib + pixels
    return struct.pack("<2sI4xI", b"BM", 14 + len(dib) + len(pixels), 14 + len(dib)) + dib + pixels


def png_chunk(kind, data):
    return (struct.pack(">I", len(data)) + kind + data +
            struct.pack(">I", zlib.crc32(kind + data)))


def png_fixture(width, height, color, filtered, *, palette=b"", transparency=b"", level=6):
    header = struct.pack(">IIBBBBB", width, height, 8, color, 0, 0, 0)
    png = PNG_SIGNATURE + png_chunk(b"IHDR", header)
    if palette:
        png += png_chunk(b"PLTE", palette)
    if transparency:
        png += png_chunk(b"tRNS", transparency)
    compressed = zlib.compress(filtered, level)
    # Split inside the zlib stream to exercise sequential IDAT handling.
    return (png + png_chunk(b"IDAT", compressed[:5]) + png_chunk(b"IDAT", compressed[5:])
            + png_chunk(b"IEND", b""))


def pixel_hash(width, height, rgba):
    return hashlib.sha256(struct.pack(">II", width, height) + rgba).digest()


def bmp_pixels(data):
    """Read fixture-sized BMP output independently of the codec."""
    offset, = struct.unpack_from("<I", data, 10)
    width, height, _, depth = struct.unpack_from("<iiHH", data, 18)
    channels = depth // 8
    stride = (width * channels + 3) & ~3
    rgba = bytearray()
    for y in range(height - 1, -1, -1):
        for x in range(width):
            start = offset + y * stride + x * channels
            b, g, r = data[start:start + 3]
            rgba.extend((r, g, b, data[start + 3] if channels == 4 else 255))
    return bytes(rgba)


def filter_rows(rows, channels):
    filtered = bytearray()
    previous = bytes(len(rows[0]))
    for mode, row in enumerate(rows):
        filtered.append(mode)
        for i, pixel in enumerate(row):
            left = row[i - channels] if i >= channels else 0
            above = previous[i]
            diagonal = previous[i - channels] if i >= channels else 0
            p = left + above - diagonal
            paeth = min((left, above, diagonal), key=lambda value: abs(p - value))
            predictor = (0, left, above, (left + above) // 2, paeth)[mode]
            filtered.append((pixel - predictor) % 256)
        previous = row
    return filtered


class ClipboardImageTests(unittest.TestCase):
    def test_bmp_png_bmp_preserves_pixels_and_zero_alpha_fix(self):
        rows = [[(201, 32, 7, 0), (33, 99, 245, 0), (0, 42, 92, 0)],
                [(19, 65, 3, 0), (10, 20, 30, 0), (1, 255, 0, 0)]]
        opaque = bytes(value for row in rows for r, g, b, _ in row for value in (r, g, b, 255))
        for header in (40, 108, 124):
            for file_header in (False, True):
                for bitfields in (False, True):
                    with self.subTest(header=header, file_header=file_header, bitfields=bitfields):
                        raw = packed_dib(rows, header=header, file_header=file_header,
                                         top_down=not file_header, bitfields=bitfields)
                        png, digest = bmp_to_png(raw)
                        self.assertEqual(png[24:26], b"\x08\x02")
                        bmp, after = png_to_bmp(png)
                        self.assertEqual(bmp[:2], b"BM")
                        self.assertEqual(struct.unpack_from("<H", bmp, 28)[0], 24)
                        self.assertEqual(bmp_pixels(bmp), opaque)
                        self.assertEqual(digest, pixel_hash(3, 2, opaque))
                        self.assertEqual(after, digest)

        rgba = [[(1, 2, 3, 4), (90, 80, 70, 255), (7, 8, 9, 0)]]
        dib = packed_dib(rgba, header=124, bitfields=True, file_header=False)
        png, _ = bmp_to_png(dib)
        bmp, _ = png_to_bmp(png)
        self.assertEqual(bmp_pixels(bmp), b"\x01\x02\x03\x04ZPF\xff\x07\x08\x09\0")

    def test_all_png_filters_and_transparency(self):
        for color, samples, expected, palette, transparency in (
            (0, b"\x23\x78", b"###\0xxx\xff", b"", b"\0\x23"),
            (2, b"\x01\x02\x03\xf0\xe1\xd2", b"\x01\x02\x03\0\xf0\xe1\xd2\xff",
             b"", b"\0\x01\0\x02\0\x03"),
            (3, b"\x01\x02", b"\x12\x34\x56\x40\x79\x7a\x7b\xff",
             b"\1\2\3\x12\x34\x56\x79\x7a\x7b", b"\0\x40"),
            (4, b"\xd0\x30\x70\xff", b"\xd0\xd0\xd0\x30\x70\x70\x70\xff", b"", b""),
            (6, b"\x09\x34\x56\0\x23\xff\x13\xaa", b"\x09\x34\x56\0\x23\xff\x13\xaa", b"", b""),
        ):
            with self.subTest(color=color):
                width = 6
                rows = [samples * 3 if i % 2 == 0 else samples[len(samples) // 2:] + samples * 2
                        + samples[:len(samples) // 2] for i in range(5)]
                split = len(expected) // 2
                rgba = b"".join(expected * 3 if i % 2 == 0 else expected[split:] + expected * 2
                                + expected[:split] for i in range(5))
                png = png_fixture(width, 5, color, filter_rows(rows, len(samples) // 2),
                                  palette=palette, transparency=transparency)
                bmp, digest = png_to_bmp(png)
                self.assertEqual(bmp_pixels(bmp), rgba)
                self.assertEqual(digest, pixel_hash(width, 5, rgba))
                self.assertEqual(canonical_image_hash("image/bmp", bmp), digest)

    def test_packed_bitmap_palette_and_16bit_bitfields(self):
        palette = b"\x13\x07\x05\0\x2f\x1f\x17\0"
        indices = b"\1\0\1"
        for depth, stored in ((1, b"\xa0"), (4, b"\x10\x10"), (8, indices)):
            with self.subTest(depth=depth):
                row = stored.ljust(4, b"\0")
                dib = struct.pack("<IiiHHIIiiII", 40, 3, -1, 1, depth, 0, len(row), 0, 0, 2, 0)
                png, _ = bmp_to_png(dib + palette + row)
                bmp, _ = png_to_bmp(png)
                self.assertEqual(bmp_pixels(bmp), b"\x17\x1f\x2f\xff\x05\x07\x13\xff\x17\x1f\x2f\xff")

        row = struct.pack("<HHHH", 0xf800, 0x07e0, 0x001f, 0)
        dib = struct.pack("<IiiHHIIiiII", 40, 3, 1, 1, 16, 3, len(row), 0, 0, 0, 0)
        dib += struct.pack("<III", 0xf800, 0x07e0, 0x001f)
        png, _ = bmp_to_png(dib + row)
        bmp, _ = png_to_bmp(png)
        self.assertEqual(bmp_pixels(bmp), b"\xff\0\0\xff\0\xff\0\xff\0\0\xff\xff")

    def test_bounded_input_bad_crc_and_bomb_rejected(self):
        valid = png_fixture(1, 1, 2, b"\0\x14\x1e\x28")
        bad_crc = bytearray(valid)
        bad_crc[-1] ^= 0xff
        invalid = (
            (png_to_bmp, valid.ljust(MAX_INPUT_BYTES + 1, b"\0"), "24 MiB"),
            (png_to_bmp, bytes(bad_crc), "CRC"),
            (png_to_bmp, png_fixture(MAX_PIXELS + 1, 1, 2, b""), "16 megapixels"),
            (png_to_bmp, png_fixture(1, MAX_PIXELS, 6, b""), "72 MiB"),
            (png_to_bmp, png_fixture(1, 1, 6, b"\0" * (1024 * 1024)), "exceeds the image layout"),
            (bmp_to_png, packed_dib([[(1, 2, 3, 4)]])[:-1], "truncated"),
        )
        for decoder, payload, diagnostic in invalid:
            with self.subTest(diagnostic=diagnostic):
                with self.assertRaisesRegex(ImageCodecError, diagnostic):
                    decoder(payload)
