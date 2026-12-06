"""Synchronize selections between the two clipboard protocol endpoints."""

import asyncio
import hashlib
import inspect
import time
from collections import deque
from collections.abc import Awaitable, Callable, Sequence
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from typing import Literal, Protocol

from clipboard_image import (
    BMP_MIMES,
    MAX_INPUT_BYTES,
    ImageCodecError,
    bmp_to_png,
    canonical_image_hash,
    png_to_bmp,
)


ClipboardBridgeStatus = Literal["disabled", "ready", "degraded"]
StatusCallback = Callable[[ClipboardBridgeStatus, str | None], Awaitable[None] | None]
SelectionTypes = Sequence[str] | asyncio.Future[Sequence[str]]
SelectionCallback = Callable[[SelectionTypes], None]
EndpointErrorCallback = Callable[[], None]
_Side = Literal["outer", "inner"]

_TEXT_TYPES = ("text/plain;charset=utf-8", "utf8_string", "text/plain", "string")
_IMAGE_TYPES = ("image/png", *BMP_MIMES)
_SENSITIVE_TYPES = {
    "x-kde-passwordmanagerhint",
    "x-keepassxc",
    "x-gtk-clipboard-sensitive",
    "x-clipboard-sensitive",
    "excludeclipboardcontentfrommonitorprocessing",
}


class ClipboardEndpointError(RuntimeError):
    """A clipboard transport could not connect or complete a transfer."""


class ClipboardSelectionChanged(ClipboardEndpointError):
    """A newer selection arrived before publication could commit."""


class ClipboardEndpoint(Protocol):
    """All calls and callbacks run on the same asyncio event loop."""

    async def start(
        self, on_change: SelectionCallback, *, on_error: EndpointErrorCallback | None = None
    ) -> None:
        """Report selections immediately, with a future if targets are still being read."""

    async def fetch(self, mime: str) -> bytes | None:
        """Read a MIME type from the current remote selection, if still available."""

    async def publish(self, offers: dict[str, bytes]) -> None:
        """Take ownership of the selection and serve the given MIME types."""

    async def close(self) -> None:
        """Release ownership, pending transfers and the native connection."""


@dataclass(frozen=True)
class _Payload:
    offers: dict[str, bytes]
    raw_hash: bytes
    canonical_hash: bytes


@dataclass(frozen=True)
class _Fingerprint:
    raw_hashes: frozenset[bytes]
    canonical_hash: bytes


@dataclass(frozen=True)
class _Feedback:
    side: _Side
    expires: float
    payloads: dict[str, _Fingerprint]


def _is_sensitive(mimes: Sequence[str]) -> bool:
    for mime in mimes:
        name = _key(mime)
        subtype = name.partition(";")[0].rsplit("/", 1)[-1]
        if (subtype in _SENSITIVE_TYPES or "clipboard_state=sensitive" in name
                or "excludeclipboardcontentfrommonitorprocessing" in name):
            return True
    return False


def _key(mime: str) -> str:
    return "".join(mime.lower().split())


def _text_payload(mime: str, data: bytes, to_outer: bool) -> _Payload:
    text = data.decode("latin-1" if _key(mime) == "string" else "utf-8")
    utf8 = text.encode("utf-8")
    offers = {"text/plain;charset=utf-8": utf8, "text/plain": utf8}
    if to_outer:
        offers["UTF8_STRING"] = utf8
        offers["STRING"] = text.encode("latin-1", "replace")
    return _Payload(offers, hashlib.sha256(data).digest(), hashlib.sha256(utf8).digest())


def _image_payload(mime: str, data: bytes, to_outer: bool) -> _Payload:
    if _key(mime) == "image/png":
        offers = {"image/png": data}
        if to_outer:
            bmp, canonical = png_to_bmp(data)
            if len(bmp) <= MAX_INPUT_BYTES:
                offers["image/bmp"] = bmp
        else:
            canonical = canonical_image_hash(mime, data)
    else:
        png, canonical = bmp_to_png(data)
        offers = {"image/png": png} if len(png) <= MAX_INPUT_BYTES else {}
        if to_outer or not offers:
            offers["image/bmp"] = data
    return _Payload(offers, hashlib.sha256(data).digest(), canonical)


class ClipboardBridge:
    """Own two endpoints for one session and report status through on_status(status, reason).

    The status callback may be synchronous or asynchronous. SessionEvents.clipboard_status
    can be passed directly and supplies the window_token in the RPC notification.
    """

    def __init__(
        self, outer: ClipboardEndpoint, inner: ClipboardEndpoint,
        on_status: StatusCallback | None = None, *, enabled: bool = True,
        feedback_ttl: float = 3.0,
    ) -> None:
        self.outer = outer
        self.inner = inner
        self.enabled = enabled
        self.status: ClipboardBridgeStatus = "disabled"
        self.reason: str | None = None
        self.event_seq = 0
        self._on_status = on_status
        self._reported: tuple[ClipboardBridgeStatus, str | None] | None = None
        self._feedback_ttl = feedback_ttl
        self._feedback: deque[_Feedback] = deque(maxlen=32)
        self._lifecycle = asyncio.Lock()
        self._status_lock = asyncio.Lock()
        self._executor: ThreadPoolExecutor | None = None
        self._tasks: set[asyncio.Task[None]] = set()
        self._failure_task: asyncio.Task[None] | None = None
        self._latest: tuple[int, _Side, SelectionTypes] | None = None
        self._failed: _Side | None = None
        self._watching = False
        self._available = False

    async def start(self) -> ClipboardBridgeStatus:
        """Start both watches, or report disabled/degraded without blocking session launch."""
        async with self._lifecycle:
            if self._watching:
                return self.status
            if not self.enabled:
                await self._report("disabled")
                return self.status

            self._watching = True
            self._failed = None
            self._executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix="clipboard-image")
            try:
                outer, inner = await asyncio.gather(
                    self.outer.start(
                        lambda mimes: self._changed("outer", mimes),
                        on_error=lambda: self._endpoint_failed("outer"),
                    ),
                    self.inner.start(
                        lambda mimes: self._changed("inner", mimes),
                        on_error=lambda: self._endpoint_failed("inner"),
                    ),
                    return_exceptions=True,
                )
                if isinstance(outer, BaseException):
                    self._failed = "outer"
                elif isinstance(inner, BaseException):
                    self._failed = "inner"
                if self._failed:
                    reason = self._endpoint_reason(self._failed)
                    await self._close()
                    await self._report("degraded", reason)
                else:
                    self._available = True
                    await self._report("ready")
                    if self._available and self._latest and not self._tasks:
                        self._schedule(self._latest)
            except BaseException:
                await self._close()
                raise
            return self.status

    async def stop(self) -> None:
        """Release the selection owners and wait for pending work to finish."""
        async with self._lifecycle:
            if self._watching:
                await self._close()
            await self._report("disabled")

    async def close(self) -> None:
        await self.stop()

    async def _close(self) -> None:
        self._watching = self._available = False
        self.event_seq += 1
        self._latest = None
        self._feedback.clear()
        tasks = list(self._tasks)
        if self._failure_task is not None and self._failure_task is not asyncio.current_task():
            tasks.append(self._failure_task)
        self._failure_task = None
        for task in tasks:
            task.cancel()
        await asyncio.gather(self.outer.close(), self.inner.close(), *tasks, return_exceptions=True)
        if self._executor is not None:
            executor, self._executor = self._executor, None
            await asyncio.to_thread(executor.shutdown, cancel_futures=True)

    async def _report(self, status: ClipboardBridgeStatus, reason: str | None = None) -> None:
        async with self._status_lock:
            current = (status, reason)
            if current == self._reported:
                return
            self.status, self.reason = self._reported = current
            if self._on_status is not None:
                result = self._on_status(status, reason)
                if inspect.isawaitable(result):
                    await result

    @staticmethod
    def _endpoint_reason(side: _Side) -> str:
        return "outer X11 clipboard endpoint unavailable" if side == "outer" else (
            "inner Wayland data-control clipboard endpoint unavailable"
        )

    def _endpoint_failed(self, side: _Side) -> None:
        if not self._watching or self._failed:
            return
        self._failed = side
        self.event_seq += 1
        self._latest = None
        for task in self._tasks:
            task.cancel()
        if self._available:
            self._available = False
            self._failure_task = asyncio.create_task(self._degrade(side))

    async def _degrade(self, side: _Side) -> None:
        async with self._lifecycle:
            await self._close()
            await self._report("degraded", self._endpoint_reason(side))

    def _changed(self, side: _Side, mimes: SelectionTypes) -> None:
        if not self._watching or self._failed:
            return
        self.event_seq += 1
        for task in self._tasks:
            task.cancel()
        self._latest = None
        if mimes:
            types = mimes if isinstance(mimes, asyncio.Future) else tuple(mimes)
            self._latest = (self.event_seq, side, types)
            if self._available:
                self._schedule(self._latest)

    def _schedule(self, event: tuple[int, _Side, SelectionTypes]) -> None:
        task = asyncio.create_task(self._copy(*event))
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)

    def _consume_feedback(self, side: _Side, payloads: dict[str, _Payload]) -> bool:
        now = time.monotonic()
        while self._feedback and self._feedback[0].expires <= now:
            self._feedback.popleft()
        for entry in reversed(self._feedback):
            if side != entry.side:
                continue
            if all(
                (fingerprint := entry.payloads.get(kind)) is not None and
                (payload.raw_hash in fingerprint.raw_hashes or
                 payload.canonical_hash == fingerprint.canonical_hash)
                for kind, payload in payloads.items()
            ):
                self._feedback.remove(entry)
                return True
        return False

    async def _copy(self, seq: int, side: _Side, types: SelectionTypes) -> None:
        source, target = (self.outer, self.inner) if side == "outer" else (self.inner, self.outer)
        to_outer = side == "inner"
        target_side: _Side = "outer" if to_outer else "inner"
        payloads: dict[str, _Payload] = {}
        feedback = None
        transfer_failed = False
        try:
            mimes = await asyncio.shield(types) if isinstance(types, asyncio.Future) else types
            if seq != self.event_seq or _is_sensitive(mimes):
                return
            available = {_key(mime): mime for mime in mimes}
            for kind, choices in (("text", _TEXT_TYPES), ("image", _IMAGE_TYPES)):
                for key in choices:
                    if key not in available:
                        continue
                    mime = available[key]
                    try:
                        data = await source.fetch(mime)
                    except (ClipboardEndpointError, OSError, asyncio.TimeoutError):
                        transfer_failed = True
                        continue
                    if seq != self.event_seq:
                        return
                    if data is None or len(data) > MAX_INPUT_BYTES:
                        continue
                    try:
                        if kind == "text":
                            payloads[kind] = _text_payload(mime, data, to_outer)
                        else:
                            payloads[kind] = await asyncio.get_running_loop().run_in_executor(
                                self._executor, _image_payload, mime, data, to_outer
                            )
                    except (ImageCodecError, UnicodeDecodeError):
                        continue
                    break

            if seq != self.event_seq:
                return
            if not payloads:
                if transfer_failed:
                    await self._report("degraded", "clipboard transfer failed")
                return
            if self._consume_feedback(side, payloads):
                return
            offers: dict[str, bytes] = {}
            fingerprints = {}
            for kind, payload in payloads.items():
                bounded = {mime: data for mime, data in payload.offers.items()
                           if len(data) <= MAX_INPUT_BYTES}
                if bounded:
                    offers.update(bounded)
                    hashes = {payload.raw_hash}
                    hashes.update(hashlib.sha256(data).digest() for data in set(bounded.values()))
                    fingerprints[kind] = _Fingerprint(
                        frozenset(hashes), payload.canonical_hash,
                    )
            if offers:
                feedback = _Feedback(target_side, time.monotonic() + self._feedback_ttl, fingerprints)
                self._feedback.append(feedback)
                await target.publish(offers)
                if seq == self.event_seq:
                    await self._report("ready")
        except (ClipboardEndpointError, OSError, asyncio.TimeoutError) as exc:
            if feedback is not None and feedback in self._feedback:
                self._feedback.remove(feedback)
            if seq == self.event_seq and not isinstance(exc, ClipboardSelectionChanged):
                await self._report("degraded", "clipboard transfer failed")
