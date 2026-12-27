import io
import json
import os
import random
import struct
import subprocess
import sys
import shutil
import tempfile
import types
import unittest
from unittest import mock
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "worker"))

import ytdlp_worker


def encoded_frame(message_type, request_id, payload, *, version=1):
    encoded = json.dumps(
        {
            "protocol_version": version,
            "message_type": message_type,
            "request_id": request_id,
            "payload": payload,
        },
        separators=(",", ":"),
    ).encode("utf-8")
    return struct.pack(">I", len(encoded)) + encoded


def decode_all(output):
    output.seek(0)
    frames = []
    while True:
        frame = ytdlp_worker.read_frame(output)
        if frame is None:
            return frames
        frames.append(frame)


class FakeRuntime:
    version = "fixture-version"

    def __init__(self):
        self.calls = []

    def execute(self, args):
        self.calls.append(args)
        return ytdlp_worker.ExecutionResult(
            exit_code=0,
            stdout=f"call-{len(self.calls)}",
            stderr="",
        )


class WorkerTests(unittest.TestCase):
    def run_worker(self, incoming, runtime=None):
        output = io.BytesIO()
        diagnostics = io.StringIO()
        selected_runtime = runtime or FakeRuntime()
        worker = ytdlp_worker.Worker(
            io.BytesIO(incoming),
            output,
            diagnostics,
            lambda: selected_runtime,
            generation_id="generation-1",
            worker_id="worker-1",
        )
        status = worker.run()
        return status, decode_all(output), diagnostics.getvalue(), selected_runtime

    def test_handshake_two_requests_ping_and_shutdown(self):
        request_temp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, request_temp, True)
        incoming = b"".join(
            [
                encoded_frame("ready", "startup", {}),
                encoded_frame(
                    "run", "request-1", {"args": ["--version"], "request_temp": request_temp}
                ),
                encoded_frame("ping", "ping-1", {}),
                encoded_frame(
                    "run", "request-2", {"args": ["example:test"], "request_temp": request_temp}
                ),
                encoded_frame("shutdown", "shutdown-1", {}),
            ]
        )

        status, frames, diagnostics, runtime = self.run_worker(incoming)

        self.assertEqual(status, 0)
        self.assertEqual(diagnostics, "")
        self.assertEqual(
            [frame["message_type"] for frame in frames],
            ["hello", "result", "pong", "result", "result"],
        )
        self.assertEqual(
            frames[0]["payload"]["yt_dlp_version"], "fixture-version"
        )
        self.assertEqual(frames[0]["payload"]["generation_id"], "generation-1")
        self.assertEqual(frames[0]["payload"]["worker_id"], "worker-1")
        self.assertEqual(
            runtime.calls,
            [("--version",), ("example:test",)],
        )
        self.assertEqual(frames[1]["payload"]["stdout"], "call-1")
        self.assertEqual(frames[3]["payload"]["stdout"], "call-2")

    def test_bad_ready_fails_closed_without_echoing_payload(self):
        secret = "cookie=secret-token"
        incoming = encoded_frame("run", secret, {"args": [secret]})

        status, frames, diagnostics, runtime = self.run_worker(incoming)

        self.assertEqual(status, 2)
        self.assertEqual(len(frames), 1)
        self.assertEqual(frames[0]["message_type"], "hello")
        self.assertEqual(runtime.calls, [])
        self.assertEqual(diagnostics, "worker protocol failure\n")
        self.assertNotIn(secret, diagnostics)

    def test_ready_requires_an_empty_payload(self):
        incoming = encoded_frame("ready", "startup", {"unexpected": True})

        status, frames, diagnostics, runtime = self.run_worker(incoming)

        self.assertEqual(status, 2)
        self.assertEqual(len(frames), 1)
        self.assertEqual(runtime.calls, [])
        self.assertEqual(diagnostics, "worker protocol failure\n")

    def test_version_mismatch_and_truncated_payload_fail_closed(self):
        cases = [
            encoded_frame("ready", "startup", {}, version=2),
            struct.pack(">I", 20) + b"short",
        ]

        for incoming in cases:
            with self.subTest(incoming=incoming):
                status, frames, diagnostics, _ = self.run_worker(incoming)
                self.assertEqual(status, 2)
                self.assertEqual(len(frames), 1)
                self.assertEqual(diagnostics, "worker protocol failure\n")

    def test_invalid_run_payload_fails_closed(self):
        incoming = b"".join(
            [
                encoded_frame("ready", "startup", {}),
                encoded_frame("run", "request-1", {"args": "not-a-list"}),
            ]
        )

        status, frames, diagnostics, runtime = self.run_worker(incoming)

        self.assertEqual(status, 2)
        self.assertEqual(len(frames), 1)
        self.assertEqual(runtime.calls, [])
        self.assertEqual(diagnostics, "worker protocol failure\n")

    def test_ping_and_shutdown_require_empty_payloads(self):
        for message_type in ("ping", "shutdown"):
            with self.subTest(message_type=message_type):
                incoming = b"".join(
                    [
                        encoded_frame("ready", "startup", {}),
                        encoded_frame(
                            message_type,
                            f"{message_type}-1",
                            {"unexpected": True},
                        ),
                    ]
                )

                status, frames, diagnostics, runtime = self.run_worker(incoming)

                self.assertEqual(status, 2)
                self.assertEqual(len(frames), 1)
                self.assertEqual(runtime.calls, [])
                self.assertEqual(diagnostics, "worker protocol failure\n")

    def test_eof_after_handshake_fails_closed(self):
        incoming = encoded_frame("ready", "startup", {})

        status, frames, diagnostics, runtime = self.run_worker(incoming)

        self.assertEqual(status, 2)
        self.assertEqual(len(frames), 1)
        self.assertEqual(runtime.calls, [])
        self.assertEqual(diagnostics, "worker protocol failure\n")

    def test_execution_exception_becomes_sanitized_error(self):
        class FailingRuntime(FakeRuntime):
            def execute(self, args):
                raise RuntimeError("cookie=secret-token")

        request_temp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, request_temp, True)
        incoming = b"".join(
            [
                encoded_frame("ready", "startup", {}),
                encoded_frame(
                    "run",
                    "request-1",
                    {"args": ["cookie=secret-token"], "request_temp": request_temp},
                ),
                encoded_frame("shutdown", "shutdown-1", {}),
            ]
        )

        status, frames, diagnostics, _ = self.run_worker(
            incoming, FailingRuntime()
        )

        self.assertEqual(status, 0)
        self.assertEqual(frames[1]["message_type"], "error")
        self.assertEqual(
            frames[1]["payload"]["code"], "EXECUTION_FAILURE"
        )
        self.assertEqual(frames[2]["message_type"], "result")
        self.assertEqual(frames[2]["request_id"], "shutdown-1")
        self.assertNotIn("secret-token", json.dumps(frames))
        self.assertNotIn("secret-token", diagnostics)
        self.assertEqual(os.listdir(request_temp), [])

    def test_request_temp_directory_is_borrowed_and_restored(self):
        class TrackingRuntime(FakeRuntime):
            def execute(self, args):
                # While executing, the worker must have switched into the owned
                # request directory and pointed the temp variables at it.
                temp_dir = os.environ["TEMP"]
                self.observed_cwd = os.getcwd()
                marker = os.path.join(temp_dir, "owned-file.txt")
                with open(marker, "w", encoding="utf-8") as handle:
                    handle.write("owned\n")
                self.observed_temp = temp_dir
                return ytdlp_worker.ExecutionResult(
                    exit_code=0, stdout="tracked", stderr=""
                )

        request_temp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, request_temp, True)
        runtime = TrackingRuntime()
        original_cwd = os.getcwd()
        original_temp = os.environ.get("TEMP")
        self.addCleanup(os.chdir, original_cwd)
        self.addCleanup(
            lambda: os.environ.pop("TEMP", None)
            if original_temp is None
            else os.environ.__setitem__("TEMP", original_temp)
        )
        incoming = b"".join(
            [
                encoded_frame("ready", "startup", {}),
                encoded_frame(
                    "run",
                    "request-1",
                    {"args": ["--version"], "request_temp": request_temp},
                ),
                encoded_frame("shutdown", "shutdown-1", {}),
            ]
        )

        status, frames, diagnostics, _ = self.run_worker(incoming, runtime)

        self.assertEqual(status, 0)
        self.assertEqual(diagnostics, "")
        self.assertEqual(frames[1]["message_type"], "result")
        self.assertEqual(frames[1]["payload"]["stdout"], "tracked")
        # While executing the request the worker was inside the owned directory
        # with the temp variables pointing at it.
        self.assertEqual(os.path.abspath(runtime.observed_cwd), os.path.abspath(request_temp))
        self.assertEqual(os.path.abspath(runtime.observed_temp), os.path.abspath(request_temp))
        # The worker wrote into the owned directory; the controller removes it,
        # so the file is still present after the worker restores state.
        self.assertTrue(os.path.isfile(os.path.join(request_temp, "owned-file.txt")))
        # The worker restored its working directory and environment afterward.
        self.assertEqual(os.getcwd(), original_cwd)
        self.assertEqual(os.environ.get("TEMP"), original_temp)

    def test_empty_request_temp_fails_closed(self):
        incoming = b"".join(
            [
                encoded_frame("ready", "startup", {}),
                encoded_frame(
                    "run", "request-1", {"args": ["--version"], "request_temp": ""}
                ),
            ]
        )

        status, frames, diagnostics, runtime = self.run_worker(incoming)

        self.assertEqual(status, 2)
        self.assertEqual(len(frames), 1)
        self.assertEqual(frames[0]["message_type"], "hello")
        self.assertEqual(runtime.calls, [])
        self.assertEqual(diagnostics, "worker protocol failure\n")

    def test_unusable_request_temp_returns_structured_error(self):
        request_temp = str(Path(tempfile.gettempdir()) / "ytdlp-missing-parent")
        self.assertFalse(os.path.isdir(request_temp))
        incoming = b"".join(
            [
                encoded_frame("ready", "startup", {}),
                encoded_frame(
                    "run",
                    "request-1",
                    {"args": ["--version"], "request_temp": request_temp},
                ),
                encoded_frame("shutdown", "shutdown-1", {}),
            ]
        )

        status, frames, diagnostics, runtime = self.run_worker(incoming)

        self.assertEqual(status, 0)
        self.assertEqual(runtime.calls, [])
        self.assertEqual(frames[1]["message_type"], "error")
        self.assertEqual(
            frames[1]["payload"]["code"], "WORKER_REQUEST_TEMP_FAILURE"
        )
        self.assertEqual(frames[2]["message_type"], "result")

    def test_sequential_requests_observe_distinct_request_tempdirs(self):
        # AC6a (design.md section 8): tempfile.gettempdir() inside a request
        # must resolve to that request's owned directory, and the process-wide
        # temp state (tempfile.tempdir, TMPDIR/TMP/TEMP, cwd) must be restored
        # between requests so the next request observes its own directory.
        class TempdirRuntime(FakeRuntime):
            def __init__(self):
                super().__init__()
                self.observed_tempdirs = []
                self.observed_cwds = []

            def execute(self, args):
                self.observed_tempdirs.append(tempfile.gettempdir())
                self.observed_cwds.append(os.getcwd())
                return ytdlp_worker.ExecutionResult(
                    exit_code=0, stdout="tracked", stderr=""
                )

        runtime = TempdirRuntime()
        temp_a = tempfile.mkdtemp()
        temp_b = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, temp_a, True)
        self.addCleanup(shutil.rmtree, temp_b, True)
        original_cwd = os.getcwd()
        original_temp = os.environ.get("TEMP")
        original_tempdir = tempfile.tempdir
        self.addCleanup(os.chdir, original_cwd)
        self.addCleanup(
            lambda: os.environ.pop("TEMP", None)
            if original_temp is None
            else os.environ.__setitem__("TEMP", original_temp)
        )
        self.addCleanup(setattr, tempfile, "tempdir", original_tempdir)
        incoming = b"".join(
            [
                encoded_frame("ready", "startup", {}),
                encoded_frame(
                    "run", "request-1", {"args": ["a"], "request_temp": temp_a}
                ),
                encoded_frame(
                    "run", "request-2", {"args": ["b"], "request_temp": temp_b}
                ),
                encoded_frame("shutdown", "shutdown-1", {}),
            ]
        )

        status, frames, diagnostics, runtime = self.run_worker(incoming, runtime)

        self.assertEqual(status, 0)
        self.assertEqual(diagnostics, "")
        self.assertEqual(
            [frame["message_type"] for frame in frames],
            ["hello", "result", "result", "result"],
        )
        # Each request resolved gettempdir() (and cwd) to its OWN directory.
        self.assertEqual(
            os.path.abspath(runtime.observed_tempdirs[0]), os.path.abspath(temp_a)
        )
        self.assertEqual(
            os.path.abspath(runtime.observed_tempdirs[1]), os.path.abspath(temp_b)
        )
        self.assertNotEqual(
            os.path.abspath(runtime.observed_tempdirs[0]),
            os.path.abspath(runtime.observed_tempdirs[1]),
        )
        self.assertEqual(
            os.path.abspath(runtime.observed_cwds[0]), os.path.abspath(temp_a)
        )
        self.assertEqual(
            os.path.abspath(runtime.observed_cwds[1]), os.path.abspath(temp_b)
        )
        # After both requests the process-wide temp state was restored.
        self.assertEqual(os.getcwd(), original_cwd)
        self.assertEqual(os.environ.get("TEMP"), original_temp)
        self.assertEqual(tempfile.tempdir, original_tempdir)


class FdIsolationTests(unittest.TestCase):
    """AC6b (design.md section 8): subprocess/fd-level isolation in main()."""

    def test_os_fd_writes_during_run_cannot_corrupt_the_protocol(self):
        # A `yt_dlp` stand-in that deliberately writes garbage bytes to the
        # inherited OS fd 1 and fd 2 while executing (what C extensions or
        # child processes can do), plus Python-level output that must stay
        # captured by redirect_stdout.
        runtime_dir = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, runtime_dir, True)
        package = Path(runtime_dir) / "yt_dlp"
        package.mkdir()
        (package / "__init__.py").write_text(
            "import os\n"
            "import sys\n"
            "from types import SimpleNamespace\n"
            "version = SimpleNamespace(__version__='fixture-version')\n"
            "def parse_options(args):\n"
            "    return SimpleNamespace(options=SimpleNamespace(rm_cachedir=False), ydl_opts={}, urls=list(args))\n"
            "class YoutubeDL:\n"
            "    def __init__(self, options):\n"
            "        self.urls = list(options.get('urls', []))\n"
            "    def __enter__(self):\n"
            "        return self\n"
            "    def __exit__(self, *exc):\n"
            "        return False\n"
            "    def download(self, urls):\n"
            "        os.write(1, b'garbage-on-fd-1\\n')\n"
            "        os.write(2, b'garbage-on-fd-2\\n')\n"
            "        sys.stdout.write('fd-safe')\n"
            "        sys.stderr.write('diag-safe')\n"
            "        return 0\n",
            encoding="utf-8",
        )

        incoming = b"".join(
            [
                encoded_frame("ready", "startup", {}),
                encoded_frame("run", "request-1", {"args": ["example:test"]}),
                encoded_frame("shutdown", "shutdown-1", {}),
            ]
        )
        env = dict(os.environ)
        env["YTDLP_GENERATION_ID"] = "generation-1"
        env["YTDLP_WORKER_ID"] = "worker-fd"
        env["PYTHONPATH"] = runtime_dir

        completed = subprocess.run(
            [sys.executable, str(ROOT / "worker" / "ytdlp_worker.py")],
            input=incoming,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            timeout=120,
        )

        self.assertEqual(completed.returncode, 0)
        # The binary framing stayed intact: exactly hello, result, shutdown
        # result, and none of the fd garbage appears in the protocol stream.
        frames = decode_all(io.BytesIO(completed.stdout))
        self.assertEqual(
            [frame["message_type"] for frame in frames],
            ["hello", "result", "result"],
        )
        self.assertEqual(frames[0]["payload"]["worker_id"], "worker-fd")
        self.assertEqual(frames[1]["payload"]["exit_code"], 0)
        self.assertEqual(frames[1]["payload"]["stdout"], "fd-safe")
        self.assertEqual(frames[1]["payload"]["stderr"], "diag-safe")
        self.assertNotIn(b"garbage-on-fd-1", completed.stdout)
        self.assertNotIn(b"garbage-on-fd-2", completed.stdout)
        # The duplicated diagnostic fd received nothing: the fd-level garbage
        # went to os.devnull, not to the diagnostics channel.
        self.assertEqual(completed.stderr, b"")


class BoundedCaptureTests(unittest.TestCase):
    """AC6c (design.md section 8): 10 MiB capture bound in YtDlpRuntime."""

    def test_bounded_stream_caps_at_limit_and_keeps_prefix(self):
        limit = ytdlp_worker.MAX_CAPTURE_BYTES
        self.assertEqual(limit, 10 * 1024 * 1024)
        stream = ytdlp_worker._BoundedTextStream(limit_bytes=limit)
        chunk = "x" * (64 * 1024)

        # 200 * 64 KiB = 12.8 MiB > the 10 MiB budget: writes must keep
        # succeeding without raising.
        for _ in range(200):
            stream.write(chunk)
        stream.flush()

        value = stream.getvalue()
        self.assertLessEqual(len(value.encode("utf-8")), limit)
        # The retained prefix matches what was written first.
        self.assertEqual(value[: len(chunk)], chunk)
        self.assertTrue(value)

    def test_bounded_stream_trims_partial_multibyte_sequences(self):
        stream = ytdlp_worker._BoundedTextStream(limit_bytes=10)
        stream.write("abcde")
        stream.write("中中中中中")  # 15 UTF-8 bytes beyond the 5 already kept

        value = stream.getvalue()
        # The budget cut at 10 bytes falls inside a multibyte character; the
        # retained text must stay valid UTF-8 (5 ascii bytes + one 中).
        self.assertEqual(value, "abcde中")
        self.assertEqual(len(value.encode("utf-8")), 8)

    def test_bounded_stream_reports_write_lengths_and_stream_protocol(self):
        stream = ytdlp_worker._BoundedTextStream(limit_bytes=8)
        self.assertEqual(stream.write("1234"), 4)
        self.assertEqual(stream.write("5678"), 4)
        # Saturated: further writes are still accepted and still report the
        # incoming length, but the content is discarded.
        self.assertEqual(stream.write("9ABCDE"), 6)
        self.assertEqual(stream.getvalue(), "12345678")
        self.assertFalse(stream.isatty())
        self.assertEqual(stream.encoding, "utf-8")


class FramingTests(unittest.TestCase):
    def test_partial_reader_and_unknown_fields(self):
        class PartialReader(io.BytesIO):
            def read(self, size=-1):
                if size > 1:
                    size = 1
                return super().read(size)

        frame = encoded_frame("ping", "ping-1", {})
        decoded = ytdlp_worker.read_frame(PartialReader(frame))
        self.assertEqual(decoded["message_type"], "ping")

        invalid = json.dumps(
            {
                "protocol_version": 1,
                "message_type": "ping",
                "request_id": "ping-1",
                "payload": {},
                "unexpected": True,
            }
        ).encode("utf-8")
        with self.assertRaises(ytdlp_worker.ProtocolError):
            ytdlp_worker.read_frame(
                io.BytesIO(struct.pack(">I", len(invalid)) + invalid)
            )

    def test_oversized_frame_is_rejected_before_payload_read(self):
        incoming = struct.pack(">I", ytdlp_worker.MAX_FRAME_BYTES + 1)
        with self.assertRaises(ytdlp_worker.ProtocolError):
            ytdlp_worker.read_frame(io.BytesIO(incoming))

    def test_empty_frame_unknown_message_and_non_object_payload_are_rejected(self):
        invalid_frames = [
            struct.pack(">I", 0),
            encoded_frame("unknown", "request-1", {}),
            encoded_frame("ping", "request-1", []),
        ]

        for incoming in invalid_frames:
            with self.subTest(incoming=incoming):
                with self.assertRaises(ytdlp_worker.ProtocolError):
                    ytdlp_worker.read_frame(io.BytesIO(incoming))


# ---------------------------------------------------------------------------
# R4 Part B (design.md section 4.4, [ASSUMPTION A1]): deterministic seeded
# property tests over worker/ytdlp_worker.py — framing round-trips under
# arbitrary chunk splits, fail-closed frame corruption handling, the
# _BoundedTextStream UTF-8-safe byte budget, and per-request tempdir
# ownership/restoration. Python 3.10+ standard library only; every case is
# reproducible via the seed printed on failure (YTDLP_PROP_SEED override).
# ---------------------------------------------------------------------------

PROP_CASES = 200
DEFAULT_PROP_SEED = 0x20261224

_PROP_MESSAGE_TYPES = sorted(ytdlp_worker.MESSAGE_TYPES)

# Character pools for generated strings: ASCII, JSON-stressing punctuation,
# multi-byte CJK/Cyrillic, and 4-byte emoji. No lone surrogates: every
# generated string must be encodable to UTF-8.
_PROP_STRING_POOLS = (
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
    " !\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~=",
    "中文測試字符日本語한국어Привет",
    "😀🚀🌟🎉🍀🔥",
)

_PROP_CORRUPTION_CATEGORIES = (
    "truncated_prefix",
    "truncated_payload",
    "zero_length",
    "oversized_length",
    "wrong_protocol_version",
    "unknown_message_type",
    "empty_request_id",
    "non_object_payload",
    "extra_top_level_fields",
    "invalid_utf8_payload",
)


def _property_seed():
    raw = os.environ.get("YTDLP_PROP_SEED")
    return int(raw, 0) if raw else DEFAULT_PROP_SEED


def _prop_random_string(rng, min_length, max_length):
    length = rng.randint(min_length, max_length)
    pool = rng.choice(_PROP_STRING_POOLS)
    return "".join(rng.choice(pool) for _ in range(length))


def _prop_random_json_value(rng, depth):
    """Random JSON value with container nesting bounded by `depth` levels."""
    if depth > 0 and rng.random() < 0.35:
        if rng.random() < 0.5:
            return [
                _prop_random_json_value(rng, depth - 1)
                for _ in range(rng.randint(0, 4))
            ]
        return {
            _prop_random_string(rng, 0, 8): _prop_random_json_value(rng, depth - 1)
            for _ in range(rng.randint(1, 4))
        }
    roll = rng.random()
    if roll < 0.2:
        return None
    if roll < 0.4:
        return rng.choice((True, False))
    if roll < 0.7:
        return rng.randint(-(2 ** 31), 2 ** 31)
    return _prop_random_string(rng, 0, 12)


def _prop_random_payload(rng):
    return {
        _prop_random_string(rng, 0, 8): _prop_random_json_value(rng, 2)
        for _ in range(rng.randint(0, 4))
    }


def _prop_longest_utf8_prefix(text, limit_bytes):
    """Independent oracle: the longest prefix of `text` whose UTF-8 encoding
    fits `limit_bytes`. A budget cut inside a multibyte sequence is trimmed
    back to the longest valid UTF-8 boundary."""
    encoded = text.encode("utf-8")
    if len(encoded) <= limit_bytes:
        return text
    keep = encoded[:limit_bytes]
    while keep:
        try:
            return keep.decode("utf-8")
        except UnicodeDecodeError:
            keep = keep[:-1]
    return ""


def _prop_build_corrupted_frame(rng, category):
    """Build one malformed frame byte string for the corruption category."""
    message_type = rng.choice(_PROP_MESSAGE_TYPES)
    request_id = _prop_random_string(rng, 1, 64)
    payload = _prop_random_payload(rng)

    if category == "truncated_prefix":
        encoded = encoded_frame(message_type, request_id, payload)
        return encoded[: rng.randint(1, 3)]
    if category == "truncated_payload":
        length = rng.randint(1, 2048)
        body = bytes(rng.randrange(256) for _ in range(length))
        return struct.pack(">I", length) + body[: rng.randrange(length)]
    if category == "zero_length":
        return struct.pack(">I", 0)
    if category == "oversized_length":
        # Length header only: proves the rejection happens before any
        # payload-sized pre-allocation.
        limit = ytdlp_worker.MAX_FRAME_BYTES
        return struct.pack(">I", limit + rng.randint(1, 4096))
    if category == "wrong_protocol_version":
        # Every candidate compares unequal to PROTOCOL_VERSION (1) under
        # Python equality; True/1.0 would NOT, so they are excluded.
        version = rng.choice((0, 2, 3, -1, 999999999, "1", None, [1], {"v": 1}))
        return encoded_frame(message_type, request_id, payload, version=version)
    if category == "unknown_message_type":
        return encoded_frame(f"bogus-{rng.randrange(10 ** 6)}", request_id, payload)
    if category == "empty_request_id":
        return encoded_frame(message_type, "", payload)
    if category == "non_object_payload":
        return encoded_frame(
            message_type,
            request_id,
            rng.choice(([], "text", 42, None, True, [1, 2])),
        )
    if category == "extra_top_level_fields":
        body = json.dumps(
            {
                "protocol_version": ytdlp_worker.PROTOCOL_VERSION,
                "message_type": message_type,
                "request_id": request_id,
                "payload": payload,
                rng.choice(("unexpected", "extra", "shadow", "z")): rng.choice(
                    (True, 1, "surprise", None)
                ),
            },
            ensure_ascii=False,
            separators=(",", ":"),
        ).encode("utf-8")
        return struct.pack(">I", len(body)) + body
    if category == "invalid_utf8_payload":
        body = bytearray(encoded_frame(message_type, request_id, payload))
        # 0xFF can never appear in valid UTF-8, so splicing it at any offset
        # keeps the payload undecodable no matter where it lands.
        position = rng.randrange(len(body) + 1)
        body[position:position] = b"\xff"
        return struct.pack(">I", len(body)) + bytes(body)
    raise AssertionError(f"unknown corruption category: {category}")


class _PropChunkedReader:
    """Binary reader delivering its payload in random 1..=32-byte chunks,
    exercising read_frame's short-read handling."""

    def __init__(self, payload, rng, max_chunk_bytes=32):
        self._payload = payload
        self._position = 0
        self._rng = rng
        self._max_chunk_bytes = max_chunk_bytes

    def read(self, size=-1):
        if size is None or size < 0:
            size = len(self._payload) - self._position
        size = min(size, self._max_chunk_bytes)
        if size <= 0:
            return b""
        take = self._rng.randint(1, size)
        chunk = self._payload[self._position : self._position + take]
        self._position += len(chunk)
        return chunk


class _PropTempdirRuntime:
    """Runtime double recording tempfile.gettempdir()/cwd per request and
    raising for the request indexes in `fail_at`."""

    version = "fixture-version"

    def __init__(self, fail_at):
        self.fail_at = fail_at
        self.observed_tempdirs = []
        self.observed_cwds = []

    def execute(self, args):
        index = len(self.observed_tempdirs)
        self.observed_tempdirs.append(tempfile.gettempdir())
        self.observed_cwds.append(os.getcwd())
        if index in self.fail_at:
            raise RuntimeError("injected property-test failure")
        return ytdlp_worker.ExecutionResult(
            exit_code=0,
            stdout=f"out-{index}",
            stderr="",
        )


def _prop_run_worker(incoming, runtime):
    output = io.BytesIO()
    diagnostics = io.StringIO()
    worker = ytdlp_worker.Worker(
        io.BytesIO(incoming),
        output,
        diagnostics,
        lambda: runtime,
        generation_id="generation-1",
        worker_id="worker-prop",
    )
    status = worker.run()
    return status, decode_all(output), diagnostics.getvalue()


def _prop_restore_env(originals):
    for key, value in originals.items():
        if value is None:
            os.environ.pop(key, None)
        else:
            os.environ[key] = value


class PropertyTests(unittest.TestCase):
    """R4 Part B (design.md section 4.4): deterministic seeded properties.

    200 generated cases per property; on any failure the message prints
    `seed=... case=...` — rerun with YTDLP_PROP_SEED set to that seed to
    reproduce the exact case.
    """

    def _fail_case(self, seed, case_index, error):
        self.fail(f"seed={seed:#x} case={case_index}: {type(error).__name__}: {error}")

    def test_frame_round_trip_under_arbitrary_chunk_splits(self):
        seed = _property_seed()
        rng = random.Random(seed)
        for case_index in range(PROP_CASES):
            try:
                message_type = rng.choice(_PROP_MESSAGE_TYPES)
                request_id = _prop_random_string(rng, 1, 64)
                payload = _prop_random_payload(rng)

                stream = io.BytesIO()
                ytdlp_worker.write_frame(stream, message_type, request_id, payload)
                reader = _PropChunkedReader(stream.getvalue(), rng)

                decoded = ytdlp_worker.read_frame(reader)
                self.assertEqual(
                    decoded,
                    {
                        "protocol_version": ytdlp_worker.PROTOCOL_VERSION,
                        "message_type": message_type,
                        "request_id": request_id,
                        "payload": payload,
                    },
                )
                # The writer emits exactly one frame: the next read is EOF.
                self.assertIsNone(ytdlp_worker.read_frame(reader))
            except Exception as error:
                self._fail_case(seed, case_index, error)

    def test_corrupted_truncated_and_oversized_frames_fail_closed(self):
        seed = _property_seed()
        rng = random.Random(seed)
        deck = []
        for case_index in range(PROP_CASES):
            try:
                if not deck:
                    deck = list(_PROP_CORRUPTION_CATEGORIES)
                    rng.shuffle(deck)
                category = deck.pop()
                case_bytes = _prop_build_corrupted_frame(rng, category)
                try:
                    ytdlp_worker.read_frame(io.BytesIO(case_bytes))
                except ytdlp_worker.ProtocolError:
                    pass
                except Exception as error:
                    self.fail(
                        f"[{category}] unhandled {type(error).__name__}: {error!r}"
                    )
                else:
                    self.fail(
                        f"[{category}] read_frame silently accepted a malformed frame"
                    )
            except Exception as error:
                self._fail_case(seed, case_index, error)

    def test_bounded_text_stream_utf8_prefix_invariant(self):
        seed = _property_seed()
        rng = random.Random(seed)
        for case_index in range(PROP_CASES):
            try:
                limit_bytes = rng.randint(0, 256)
                chunks = [
                    _prop_random_string(rng, 0, 12) for _ in range(rng.randint(1, 8))
                ]

                stream = ytdlp_worker._BoundedTextStream(limit_bytes=limit_bytes)
                for chunk in chunks:
                    # write() must never raise and must always report the
                    # incoming length, even once the budget is saturated.
                    self.assertEqual(stream.write(chunk), len(chunk))

                value = stream.getvalue()
                self.assertLessEqual(len(value.encode("utf-8")), limit_bytes)
                self.assertEqual(
                    value,
                    _prop_longest_utf8_prefix("".join(chunks), limit_bytes),
                )
            except Exception as error:
                self._fail_case(seed, case_index, error)

    def test_request_tempdir_restore_invariant(self):
        seed = _property_seed()
        rng = random.Random(seed)
        original_cwd = os.getcwd()
        true_original_tempdir = tempfile.tempdir
        original_env = {key: os.environ.get(key) for key in ("TMPDIR", "TMP", "TEMP")}
        base_dir = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, base_dir, True)
        self.addCleanup(os.chdir, original_cwd)
        self.addCleanup(setattr, tempfile, "tempdir", true_original_tempdir)
        self.addCleanup(_prop_restore_env, original_env)

        for case_index in range(PROP_CASES):
            request_dirs = []
            expected_tempdir = tempfile.tempdir
            hidden_key = None
            try:
                request_count = rng.randint(1, 5)
                request_dirs = [
                    tempfile.mkdtemp(dir=base_dir) for _ in range(request_count)
                ]
                # Snapshot the process-wide state the sequence must restore to.
                expected_tempdir = tempfile.tempdir
                if rng.random() < 0.5:
                    hidden_key = rng.choice(("TMPDIR", "TMP", "TEMP"))
                    os.environ.pop(hidden_key, None)
                expected_env = {
                    key: os.environ.get(key) for key in ("TMPDIR", "TMP", "TEMP")
                }

                fail_at = {
                    index for index in range(request_count) if rng.random() < 0.35
                }
                runtime = _PropTempdirRuntime(fail_at)
                incoming = [encoded_frame("ready", "startup", {})]
                for index, request_dir in enumerate(request_dirs):
                    incoming.append(
                        encoded_frame(
                            "run",
                            f"case-{case_index}-request-{index}",
                            {"args": [f"arg-{index}"], "request_temp": request_dir},
                        )
                    )
                incoming.append(encoded_frame("shutdown", "shutdown-1", {}))

                status, frames, diagnostics = _prop_run_worker(
                    b"".join(incoming), runtime
                )

                expected_types = ["hello"]
                expected_types += [
                    "error" if index in fail_at else "result"
                    for index in range(request_count)
                ]
                expected_types.append("result")
                self.assertEqual(status, 0)
                self.assertEqual(diagnostics, "")
                self.assertEqual(
                    [frame["message_type"] for frame in frames], expected_types
                )
                for index, request_dir in enumerate(request_dirs):
                    # During each request, gettempdir() and cwd resolved to
                    # that request's OWN owned directory.
                    self.assertEqual(
                        os.path.abspath(runtime.observed_tempdirs[index]),
                        os.path.abspath(request_dir),
                    )
                    self.assertEqual(
                        os.path.abspath(runtime.observed_cwds[index]),
                        os.path.abspath(request_dir),
                    )
                    if index in fail_at:
                        self.assertEqual(
                            frames[1 + index]["payload"]["code"], "EXECUTION_FAILURE"
                        )
                    else:
                        self.assertEqual(
                            frames[1 + index]["payload"]["stdout"], f"out-{index}"
                        )
                # After the sequence, cwd, tempfile.tempdir and the temp env
                # variables are restored to their pre-sequence values.
                self.assertEqual(os.getcwd(), original_cwd)
                self.assertEqual(tempfile.tempdir, expected_tempdir)
                for key, value in expected_env.items():
                    self.assertEqual(os.environ.get(key), value, f"env {key}")
            except Exception as error:
                self._fail_case(seed, case_index, error)
            finally:
                # Defensive: never leak process-wide state into the next case.
                os.chdir(original_cwd)
                tempfile.tempdir = expected_tempdir
                if hidden_key is not None:
                    value = original_env[hidden_key]
                    if value is None:
                        os.environ.pop(hidden_key, None)
                    else:
                        os.environ[hidden_key] = value
                for request_dir in request_dirs:
                    shutil.rmtree(request_dir, True)


# ---------------------------------------------------------------------------
# Resident worker extraction latency optimizations (12-26 design.md §4, §7):
# deterministic, dependency-free unit tests covering _LruCache and AC1-AC5.
# ---------------------------------------------------------------------------


def _make_fake_yt_dlp_tree():
    """Build a self-contained synthetic yt_dlp module hierarchy matching the
    upstream attributes inspected by worker/ytdlp_worker.py hooks."""
    yt_dlp = types.ModuleType("fake_yt_dlp")
    yt_dlp.version = types.SimpleNamespace(__version__="2026.12.12")

    # Cache
    cache_mod = types.ModuleType("fake_yt_dlp.cache")

    class FakeCache:
        removals = 0

        def __init__(self):
            self.disk_loads = []
            self.disk_stores = []
            self.disk = {}

        def load(self, section, key, dtype="json", default=None, *, min_ver=None):
            self.disk_loads.append((section, key))
            return self.disk.get((section, key), default)

        def store(self, section, key, data, dtype="json"):
            self.disk_stores.append((section, key, data))
            self.disk[(section, key)] = data

        def remove(self):
            type(self).removals += 1
            self.disk.clear()

    cache_mod.Cache = FakeCache
    yt_dlp.cache = cache_mod

    # EJSBaseJCP
    extractor_mod = types.ModuleType("fake_yt_dlp.extractor")
    youtube_mod = types.ModuleType("fake_yt_dlp.extractor.youtube")
    jsc_mod = types.ModuleType("fake_yt_dlp.extractor.youtube.jsc")
    builtin_mod = types.ModuleType("fake_yt_dlp.extractor.youtube.jsc._builtin")
    ejs_mod = types.ModuleType("fake_yt_dlp.extractor.youtube.jsc._builtin.ejs")

    class FakeEJSBaseJCP:
        _CACHE_SECTION = "challenge-solver"
        _ENABLE_PREPROCESSED_PLAYER_CACHE = False
        _SCRIPT_VERSION = "0.9.0"
        _REPOSITORY = "yt-dlp/ejs"

        def __init__(self, cache, solver_fn=None, *, is_dev=False):
            self.ie = types.SimpleNamespace(cache=cache)
            self.is_dev = is_dev
            self.get_player_calls = []
            self.solve_calls = []
            self._solver_fn = solver_fn

        def _get_player(self, video_id, player_url):
            self.get_player_calls.append((video_id, player_url))
            return f"raw-player:{player_url}"

        def _real_bulk_solve(self, requests):
            grouped = {}
            for req in requests:
                grouped.setdefault(req.input.player_url, []).append(req)
            for player_url, group in grouped.items():
                player = None
                if self._ENABLE_PREPROCESSED_PLAYER_CACHE:
                    player = self.ie.cache.load(self._CACHE_SECTION, f"player:{player_url}")
                if player:
                    cached = True
                else:
                    cached = False
                    player = self._get_player(group[0].video_id, player_url)
                self.solve_calls.append((player_url, cached, player))
                if self._solver_fn is not None:
                    out = self._solver_fn(player_url, cached, player, group)
                else:
                    out = {
                        "preprocessed_player": f"pre:{player_url}",
                        "responses": [
                            types.SimpleNamespace(
                                request=req, response=f"ok:{cached}:{player}", error=None
                            )
                            for req in group
                        ],
                    }
                if self._ENABLE_PREPROCESSED_PLAYER_CACHE and out.get("preprocessed_player"):
                    self.ie.cache.store(
                        self._CACHE_SECTION, f"player:{player_url}", out["preprocessed_player"]
                    )
                for resp in out["responses"]:
                    yield resp

    ejs_mod.EJSBaseJCP = FakeEJSBaseJCP
    builtin_mod.ejs = ejs_mod
    jsc_mod._builtin = builtin_mod
    youtube_mod.jsc = jsc_mod

    # YoutubeIE
    video_mod = types.ModuleType("fake_yt_dlp.extractor.youtube._video")

    class FakeYoutubeIE:
        def __init__(self, downloader):
            self._downloader = downloader
            self._player_cache = {}
            self.orig_player_loads = []
            self.orig_player_stores = []
            self.ytcfg_fetches = []

        @staticmethod
        def _player_js_cache_key(player_url):
            return player_url.rsplit("/", 1)[-1]

        def _load_player_data_from_cache(self, name, player_url, *cache_keys, use_disk_cache=False):
            self.orig_player_loads.append((name, player_url, cache_keys, use_disk_cache))
            cache_id = (f"youtube-{name}", self._player_js_cache_key(player_url), *map(str, cache_keys))
            return self._player_cache.get(cache_id)

        def _store_player_data_to_cache(self, data, name, player_url, *cache_keys, use_disk_cache=False):
            self.orig_player_stores.append((name, player_url, cache_keys, use_disk_cache))
            cache_id = (f"youtube-{name}", self._player_js_cache_key(player_url), *map(str, cache_keys))
            if cache_id not in self._player_cache:
                self._player_cache[cache_id] = data

        def _download_ytcfg(self, client, video_id):
            self.ytcfg_fetches.append((client, video_id))
            return {
                "client": client,
                "seq": len(self.ytcfg_fetches),
                "nested": {"visitor": f"v-{len(self.ytcfg_fetches)}"},
            }

    video_mod.YoutubeIE = FakeYoutubeIE
    youtube_mod._video = video_mod
    extractor_mod.youtube = youtube_mod
    yt_dlp.extractor = extractor_mod

    # RequestsRH / adapter pooling
    networking_mod = types.ModuleType("fake_yt_dlp.networking")
    requests_rh_mod = types.ModuleType("fake_yt_dlp.networking._requests")

    class FakeHTTPAdapter:
        def __init__(self, ssl_context=None, source_address=None, max_retries=None):
            self.ssl_context = ssl_context
            self.source_address = source_address
            self.max_retries = max_retries
            self.closed_count = 0

        def close(self):
            self.closed_count += 1

    class FakeSession:
        def __init__(self):
            self.adapters = {}
            self.headers = {}
            self.cookies = None
            self.trust_env = True

        def mount(self, prefix, adapter):
            self.adapters[prefix] = adapter

        def close(self):
            for adapter in self.adapters.values():
                adapter.close()

    class FakeRequestsRH:
        def __init__(
            self,
            *,
            verify=True,
            prefer_system_certs=False,
            legacy_ssl_support=False,
            source_address=None,
            proxies=None,
            verbose=False,
            client_cert=None,
        ):
            self.verify = verify
            self.prefer_system_certs = prefer_system_certs
            self.legacy_ssl_support = legacy_ssl_support
            self.source_address = source_address
            self.proxies = proxies or {}
            self.verbose = verbose
            self._client_cert = client_cert or {}
            self.ssl_context_builds = 0
            self.orig_create_calls = 0

        def _make_sslcontext(self, legacy_ssl_support=None):
            self.ssl_context_builds += 1
            return ("ssl", self.verify, self.prefer_system_certs, legacy_ssl_support)

        def _create_instance(self, cookiejar, legacy_ssl_support=None):
            self.orig_create_calls += 1
            session = FakeSession()
            adapter = FakeHTTPAdapter(
                ssl_context=self._make_sslcontext(legacy_ssl_support=legacy_ssl_support),
                source_address=self.source_address,
                max_retries=False,
            )
            session.mount("https://", adapter)
            session.mount("http://", adapter)
            session.cookies = cookiejar
            session.trust_env = False
            return session

    requests_rh_mod.RequestsRH = FakeRequestsRH
    requests_rh_mod.RequestsHTTPAdapter = FakeHTTPAdapter
    requests_rh_mod.RequestsSession = FakeSession
    requests_rh_mod.requests = types.SimpleNamespace(
        models=types.SimpleNamespace(CaseInsensitiveDict=dict)
    )
    requests_rh_mod.urllib3 = types.SimpleNamespace(
        util=types.SimpleNamespace(retry=types.SimpleNamespace(Retry=lambda flag: ("retry", flag)))
    )
    networking_mod._requests = requests_rh_mod
    yt_dlp.networking = networking_mod

    # JsRuntime
    utils_mod = types.ModuleType("fake_yt_dlp.utils")
    jsruntime_mod = types.ModuleType("fake_yt_dlp.utils._jsruntime")

    class FakeDenoJsRuntime:
        probe_calls = 0
        next_info_factory = None

        def __init__(self, path=None):
            self._path = path

        def _info(self):
            type(self).probe_calls += 1
            if type(self).next_info_factory is not None:
                return type(self).next_info_factory(self)
            return types.SimpleNamespace(name="deno", path=self._path, version="2.9.10")

    jsruntime_mod.DenoJsRuntime = FakeDenoJsRuntime
    utils_mod._jsruntime = jsruntime_mod
    yt_dlp.utils = utils_mod

    # YoutubeDL + parse_options
    class FakeUnsupportedIE:
        pass

    class FakeIEAlpha:
        pass

    class FakeIEBeta:
        pass

    class FakeYoutubeDL:
        orig_add_default_calls = 0
        download_hook = None

        def __init__(self, options):
            self.params = dict(options)
            self.cache = FakeCache()
            self.proxies = dict(options.get("_proxies") or {})
            self.cookiejar = list(options.get("_cookies") or [])
            self._ies = {}
            self._ies_instances = {}
            self.debug_messages = []
            self.add_default_info_extractors()

        def write_debug(self, message):
            self.debug_messages.append(message)

        def add_info_extractor(self, ie):
            key = type(ie).__name__ if not isinstance(ie, type) else ie.__name__
            self._ies[key] = ie
            if not isinstance(ie, type):
                self._ies_instances[key] = ie

        def add_default_info_extractors(self):
            type(self).orig_add_default_calls += 1
            allowed = self.params.get("allowed_extractors", ["default"])
            if allowed == ["default"]:
                self._ies["Alpha"] = FakeIEAlpha
                self._ies["Beta"] = FakeIEBeta
                self.add_info_extractor(FakeUnsupportedIE())
            else:
                self._ies["CustomOnly"] = FakeIEAlpha

        def __enter__(self):
            return self

        def __exit__(self, *exc):
            return False

        def download(self, urls):
            if type(self).download_hook is not None:
                return type(self).download_hook(self, urls)
            return 0

    def parse_options(args):
        opts = {}
        cli_opts = types.SimpleNamespace(rm_cachedir=False)
        urls = []
        for arg in args:
            if arg == "--no-cache-dir":
                opts["cachedir"] = False
            elif arg == "--rm-cache-dir":
                cli_opts.rm_cachedir = True
            else:
                urls.append(arg)
        return types.SimpleNamespace(options=cli_opts, ydl_opts=opts, urls=urls)

    yt_dlp.YoutubeDL = FakeYoutubeDL
    yt_dlp.parse_options = parse_options
    yt_dlp._FakeUnsupportedIE = FakeUnsupportedIE
    return yt_dlp


def _make_runtime(fake_yt_dlp):
    with mock.patch.dict(sys.modules, {"yt_dlp": fake_yt_dlp}):
        return ytdlp_worker.YtDlpRuntime()


class LruCacheTests(unittest.TestCase):
    def test_lru_eviction_order_replace_pop_clear_and_evict_callback(self):
        evicted = []
        cache = ytdlp_worker._LruCache(max_entries=2, on_evict=evicted.append)
        v1, v2, v3, v2b = object(), object(), object(), object()
        cache.put("a", v1)
        cache.put("b", v2)
        # Touch 'a' so 'b' becomes LRU
        self.assertEqual(cache.get("a"), (True, v1))
        cache.put("c", v3)
        self.assertEqual(evicted, [v2])
        self.assertEqual(cache.get("b"), (False, None))

        # Replacing same object does not evict; replacing different object does
        cache.put("c", v3)
        self.assertEqual(evicted, [v2])
        cache.put("c", v2b)
        self.assertEqual(evicted, [v2, v3])

        self.assertTrue(cache.pop("a"))
        self.assertFalse(cache.pop("missing"))
        self.assertEqual(evicted, [v2, v3, v1])

        cache.clear()
        self.assertEqual(evicted, [v2, v3, v1, v2b])

    def test_absolute_and_idle_ttl_with_injectable_clock_and_error_suppression(self):
        now = [100.0]
        evicted = []

        def flaky_evict(val):
            evicted.append(val)
            raise RuntimeError("evict boom")

        abs_cache = ytdlp_worker._LruCache(
            max_entries=4, ttl_seconds=10.0, ttl_mode="absolute",
            on_evict=flaky_evict, clock=lambda: now[0],
        )
        abs_cache.put("k", "v-abs")
        now[0] = 108.0
        self.assertEqual(abs_cache.get("k"), (True, "v-abs"))
        # Absolute TTL does not extend on get
        now[0] = 110.1
        self.assertEqual(abs_cache.get("k"), (False, None))
        self.assertEqual(evicted, ["v-abs"])

        idle_cache = ytdlp_worker._LruCache(
            max_entries=4, ttl_seconds=10.0, ttl_mode="idle",
            on_evict=flaky_evict, clock=lambda: now[0],
        )
        now[0] = 200.0
        idle_cache.put("k", "v-idle")
        now[0] = 208.0
        self.assertEqual(idle_cache.get("k"), (True, "v-idle"))
        # Idle TTL extended to 208 + 10 = 218
        now[0] = 216.0
        self.assertEqual(idle_cache.get("k"), (True, "v-idle"))
        now[0] = 226.1
        self.assertEqual(idle_cache.get("k"), (False, None))
        self.assertEqual(evicted, ["v-abs", "v-idle"])


class PlayerArtifactCacheTests(unittest.TestCase):
    """AC1: preprocessed_player, sts, and sigfuncs caching & self-healing."""

    def test_preprocessed_player_hit_no_disk_write_and_size_cap(self):
        fake = _make_fake_yt_dlp_tree()
        runtime = _make_runtime(fake)
        self.addCleanup(runtime.close)
        disk_cache = fake.cache.Cache()
        req = types.SimpleNamespace(
            video_id="vid1", input=types.SimpleNamespace(player_url="/s/player/abc12345/base.js")
        )
        jcp = fake.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP(disk_cache)

        def run_solve(ydl, urls):
            results = list(jcp._real_bulk_solve([req]))
            sys.stdout.write(results[0].response)
            return 0

        fake.YoutubeDL.download_hook = run_solve
        r1 = runtime.execute(["https://youtu.be/vid1"])
        r2 = runtime.execute(["https://youtu.be/vid2"])

        self.assertEqual(r1.exit_code, 0)
        self.assertEqual(r2.exit_code, 0)
        self.assertEqual(r1.stdout, "ok:False:raw-player:/s/player/abc12345/base.js")
        self.assertEqual(r2.stdout, "ok:True:pre:/s/player/abc12345/base.js")
        self.assertEqual(len(jcp.get_player_calls), 1)
        self.assertEqual(disk_cache.disk_loads, [])
        self.assertEqual(disk_cache.disk_stores, [])
        # Class attribute must remain untouched
        self.assertFalse(fake.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP._ENABLE_PREPROCESSED_PLAYER_CACHE)

        # Large real-world preprocessed player (e.g. 5 MiB astring output for
        # classic TV players) must fit inside the 16 MiB cap and hit on reuse.
        self.assertEqual(ytdlp_worker.MAX_PREPROCESSED_PLAYER_BYTES, 16 * 1024 * 1024)
        large_req = types.SimpleNamespace(
            video_id="vid3a", input=types.SimpleNamespace(player_url="/s/player/e03ac44d/tcl.js")
        )
        large_payload = "y" * (5 * 1024 * 1024)
        large_jcp = fake.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP(
            disk_cache,
            solver_fn=lambda url, cached, player, group: {
                "preprocessed_player": large_payload,
                "responses": [
                    types.SimpleNamespace(request=group[0], response=f"large:{cached}:{len(player)}", error=None)
                ],
            },
        )
        fake.YoutubeDL.download_hook = lambda ydl, urls: (
            sys.stdout.write(list(large_jcp._real_bulk_solve([large_req]))[0].response) and 0
        )
        l1 = runtime.execute(["u1"])
        l2 = runtime.execute(["u2"])
        self.assertEqual(l1.stdout, f"large:False:{len('raw-player:/s/player/e03ac44d/tcl.js')}")
        self.assertEqual(l2.stdout, f"large:True:{len(large_payload)}")
        self.assertEqual(len(large_jcp.get_player_calls), 1)
        self.assertEqual(disk_cache.disk_stores, [])

        # Oversized preprocessed player (> 16 MiB) must not be cached or written to disk
        big_req = types.SimpleNamespace(
            video_id="vid3", input=types.SimpleNamespace(player_url="/s/player/deadbeef/big.js")
        )
        big_jcp = fake.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP(
            disk_cache,
            solver_fn=lambda url, cached, player, group: {
                "preprocessed_player": "x" * (ytdlp_worker.MAX_PREPROCESSED_PLAYER_BYTES + 1),
                "responses": [
                    types.SimpleNamespace(request=group[0], response=f"big:{cached}", error=None)
                ],
            },
        )
        fake.YoutubeDL.download_hook = lambda ydl, urls: (
            sys.stdout.write(list(big_jcp._real_bulk_solve([big_req]))[0].response) and 0
        )
        b1 = runtime.execute(["u1"])
        b2 = runtime.execute(["u2"])
        self.assertEqual(b1.stdout, "big:False")
        self.assertEqual(b2.stdout, "big:False")
        self.assertEqual(len(big_jcp.get_player_calls), 2)
        self.assertEqual(disk_cache.disk_stores, [])

    def test_preprocessed_player_self_heals_on_exception_and_error_response(self):
        fake = _make_fake_yt_dlp_tree()
        runtime = _make_runtime(fake)
        self.addCleanup(runtime.close)
        disk_cache = fake.cache.Cache()
        req = types.SimpleNamespace(
            video_id="vid1", input=types.SimpleNamespace(player_url="/s/player/1111aaaa/base.js")
        )

        # Case 1: exception on cached hit -> evict and single uncached retry succeeds
        def fail_on_cached_exc(url, cached, player, group):
            if cached:
                raise RuntimeError("stale preprocessed player")
            return {
                "preprocessed_player": f"fresh:{len(jcp_exc.get_player_calls)}",
                "responses": [
                    types.SimpleNamespace(request=group[0], response=f"healed:{cached}", error=None)
                ],
            }

        jcp_exc = fake.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP(disk_cache, solver_fn=fail_on_cached_exc)
        fake.YoutubeDL.download_hook = lambda ydl, urls: (
            sys.stdout.write(list(jcp_exc._real_bulk_solve([req]))[0].response) and 0
        )
        r1 = runtime.execute(["u1"])
        r2 = runtime.execute(["u2"])
        self.assertEqual(r1.stdout, "healed:False")
        self.assertEqual(r2.stdout, "healed:False")
        # Request 1: 1 download; Request 2: cached hit threw -> evicted -> 1 retry download
        self.assertEqual(len(jcp_exc.get_player_calls), 2)
        self.assertEqual([c[1] for c in jcp_exc.solve_calls], [False, True, False])

        # Case 2: per-request error response on cached hit -> evict and retry succeeds
        req2 = types.SimpleNamespace(
            video_id="vid2", input=types.SimpleNamespace(player_url="/s/player/2222bbbb/base.js")
        )

        def fail_on_cached_resp(url, cached, player, group):
            if cached:
                return {
                    "responses": [
                        types.SimpleNamespace(request=group[0], response=None, error=RuntimeError("bad n"))
                    ]
                }
            return {
                "preprocessed_player": "fresh-2",
                "responses": [
                    types.SimpleNamespace(request=group[0], response="resp-healed", error=None)
                ],
            }

        jcp_resp = fake.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP(disk_cache, solver_fn=fail_on_cached_resp)
        fake.YoutubeDL.download_hook = lambda ydl, urls: (
            sys.stdout.write(list(jcp_resp._real_bulk_solve([req2]))[0].response) and 0
        )
        runtime.execute(["u1"])
        r2 = runtime.execute(["u2"])
        self.assertEqual(r2.stdout, "resp-healed")
        self.assertEqual(len(jcp_resp.get_player_calls), 2)
        self.assertEqual([c[1] for c in jcp_resp.solve_calls], [False, True, False])

        # is_dev=True bypasses preprocessed cache completely
        dev_jcp = fake.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP(disk_cache, is_dev=True)
        fake.YoutubeDL.download_hook = lambda ydl, urls: (
            sys.stdout.write(list(dev_jcp._real_bulk_solve([req2]))[0].response) and 0
        )
        runtime.execute(["u3"])
        self.assertEqual(len(dev_jcp.get_player_calls), 1)

    def test_cached_error_with_failing_fallback_is_not_retried_twice(self):
        for initial_failure in ("response", "exception"):
            with self.subTest(initial_failure=initial_failure):
                fake = _make_fake_yt_dlp_tree()
                runtime = _make_runtime(fake)
                self.addCleanup(runtime.close)
                request = types.SimpleNamespace(
                    video_id="video", input=types.SimpleNamespace(player_url="player.js")
                )
                jcp = fake.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP(fake.cache.Cache())
                observed = []

                def download(ydl, urls):
                    observed.extend(jcp._real_bulk_solve([request]))
                    return 0

                fake.YoutubeDL.download_hook = download
                self.assertEqual(runtime.execute(["warm"]).exit_code, 0)
                observed.clear()
                jcp.solve_calls.clear()

                def failing_solver(url, cached, player, group):
                    if cached and initial_failure == "response":
                        return {"responses": [
                            types.SimpleNamespace(error=None, response="partial"),
                            types.SimpleNamespace(error=ValueError("stale"), response=None),
                        ]}
                    raise ValueError("cached failure" if cached else "fallback failure")

                jcp._solver_fn = failing_solver
                self.assertEqual(runtime.execute(["fail"]).exit_code, 1)
                self.assertEqual([call[1] for call in jcp.solve_calls], [True, False])
                self.assertEqual(observed, [])
                self.assertIsNone(ytdlp_worker._ACTIVE_EXECUTION)
                self.assertNotIn("_ENABLE_PREPROCESSED_PLAYER_CACHE", jcp.__dict__)

    def test_sts_and_sigfuncs_cache_hit_and_copy_isolation(self):
        fake = _make_fake_yt_dlp_tree()
        runtime = _make_runtime(fake)
        self.addCleanup(runtime.close)
        player_url = "/s/player/e03ac44d/base.js"
        observed = []

        def run_req(ydl, urls):
            ie = fake.extractor.youtube._video.YoutubeIE(ydl)
            sts = ie._load_player_data_from_cache("sts", player_url)
            if sts is None:
                ie._store_player_data_to_cache(20123, "sts", player_url)
                sts = 20123
            sig = ie._load_player_data_from_cache("sigfuncs", player_url, 42, use_disk_cache=True)
            if sig is None:
                ie._store_player_data_to_cache([1, 2, 3], "sigfuncs", player_url, 42, use_disk_cache=True)
                sig = [1, 2, 3]
            else:
                # Mutate returned list to prove cached copy is isolated
                sig.append(999)
            n_val = ie._load_player_data_from_cache("n", player_url, "chal1")
            if n_val is None:
                ie._store_player_data_to_cache("solved", "n", player_url, "chal1")
            observed.append((sts, list(sig), len(ie.orig_player_loads), n_val))
            return 0

        fake.YoutubeDL.download_hook = run_req
        runtime.execute(["u1"])
        runtime.execute(["u2"])
        runtime.execute(["u3"])

        # Req 1 missed all 3; Req 2 & 3 hit sts and sigfuncs (only 'n' called orig load)
        self.assertEqual(observed[0], (20123, [1, 2, 3], 3, None))
        self.assertEqual(observed[1], (20123, [1, 2, 3, 999], 1, None))
        self.assertEqual(observed[2], (20123, [1, 2, 3, 999], 1, None))


class ZeroAuthCacheInvariantTests(unittest.TestCase):
    """Verify auth/cookie-coupled client configs (_download_ytcfg) are never cached."""

    def test_download_ytcfg_is_unpatched_and_never_cached(self):
        fake = _make_fake_yt_dlp_tree()
        orig_download_ytcfg = fake.extractor.youtube._video.YoutubeIE._download_ytcfg
        runtime = _make_runtime(fake)
        self.addCleanup(runtime.close)

        self.assertIs(fake.extractor.youtube._video.YoutubeIE._download_ytcfg, orig_download_ytcfg)
        self.assertFalse(getattr(orig_download_ytcfg, "_ytdlp_worker_patched", False))

        fetches = [0]

        def run_req(ydl, urls):
            ie = fake.extractor.youtube._video.YoutubeIE(ydl)
            ie._download_ytcfg("tv_downgraded", urls[0])
            fetches[0] += len(ie.ytcfg_fetches)
            return 0

        fake.YoutubeDL.download_hook = run_req
        runtime.execute(["v1"])
        runtime.execute(["v2"])
        self.assertEqual(fetches[0], 2)


class HttpAdapterPoolTests(unittest.TestCase):
    """AC3: transport-only adapter pooling, isolation, TTL, eviction, shutdown."""

    def test_adapter_reuse_isolation_bypass_eviction_and_shutdown(self):
        fake = _make_fake_yt_dlp_tree()
        runtime = _make_runtime(fake)
        now = [500.0]
        runtime._cache_state.http_adapters._clock = lambda: now[0]

        rh_kwargs = [{}]
        next_exit = [0]
        observed = []

        def run_req(ydl, urls):
            rh = fake.networking._requests.RequestsRH(**rh_kwargs[0])
            jar = object()
            session = rh._create_instance(cookiejar=jar)
            adapter = session.adapters["https://"]
            session.close()
            observed.append((session, jar, adapter, rh.ssl_context_builds, rh.orig_create_calls))
            return next_exit[0]

        fake.YoutubeDL.download_hook = run_req

        # 1 & 2: matching transport keys reuse adapter with fresh session & cookiejar
        runtime.execute(["u1"])
        runtime.execute(["u2"])
        self.assertIs(observed[0][2], observed[1][2])
        self.assertIsNot(observed[0][0], observed[1][0])
        self.assertIsNot(observed[0][1], observed[1][1])
        self.assertEqual(observed[0][3], 1)
        self.assertEqual(observed[1][3], 0)
        # session.close() must NOT close the pooled adapter
        self.assertEqual(observed[0][2].closed_count, 0)

        # 3: distinct transport keys never share adapters
        shared_adapter = observed[0][2]
        for kwargs in (
            {"verify": False},
            {"prefer_system_certs": True},
            {"legacy_ssl_support": True},
            {"source_address": "0.0.0.0"},
            {"proxies": {"https": "http://proxy:8080"}},
        ):
            rh_kwargs[0] = kwargs
            runtime.execute(["u-key"])
            self.assertIsNot(observed[-1][2], shared_adapter, f"key leaked for {kwargs}")

        # 4: client_cert and verbose bypass pooling and are closed on session.close()
        # (mounted on both https:// and http://, so FakeSession.close() closes twice)
        for bypass_kwargs in (
            {"client_cert": {"client_certificate": "/tmp/cert.pem"}},
            {"verbose": True},
        ):
            rh_kwargs[0] = bypass_kwargs
            runtime.execute(["u-bypass"])
            self.assertEqual(observed[-1][4], 1)
            self.assertEqual(observed[-1][2].closed_count, 2)

        # 5: idle TTL expiry (55s) closes expired adapter and builds fresh one
        rh_kwargs[0] = {}
        now[0] += 56.0
        runtime.execute(["u-ttl"])
        self.assertEqual(shared_adapter.closed_count, 1)
        fresh_adapter = observed[-1][2]
        self.assertIsNot(fresh_adapter, shared_adapter)
        self.assertEqual(fresh_adapter.closed_count, 0)

        # 6: non-zero exit evicts & closes touched adapter
        next_exit[0] = 1
        runtime.execute(["u-fail"])
        self.assertEqual(fresh_adapter.closed_count, 1)
        next_exit[0] = 0

        # 7: LRU capacity (8) evicts & closes oldest adapter
        lru_adapters = []
        for idx in range(9):
            rh_kwargs[0] = {"source_address": f"10.0.0.{idx}"}
            runtime.execute([f"u-lru-{idx}"])
            lru_adapters.append(observed[-1][2])
        self.assertEqual(lru_adapters[0].closed_count, 1)
        self.assertEqual(lru_adapters[-1].closed_count, 0)

        # 8: Worker shutdown invokes runtime.close() and closes all remaining adapters
        incoming = b"".join(
            [
                encoded_frame("ready", "startup", {}),
                encoded_frame("shutdown", "shutdown-1", {}),
            ]
        )
        output = io.BytesIO()
        diagnostics = io.StringIO()
        worker = ytdlp_worker.Worker(
            io.BytesIO(incoming),
            output,
            diagnostics,
            lambda: runtime,
            generation_id="gen-1",
            worker_id="w-1",
        )
        self.assertEqual(worker.run(), 0)
        for adapter in lru_adapters[1:]:
            self.assertEqual(adapter.closed_count, 1)


class InitOptimizationTests(unittest.TestCase):
    """AC4: JsRuntime._info stat+PATH cache & add_default_info_extractors fast path."""

    def test_js_runtime_info_stat_path_invalidation_and_none_not_cached(self):
        fake = _make_fake_yt_dlp_tree()
        runtime = _make_runtime(fake)
        self.addCleanup(runtime.close)
        deno_cls = fake.utils._jsruntime.DenoJsRuntime

        temp_dir = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, temp_dir, True)
        fake_bin = Path(temp_dir) / "deno"
        fake_bin.write_bytes(b"v1")

        return_none = [False]

        def factory(self_rt):
            if return_none[0]:
                return None
            return types.SimpleNamespace(name="deno", path=str(fake_bin), version="2.9.10")

        deno_cls.next_info_factory = factory
        seen = []
        fake.YoutubeDL.download_hook = lambda ydl, urls: (
            seen.append(deno_cls(str(fake_bin))._info()) or 0
        )

        # 1 & 2: identical stat & PATH -> single probe
        runtime.execute(["u1"])
        runtime.execute(["u2"])
        self.assertEqual(deno_cls.probe_calls, 1)
        self.assertIs(seen[0], seen[1])

        # 3: file size change invalidates immediately
        fake_bin.write_bytes(b"v2-longer-binary")
        runtime.execute(["u3"])
        self.assertEqual(deno_cls.probe_calls, 2)

        # 4: PATH change misses
        with mock.patch.dict(os.environ, {"PATH": temp_dir + os.pathsep + os.environ.get("PATH", "")}):
            runtime.execute(["u4"])
            self.assertEqual(deno_cls.probe_calls, 3)

        # 5: None results are never cached
        return_none[0] = True
        fake.YoutubeDL.download_hook = lambda ydl, urls: (
            seen.append(deno_cls("/nonexistent/deno")._info()) or 0
        )
        runtime.execute(["u5"])
        runtime.execute(["u6"])
        self.assertEqual(deno_cls.probe_calls, 5)

    def test_default_extractors_fast_path_order_fresh_unsupported_and_custom_fallback(self):
        fake = _make_fake_yt_dlp_tree()
        runtime = _make_runtime(fake)
        self.addCleanup(runtime.close)
        snapshots = []

        def run_req(ydl, urls):
            snapshots.append((list(ydl._ies.keys()), ydl._ies.get("FakeUnsupportedIE")))
            return 0

        fake.YoutubeDL.download_hook = run_req
        runtime.execute(["u1"])
        runtime.execute(["u2"])

        self.assertEqual(fake.YoutubeDL.orig_add_default_calls, 1)
        self.assertEqual(snapshots[0][0], ["Alpha", "Beta", "FakeUnsupportedIE"])
        self.assertEqual(snapshots[1][0], ["Alpha", "Beta", "FakeUnsupportedIE"])
        # Each YoutubeDL instance receives a fresh UnsupportedURLIE instance
        self.assertIsNotNone(snapshots[0][1])
        self.assertIsNot(snapshots[0][1], snapshots[1][1])

        # Non-default allowed_extractors falls back to upstream
        fake.parse_options = lambda args: types.SimpleNamespace(
            options=types.SimpleNamespace(rm_cachedir=False),
            ydl_opts={"allowed_extractors": ["custom"]},
            urls=list(args),
        )
        runtime.execute(["u3"])
        self.assertEqual(fake.YoutubeDL.orig_add_default_calls, 2)
        self.assertEqual(snapshots[2][0], ["CustomOnly"])


class CacheControlAndIsolationTests(unittest.TestCase):
    """AC5: --no-cache-dir, --rm-cache-dir, multi-runtime isolation, degradation."""

    def test_no_cache_dir_and_rm_cache_dir(self):
        fake = _make_fake_yt_dlp_tree()
        runtime = _make_runtime(fake)
        self.addCleanup(runtime.close)
        disk_cache = fake.cache.Cache()
        req = types.SimpleNamespace(
            video_id="v1", input=types.SimpleNamespace(player_url="/s/player/cafe1234/base.js")
        )
        jcp = fake.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP(disk_cache)
        sts_misses = [0]

        def run_req(ydl, urls):
            ie = fake.extractor.youtube._video.YoutubeIE(ydl)
            if ie._load_player_data_from_cache("sts", "/s/player/cafe1234/base.js") is None:
                sts_misses[0] += 1
                ie._store_player_data_to_cache(20123, "sts", "/s/player/cafe1234/base.js")
            list(jcp._real_bulk_solve([req]))
            return 0

        fake.YoutubeDL.download_hook = run_req

        # --no-cache-dir bypasses writing & reading
        runtime.execute(["--no-cache-dir", "u1"])
        runtime.execute(["--no-cache-dir", "u2"])
        self.assertEqual(sts_misses[0], 2)
        self.assertEqual(len(jcp.get_player_calls), 2)

        # Normal run populates caches; 2nd hits
        runtime.execute(["u3"])
        runtime.execute(["u4"])
        self.assertEqual(sts_misses[0], 3)
        self.assertEqual(len(jcp.get_player_calls), 3)

        # --rm-cache-dir clears caches so that request misses and re-fetches
        runtime.execute(["--rm-cache-dir", "u5"])
        self.assertEqual(sts_misses[0], 4)
        self.assertEqual(len(jcp.get_player_calls), 4)
        self.assertEqual(fake.cache.Cache.removals, 1)

        # Standalone removal must not download or immediately refill caches.
        self.assertEqual(runtime.execute(["--rm-cache-dir"]).exit_code, 0)
        self.assertEqual(fake.cache.Cache.removals, 2)
        self.assertEqual(sts_misses[0], 4)
        runtime.execute(["u6"])
        self.assertEqual(sts_misses[0], 5)
        self.assertEqual(len(jcp.get_player_calls), 5)

    def test_two_runtimes_idempotent_hooks_isolated_state_and_outside_passthrough(self):
        fake = _make_fake_yt_dlp_tree()
        rt1 = _make_runtime(fake)
        hook_after_rt1 = fake.extractor.youtube._video.YoutubeIE._load_player_data_from_cache
        rt2 = _make_runtime(fake)
        hook_after_rt2 = fake.extractor.youtube._video.YoutubeIE._load_player_data_from_cache
        self.addCleanup(rt1.close)
        self.addCleanup(rt2.close)

        # Hooks are installed idempotently (exact same function, no double-wrapping)
        self.assertIs(hook_after_rt1, hook_after_rt2)

        sts_misses = [0]

        def run_req(ydl, urls):
            ie = fake.extractor.youtube._video.YoutubeIE(ydl)
            if ie._load_player_data_from_cache("sts", "/s/player/iso12345/base.js") is None:
                sts_misses[0] += 1
                ie._store_player_data_to_cache(20123, "sts", "/s/player/iso12345/base.js")
            return 0

        fake.YoutubeDL.download_hook = run_req
        rt1.execute(["u1"])
        rt1.execute(["u2"])
        self.assertEqual(sts_misses[0], 1)

        # Separate runtime instance must NOT see rt1's cached sts
        rt2.execute(["u3"])
        self.assertEqual(sts_misses[0], 2)

        # Outside execute(), _ACTIVE_EXECUTION is None and hooks pass through
        self.assertIsNone(ytdlp_worker._ACTIVE_EXECUTION)
        direct_ydl = fake.YoutubeDL({})
        direct_ie = fake.extractor.youtube._video.YoutubeIE(direct_ydl)
        self.assertIsNone(direct_ie._load_player_data_from_cache("sts", "/s/player/iso12345/base.js"))
        self.assertEqual(len(direct_ie.orig_player_loads), 1)

    def test_minimal_stub_yt_dlp_degrades_gracefully(self):
        stub = types.ModuleType("minimal_yt_dlp")
        stub.version = types.SimpleNamespace(__version__="0.0.1")
        stub.parse_options = lambda args: types.SimpleNamespace(
            options=types.SimpleNamespace(rm_cachedir=False), ydl_opts={}, urls=list(args),
        )

        class MinimalYDL:
            def __init__(self, options):
                self.options = options

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

            def download(self, urls):
                sys.stdout.write("minimal-ok")
                return 0

        stub.YoutubeDL = MinimalYDL
        runtime = _make_runtime(stub)
        self.addCleanup(runtime.close)
        res = runtime.execute(["example:test"])
        self.assertEqual(res.exit_code, 0)
        self.assertEqual(res.stdout, "minimal-ok")


if __name__ == "__main__":
    unittest.main()
