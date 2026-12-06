"""Desktop profile interfaces and the explicit v1 registry."""

from __future__ import annotations

from collections.abc import Awaitable
from dataclasses import dataclass
from pathlib import Path
from types import MappingProxyType
from typing import Literal, Protocol, TYPE_CHECKING

if TYPE_CHECKING:
    from wsldesk_agent import SessionRuntime


CheckStatus = Literal["ok", "missing_required", "missing_optional", "unavailable"]


@dataclass(frozen=True)
class CheckItem:
    id: str
    status: CheckStatus
    message: str
    remedy: str | None = None

    def to_wire(self) -> dict[str, str]:
        item = {"id": self.id, "status": self.status, "message": self.message}
        if self.remedy is not None:
            item["remedy"] = self.remedy
        return item


@dataclass(frozen=True)
class DisplayMetrics:
    physical_width: int
    physical_height: int
    scale_factor: float


@dataclass(frozen=True)
class SessionContext:
    window_token: str
    display: DisplayMetrics
    runtime_dir: Path
    bidirectional_clipboard: bool = True
    clipboard_fallback: str = "auto"
    linux_ime: str = "fcitx5"
    inner_x11_display: str | None = None
    inner_xauthority: Path | None = None

    @property
    def window_marker(self) -> str:
        return f"WSLDESK_HOST::{self.window_token}"


class DesktopProfile(Protocol):
    name: str
    available: bool

    @property
    def session_runtime(self) -> SessionRuntime | None: ...

    def preflight(self) -> list[CheckItem] | Awaitable[list[CheckItem]]: ...
    def build_command(self, ctx: SessionContext) -> list[str]: ...
    def build_env(self, ctx: SessionContext) -> dict[str, str]: ...
    def verify_ready(self, ctx: SessionContext) -> bool: ...
    def graceful_shutdown(self, ctx: SessionContext) -> None: ...


@dataclass(frozen=True)
class UnavailableProfile:
    name: str
    description: str
    available = False
    session_runtime = None

    def preflight(self) -> list[CheckItem]:
        return [
            CheckItem("profile", "unavailable", f"{self.description} is not yet available in this release.")
        ]

    def build_command(self, ctx: SessionContext) -> list[str]:
        raise NotImplementedError(f"{self.name} is not yet available in this release")

    def build_env(self, ctx: SessionContext) -> dict[str, str]:
        raise NotImplementedError(f"{self.name} is not yet available in this release")

    def verify_ready(self, ctx: SessionContext) -> bool:
        return False

    def graceful_shutdown(self, ctx: SessionContext) -> None:
        pass


def _load_profiles() -> dict[str, DesktopProfile]:
    from .labwc_wayland import PROFILE as labwc
    from .plasma_wayland import PROFILE as plasma
    from .sway_wayland import PROFILE as sway
    from .xwayland_xfce import PROFILE as xfce

    return {profile.name: profile for profile in (plasma, labwc, sway, xfce)}


PROFILES = MappingProxyType(_load_profiles())


def get_profile(name: str) -> DesktopProfile:
    return PROFILES[name]
