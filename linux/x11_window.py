"""Identify, decorate and keep the nested KWin client tagged on WSLg :0."""

from __future__ import annotations

import argparse
from collections.abc import Callable, Iterator
import ctypes as C
import select
import signal
import sys
import time


Window = Atom = C.c_ulong
Display_p = C.c_void_p
_MOTIF_WM_HINTS = (C.c_long * 5)(2, 0, 0, 0, 0)
_CLIENT_MESSAGE = 33
_PROPERTY_NOTIFY = 28
_DESTROY_NOTIFY = 17
_STRUCTURE_NOTIFY_MASK = 1 << 17
_SUBSTRUCTURE_NOTIFY_MASK = 1 << 19
_SUBSTRUCTURE_REDIRECT_MASK = 1 << 20
_PROPERTY_CHANGE_MASK = 1 << 22
_IS_VIEWABLE = 2


class XWindowAttributes(C.Structure):
    _fields_ = [
        ("x", C.c_int), ("y", C.c_int), ("width", C.c_int), ("height", C.c_int),
        ("border_width", C.c_int), ("depth", C.c_int), ("visual", C.c_void_p),
        ("root", Window), ("window_class", C.c_int), ("bit_gravity", C.c_int),
        ("win_gravity", C.c_int), ("backing_store", C.c_int), ("backing_planes", C.c_ulong),
        ("backing_pixel", C.c_ulong), ("save_under", C.c_int), ("colormap", C.c_ulong),
        ("map_installed", C.c_int), ("map_state", C.c_int), ("all_event_masks", C.c_long),
        ("your_event_mask", C.c_long), ("do_not_propagate_mask", C.c_long),
        ("override_redirect", C.c_int), ("screen", C.c_void_p),
    ]


_EVENT_FIELDS = [
    ("type", C.c_int), ("serial", C.c_ulong), ("send_event", C.c_int), ("display", Display_p),
]


class _ClientData(C.Union):
    _fields_ = [("b", C.c_char * 20), ("s", C.c_short * 10), ("l", C.c_long * 5)]


class XClientMessageEvent(C.Structure):
    _fields_ = _EVENT_FIELDS + [
        ("window", Window), ("message_type", Atom), ("format", C.c_int), ("data", _ClientData),
    ]


class _PropertyEvent(C.Structure):
    _fields_ = _EVENT_FIELDS + [
        ("window", Window), ("atom", Atom), ("time", C.c_ulong), ("state", C.c_int),
    ]


class _DestroyEvent(C.Structure):
    _fields_ = _EVENT_FIELDS + [("event", Window), ("window", Window)]


class XEvent(C.Union):
    _fields_ = [
        ("type", C.c_int), ("client", XClientMessageEvent), ("property", _PropertyEvent),
        ("destroy", _DestroyEvent), ("pad", C.c_long * 24),
    ]


class _XErrorEvent(C.Structure):
    _fields_ = [
        ("type", C.c_int), ("display", Display_p), ("resourceid", C.c_ulong), ("serial", C.c_ulong),
        ("error_code", C.c_ubyte), ("request_code", C.c_ubyte), ("minor_code", C.c_ubyte),
    ]


_ErrorHandler = C.CFUNCTYPE(C.c_int, Display_p, C.POINTER(_XErrorEvent))
_errors: dict[int, int] = {}


@_ErrorHandler
def _handle_error(display: int, event: C.POINTER(_XErrorEvent)) -> int:
    _errors[display] = event.contents.error_code
    return 0


def _load_x11() -> C.CDLL:
    if sys.platform != "linux" or C.sizeof(C.c_void_p) != 8:
        raise OSError("outer window tracking requires 64-bit Linux Xlib")
    assert C.sizeof(_MOTIF_WM_HINTS) == 40
    assert C.sizeof(XEvent) == 192
    x11 = C.CDLL("libX11.so.6")
    pointer, integer, long, ulong = C.POINTER, C.c_int, C.c_long, C.c_ulong
    declarations = (
        ("XOpenDisplay", Display_p, [C.c_char_p]),
        ("XCloseDisplay", integer, [Display_p]),
        ("XDefaultRootWindow", Window, [Display_p]),
        ("XConnectionNumber", integer, [Display_p]),
        ("XQueryTree", integer, [
            Display_p, Window, pointer(Window), pointer(Window), pointer(pointer(Window)), pointer(C.c_uint),
        ]),
        ("XGetWindowAttributes", integer, [Display_p, Window, pointer(XWindowAttributes)]),
        ("XInternAtom", Atom, [Display_p, C.c_char_p, integer]),
        ("XGetWindowProperty", integer, [
            Display_p, Window, Atom, long, long, integer, Atom, pointer(Atom), pointer(integer),
            pointer(ulong), pointer(ulong), pointer(C.c_void_p),
        ]),
        ("XChangeProperty", integer, [Display_p, Window, Atom, Atom, integer, integer, C.c_void_p, integer]),
        ("XStoreName", integer, [Display_p, Window, C.c_char_p]),
        ("XSendEvent", integer, [Display_p, Window, integer, long, pointer(XEvent)]),
        ("XSelectInput", integer, [Display_p, Window, long]),
        ("XSetErrorHandler", _ErrorHandler, [_ErrorHandler]),
        ("XSync", integer, [Display_p, integer]),
        ("XPending", integer, [Display_p]),
        ("XNextEvent", integer, [Display_p, pointer(XEvent)]),
        ("XFree", integer, [C.c_void_p]),
    )
    for name, result, args in declarations:
        function = getattr(x11, name)
        function.argtypes, function.restype = args, result
    # Xlib's handler is process-wide. The window worker owns the connection and callback.
    x11.XSetErrorHandler(_handle_error)
    return x11


class X11Window:
    def __init__(self, display: bytes = b":0") -> None:
        self.x11 = _load_x11()
        self.display = self.x11.XOpenDisplay(display)
        if not self.display:
            raise OSError("XOpenDisplay failed for WSLg :0")
        self.root = self.x11.XDefaultRootWindow(self.display)
        self._atoms: dict[str, int] = {}

    def __enter__(self) -> X11Window:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def close(self) -> None:
        if self.display:
            self.x11.XCloseDisplay(self.display)
            _errors.pop(self.display, None)
            self.display = None

    def atom(self, name: str) -> int:
        if name not in self._atoms:
            self._atoms[name] = self.x11.XInternAtom(self.display, name.encode("ascii"), 0)
        return self._atoms[name]

    def children(self, window: int) -> list[int]:
        root, parent, count = Window(), Window(), C.c_uint()
        children = C.POINTER(Window)()
        try:
            if self.x11.XQueryTree(
                self.display, window, C.byref(root), C.byref(parent), C.byref(children), C.byref(count),
            ):
                return children[:count.value]
            return []
        finally:
            if children:
                self.x11.XFree(children)

    def windows(self) -> Iterator[int]:
        stack = self.children(self.root)
        seen = set()
        while stack:
            window = stack.pop()
            if window not in seen:
                seen.add(window)
                yield window
                stack.extend(self.children(window))

    def attributes(self, window: int) -> XWindowAttributes | None:
        attrs = XWindowAttributes()
        if self.x11.XGetWindowAttributes(self.display, window, C.byref(attrs)):
            return attrs
        return None

    def property(self, window: int, name: str, kind: str) -> bytes | list[int] | None:
        actual, form = Atom(), C.c_int()
        size, bytes_after, data = C.c_ulong(), C.c_ulong(), C.c_void_p()
        expected = self.atom(kind)
        result = self.x11.XGetWindowProperty(
            self.display, window, self.atom(name), 0, 1024, 0, expected,
            C.byref(actual), C.byref(form), C.byref(size), C.byref(bytes_after), C.byref(data),
        )
        try:
            if result != 0 or not data.value or actual.value != expected or bytes_after.value:
                return None
            if form.value == 8:
                return C.string_at(data, size.value)
            if form.value == 32:
                # Xlib expands protocol CARD32 values into native-long array slots.
                return C.cast(data, C.POINTER(C.c_ulong))[:size.value]
            return None
        finally:
            if data.value:
                self.x11.XFree(data)

    def find_client(self, pid: int, before: set[int]) -> int | None:
        for window in self.windows():
            if window not in before and self.property(window, "_NET_WM_PID", "CARDINAL") == [pid]:
                attrs = self.attributes(window)
                if attrs and attrs.map_state == _IS_VIEWABLE and not attrs.override_redirect:
                    return window
        return None

    def _write_titles(self, window: int, title: bytes) -> None:
        self.x11.XStoreName(self.display, window, title)
        self.x11.XChangeProperty(
            self.display, window, self.atom("_NET_WM_NAME"), self.atom("UTF8_STRING"), 8, 0,
            C.c_char_p(title), len(title),
        )

    def _send_fullscreen(self, window: int) -> bool:
        event = XEvent()
        event.client.type = _CLIENT_MESSAGE
        event.client.display = self.display
        event.client.window = window
        event.client.message_type = self.atom("_NET_WM_STATE")
        event.client.format = 32
        event.client.data.l[:] = (1, self.atom("_NET_WM_STATE_FULLSCREEN"), 0, 1, 0)
        return bool(self.x11.XSendEvent(
            self.display, self.root, 0, _SUBSTRUCTURE_NOTIFY_MASK | _SUBSTRUCTURE_REDIRECT_MASK, C.byref(event),
        ))

    def tag(self, window: int, pid: int, title: bytes) -> bool:
        if self.property(window, "_NET_WM_PID", "CARDINAL") != [pid]:
            return False
        _errors.pop(self.display, None)
        self.x11.XSelectInput(self.display, window, _PROPERTY_CHANGE_MASK | _STRUCTURE_NOTIFY_MASK)
        motif = self.atom("_MOTIF_WM_HINTS")
        self.x11.XChangeProperty(self.display, window, motif, motif, 32, 0, C.byref(_MOTIF_WM_HINTS), 5)
        self._write_titles(window, title)
        sent = self._send_fullscreen(window)
        self.x11.XSync(self.display, 0)
        readback = self.property(window, "_NET_WM_NAME", "UTF8_STRING")
        return sent and readback == title and self.display not in _errors

    def restore_title(self, window: int, pid: int, title: bytes) -> None:
        if (self.property(window, "_NET_WM_NAME", "UTF8_STRING") != title
                or self.property(window, "WM_NAME", "STRING") != title):
            if self.property(window, "_NET_WM_PID", "CARDINAL") == [pid]:
                self._write_titles(window, title)
                self.x11.XSync(self.display, 0)

    def watch_title(self, window: int, pid: int, title: bytes, stopped: Callable[[], bool]) -> None:
        fd = self.x11.XConnectionNumber(self.display)
        names = {self.atom("_NET_WM_NAME"), self.atom("WM_NAME")}
        event = XEvent()
        while not stopped():
            if not self.x11.XPending(self.display):
                select.select([fd], [], [], 0.2)
                continue
            self.x11.XNextEvent(self.display, C.byref(event))
            if event.type == _DESTROY_NOTIFY and event.destroy.window == window:
                return
            if event.type == _PROPERTY_NOTIFY and event.property.window == window and event.property.atom in names:
                self.restore_title(window, pid, title)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--probe", action="store_true")
    mode.add_argument("--title")
    args = parser.parse_args()
    stopping = False

    def stop(_number: int, _frame: object) -> None:
        nonlocal stopping
        stopping = True

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    try:
        with X11Window() as tracker:
            if args.probe:
                return 0
            title = args.title.encode("ascii")
            before = set(tracker.windows())
            print("snapshot", flush=True)
            line = sys.stdin.buffer.readline(32)
            if not line:
                return 0
            pid = int(line)
            if pid <= 1:
                raise ValueError("invalid KWin PID")
            tagged = False
            deadline = time.monotonic() + 12
            while not stopping and time.monotonic() < deadline:
                window = tracker.find_client(pid, before)
                if window is None or not tracker.tag(window, pid, title):
                    time.sleep(0.05)
                    continue
                if not tagged:
                    print("tagged", flush=True)
                    tagged = True
                tracker.watch_title(window, pid, title, lambda: stopping)
                deadline = time.monotonic() + 5
            if not stopping:
                raise OSError("could not identify and tag the KWin client")
    except (OSError, ValueError) as error:
        print(f"x11_window: {error}", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
