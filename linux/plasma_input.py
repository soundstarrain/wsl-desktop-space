"""Session-local Plasma configuration, XKB options, and KGlobalAccel fallback."""

from __future__ import annotations

from collections.abc import Iterator, Mapping, Sequence
from contextlib import contextmanager
import ctypes as C
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from typing import Protocol
from xml.etree import ElementTree


_XKB_ROOT = Path(__file__).resolve().with_name("xkb")
_SUPER_OPTION = "wsldesk:f24_to_super"
_ALT_TAB_OPTIONS = {"f19": "wsldesk:f19", "f14": "wsldesk:f14"}
_XKB_SYMBOLS = {
    _SUPER_OPTION: (b"FK24", 0xFFEB),
    "wsldesk:f19": (b"FK19", 0xFFD0),
    "wsldesk:f14": (b"FK14", 0xFFCB),
}
_SERVICE = "org.kde.kglobalaccel"
_INTERFACE = "org.kde.kglobalaccel.Component"
_SHORTCUTS = {
    "task_switch_next": ("kwin", "Walk Through Windows"),
    "task_switch_previous": ("kwin", "Walk Through Windows (Reverse)"),
    "launcher_activate": ("plasmashell", "activate application launcher"),
}
_TOKEN = re.compile(r"[A-Za-z0-9_-]{1,64}")


class SessionInput(Protocol):
    """Input routing fields supplied by the agent."""

    @property
    def alt_tab(self) -> str: ...

    @property
    def super_key(self) -> str: ...


@dataclass(frozen=True)
class InputEnvironment:
    overlay: Path
    session_env: dict[str, str]
    kwin_env: dict[str, str]


def normalize_session_input(
    session_input: SessionInput | Mapping[str, object] | None = None,
) -> dict[str, str]:
    """Accept the agent's SessionInput or its wire object and fill defaults."""
    if session_input is None:
        session_input = {}
    if isinstance(session_input, Mapping):
        if set(session_input) - {"alt_tab", "super_key"}:
            raise ValueError("unexpected session input field")
        alt_tab = session_input.get("alt_tab", "f19")
        super_key = session_input.get("super_key", "f24")
    else:
        alt_tab, super_key = session_input.alt_tab, session_input.super_key
    if alt_tab not in ("f19", "f14", "kglobalaccel", "native"):
        raise ValueError("invalid Alt+Tab route")
    if super_key not in ("f24", "launcher_dbus", "native"):
        raise ValueError("invalid Super route")
    return {"alt_tab": alt_tab, "super_key": super_key}


def shortcut_enabled(session_input: SessionInput | Mapping[str, object], action: str) -> bool:
    routes = normalize_session_input(session_input)
    if action in ("task_switch_next", "task_switch_previous"):
        return routes["alt_tab"] == "kglobalaccel"
    return action == "launcher_activate" and routes["super_key"] == "launcher_dbus"


def user_config_dir(environ: Mapping[str, str]) -> Path:
    config = Path(environ.get("XDG_CONFIG_HOME", "")).expanduser()
    if config.is_absolute():
        return config
    home = environ.get("HOME")
    return (Path(home) if home else Path.home()) / ".config"


def prepare_session_input(
    session_dir: Path,
    session_input: SessionInput | Mapping[str, object] | None = None,
    *,
    environ: Mapping[str, str] | None = None,
    xkb_root: Path = _XKB_ROOT,
) -> InputEnvironment:
    """Stage the input overlay and return shared and KWin-only overrides."""
    routes = normalize_session_input(session_input)
    env = os.environ if environ is None else environ
    user_config = user_config_dir(env)
    overlay = (session_dir / "xdg-config").resolve()
    if overlay.is_relative_to(user_config.resolve()):
        raise ValueError("session overlay must be outside the user's config directory")
    overlay.mkdir(mode=0o700, parents=True, exist_ok=True)

    keyboard = _read_config(user_config / "kxkbrc")
    options_entry = _entry(keyboard, "Layout", "Options")
    option_value = options_entry["value"] if options_entry else env.get("XKB_DEFAULT_OPTIONS", "")
    options = [option.strip() for option in option_value.split(",") if option.strip()]
    additions = []
    if routes["super_key"] == "f24" and (
        _SUPER_OPTION in options or not options or _super_is_available(keyboard, options, xkb_root)
    ):
        additions.append(_SUPER_OPTION)
    alt_option = _ALT_TAB_OPTIONS.get(routes["alt_tab"])
    if alt_option:
        additions.append(alt_option)
    if additions and not (options_entry and "[$i]" in options_entry["flags"]):
        combined = ",".join(dict.fromkeys([*options, *additions]))
        keyboard = _set_entry(keyboard, "Layout", "Options", combined)
        keyboard = _set_entry(keyboard, "Layout", "ResetOldOptions", "true")
    _write_config(overlay / "kxkbrc", keyboard)

    # KGlobalAccel opens kglobalshortcutsrc with KConfig::SimpleConfig.
    # Give KWin its own writable copy and keep its other user config visible below it.
    shortcuts = _read_config(user_config / "kglobalshortcutsrc")
    if alt_option:
        target = routes["alt_tab"].upper()
        for action, shortcut, default in (
            ("Walk Through Windows", f"Alt+{target}", r"Meta+Tab\tAlt+Tab"),
            ("Walk Through Windows (Reverse)", f"Alt+Shift+{target}", r"Meta+Shift+Tab\tAlt+Shift+Tab"),
        ):
            entry = _entry(shortcuts, "kwin", action)
            current, separator, rest = (entry["value"] if entry else f"{default},{default},{action}").partition(",")
            bindings = [] if current in ("none", "") else current.split(r"\t")
            if shortcut not in bindings:
                bindings.append(shortcut)
            value = r"\t".join(bindings) + (separator + rest if separator else f",{default},{action}")
            shortcuts = _set_entry(shortcuts, "kwin", action, value)
    _write_config(overlay / "kglobalshortcutsrc", shortcuts)

    # KWin starts Fcitx directly, and Fcitx reads its profile from XDG_CONFIG_HOME.
    fcitx_config = (user_config / "fcitx5").absolute()
    fcitx_config.mkdir(mode=0o700, parents=True, exist_ok=True)
    fcitx_link = overlay / "fcitx5"
    if not (fcitx_link.is_symlink() and fcitx_link.resolve() == fcitx_config.resolve()):
        fcitx_link.symlink_to(fcitx_config, target_is_directory=True)

    config_dirs = (env.get("XDG_CONFIG_DIRS") or "/etc/xdg").split(os.pathsep)
    return InputEnvironment(
        overlay=overlay,
        session_env={
            "XDG_CONFIG_DIRS": os.pathsep.join(dict.fromkeys([str(overlay), *config_dirs])),
            "XKB_CONFIG_EXTRA_PATH": str(xkb_root.resolve()),
        },
        kwin_env={
            "XDG_CONFIG_HOME": str(overlay),
            "XDG_CONFIG_DIRS": os.pathsep.join(dict.fromkeys([str(overlay), str(user_config), *config_dirs])),
        },
    )


def stage_kwin_config(overlay: Path, *, environ: Mapping[str, str] | None = None) -> Path:
    """Copy KWin's settings and return the directory of session graphics defaults."""
    env = os.environ if environ is None else environ
    user_config = user_config_dir(env).resolve()
    overlay = overlay.resolve()
    if overlay.is_relative_to(user_config) or user_config.is_relative_to(overlay):
        raise ValueError("session overlay must be outside the user's config directory")
    defaults_dir = (overlay / "defaults").resolve()
    if defaults_dir.parent != overlay:
        raise ValueError("session defaults must stay inside the overlay")
    _write_config(overlay / "kwinrc", _read_config(user_config / "kwinrc"))

    config_dirs = (Path(directory) for directory in (env.get("XDG_CONFIG_DIRS") or "/etc/xdg").split(os.pathsep))
    inherited = [_read_config(user_config / "kdeglobals")]
    inherited.extend(
        _read_config(directory / "kdeglobals") for directory in config_dirs
        if directory.is_absolute() and directory.resolve() not in (overlay, defaults_dir)
    )
    defaults = ""
    for group, key, value in (
        # KWin derives its runtime [Xwayland] Scale from this preference and the output scale.
        ("KScreen", "XwaylandClientsScale", "true"),
        ("KDE", "AnimationDurationFactor", "0.5"),
    ):
        if not any(_explicit_setting(config, group, key) for config in inherited):
            defaults = _set_entry(defaults, group, key, value)
    defaults_dir.mkdir(mode=0o700, exist_ok=True)
    _write_config(defaults_dir / "kdeglobals", defaults)
    return defaults_dir


def _read_config(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return ""


def _write_config(path: Path, content: str) -> None:
    with tempfile.NamedTemporaryFile(
        mode="w", encoding="utf-8", newline="\n", dir=path.parent, delete=False,
    ) as config:
        temporary = Path(config.name)
        try:
            config.write(content)
            config.close()
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)


def _sections(config: str, group: str) -> Iterator[re.Match[str]]:
    return re.finditer(
        rf"^[ \t]*\[{re.escape(group)}\](?P<flags>(?:\[\$[^]\n]+\])*)[ \t]*(?:\n|$)"
        r"(?P<body>(?:(?![ \t]*\[).*\n?)*)",
        config,
        re.MULTILINE,
    )


def _entry(config: str, group: str, name: str) -> re.Match[str] | None:
    section = next(_sections(config, group), None)
    if section is None:
        return None
    return re.compile(
        rf"^[ \t]*{re.escape(name)}(?P<flags>(?:\[\$[^]\n]+\])*)[ \t]*=(?P<value>[^\n]*)",
        re.MULTILINE,
    ).search(config, *section.span("body"))


def _explicit_setting(config: str, group: str, key: str) -> bool:
    entry = re.compile(rf"^[ \t]*{re.escape(key)}(?:\[\$[^]\n]+\])*[ \t]*(?:=|$)", re.MULTILINE)
    return any("[$i]" in section["flags"] or entry.search(section["body"]) for section in _sections(config, group))


def _set_entry(config: str, group: str, name: str, value: str) -> str:
    entry = _entry(config, group, name)
    if entry:
        return config[:entry.start("value")] + value + config[entry.end("value"):]
    section = next(_sections(config, group), None)
    if section:
        pos = section.start("body")
        separator = "" if config[pos - 1] == "\n" else "\n"
        return config[:pos] + f"{separator}{name}={value}\n" + config[pos:]
    prefix = config.rstrip("\n") + "\n\n" if config else ""
    return prefix + f"[{group}]\n{name}={value}\n"


class _RuleNames(C.Structure):
    _fields_ = [
        (name, C.c_char_p) for name in ("rules", "model", "layout", "variant", "options")
    ]


@contextmanager
def _xkb_keymap(
    xkb_root: Path, options: Sequence[str], model: str = "pc105",
    layout: str = "us", variant: str = "",
) -> Iterator[tuple[C.CDLL, int]]:
    xkb = C.CDLL("libxkbcommon.so.0")
    pointer, uint, string = C.c_void_p, C.c_uint32, C.c_char_p
    functions = (
        ("xkb_context_new", pointer, [uint]),
        ("xkb_context_unref", None, [pointer]),
        ("xkb_context_include_path_append", C.c_int, [pointer, string]),
        ("xkb_context_include_path_append_default", C.c_int, [pointer]),
        ("xkb_keymap_new_from_names", pointer, [pointer, C.POINTER(_RuleNames), uint]),
        ("xkb_keymap_unref", None, [pointer]),
        ("xkb_keymap_key_by_name", uint, [pointer, string]),
        ("xkb_keymap_num_layouts_for_key", uint, [pointer, uint]),
        ("xkb_keymap_num_levels_for_key", uint, [pointer, uint, uint]),
        ("xkb_keymap_key_get_syms_by_level", C.c_int, [pointer, uint, uint, uint, C.POINTER(C.POINTER(uint))]),
        ("xkb_state_new", pointer, [pointer]),
        ("xkb_state_unref", None, [pointer]),
        ("xkb_state_update_key", uint, [pointer, uint, C.c_int]),
        ("xkb_state_mod_name_is_active", C.c_int, [pointer, string, uint]),
    )
    for name, restype, argtypes in functions:
        function = getattr(xkb, name)
        function.restype = restype
        function.argtypes = argtypes

    # Put the private rules before the system fallback and pass explicit RMLVO.
    context = xkb.xkb_context_new(1 | 2)  # NO_DEFAULT_INCLUDES | NO_ENVIRONMENT_NAMES
    if not context:
        raise OSError("could not allocate an XKB context")
    try:
        if not xkb.xkb_context_include_path_append(context, os.fsencode(xkb_root)):
            raise OSError("could not load the private XKB directory")
        xkb.xkb_context_include_path_append_default(context)
        names = _RuleNames(
            b"evdev", model.encode(), layout.encode(), variant.encode(), ",".join(options).encode(),
        )
        keymap = xkb.xkb_keymap_new_from_names(context, C.byref(names), 0)
        if not keymap:
            raise OSError("could not compile the XKB keymap")
        try:
            yield xkb, keymap
        finally:
            xkb.xkb_keymap_unref(keymap)
    finally:
        xkb.xkb_context_unref(context)


def _keysyms(xkb: C.CDLL, keymap: int, key: int) -> set[int]:
    symbols = set()
    for layout in range(xkb.xkb_keymap_num_layouts_for_key(keymap, key)):
        for level in range(xkb.xkb_keymap_num_levels_for_key(keymap, key, layout)):
            values = C.POINTER(C.c_uint32)()
            count = xkb.xkb_keymap_key_get_syms_by_level(keymap, key, layout, level, C.byref(values))
            symbols.update(values[:count])
    return symbols


def _super_is_available(config: str, options: Sequence[str], xkb_root: Path) -> bool:
    fields = [_entry(config, "Layout", key) for key in ("Model", "LayoutList", "VariantList")]
    model, layout, variant = [entry["value"].strip() if entry else "" for entry in fields]
    try:
        with _xkb_keymap(xkb_root, options, model or "pc105", layout or "us", variant) as (xkb, keymap):
            key = xkb.xkb_keymap_key_by_name(keymap, b"FK24")
            # An unbound FK24, the ordinary F24 keysym, or an existing Super_L is compatible.
            return _keysyms(xkb, keymap, key) <= {0, 0xFFD5, 0xFFEB}
    except (OSError, AttributeError):
        return False


def validate_xkb(xkb_root: Path = _XKB_ROOT, options: Sequence[str] = (_SUPER_OPTION,)) -> bool:
    """Compile with libxkbcommon and verify each requested keysym and the Mod4 edge."""
    if not options or any(option not in _XKB_SYMBOLS for option in options):
        return False
    try:
        with _xkb_keymap(xkb_root, options) as (xkb, keymap):
            for option in options:
                name, expected = _XKB_SYMBOLS[option]
                key = xkb.xkb_keymap_key_by_name(keymap, name)
                if _keysyms(xkb, keymap, key) != {expected}:
                    return False
                if option == _SUPER_OPTION:
                    state = xkb.xkb_state_new(keymap)
                    if not state:
                        return False
                    try:
                        xkb.xkb_state_update_key(state, key, 1)  # XKB_KEY_DOWN
                        if xkb.xkb_state_mod_name_is_active(state, b"Mod4", 1) != 1:
                            return False
                        xkb.xkb_state_update_key(state, key, 0)  # XKB_KEY_UP
                        if xkb.xkb_state_mod_name_is_active(state, b"Mod4", 1) != 0:
                            return False
                    finally:
                        xkb.xkb_state_unref(state)
    except (OSError, AttributeError):
        return False
    return True


def _valid_bus_address(address: str) -> bool:
    return isinstance(address, str) and address.startswith("unix:") and not any(
        character in address for character in ";\r\n\0"
    )


def _busctl(bus_address: str, *args: str) -> str | None:
    try:
        process = subprocess.run(
            ["busctl", f"--address={bus_address}", "--timeout=2s", "--no-pager", *args],
            capture_output=True, text=True, encoding="utf-8", timeout=3, check=False,
        )
    except (OSError, subprocess.TimeoutExpired, UnicodeError):
        return None
    return process.stdout if process.returncode == 0 else None


def _shortcut_names(bus_address: str, component: str) -> list[str]:
    output = _busctl(
        bus_address, "--json=short", "call", _SERVICE, f"/component/{component}",
        _INTERFACE, "shortcutNames",
    )
    if output is None:
        return []
    try:
        result = json.loads(output)
        if result["type"] == "as":
            names, = result["data"]
            if isinstance(names, list):
                return names
    except (ValueError, TypeError, KeyError):
        pass
    return []


def probe_shortcuts(bus_address: str) -> frozenset[str]:
    """Introspect the session's KGlobalAccel service for the supported actions."""
    if not _valid_bus_address(bus_address):
        return frozenset()
    supported = set()
    for component in ("kwin", "plasmashell"):
        xml = _busctl(bus_address, "--xml-interface", "introspect", _SERVICE, f"/component/{component}")
        if xml is None:
            continue
        try:
            interface = ElementTree.fromstring(xml).find(f"./interface[@name='{_INTERFACE}']")
        except ElementTree.ParseError:
            continue
        if interface is None or not any(
            [arg.get("type") for arg in method.findall("arg") if arg.get("direction") == "in"] == ["s"]
            for method in interface.findall("./method[@name='invokeShortcut']")
        ):
            continue
        names = _shortcut_names(bus_address, component)
        supported.update(
            action for action, (owner, name) in _SHORTCUTS.items() if owner == component and name in names
        )
    return frozenset(supported)


def activate_shortcut(
    window_token: str, expected_token: str, action: str, bus_address: str, enabled: bool,
) -> bool:
    """Invoke one enabled action for the active session on its explicit bus."""
    if (
        enabled is not True or not isinstance(window_token, str)
        or not _TOKEN.fullmatch(window_token) or window_token != expected_token
        or not isinstance(action, str) or action not in _SHORTCUTS
        or not _valid_bus_address(bus_address)
    ):
        return False
    component, name = _SHORTCUTS[action]
    if name not in _shortcut_names(bus_address, component):
        return False
    return _busctl(
        bus_address, "call", _SERVICE, f"/component/{component}", _INTERFACE,
        "invokeShortcut", "s", name,
    ) is not None
