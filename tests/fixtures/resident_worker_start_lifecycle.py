"""Native startup fixture with independently observable parent/descendant lifetime."""
from __future__ import annotations

import json
import os
from pathlib import Path
import platform
import signal
import struct
import subprocess
import sys
import time


def read_frame():
    header = sys.stdin.buffer.read(4)
    if not header:
        return None
    return json.loads(sys.stdin.buffer.read(struct.unpack(">I", header)[0]))


def write_frame(kind, request_id, payload):
    data = json.dumps(dict(protocol_version=1, message_type=kind,
                           request_id=request_id, payload=payload)).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(data)) + data)
    sys.stdout.buffer.flush()


root = Path(os.environ["YTDLP_GENERATION_ID"])
worker_id = os.environ["YTDLP_WORKER_ID"]
settings = json.loads((root / "settings.json").read_text())
child = subprocess.Popen(
    [sys.executable, "-c",
     "import pathlib,sys,time\np=pathlib.Path(sys.argv[1])\n"
     "for i in range(6000):\n p.write_text(str(i)); time.sleep(0.02)\n",
     str(root / f"{worker_id}.heartbeat")],
    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
)
(root / f"{worker_id}.child.pid").write_text(str(child.pid))
(root / f"{worker_id}.pid").write_text(str(os.getpid()))


def stop_child(*_):
    if child.poll() is None:
        child.terminate()
    child.wait(timeout=5)
    raise SystemExit(0)


if os.name != "nt":
    signal.signal(signal.SIGTERM, stop_child)
time.sleep(settings.get("delays", {}).get(worker_id, 0))
write_frame("hello", "startup", dict(
    protocol_version=1, yt_dlp_version="fixture-version",
    python_version=platform.python_version(),
    generation_id=os.environ["YTDLP_GENERATION_ID"], worker_id=worker_id,
))
ready = read_frame()
if ready is None or ready["message_type"] != "ready":
    stop_child()
(root / f"{worker_id}.ready").touch()
while (frame := read_frame()) is not None:
    if frame["message_type"] == "shutdown":
        write_frame("result", frame["request_id"],
                    {"shutdown": not settings.get("invalid_shutdown", False)})
        if settings.get("leave_child_on_shutdown", False):
            # The direct child exits while a DEVNULL-piped descendant keeps
            # the JobObject alive, forcing the controller's job wait timeout.
            raise SystemExit(0)
        stop_child()
    if frame["message_type"] == "run":
        write_frame("result", frame["request_id"],
                    dict(exit_code=0, stdout=worker_id, stderr=""))
stop_child()
