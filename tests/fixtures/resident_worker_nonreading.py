"""Hermetic worker that stops reading after Ready and fills the stdin pipe."""
import json
import os
import platform
import signal
import struct
import sys
import time

if os.name == "posix":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
hello = {
    "protocol_version": 1,
    "message_type": "hello",
    "request_id": "startup",
    "payload": {
        "protocol_version": 1,
        "yt_dlp_version": "fixture-version",
        "python_version": platform.python_version(),
        "generation_id": os.environ["YTDLP_GENERATION_ID"],
        "worker_id": os.environ["YTDLP_WORKER_ID"],
    },
}
encoded = json.dumps(hello).encode()
sys.stdout.buffer.write(struct.pack(">I", len(encoded)) + encoded)
sys.stdout.buffer.flush()
size = struct.unpack(">I", sys.stdin.buffer.read(4))[0]
sys.stdin.buffer.read(size)  # Ready only; never consume the subsequent Run.
time.sleep(60)
