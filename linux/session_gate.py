#!/usr/bin/env python3
"""Report KWin's session endpoints, then let the controller end its session."""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import select
import signal
import stat
import sys
import tempfile
from collections.abc import Mapping


def observed_environment(env: Mapping[str, str]) -> dict[str, str | int]:
    wayland = env.get("WAYLAND_DISPLAY", "")
    display = env.get("DISPLAY", "")
    authority = env.get("XAUTHORITY", "")
    if not re.fullmatch(r"wayland-wsldesk-[A-Za-z0-9_-]+", wayland):
        raise ValueError("KWin did not provide the inner Wayland display")
    if not re.fullmatch(r":[1-9][0-9]*(?:\.[0-9]+)?", display):
        raise ValueError("KWin did not provide a dedicated local Xwayland display")
    if authority and not Path(authority).is_absolute():
        raise ValueError("KWin provided an invalid Xauthority path")
    return {
        "WAYLAND_DISPLAY": wayland,
        "DISPLAY": display,
        "XAUTHORITY": authority,
        "pid": os.getpid(),
        "uid": os.getuid(),
    }


def write_json_atomic(path: Path, data: object) -> None:
    with tempfile.NamedTemporaryFile(
        mode="w", encoding="utf-8", newline="\n", dir=path.parent, delete=False,
    ) as file:
        temporary = Path(file.name)
        try:
            json.dump(data, file, separators=(",", ":"))
            file.write("\n")
            file.close()
            os.replace(temporary, path)
        finally:
            temporary.unlink(missing_ok=True)


def main() -> int:
    stopping = False

    def stop(_number: int, _frame: object) -> None:
        nonlocal stopping
        stopping = True

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    try:
        data = observed_environment(os.environ)
        out = Path(os.environ["WSLDESK_GATE_OUT"])
        fd = os.open(os.environ["WSLDESK_GATE_FIFO"], os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        try:
            if not stat.S_ISFIFO(os.fstat(fd).st_mode):
                raise ValueError("session control path must be a FIFO")
            write_json_atomic(out, data)
            while not stopping:
                ready, _, _ = select.select([fd], [], [], 0.1)
                if ready and not os.read(fd, 4096):
                    break
        finally:
            os.close(fd)
    except (KeyError, OSError, ValueError) as error:
        print(f"session_gate: {error}", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
