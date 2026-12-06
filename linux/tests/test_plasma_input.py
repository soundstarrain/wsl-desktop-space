import os
from pathlib import Path
from types import SimpleNamespace
import sys
import tempfile
import unittest
from unittest.mock import patch


LINUX = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(LINUX))
import plasma_input as plasma


class PlasmaInputTests(unittest.TestCase):
    def test_xkb_rules_and_environment(self):
        rules = (LINUX / "xkb/rules/evdev").read_text(encoding="utf-8")
        self.assertIn("! include %S/evdev", rules)
        self.assertIn("wsldesk:f24_to_super = +wsldesk(f24_to_super)", rules)
        symbols = (LINUX / "xkb/symbols/wsldesk").read_text(encoding="utf-8")
        self.assertIn("replace key <FK24> { [ Super_L ] }", symbols)
        self.assertIn("modifier_map Mod4 { <FK24> };", symbols)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = plasma.prepare_session_input(root / "session", environ={"HOME": str(root)})
            overlay = env.overlay
            self.assertEqual(Path(env.kwin_env["XDG_CONFIG_HOME"]), overlay)
            self.assertNotIn("XDG_CONFIG_HOME", env.session_env)
            self.assertEqual(Path(env.session_env["XKB_CONFIG_EXTRA_PATH"]), LINUX / "xkb")
            keyboard = (overlay / "kxkbrc").read_text(encoding="utf-8")
            self.assertIn("Options=wsldesk:f24_to_super,wsldesk:f19\n", keyboard)
            self.assertIn("ResetOldOptions=true", keyboard)
            self.assertEqual(list((root / ".config").iterdir()), [root / ".config" / "fcitx5"])
            plasma.prepare_session_input(
                root / "session", {"alt_tab": "native", "super_key": "native"},
                environ={"HOME": str(root)},
            )
            self.assertEqual((overlay / "kxkbrc").read_bytes(), b"")
            self.assertEqual((overlay / "kglobalshortcutsrc").read_bytes(), b"")

    def test_shortcut_overlay_preserves_user_config(self):
        original = (
            "[other]\nWalk Through Windows=Other,Other,Other\n\n"
            "[kwin]\n_k_friendly_name=KWin\n"
            "Walk Through Windows=Alt+Tab\\tMeta+Tab,Alt+Tab,Keep Name\n"
            "Walk Through Windows (Reverse)=none,Alt+Shift+Tab,Reverse Name\n"
            "Switch to Desktop 2=Ctrl+2,none,Other Action\n"
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / "config"
            config.mkdir()
            source = config / "kglobalshortcutsrc"
            source.write_text(original, encoding="utf-8", newline="\n")
            user_env = {"XDG_CONFIG_HOME": str(config), "XDG_CONFIG_DIRS": str(root / "system")}
            result = plasma.prepare_session_input(
                root / "session", {"alt_tab": "f14", "super_key": "native"}, environ=user_env,
            )
            overlay = result.overlay
            shortcuts = (overlay / source.name).read_text(encoding="utf-8")
            self.assertEqual(source.read_bytes(), original.encode())
            self.assertIn("Walk Through Windows=Other,Other,Other\n", shortcuts)
            self.assertIn("Walk Through Windows=Alt+Tab\\tMeta+Tab\\tAlt+F14,Alt+Tab,Keep Name\n", shortcuts)
            self.assertIn("Walk Through Windows (Reverse)=Alt+Shift+F14,Alt+Shift+Tab,Reverse Name\n", shortcuts)
            self.assertIn("Switch to Desktop 2=Ctrl+2,none,Other Action\n", shortcuts)
            self.assertEqual(result.session_env["XDG_CONFIG_DIRS"].split(os.pathsep), [
                str(overlay), str(root / "system"),
            ])
            self.assertEqual(result.kwin_env["XDG_CONFIG_DIRS"].split(os.pathsep), [
                str(overlay), str(config), str(root / "system"),
            ])
            self.assertEqual(result, plasma.prepare_session_input(
                root / "session", {"alt_tab": "f14", "super_key": "native"}, environ=user_env,
            ))
            self.assertEqual(shortcuts, (overlay / source.name).read_text(encoding="utf-8"))

    def test_overlay_fcitx_uses_the_persistent_profile(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / ".config" / "fcitx5"
            config.mkdir(parents=True)
            profile = config / "profile"
            profile.write_bytes(b"persistent Fcitx profile\n")
            env = plasma.prepare_session_input(root / "session", environ={"HOME": str(root)})
            link = env.overlay / "fcitx5"
            self.assertTrue(link.is_symlink())
            self.assertEqual(link.resolve(), config.resolve())
            self.assertEqual((link / "profile").read_bytes(), profile.read_bytes())

    def test_kwin_overlay_preserves_input_method_and_stages_rendering_defaults(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config, overlay = root / "config", root / "overlay"
            config.mkdir()
            overlay.mkdir()
            kwinrc = config / "kwinrc"
            original = (
                b"# Keep the input method and other KWin preferences\n"
                b"[Wayland]\nInputMethod[$e]=/usr/share/applications/org.fcitx.Fcitx5.desktop\n"
                b"\n[Plugins]\nblurEnabled=true\n\n[Xwayland]\nScale=1.25\n"
            )
            kwinrc.write_bytes(original)
            env = {"XDG_CONFIG_HOME": str(config), "XDG_CONFIG_DIRS": str(root / "system")}
            defaults_dir = plasma.stage_kwin_config(overlay, environ=env)

            self.assertEqual((overlay / "kwinrc").read_bytes(), original)
            self.assertEqual(kwinrc.read_bytes(), original)
            self.assertEqual(defaults_dir, overlay.resolve() / "defaults")
            self.assertEqual((defaults_dir / "kdeglobals").read_bytes(),
                             b"[KScreen]\nXwaylandClientsScale=true\n\n[KDE]\nAnimationDurationFactor=0.5\n")
            self.assertFalse((overlay / "kdeglobals").exists())
            self.assertFalse((config / "kdeglobals").exists())
            with self.assertRaisesRegex(ValueError, "outside the user's config directory"):
                plasma.stage_kwin_config(config, environ=env)
            linked_overlay = root / "linked-overlay"
            linked_overlay.mkdir()
            (linked_overlay / "defaults").symlink_to(config, target_is_directory=True)
            with self.assertRaisesRegex(ValueError, "must stay inside the overlay"):
                plasma.stage_kwin_config(linked_overlay, environ=env)
            self.assertEqual(kwinrc.read_bytes(), original)
            self.assertFalse((config / "kdeglobals").exists())

    def test_explicit_rendering_preferences_survive_rebuilding_the_overlay(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            user = root / ".config"
            user.mkdir()
            overlay = root / "overlay"
            overlay.mkdir()
            env = {"HOME": str(root), "XDG_CONFIG_DIRS": str(root / "system")}
            plasma.stage_kwin_config(overlay, environ=env)
            source = user / "kdeglobals"
            explicit = (
                b"[KScreen]\nUnused=true\n\n"
                b"[KScreen]\n    XwaylandClientsScale[$i] = false\n\n"
                b"[KDE]\nAnimationDurationFactor=1.25\n"
            )
            source.write_bytes(explicit)

            defaults_dir = plasma.stage_kwin_config(overlay, environ=env)

            self.assertEqual(source.read_bytes(), explicit)
            self.assertEqual((defaults_dir / source.name).read_bytes(), b"")
            self.assertFalse((user / "kwinrc").exists())

    def test_system_rendering_preferences_and_deleted_keys_take_precedence(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            overlay, system, user = (root / name for name in ("overlay", "system", "user"))
            for path in (overlay, system, user):
                path.mkdir()
            env = {"XDG_CONFIG_HOME": str(user), "XDG_CONFIG_DIRS": str(system)}
            (system / "kdeglobals").write_bytes(b"[KDE][$i]\nLookAndFeelPackage=org.kde.breeze.desktop\n")

            defaults_dir = plasma.stage_kwin_config(overlay, environ=env)
            self.assertEqual((defaults_dir / "kdeglobals").read_bytes(), b"[KScreen]\nXwaylandClientsScale=true\n")

            (user / "kdeglobals").write_bytes(b"[KScreen]\nXwaylandClientsScale[$d]\n")
            plasma.stage_kwin_config(overlay, environ=env)
            self.assertEqual((defaults_dir / "kdeglobals").read_bytes(), b"")

    def test_existing_keyboard_options_and_conflict(self):
        content = "[Layout]\nLayoutList=de,us\nOptions=caps:escape\n"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            user = root / ".config"
            user.mkdir()
            original = user / "kxkbrc"
            original.write_text(content, encoding="utf-8", newline="\n")
            for compatible in (True, False):
                with self.subTest(compatible=compatible), patch.object(
                    plasma, "_super_is_available", return_value=compatible,
                ):
                    environment = plasma.prepare_session_input(
                        root / f"session-{compatible}", {"alt_tab": "native"},
                        environ={"HOME": str(root)},
                    )
                    keyboard = (environment.overlay / original.name).read_text(
                        encoding="utf-8",
                    )
                    self.assertIn("LayoutList=de,us", keyboard)
                    self.assertEqual("wsldesk:f24_to_super" in keyboard, compatible)
                    self.assertIn("Options=caps:escape", keyboard)
                    self.assertEqual(original.read_bytes(), content.encode())

    def test_session_input_normalization(self):
        self.assertEqual(plasma.normalize_session_input(), {"alt_tab": "f19", "super_key": "f24"})
        self.assertEqual(
            plasma.normalize_session_input(SimpleNamespace(alt_tab="kglobalaccel", super_key="launcher_dbus")),
            {"alt_tab": "kglobalaccel", "super_key": "launcher_dbus"},
        )
        self.assertEqual(
            plasma.normalize_session_input({"alt_tab": "f14"}), {"alt_tab": "f14", "super_key": "f24"},
        )
        for invalid in ({"alt_tab": "f20"}, {"super_key": None}, {"unknown": True}):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                plasma.normalize_session_input(invalid)

    def test_dbus_introspection_checks_signature_and_names(self):
        xml = (
            '<node><interface name="org.kde.kglobalaccel.Component">'
            '<method name="invokeShortcut"><arg type="s" direction="in"/></method>'
            '</interface></node>'
        )
        address = "unix:path=/tmp/private-bus"
        with patch.object(plasma, "_busctl", side_effect=[
            xml, '{"type":"as","data":[["Walk Through Windows"]]}',
            xml.replace('type="s"', 'type="x"'),
        ]) as bus:
            self.assertEqual(plasma.probe_shortcuts(address), {"task_switch_next"})
            self.assertEqual(bus.call_count, 3)

    def dbus_fallback_checks_token_and_capability(self):
        address = "unix:path=/tmp/private-bus"
        token = "active-session"
        action = "task_switch_next"
        with patch.object(plasma, "_busctl") as bus:
            self.assertFalse(plasma.activate_shortcut("old-session", token, action, address, True))
            self.assertFalse(plasma.activate_shortcut(token, token, action, address, False))
            self.assertFalse(plasma.activate_shortcut(token, token, "other_action", address, True))
            self.assertFalse(plasma.activate_shortcut(token, token, action, "", True))
            bus.assert_not_called()
            bus.return_value = '{"type":"as","data":[["Walk Through Windows (Reverse)"]]}'
            self.assertFalse(plasma.activate_shortcut(token, token, action, address, True))
            self.assertEqual(bus.call_count, 1)
        for name, component, kde_action in (
            (action, "kwin", "Walk Through Windows"),
            ("task_switch_previous", "kwin", "Walk Through Windows (Reverse)"),
            ("launcher_activate", "plasmashell", "activate application launcher"),
        ):
            with self.subTest(action=name), patch.object(
                plasma, "_busctl", side_effect=[f'{{"type":"as","data":[["{kde_action}"]]}}', ""],
            ) as bus:
                self.assertTrue(plasma.activate_shortcut(token, token, name, address, True))
                bus.assert_called_with(
                    address, "call", "org.kde.kglobalaccel", f"/component/{component}",
                    "org.kde.kglobalaccel.Component", "invokeShortcut", "s", kde_action,
                )
        self.assertFalse(plasma.shortcut_enabled({"super_key": "launcher_dbus"}, action))
        self.assertTrue(plasma.shortcut_enabled({"alt_tab": "kglobalaccel"}, action))
        self.assertTrue(plasma.shortcut_enabled({"super_key": "launcher_dbus"}, "launcher_activate"))


def load_tests(loader, tests, pattern):
    tests.addTest(PlasmaInputTests("dbus_fallback_checks_token_and_capability"))
    return tests
