from __future__ import annotations

from collections import deque
import ctypes as C
from pathlib import Path
import sys
import unittest
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import x11_window as x11


class X11WindowTests(unittest.TestCase):
    TITLE = b"WSLDESK_HOST::test"
    PID = 1234

    def setUp(self):
        self.lib = MagicMock()
        self.lib.XOpenDisplay.return_value = 321
        self.lib.XDefaultRootWindow.return_value = 1
        self.lib.XSendEvent.return_value = 1
        atoms = {}
        self.lib.XInternAtom.side_effect = lambda _, name, __: atoms.setdefault(name, len(atoms) + 1)
        with patch.object(x11, "_load_x11", return_value=self.lib):
            self.tracker = x11.X11Window()
        self.addCleanup(self.tracker.close)

    @unittest.skipUnless(sys.platform == "linux" and C.sizeof(C.c_void_p) == 8, "Xlib ABI is Linux LP64")
    def test_xlib_uses_64_bit_window_event_and_motif_abi(self):
        self.assertEqual(C.sizeof(x11.Window), 8)
        self.assertEqual(C.sizeof(x11.Atom), 8)
        self.assertEqual(C.sizeof(x11.Display_p), 8)
        self.assertEqual(C.sizeof(x11.XEvent), 192)
        self.assertEqual(C.sizeof(x11.XClientMessageEvent), 96)
        self.assertEqual(C.sizeof(x11._MOTIF_WM_HINTS), 40)
        self.assertEqual(list(x11._MOTIF_WM_HINTS), [2, 0, 0, 0, 0])
        with patch.object(x11.C, "CDLL", return_value=self.lib):
            x11._load_x11()
        self.assertEqual(self.lib.XOpenDisplay.restype, x11.Display_p)
        self.assertEqual(self.lib.XDefaultRootWindow.restype, x11.Window)
        self.assertEqual(self.lib.XSendEvent.argtypes[-1], C.POINTER(x11.XEvent))
        self.lib.XSetErrorHandler.assert_called_once_with(x11._handle_error)

    def test_query_tree_and_cardinal_properties_free_xlib_allocations(self):
        children = (x11.Window * 2)(65536, 65537)
        values = (C.c_ulong * 2)(4294967295, self.PID)
        pid_atom = self.tracker.atom("CARDINAL")

        def query(_display, _window, _root, _parent, pointer, count):
            C.cast(pointer, C.POINTER(C.POINTER(x11.Window)))[0] = C.cast(children, C.POINTER(x11.Window))
            count._obj.value = len(children)
            return 1

        def get_property(_display, _window, _atom, _offset, _limit, _delete, _type, actual, form, n, _after, data):
            actual._obj.value, form._obj.value, n._obj.value = pid_atom, 32, len(values)
            data._obj.value = C.addressof(values)
            return 0

        self.lib.XQueryTree.side_effect = query
        self.lib.XGetWindowProperty.side_effect = get_property
        self.assertEqual(self.tracker.children(1), list(children))
        self.assertEqual(self.tracker.property(65537, "_NET_WM_PID", "CARDINAL"), list(values))
        self.assertEqual(self.lib.XFree.call_count, 2)

    def test_recurses_under_old_windows_and_requires_the_new_visible_owning_pid(self):
        # Traverse an existing Weston frame to reach the new reparented client.
        tree = {1: [10, 20, 30], 10: [11, 12, 13], 20: [21]}
        owners = {11: [self.PID], 12: [self.PID], 13: [self.PID], 21: [42], 30: [self.PID]}
        viewable = x11.XWindowAttributes(map_state=2)
        hidden = x11.XWindowAttributes(map_state=0)
        attrs = {11: viewable, 12: hidden, 13: None, 30: viewable}
        with (
            patch.object(self.tracker, "children", side_effect=lambda window: tree.get(window, [])),
            patch.object(self.tracker, "property", side_effect=lambda window, *_: owners.get(window)),
            patch.object(self.tracker, "attributes", side_effect=attrs.get),
        ):
            self.assertEqual(self.tracker.find_client(self.PID, {10, 20, 30}), 11)
            self.assertIsNone(self.tracker.find_client(self.PID, {10, 11, 20, 30}))
        self.lib.XChangeProperty.assert_not_called()
        self.lib.XSendEvent.assert_not_called()

    def test_motif_title_fullscreen_sequence_and_utf8_title_readback(self):
        writes = []

        def change(_display, window, atom, kind, form, operation, data, count):
            if form == 32:
                payload = C.cast(data, C.POINTER(C.c_long))[:count]
            else:
                payload = C.string_at(data, count)
            writes.append(("property", window, atom, kind, form, operation, payload))
            return 1

        def send(display, root, propagate, mask, pointer):
            event = C.cast(pointer, C.POINTER(x11.XEvent)).contents.client
            writes.append(("client", display, root, propagate, mask, event.type, event.window,
                           event.message_type, event.format, list(event.data.l)))
            return 1

        self.lib.XChangeProperty.side_effect = change
        self.lib.XStoreName.side_effect = lambda *args: writes.append(("name", *args))
        self.lib.XSendEvent.side_effect = send
        with patch.object(self.tracker, "property", side_effect=([self.PID], self.TITLE)) as read:
            self.assertTrue(self.tracker.tag(17, self.PID, self.TITLE))
            read.assert_called_with(17, "_NET_WM_NAME", "UTF8_STRING")
        motif, title, utf8, state, fullscreen = (self.tracker.atom(name) for name in (
            "_MOTIF_WM_HINTS", "_NET_WM_NAME", "UTF8_STRING", "_NET_WM_STATE", "_NET_WM_STATE_FULLSCREEN",
        ))
        self.assertEqual(writes, [
            ("property", 17, motif, motif, 32, 0, [2, 0, 0, 0, 0]),
            ("name", self.tracker.display, 17, self.TITLE),
            ("property", 17, title, utf8, 8, 0, self.TITLE),
            ("client", self.tracker.display, 1, 0, (1 << 19) | (1 << 20), 33, 17,
             state, 32, [1, fullscreen, 0, 1, 0]),
        ])
        self.lib.XSelectInput.assert_called_once_with(self.tracker.display, 17, (1 << 17) | (1 << 22))
        with patch.object(self.tracker, "property", side_effect=([self.PID], b"KWin")):
            self.assertFalse(self.tracker.tag(17, self.PID, self.TITLE))

    def test_disappearing_or_unrelated_client_is_never_reported_as_tagged(self):
        with patch.object(self.tracker, "property", return_value=[self.PID + 1]):
            self.assertFalse(self.tracker.tag(19, self.PID, self.TITLE))
        self.lib.XChangeProperty.assert_not_called()
        self.lib.XSendEvent.assert_not_called()

        for code in (3, 8):  # BadWindow and BadMatch
            with self.subTest(code=code):
                error = x11._XErrorEvent(error_code=code)
                self.lib.XSync.side_effect = lambda display, _: x11._handle_error(display, C.pointer(error))
                with patch.object(self.tracker, "property", side_effect=([self.PID], self.TITLE)):
                    self.assertFalse(self.tracker.tag(19, self.PID, self.TITLE))

    def test_title_watcher_restores_both_title_properties_on_either_drift(self):
        net = self.tracker.atom("_NET_WM_NAME")
        wm = self.tracker.atom("WM_NAME")
        changes = deque([
            (28, 19, net, None),
            (28, 17, self.tracker.atom("WM_CLASS"), None),
            (28, 17, net, b"KWin, grab with Right Ctrl"),
            (28, 17, wm, b"Other WM_NAME"),
            (28, 17, net, self.TITLE),
            (17, 17, None, None),
        ])
        current = {net: self.TITLE, wm: self.TITLE, self.tracker.atom("_NET_WM_PID"): [self.PID]}

        def next_event(_display, pointer):
            form, window, atom, value = changes.popleft()
            event = C.cast(pointer, C.POINTER(x11.XEvent)).contents
            event.type = form
            if form == 28:
                event.property.window, event.property.atom = window, atom
                if window == 17 and value is not None:
                    current[atom] = value
            else:
                event.destroy.window = window
            return 0

        def store_name(_display, _window, title):
            current[wm] = title
            return 1

        def store_property(_display, _window, _atom, _kind, _form, _mode, data, count):
            current[net] = C.string_at(data, count)
            return 1

        self.lib.XPending.side_effect = lambda _: len(changes)
        self.lib.XNextEvent.side_effect = next_event
        self.lib.XStoreName.side_effect = store_name
        self.lib.XChangeProperty.side_effect = store_property
        with patch.object(self.tracker, "property", side_effect=lambda _, name, __: current[self.tracker.atom(name)]):
            self.tracker.watch_title(17, self.PID, self.TITLE, lambda: False)
            self.assertEqual((current[net], current[wm]), (self.TITLE, self.TITLE))
            current[net] = b"An unrelated client reused this XID"
            current[self.tracker.atom("_NET_WM_PID")] = [self.PID + 1]
            self.tracker.restore_title(17, self.PID, self.TITLE)
        self.assertEqual(current[net], b"An unrelated client reused this XID")
        self.assertEqual(current[wm], self.TITLE)
        self.assertEqual(self.lib.XStoreName.call_count, 2)
        self.assertEqual(self.lib.XChangeProperty.call_count, 2)
        self.tracker.close()
        self.tracker.close()
        self.lib.XCloseDisplay.assert_called_once_with(321)


if __name__ == "__main__":
    unittest.main()
