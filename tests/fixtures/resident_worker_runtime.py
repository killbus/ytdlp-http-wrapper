from __future__ import annotations

import json
import os
import platform
import subprocess
import struct
import sys
import time


def read_frame() -> dict[str, object] | None:
    header = sys.stdin.buffer.read(4)
    if not header:
        return None
    size = struct.unpack(">I", header)[0]
    payload = sys.stdin.buffer.read(size)
    if len(payload) != size:
        raise EOFError("truncated frame")
    return json.loads(payload)


def write_frame(
    message_type: str,
    request_id: str,
    payload: dict[str, object],
) -> None:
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


def report_pid(args: list[str]) -> None:
    """Write this worker's PID to the first `report-pid:<path>` argument.

    Cancellation tests read the PID back so they can assert the worker
    process actually exited after the request was cancelled, rather than
    only observing slot health. Defined before the top-level scenario
    dispatch because the `request-slow` branch reports at module level.
    """
    for argument in args:
        if argument.startswith("report-pid:"):
            with open(argument[len("report-pid:"):], "w", encoding="utf-8") as handle:
                handle.write(str(os.getpid()))
            return


worker_id = os.environ["YTDLP_WORKER_ID"]
generation_id = os.environ["YTDLP_GENERATION_ID"]
if generation_id.startswith("startup-proof:"):
    # Ordinary-executor startup tests observe the OS child BEFORE Hello, using
    # a private test path. No production worker behavior depends on this.
    mode, pid_path = generation_id[len("startup-proof:"):].split(":", 1)
    first_start = not os.path.exists(pid_path)
    with open(pid_path, "w", encoding="utf-8") as handle:
        handle.write(str(os.getpid()))
    if mode.endswith("-after-first"):
        mode = "normal" if first_start else mode.removesuffix("-after-first")
    if mode == "delayed":
        time.sleep(2.0)
    elif mode == "missing":
        time.sleep(60)
    elif mode == "missing-ignore-term":
        if os.name == "posix":
            import signal
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
        time.sleep(60)
if worker_id == "slow-start" or os.environ.get("YTDLP_GENERATION_ID") == "slow-start-pool":
    # Delay hello so both boot and lazy replacement pay the handshake cost.
    time.sleep(2.0)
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

ready = read_frame()
if ready is None or ready["message_type"] != "ready":
    raise RuntimeError("missing ready frame")

request = read_frame()
if request is None:
    raise RuntimeError("missing run frame")

request_id = str(request["request_id"])
if worker_id == "request-id-mismatch":
    request_id = "unexpected-request"
elif worker_id == "crash-eof":
    sys.exit(17)
elif worker_id == "shutdown-stderr-eof-before-reply":
    if request["message_type"] != "shutdown":
        raise RuntimeError("expected shutdown frame")
    # Close stderr before emitting the shutdown acknowledgement to reproduce
    # the Windows/Unix race where stderr EOF becomes ready before stdout is read.
    sys.stderr.close()
    os.close(2)
    time.sleep(0.05)
    write_frame("result", request_id, {"shutdown": True})
    sys.exit(0)
elif worker_id == "unexpected-frame":
    write_frame("pong", request_id, {})
    sys.exit(0)
elif worker_id == "invalid-result-payload":
    write_frame(
        "result",
        request_id,
        {"exit_code": "invalid", "stdout": "", "stderr": ""},
    )
    sys.exit(0)
elif worker_id == "stderr-diagnostic":
    sys.stderr.write("fixture diagnostic\n")
    sys.stderr.flush()
    write_frame(
        "result",
        request_id,
        {"exit_code": 0, "stdout": "", "stderr": ""},
    )
    sys.exit(0)
elif worker_id == "oversized-stdout":
    write_frame(
        "result",
        request_id,
        {"exit_code": 0, "stdout": "x" * (10 * 1024 * 1024 + 1), "stderr": ""},
    )
    sys.exit(0)
elif worker_id == "business-error":
    while True:
        write_frame(
            "error",
            request_id,
            {"code": "FIXTURE_FAILURE", "message": "structured fixture failure"},
        )
        request = read_frame()
        if request is None:
            break
        request_id = str(request["request_id"])
        if request["message_type"] == "shutdown":
            write_frame("result", request_id, {"shutdown": True})
            break
elif worker_id == "manager-shutdown":
    if request["message_type"] != "shutdown":
        raise RuntimeError("manager shutdown fixture expected a shutdown frame")
    write_frame("result", request_id, {"shutdown": True})
    sys.exit(0)
elif worker_id == "request-timeout":
    time.sleep(30)
elif worker_id == "request-slow":
    # Long enough that a cancelled client must be what stops the request: the
    # request deadline used by the cancellation test is far shorter. Like the
    # real worker, this fixture does not read frames while it executes, so the
    # cooperative cancel frame cannot be proven to apply and the worker is
    # retired after the bounded grace period.
    report_pid(request["payload"]["args"])
    time.sleep(120)
elif worker_id == "descendant-timeout":
    heartbeat = str(request["payload"]["args"][0])
    subprocess.Popen(
        [
            sys.executable,
            "-c",
            (
                "import pathlib,sys,time\n"
                "path = pathlib.Path(sys.argv[1])\n"
                "for value in range(3000):\n"
                "    path.write_text(str(value), encoding='utf-8')\n"
                "    time.sleep(0.02)\n"
            ),
            heartbeat,
        ],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    deadline = time.monotonic() + 5
    while not os.path.exists(heartbeat):
        if time.monotonic() >= deadline:
            raise RuntimeError("descendant did not start")
        time.sleep(0.01)
    time.sleep(30)
elif worker_id == "descendant-shutdown":
    heartbeat = str(request["payload"]["args"][0])
    write_frame(
        "result",
        request_id,
        {"exit_code": 0, "stdout": "ok\n", "stderr": ""},
    )
    shutdown = read_frame()
    if shutdown is None or shutdown["message_type"] != "shutdown":
        raise RuntimeError("missing shutdown frame")
    subprocess.Popen(
        [
            sys.executable,
            "-c",
            (
                "import pathlib,sys,time\n"
                "path = pathlib.Path(sys.argv[1])\n"
                "for value in range(3000):\n"
                "    path.write_text(str(value), encoding='utf-8')\n"
                "    time.sleep(0.02)\n"
            ),
            heartbeat,
        ],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    deadline = time.monotonic() + 5
    while not os.path.exists(heartbeat):
        if time.monotonic() >= deadline:
            raise RuntimeError("descendant did not start")
        time.sleep(0.01)
    write_frame("result", str(shutdown["request_id"]), {"shutdown": True})
    sys.exit(0)


def sleep_arg(args: list[str]) -> float | None:
    """Read the controllable per-scenario sleep from the request args.

    The slow-request pool scenarios drive the duration with a leading
    `sleep:<seconds>` argument, so concurrency and saturation tests can pick
    their timing margins without new fixture scenarios.
    """
    for argument in args:
        if argument.startswith("sleep:"):
            return float(argument[len("sleep:"):])
    return None


def run_default(request_id: str, args: list[str], request_temp: str | None = None) -> None:
    """Write a default-scenario result with the worker_id in-band.

    The result frame's stdout field is the in-band channel the Rust pool
    tests read to learn which worker served the request (never plain-text
    stdout, which is the binary protocol channel). Request args optionally
    drive a `sleep:<seconds>` delay, a `crash:eof` abort (immediate EOF
    on the result, the same semantics as the crash-eof worker_id scenario),
    an `error:business` structured error frame (the pool must surface
    `FIXTURE_FAILURE` without retiring the worker), a `report-pid:<path>`
    write of this worker's process id, and a
    `lock-temp` hold (Windows: an exclusive lock on a file inside the
    controller-owned request directory, kept open while the worker sleeps,
    so the controller's cleanup observes TEMP_CLEANUP_FAILURE).
    """
    for argument in args:
        if argument == "crash:eof":
            sys.exit(17)
    for argument in args:
        if argument == "error:business":
            write_frame(
                "error",
                request_id,
                {"code": "FIXTURE_FAILURE", "message": "structured fixture failure"},
            )
            return
    report_pid(args)
    delay = sleep_arg(args)
    if delay is not None:
        time.sleep(delay)
    lock_handle = None
    if "lock-temp" in args and request_temp and sys.platform == "win32":
        # Hold an open handle inside the controller-owned request directory:
        # Python opens files without FILE_SHARE_DELETE, so any live handle
        # blocks the directory's removal and the controller observes
        # TEMP_CLEANUP_FAILURE at settle time.
        lock_handle = open(os.path.join(request_temp, "locked.bin"), "w")
        lock_handle.write("x")
        lock_handle.flush()
    write_frame(
        "result",
        request_id,
        {
            "exit_code": 0,
            "stdout": f"{worker_id}:{':'.join(args)}\n",
            "stderr": "",
        },
    )
    if lock_handle is not None:
        # Keep the handle open past the controller's settle attempt, like the
        # request-timeout scenario keeps the worker alive.
        time.sleep(600)


def next_default_frame() -> dict | None:
    """Read the next frame while a default-scenario worker is alive.

    Mirrors the real worker's protocol loop: a shutdown frame is answered
    with its acknowledgement and ends the worker. A fresh worker that never
    handled a run request therefore receives shutdown as its first request
    and still shuts down cleanly.
    """
    frame = read_frame()
    if frame is None or frame["message_type"] != "run":
        if frame is not None and frame["message_type"] == "shutdown":
            write_frame("result", str(frame["request_id"]), {"shutdown": True})
        return None
    return frame


def run_args(frame: dict) -> list[str]:
    return [str(a) for a in frame["payload"]["args"]]


if request["message_type"] == "shutdown":
    # A fresh worker whose first frame is a shutdown (it never handled a run
    # request) is still answered, mirroring the real worker's protocol loop.
    write_frame("result", str(request["request_id"]), {"shutdown": True})
else:
    # The first request is `request`; its request_id may have been reassigned
    # by a scenario above (e.g. request-id-mismatch), so it is not re-derived
    # from the frame. Further run frames keep the warm worker serving serial
    # requests. The run payload's request_temp is forwarded so args-driven
    # scenarios (lock-temp) can act on the controller-owned directory.
    run_default(request_id, run_args(request), request["payload"].get("request_temp"))
    while (frame := next_default_frame()) is not None:
        run_default(
            str(frame["request_id"]),
            run_args(frame),
            frame["payload"].get("request_temp"),
        )
