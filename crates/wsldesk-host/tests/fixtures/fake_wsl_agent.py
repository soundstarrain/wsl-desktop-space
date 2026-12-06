"""Local stdio fixture for the Windows host transport and bundle receiver."""

import io
import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace

MAX_FRAME_BYTES = 128 * 1024


def encode(message: dict) -> bytes:
    return json.dumps(message, separators=(",", ":"), ensure_ascii=False).encode("utf-8") + b"\n"


def emit(message: dict) -> None:
    sys.stdout.buffer.write(encode(message))
    sys.stdout.buffer.flush()


def reply(request: dict, result: dict) -> None:
    emit({"jsonrpc": "2.0", "id": request["id"], "result": result})


def notification(method: str, params: dict) -> dict:
    return {"jsonrpc": "2.0", "method": method, "params": params}


def progress(message: str) -> dict:
    return notification(
        "phase_progress", {"window_token": "fake", "phase": "checking_env", "message": message}
    )


def diagnostics(data: bytes) -> None:
    sys.stderr.buffer.write(data)
    sys.stderr.buffer.flush()


def run_agent(mode: str) -> None:
    hello = json.loads(sys.stdin.buffer.readline())
    assert hello["method"] == "hello"
    assert hello["params"]["protocol_version"] == 1
    if mode == "old":
        diagnostics("wsl: 旧版代理\r\n".encode("utf-16-le"))
        diagnostics(encode({"event": "agent_started", "protocol_version": 99}))
        emit({
            "jsonrpc": "2.0",
            "id": hello["id"],
            "error": {"code": -32000, "message": "Protocol version mismatch", "data": {"supported": 99}},
        })
        return

    reply(hello, {
        "protocol_version": 1,
        "session_id": hello["params"]["session_id"],
        "agent_version": "test",
    })
    if mode == "blocked":
        burst = encode({"event": "flood", "message": "x" * 256}) * 2048
        diagnostics(burst)
        emit(progress("stderr drained"))
        while True:
            diagnostics(burst)
    if mode == "oversized":
        diagnostics(encode({"event": "sending_oversized_frame"}))
        exact = progress("")
        exact["params"]["message"] = "x" * (MAX_FRAME_BYTES - len(encode(exact)))
        emit(exact)
        # A frame at the byte limit without LF can never be finished legally.
        sys.stdout.buffer.write(b"x" * MAX_FRAME_BYTES)
        sys.stdout.buffer.flush()
        sys.stdin.buffer.read()
        return

    pending = []
    for line in sys.stdin.buffer:
        request = json.loads(line)
        method = request["method"]
        if method == "ping":
            reply(request, {"alive": True})
            emit(progress("ping received"))
        elif method == "shutdown":
            reply(request, {"stopped": True})
            return
        else:
            pending.append(request)
            if len(pending) == 2:
                emit(notification("future_event", {"new_field": 1}))
                reply(pending[1], {"method": pending[1]["method"]})
                reply(pending[0], {"method": pending[0]["method"]})
                emit(notification("session_ready", {
                    "window_token": "fake",
                    "display_revision": 2,
                    "input": {"alt_tab": "f19", "super_key": "f24"},
                }))
                pending.clear()


def run_receiver(mode: str, script: str, argv: list[str]) -> None:
    sys.argv = ["-c", *argv]
    os.geteuid = lambda: 0 if mode == "root" else 1000
    if mode == "interrupted_upload":
        first = sys.stdin.buffer.readline

        def truncated_upload() -> bytes:
            stream.readline = lambda: b""
            return first()

        stream = SimpleNamespace(readline=truncated_upload)
        sys.stdin = SimpleNamespace(buffer=stream)
    elif mode == "interrupted_publish":
        replace = os.replace

        def interrupted_replace(source: Path, destination: Path) -> None:
            if destination.name == "version.sha256":
                os._exit(77)
            replace(source, destination)

        os.replace = interrupted_replace
    elif mode in {"bad_path", "bad_digest"}:
        def corrupt_upload() -> bytes:
            stream.readline = upload.readline
            record = json.loads(upload.readline())
            if mode == "bad_path":
                record["path"] = "../escaped.py"
            else:
                record["contents"] += "corrupted"
            return encode(record)

        upload = sys.stdin.buffer
        stream = SimpleNamespace(readline=corrupt_upload)
        sys.stdin = SimpleNamespace(buffer=stream)
    elif mode == "skip_only":
        # The digest check must finish without even trying to read the upload.
        sys.stdin = SimpleNamespace(buffer=io.BytesIO())
    exec(compile(script, "<bundle receiver>", "exec"), {"__name__": "__main__"})


if __name__ == "__main__":
    if sys.argv[1] == "deploy":
        run_receiver(sys.argv[2], sys.argv[3], sys.argv[4:])
    else:
        run_agent(sys.argv[1])
