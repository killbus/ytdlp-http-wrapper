"""Partial-boot fixture: slot 2 fails its handshake before hello.

Used by the deterministic pool tests to prove `ResidentWorkerPool::start`
shuts down already-started slots when a later slot fails (design.md
section 4.3). Slot 1 (`worker-1`) serves a minimal protocol loop; slot 2
(`worker-2`) exits before hello so its handshake fails with EOF.
"""

from __future__ import annotations

import json
import os
import platform
import struct
import sys
import tempfile


def read_frame() -> dict | None:
    header = sys.stdin.buffer.read(4)
    if not header:
        return None
    (size,) = struct.unpack(">I", header)
    payload = sys.stdin.buffer.read(size)
    if len(payload) != size:
        raise EOFError("truncated frame")
    return json.loads(payload)


def write_frame(message_type: str, request_id: str, payload: dict) -> None:
    encoded = json.dumps(
        {
            "protocol_version": 1,
            "message_type": message_type,
            "request_id": request_id,
            "payload": payload,
        },
        separators=(",", ":"),
    ).encode("utf-8")
    sys.stdout.buffer.write(struct.pack(">I", len(encoded)))
    sys.stdout.buffer.write(encoded)
    sys.stdout.buffer.flush()


worker_id = os.environ["YTDLP_WORKER_ID"]
if worker_id == "worker-2":
    # Slot 2's handshake must fail: EOF before hello, with no protocol state.
    sys.exit(17)

# Slot 1 reports its PID before hello so the pool test can assert the
# partial-start cleanup actually terminated the started worker's process,
# not merely that the slot health state went `Absent` (design.md section 4.3).
# The path is keyed on the generation id, which the test makes unique.
pid_path = os.path.join(
    tempfile.gettempdir(),
    f"ytdlp-partial-boot-{os.environ['YTDLP_GENERATION_ID']}.pid",
)
with open(pid_path, "w", encoding="utf-8") as handle:
    handle.write(str(os.getpid()))

write_frame(
    "hello",
    "startup",
    {
        "protocol_version": 1,
        "yt_dlp_version": "fixture-version",
        "python_version": platform.python_version(),
        "generation_id": os.environ["YTDLP_GENERATION_ID"],
        "worker_id": worker_id,
    },
)

if read_frame()["message_type"] != "ready":
    raise RuntimeError("missing ready frame")

while True:
    frame = read_frame()
    if frame is None:
        break
    if frame["message_type"] == "shutdown":
        write_frame("result", str(frame["request_id"]), {"shutdown": True})
        break
    if frame["message_type"] == "run":
        write_frame(
            "result",
            str(frame["request_id"]),
            {
                "exit_code": 0,
                "stdout": f"{worker_id}:ok\n",
                "stderr": "",
            },
        )
