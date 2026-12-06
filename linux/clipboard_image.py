"""Bounded clipboard image conversion with no dependencies beyond the stdlib."""

import hashlib
import struct
import zlib
from dataclasses import dataclass
from functools import lru_cache
from typing import Iterator


MAX_INPUT_BYTES = 24 * 1024 * 1024
MAX_PIXELS = 16_000_000
MAX_PIXEL_BYTES = 72 * 1024 * 1024
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
BMP_MIMES = ("image/bmp", "image/x-bmp", "image/x-ms-bmp")

_BMP_RGB_MASKS = (0x00FF0000, 0x0000FF00, 0x000000FF)
_BMP_RGB555_MASKS = (0x7C00, 0x03E0, 0x001F)
_NIBBLE_PIXELS = tuple(bytes((value >> shift) & 15 for value in range(256)) for shift in (4, 0))
_BIT_PIXELS = tuple(bytes((value >> shift) & 1 for value in range(256)) for shift in range(7, -1, -1))
_BLOCK = 65536
_ADAM7 = ((0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4),
          (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2))
_PNG_CHANNELS = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}


class ImageCodecError(ValueError):
    """Malformed, unsupported, or oversized clipboard image."""


@dataclass
class _Image:
    width: int
    height: int
    channels: int
    pixels: bytearray

    def digest(self) -> bytes:
        # Hash the dimensions and top-down RGBA8 pixels, with implicit opaque alpha.
        digest = hashlib.sha256(struct.pack(">II", self.width, self.height))
        if self.channels == 4:
            digest.update(self.pixels)
        else:
            for start in range(0, len(self.pixels), _BLOCK * 3):
                rgb = self.pixels[start:start + _BLOCK * 3]
                rgba = bytearray(b"\xff") * (len(rgb) // 3 * 4)
                for channel in range(3):
                    rgba[channel::4] = rgb[channel::3]
                digest.update(rgba)
        return digest.digest()


def _check_input(data: bytes) -> None:
    if len(data) > MAX_INPUT_BYTES:
        raise ImageCodecError("image input exceeds 24 MiB")


def _check_size(width: int, height: int, buffer_size: int) -> None:
    if width <= 0 or height <= 0 or width * height > MAX_PIXELS:
        raise ImageCodecError("image dimensions exceed 16 megapixels or are invalid")
    if buffer_size > MAX_PIXEL_BYTES:
        raise ImageCodecError("pixel buffer exceeds 72 MiB")


@lru_cache(maxsize=32)
def _scale_table(maximum: int, shift: int = 0) -> bytes:
    return bytes((((value >> shift) & maximum) * 255 + maximum // 2) // maximum
                 for value in range(256))


def _bmp_channel(raw: memoryview, stride: int, mask: int) -> bytes:
    shift = (mask & -mask).bit_length() - 1
    maximum = mask >> shift
    bits = maximum.bit_length()
    if shift % 8 + bits <= 8:
        channel = raw[shift // 8::stride].tobytes()
        return channel if bits == 8 else channel.translate(_scale_table(maximum, shift % 8))

    if bits < 8:
        # The mask crosses a byte boundary. Shift whole pixels before taking the
        # low byte of each lane, and mask out bits from the adjacent pixel.
        shifted = (int.from_bytes(raw, "little") >> shift).to_bytes(len(raw), "little")
        return shifted[::stride].translate(_scale_table(maximum))
    return bytes(
        (((sample & mask) >> shift) * 255 + maximum // 2) // maximum
        for (sample,) in struct.iter_unpack("<H" if stride == 2 else "<I", raw)
    )


def _has_alpha(pixels: memoryview, mask: int) -> bool:
    for start in range(0, len(pixels), _BLOCK * 4):
        block = pixels[start:start + _BLOCK * 4]
        if mask == 0xFF000000:
            alpha = block[3::4].tobytes()
            if alpha.count(0) != len(alpha):
                return True
        elif int.from_bytes(block, "little") & int.from_bytes(
            struct.pack("<I", mask) * (len(block) // 4), "little"
        ):
            return True
    return False


def _read_bmp(data: bytes) -> _Image:
    _check_input(data)
    dib = 14 if data.startswith(b"BM") else 0
    if len(data) < dib + 40:
        raise ImageCodecError("truncated BMP header")
    file_size, file_offset = struct.unpack_from("<I4xI", data, 2) if dib else (0, 0)
    header, width, signed_height, planes, depth, compression, _, _, _, colors, _ = (
        struct.unpack_from("<IiiHHIIiiII", data, dib)
    )
    if header not in (40, 108, 124) or len(data) < dib + header:
        raise ImageCodecError("unsupported or truncated DIB header")
    if planes != 1 or depth not in (1, 4, 8, 16, 24, 32) or compression not in (0, 3):
        raise ImageCodecError("unsupported BMP pixel format")
    if compression == 3 and depth not in (16, 32):
        raise ImageCodecError("BMP bitfields require 16 or 32 bits per pixel")

    height = abs(signed_height)
    _check_size(width, height, width * height * 4)
    stride = depth // 8
    row_size = ((width * depth + 31) // 32) * 4
    bit_size = row_size * height
    minimum = dib + header
    alpha_mask = 0xFF000000 if stride == 4 else 0
    masks = _BMP_RGB555_MASKS if stride == 2 else _BMP_RGB_MASKS
    if compression == 3:
        if len(data) < dib + 52:
            raise ImageCodecError("truncated BMP channel masks")
        masks = struct.unpack_from("<III", data, dib + 40)
        alpha_mask = 0
        if header == 40:
            minimum += 12
            # Some 40-byte DIB producers append a fourth mask after the RGB masks.
            if colors == 0 and (file_offset == minimum + 4 if dib else
                                len(data) == minimum + 4 + bit_size):
                if len(data) < minimum + 4:
                    raise ImageCodecError("truncated BMP alpha mask")
                alpha_mask, = struct.unpack_from("<I", data, minimum)
                minimum += 4
        else:
            alpha_mask, = struct.unpack_from("<I", data, dib + 52)
        used = 0
        for mask in (*masks, alpha_mask):
            low_bit = mask & -mask
            if mask >> depth or mask & used or mask & (mask + low_bit):
                raise ImageCodecError("invalid or overlapping BMP channel masks")
            used |= mask
        if not all(masks):
            raise ImageCodecError("BMP RGB channel mask is empty")

    palette_offset = minimum
    if depth <= 8:
        colors = colors or (1 << depth)
        if colors > 1 << depth:
            raise ImageCodecError("invalid BMP palette size")
    minimum += colors * 4
    offset = file_offset if dib else minimum
    end = offset + bit_size
    if offset < minimum or end > len(data) or (file_size and not end <= file_size <= len(data)):
        raise ImageCodecError("invalid or truncated BMP pixel data")

    raw = memoryview(data)[offset:end]
    if depth <= 8:
        palette = memoryview(data)[palette_offset:minimum]
        return _read_indexed_bmp(raw, palette, width, signed_height, depth, row_size)

    channels = (*masks, alpha_mask) if alpha_mask and (stride == 2 or _has_alpha(raw, alpha_mask)) else masks
    count = len(channels)
    pixels = bytearray(width * height * count)
    for y in range(height):
        stored_y = height - 1 - y if signed_height > 0 else y
        row_start = stored_y * row_size
        for x in range(0, width, _BLOCK):
            size = min(_BLOCK, width - x)
            start = row_start + x * stride
            block = raw[start:start + size * stride]
            dst = (y * width + x) * count
            for index, mask in enumerate(channels):
                pixels[dst + index:dst + size * count:count] = _bmp_channel(block, stride, mask)
    return _Image(width, height, count, pixels)


def _read_indexed_bmp(
    raw: memoryview, palette: memoryview, width: int, signed_height: int, depth: int, row_size: int,
) -> _Image:
    height = abs(signed_height)
    pixels = bytearray(width * height * 3)
    row_bytes = (width * depth + 7) // 8
    rgb_tables = [palette[channel::4].tobytes().ljust(256, b"\0") for channel in (2, 1, 0)]
    for y in range(height):
        stored_y = height - 1 - y if signed_height > 0 else y
        start = stored_y * row_size
        indices = raw[start:start + row_bytes].tobytes()
        if depth != 8:
            tables = _NIBBLE_PIXELS if depth == 4 else _BIT_PIXELS
            expanded = bytearray(len(indices) * len(tables))
            for i, table in enumerate(tables):
                expanded[i::len(tables)] = indices.translate(table)
            indices = expanded[:width]
        if max(indices) >= len(palette) // 4:
            raise ImageCodecError("BMP palette index out of bounds")
        dst = y * width * 3
        for channel, table in enumerate(rgb_tables):
            pixels[dst + channel:dst + width * 3:3] = indices.translate(table)
    return _Image(width, height, 3, pixels)


def _chunk(kind: bytes, body: bytes) -> bytes:
    crc = zlib.crc32(body, zlib.crc32(kind))
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", crc)


def _write_png(image: _Image) -> bytes:
    color = 2 if image.channels == 3 else 6
    header = struct.pack(">IIBBBBB", image.width, image.height, 8, color, 0, 0, 0)
    output = [PNG_SIGNATURE, _chunk(b"IHDR", header)]
    compressor = zlib.compressobj(3)
    pixels = memoryview(image.pixels)
    stride = image.width * image.channels
    for start in range(0, len(pixels), stride):
        data = compressor.compress(b"\0")
        if data:
            output.append(_chunk(b"IDAT", data))
        data = compressor.compress(pixels[start:start + stride])
        if data:
            output.append(_chunk(b"IDAT", data))
    output.append(_chunk(b"IDAT", compressor.flush()))
    output.append(_chunk(b"IEND", b""))
    return b"".join(output)


def _png_chunks(data: bytes) -> Iterator[tuple[bytes, memoryview]]:
    offset = len(PNG_SIGNATURE)
    view = memoryview(data)
    while offset + 12 <= len(data):
        size, kind = struct.unpack_from(">I4s", data, offset)
        end = offset + 8 + size
        if end + 4 > len(data):
            raise ImageCodecError("truncated PNG chunk")
        if not kind.isalpha() or not 65 <= kind[2] <= 90:
            raise ImageCodecError("invalid PNG chunk type")
        body = view[offset + 8:end]
        crc, = struct.unpack_from(">I", data, end)
        if zlib.crc32(body, zlib.crc32(kind)) != crc:
            raise ImageCodecError("bad PNG chunk CRC")
        offset = end + 4
        if kind == b"IEND" and (size or offset != len(data)):
            raise ImageCodecError("invalid PNG end chunk")
        yield kind, body
        if kind == b"IEND":
            return
    raise ImageCodecError("missing PNG end chunk")


class _Inflate:
    def __init__(self, size: int) -> None:
        self.size = size
        self.data = bytearray()
        self.stream = zlib.decompressobj()

    def add(self, data: memoryview) -> None:
        for start in range(0, len(data), _BLOCK):
            pending = data[start:start + _BLOCK]
            while pending:
                try:
                    self.data.extend(self.stream.decompress(
                        pending, min(_BLOCK * 4, self.size - len(self.data) + 1)
                    ))
                except zlib.error as exc:
                    raise ImageCodecError("invalid PNG deflate stream") from exc
                if len(self.data) > self.size or self.stream.unused_data:
                    raise ImageCodecError("PNG deflate stream exceeds the image layout")
                pending = self.stream.unconsumed_tail

    def finish(self) -> bytearray:
        if not self.stream.eof or len(self.data) != self.size:
            raise ImageCodecError("incomplete PNG deflate stream")
        return self.data


def _unfilter(row: bytearray, previous: bytearray | None, step: int, mode: int) -> None:
    if mode == 0 or (mode == 2 and previous is None):
        return
    if mode == 1 or (mode == 4 and previous is None):
        for i in range(step, len(row)):
            row[i] = (row[i] + row[i - step]) & 255
    elif mode == 2:
        low = int.from_bytes(b"\x7f" * len(row), "little")
        a = int.from_bytes(row, "little")
        b = int.from_bytes(previous, "little")
        row[:] = (((a & low) + (b & low)) ^ ((a ^ b) & ~low)).to_bytes(len(row), "little")
    elif mode == 3:
        if previous is None:
            for i in range(step, len(row)):
                row[i] = (row[i] + (row[i - step] >> 1)) & 255
        else:
            for i in range(step):
                row[i] = (row[i] + (previous[i] >> 1)) & 255
            for i in range(step, len(row)):
                row[i] = (row[i] + ((row[i - step] + previous[i]) >> 1)) & 255
    elif mode == 4:
        for i in range(step):
            row[i] = (row[i] + previous[i]) & 255
        for i in range(step, len(row)):
            left, above, upper_left = row[i - step], previous[i], previous[i - step]
            pa, pb = abs(above - upper_left), abs(left - upper_left)
            pc = abs(left + above - 2 * upper_left)
            predictor = left if pa <= pb and pa <= pc else above if pb <= pc else upper_left
            row[i] = (row[i] + predictor) & 255
    else:
        raise ImageCodecError("invalid PNG row filter")


def _expand_row(
    row: bytearray, color: int, channels: int, palette: bytes, transparency: bytes
) -> bytearray:
    if color == 6 or (color == 2 and channels == 3):
        return row
    count = len(row) // _PNG_CHANNELS[color]
    expanded = bytearray(count * channels)
    if color == 3:
        if max(row) >= len(palette) // 3:
            raise ImageCodecError("PNG palette index out of bounds")
        for k in range(3):
            expanded[k::channels] = row.translate(palette[k::3].ljust(256, b"\0"))
        if channels == 4:
            expanded[3::4] = row.translate(transparency.ljust(256, b"\xff"))
    elif color == 2:
        matches = -1
        for i, transparent in enumerate(transparency):
            channel = row[i::3]
            expanded[i::4] = channel
            key = bytearray(256)
            key[transparent] = 255
            matches &= int.from_bytes(channel.translate(key), "little")
        expanded[3::4] = (~matches & ((1 << (count * 8)) - 1)).to_bytes(count, "little")
    else:
        gray = row[::2] if color == 4 else row
        for k in range(3):
            expanded[k::channels] = gray
        if color == 4:
            expanded[3::4] = row[1::2]
        elif channels == 4:
            key = bytearray(b"\xff") * 256
            key[transparency[0]] = 0
            expanded[3::4] = gray.translate(key)
    return expanded


def _read_png(data: bytes) -> _Image:
    _check_input(data)
    if not data.startswith(PNG_SIGNATURE):
        raise ImageCodecError("invalid PNG signature")
    chunks = _png_chunks(data)
    kind, body = next(chunks)
    if kind != b"IHDR" or len(body) != 13:
        raise ImageCodecError("invalid PNG header")
    width, height, depth, color, compression, filtering, interlace = struct.unpack(">IIBBBBB", body)
    if (depth != 8 or color not in _PNG_CHANNELS or compression != 0 or
            filtering != 0 or interlace not in (0, 1)):
        raise ImageCodecError("unsupported PNG pixel format")
    step = _PNG_CHANNELS[color]
    layout = _ADAM7 if interlace else ((0, 0, 1, 1),)
    passes = [(x, y, dx, dy, (width - x + dx - 1) // dx, (height - y + dy - 1) // dy)
              for x, y, dx, dy in layout if width > x and height > y]
    size = sum((pw * step + 1) * ph for _, _, _, _, pw, ph in passes)
    _check_size(width, height, max(size, width * height * 4))

    inflate = _Inflate(size)
    palette = transparency = b""
    have_data = data_ended = False
    for kind, body in chunks:
        if kind == b"IDAT":
            if data_ended or (color == 3 and not palette):
                raise ImageCodecError("invalid PNG image data order")
            inflate.add(body)
            have_data = True
            continue
        data_ended = have_data
        if kind == b"PLTE":
            if (have_data or palette or transparency or color in (0, 4) or
                    not 0 < len(body) <= 768 or len(body) % 3):
                raise ImageCodecError("invalid PNG palette")
            palette = bytes(body)
        elif kind == b"tRNS":
            if have_data or transparency:
                raise ImageCodecError("invalid PNG transparency order")
            if color == 3 and 0 < len(body) <= len(palette) // 3:
                transparency = bytes(body)
            elif color in (0, 2) and len(body) == 2 * step and not any(body[::2]):
                transparency = body[1::2].tobytes()
            else:
                raise ImageCodecError("invalid PNG transparency")
        elif kind == b"IEND":
            break
        elif not kind[0] & 32:
            raise ImageCodecError("unknown or repeated critical PNG chunk")

    filtered = inflate.finish()
    channels = 4 if color in (4, 6) or transparency else 3
    pixels = bytearray(width * height * channels)
    offset = 0
    for x, y, dx, dy, pw, ph in passes:
        previous = None
        row_size = pw * step
        for yy in range(y, y + ph * dy, dy):
            row = filtered[offset + 1:offset + 1 + row_size]
            _unfilter(row, previous, step, filtered[offset])
            previous = row
            offset += 1 + row_size
            expanded = _expand_row(row, color, channels, palette, transparency)
            start, end = (yy * width + x) * channels, (yy + 1) * width * channels
            if dx == 1:
                pixels[start:end] = expanded
            else:
                for channel in range(channels):
                    pixels[start + channel:end:dx * channels] = expanded[channel::channels]
    return _Image(width, height, channels, pixels)


def _write_bmp(image: _Image) -> bytes:
    opaque = image.channels == 3 or image.pixels[3::4].count(255) == image.width * image.height
    channels, header = (3, 40) if opaque else (4, 108)
    row_size = (image.width * channels + 3) & ~3
    bit_size = row_size * image.height
    offset = 14 + header
    output = bytearray(offset + bit_size)
    struct.pack_into("<2sI4xI", output, 0, b"BM", len(output), offset)
    struct.pack_into("<IiiHHIIiiII", output, 14, header, image.width, image.height, 1,
                     channels * 8, 0 if opaque else 3, bit_size, 0, 0, 0, 0)
    if not opaque:
        struct.pack_into("<IIIII", output, 54, *_BMP_RGB_MASKS, 0xFF000000, 0x73524742)
    src = memoryview(image.pixels)
    for y in range(image.height):
        dst = offset + (image.height - 1 - y) * row_size
        row = src[y * image.width * image.channels:(y + 1) * image.width * image.channels]
        for target, source in enumerate((2, 1, 0, 3)[:channels]):
            output[dst + target:dst + image.width * channels:channels] = row[source::image.channels]
    return bytes(output)


def bmp_to_png(data: bytes) -> tuple[bytes, bytes]:
    """Convert a BMP file or packed DIB to PNG and return its canonical SHA-256 digest."""
    image = _read_bmp(data)
    return _write_png(image), image.digest()


def png_to_bmp(data: bytes) -> tuple[bytes, bytes]:
    """Convert a PNG to a BMP file and return the source pixels' canonical SHA-256 digest."""
    image = _read_png(data)
    return _write_bmp(image), image.digest()


def canonical_image_hash(mime: str, data: bytes) -> bytes:
    """Return the SHA-256 of image dimensions and normalized RGBA pixels."""
    mime = mime.partition(";")[0].strip().lower()
    if mime == "image/png":
        return _read_png(data).digest()
    if mime in BMP_MIMES:
        return _read_bmp(data).digest()
    raise ImageCodecError("unsupported image MIME type")
