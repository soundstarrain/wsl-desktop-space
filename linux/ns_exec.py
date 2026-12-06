#!/usr/bin/env python3
"""Exec a session child with a parent-death signal and optional split namespaces."""

from __future__ import annotations

import argparse
import ctypes
import os
from pathlib import Path
import re
import signal
import subprocess
import sys


CLONE_NEWUSER = 0x10000000
CLONE_NEWNS = 0x00020000
MS_BIND = 4096
MS_REC = 16384
MS_PRIVATE = 1 << 18
PR_SET_PDEATHSIG = 1
X11_DIR = Path("/tmp/.X11-unix")
OUTER_X0 = Path("/mnt/wslg/.X11-unix/X0")
_SCOPE = re.compile(r"wsldesk-[A-Za-z0-9_-]{1,64}\.scope")


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--parent", type=int, required=True)
    parser.add_argument("--split", action="store_true")
    parser.add_argument("--probe", action="store_true", help="test the private mounts and exit")
    parser.add_argument("--scope", nargs=2, metavar=("UNIT", "BUS_ADDRESS"))
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    if args.command[:1] == ["--"]:
        args.command = args.command[1:]
    if args.parent <= 1:
        parser.error("--parent must identify the spawning process")
    if args.scope:
        unit, address = args.scope
        if not _SCOPE.fullmatch(unit) or not re.fullmatch(r"unix:path=/run/user/[0-9]+/bus", address):
            parser.error("--scope requires a wsldesk scope and its local user manager bus")
    if args.probe:
        if not args.split or args.command or args.scope:
            parser.error("--probe takes --split and no command or scope")
    elif not args.command or not args.command[0] or args.command[0].startswith("-"):
        parser.error("an executable is required after --")
    return args


def _libc() -> ctypes.CDLL:
    libc = ctypes.CDLL("libc.so.6", use_errno=True)
    ulong = ctypes.c_ulong
    libc.prctl.argtypes = [ctypes.c_int, ulong, ulong, ulong, ulong]
    libc.prctl.restype = ctypes.c_int
    libc.unshare.argtypes = [ctypes.c_int]
    libc.unshare.restype = ctypes.c_int
    libc.mount.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p, ulong, ctypes.c_char_p]
    libc.mount.restype = ctypes.c_int
    return libc


def _check(result: int, operation: str) -> None:
    if result != 0:
        error = ctypes.get_errno()
        raise OSError(error, f"{operation}: {os.strerror(error)}")


def set_parent_death_signal(libc: ctypes.CDLL, parent: int) -> None:
    _check(libc.prctl(PR_SET_PDEATHSIG, signal.SIGTERM, 0, 0, 0), "PR_SET_PDEATHSIG")
    if os.getppid() != parent:
        raise ProcessLookupError("session supervisor already exited")


def enter_split_namespace(libc: ctypes.CDLL, parent: int) -> None:
    uid, gid = os.getuid(), os.getgid()
    _check(libc.unshare(CLONE_NEWUSER | CLONE_NEWNS), "unshare user and mount namespaces")
    proc = Path("/proc/self")
    (proc / "setgroups").write_text("deny", encoding="ascii")
    (proc / "uid_map").write_text(f"{uid} {uid} 1\n", encoding="ascii")
    (proc / "gid_map").write_text(f"{gid} {gid} 1\n", encoding="ascii")
    set_parent_death_signal(libc, parent)
    _check(libc.mount(None, b"/", None, MS_REC | MS_PRIVATE, None), "make mounts private")
    # Preserve the real socket even if /tmp/.X11-unix points at /mnt/wslg/.X11-unix.
    outer = os.open(OUTER_X0, os.O_PATH)
    try:
        _check(
            libc.mount(b"tmpfs", os.fsencode(X11_DIR), b"tmpfs", 0, b"mode=1777,size=4m"),
            "mount private X11 socket directory",
        )
        target = X11_DIR / "X0"
        target.touch(exist_ok=False)
        _check(libc.mount(os.fsencode(f"/proc/self/fd/{outer}"), os.fsencode(target), None, MS_BIND, None), "bind WSLg X0")
    finally:
        os.close(outer)


def _attach(unit: str, address: str) -> None:
    result = subprocess.run(
        [
            "busctl", f"--address={address}", "--timeout=2s", "call",
            "org.freedesktop.systemd1", "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager", "AttachProcessesToUnit",
            "ssau", unit, "", "1", str(os.getpid()),
        ],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, timeout=2.5, check=False,
    )
    if result.returncode:
        raise RuntimeError("could not join the session scope")


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    try:
        libc = _libc()
        set_parent_death_signal(libc, args.parent)
        if args.scope:
            _attach(*args.scope)
        if args.split:
            enter_split_namespace(libc, args.parent)
        if args.probe:
            return 0
        os.execvp(args.command[0], args.command)
    except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(f"ns_exec: {error}", file=sys.stderr, flush=True)
    return 1


if __name__ == "__main__":
    sys.exit(main())
