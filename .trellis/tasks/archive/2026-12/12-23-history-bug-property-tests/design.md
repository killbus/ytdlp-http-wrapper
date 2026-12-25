# Design: 12-23-history-bug-property-tests

- **Parent Task**: `.trellis/tasks/12-23-invariants-proptest-perf-hardening`
- **Baseline Commit**: `b3e7adc` (`main`, immediately after Child 1 archive)
- **Package**: `wrapper` (root Rust HTTP wrapper + `worker/ytdlp_worker.py`)
- **Prerequisite**: Child 1 (`cb7bc18`, `898a3c1`, `b3e7adc`) merged on `main`

---

## §1 Goal & Architectural Principles

Encode all 7 property-testable historical bug classes from `fb29047..HEAD` plus the invariants codified in Child 1 (`cb7bc18`) into fast, deterministic, shrinking property-based and stateful model test suites (`prd.md` Goal, R1–R7):

1. **Zero production bloat**: `proptest` lives strictly under `[dev-dependencies]` (`prd.md` AC1, `[ASSUMPTION A4]`). Production `[dependencies]`, `#[forbid(unsafe_code)]`, and runtime behavior remain untouched.
2. **Minimal visibility / zero test-only branches**: Private production helpers (`Drain`, `child_temp_path`, `validate_config`, `resolve_plan_file`, `stable_version`, `parse_sums_sha256`, `derive_runtime_id`, `curl_to_memory`, `reject_denied_args`, `update_requested`) remain private and are property-tested via inline `#[cfg(test)] mod property_tests` inside their owning source files (`prd.md` Non-goals). No `#[cfg(test)]` conditional branches are added inside production execution paths.
3. **CI-native execution**: Every Rust property test executes under `cargo test --locked`, and every Python property test executes under `python -m unittest tests.test_ytdlp_worker -v` (exact command invoked by `scripts/ci.py:165`) with zero network access and zero third-party pip packages (`prd.md` AC2, AC5, `[ASSUMPTION A1]`).

---

## §2 Module Boundaries & Single Responsibilities

| File / Module | Primary Responsibility | Traces To |
|---|---|---|
| `Cargo.toml`, `Cargo.lock` | Declare `proptest = "1"` strictly under `[dev-dependencies]` and lock its transitive graph for `--locked` builds. | AC1, AC5, `[ASSUMPTION A4]` |
| `tests/property_query_deserialization.rs` | Property tests proving GET `axum_extra::extract::Query<RunRequest>` matches POST JSON `RunRequest` across arbitrary `args` and `timeout_seconds` (commit `5fed51a`). | R1, AC2 |
| `src/supervisor.rs` (`Drain::limit` + `#[cfg(test)] mod property_tests`) | Parameterize `Drain<R>` capture capacity (initialized to `MAX_OUTPUT_BYTES` in `Drain::new`, zero behavior change) and host R2 bounded-drain properties, R3 `child_temp_path` normalization properties, and R3 supervisor resource-cleanup / admission-closure stateful model tests (commits `dfc14c2`, `2afc892`, `7f9f83b`). | R2, R3, AC2, `[ASSUMPTION A2]` |
| `src/resident_worker.rs` (`#[cfg(test)] mod property_tests`) | Host R3 property tests for `normalize_child_temp_path` (`src/resident_worker.rs:763`) verifying parity with `supervisor::child_temp_path` (idempotence, verbatim stripping, UNC preservation). | R3, AC2, `process-lifecycle.md §8` |
| `tests/property_worker_protocol.rs` | Host R4 Rust `proptest` suites for `worker_protocol::{write_frame, read_frame, Frame}` under arbitrary payloads, chunk splits, and fail-closed frame corruptions (commit `658075b`). | R4, AC2 |
| `tests/property_worker_pool.rs` | Host R4 stateful operation-sequence `proptest` model against real `ResidentWorkerPool` + `tests/fixtures/resident_worker_runtime.py` covering dispatch, business error, crash/EOF, timeout, cancel, replacement, and shutdown (commit `658075b` + Child 1). | R4, AC2, `[ASSUMPTION A3]` |
| `tests/test_ytdlp_worker.py` | Host R4 Python deterministic seeded property tests for `worker/ytdlp_worker.py` (`read_frame` / `write_frame` fragmentation & corruption, `_BoundedTextStream` UTF-8-safe byte bound, per-request `tempfile.tempdir` restoration) under stdlib `unittest`. | R4, AC2, AC5, `[ASSUMPTION A1]` |
| `src/runtime_installer.rs` (`#[cfg(test)] mod property_tests`) | Host R5 (`validate_config`, `resolve_plan_file`, `stable_version`, `persisted_config`, `derive_runtime_id`) and R6 (`parse_sums_sha256`, secret URL redaction in `curl_to_memory`) `proptest` suites (commits `50a342d`, `5f66bb4`, `1d38649`, `643a5f0`). | R5, R6, AC2 |
| `src/executor.rs` (`#[cfg(test)] mod property_tests`) | Host R7 `proptest` suites for `parse_denied_args`, `reject_denied_args`, and `update_requested` covering `optparse` prefixes, `=` forms, `--` sentinel, `--downloader` exemption, and `-U` short clusters (Child 1). | R7, AC2, `index.md` |

---

## §3 Dependency Direction & Cycle Policy

### §3.1 Allowed Dependencies
- Integration property test binaries (`tests/property_query_deserialization.rs`, `tests/property_worker_protocol.rs`, `tests/property_worker_pool.rs`) -> public API of `ytdlp_http_wrapper` + `[dev-dependencies]` (`proptest`, `axum`, `axum_extra`, `serde_json`, `tokio`, `tokio_util`, `tempfile`).
- Inline unit property modules (`#[cfg(test)] mod property_tests` in `src/supervisor.rs`, `src/resident_worker.rs`, `src/runtime_installer.rs`, `src/executor.rs`) -> owning module internals + `proptest` (compiled only under `#[cfg(test)]`).
- `tests/test_ytdlp_worker.py` -> `worker/ytdlp_worker.py` + Python 3.10+ standard library only (`[ASSUMPTION A1]`).

### §3.2 Forbidden Dependencies
- Production `[dependencies]` MUST NOT reference `proptest` or any test crate.
- Production modules MUST NOT gain `pub` exports solely for Child 2 tests; keep `mod supervisor` (`src/lib.rs:10`) and all private functions private.
- `tests/test_ytdlp_worker.py` MUST NOT import third-party pip packages (e.g., `hypothesis`, `pytest`) unconditionally.
- No edits to `scripts/ci.py`, `.github/workflows/*`, `tests/process_lifecycle.rs`, `tests/linux_ytdlp_smoke.rs`, `scripts/runtime-ejs-smoke.py`, `scripts/tests/test_runtime_ejs_smoke.py` (Docker EJS smoke, driven by `scripts/ci.py` script-tests), or `worker/ytdlp_worker.py`.

### §3.3 Cycle Policy
- Pre-existing `routes::AppState` mutual references (`routes <-> executor/backend/online_update/supervisor`) at baseline `b3e7adc` are preserved untouched; Child 2 introduces **zero** new production module edges and **zero** new cycles.

---

## §4 Detailed Property Specifications (R1–R7)

### §4.1 R1 — GET/POST Query Round-Trip (`tests/property_query_deserialization.rs`)
- **Historical bug**: commit `5fed51a` (`axum::extract::Query` failed on repeated `args` keys; switched to `axum_extra::extract::Query`).
- **Target API**: `ytdlp_http_wrapper::models::RunRequest` (`src/models.rs:4`), `axum_extra::extract::Query<RunRequest>` (`src/routes.rs:3,101`), `serde_json::from_str::<RunRequest>`.
- **Strategy**:
  - `args`: `prop::collection::vec(any_arg_string, 1..=12)` where `any_arg_string` spans ASCII punctuation (`=`, `&`, `%`, `+`, `#`, `?`, spaces, quotes, `--`, `/`, `:`), empty strings, and valid Unicode strings. (Note: `Vec<String>` in `axum_extra::extract::Query` requires at least 1 `args=` pair, matching existing contract `tests/query_deserialization_test.rs:33-37`.)
  - `timeout_seconds`: `prop::option::of(any::<u64>())`.
  - Percent-encode each key/value with RFC 3986 unreserved-safe encoding (`[A-Za-z0-9\-_.~]` unescaped, all other UTF-8 bytes as `%XX`) to build `/run?args=...&timeout_seconds=...`.
- **Properties**:
  1. `Query::<RunRequest>::from_request_parts` succeeds and produces exact equality (`get_req.args == post_req.args && get_req.timeout_seconds == post_req.timeout_seconds`) with `serde_json::from_value(json!({"args": args, "timeout_seconds": timeout_seconds}))`.
  2. Queries omitting `args` or supplying arbitrary non-`u64` `timeout_seconds` strings always fail with HTTP `400 BAD_REQUEST`.

### §4.2 R2 — Bounded Pipe Drain (`src/supervisor.rs` `#[cfg(test)] mod property_tests`)
- **Historical bug**: commit `dfc14c2` (pipe buffer deadlock and unbounded OOM on noisy children).
- **Minimal production seam (`[ASSUMPTION A2]`)**:
  - Add `limit: usize` field to private `struct Drain<R>` (`src/supervisor.rs:84-88`).
  - `Drain::new(reader: Option<R>)` sets `limit: MAX_OUTPUT_BYTES` (`10 * 1024 * 1024`).
  - `Drain::finish()` (`src/supervisor.rs:108`) uses `self.limit - self.bytes.len()` instead of `MAX_OUTPUT_BYTES - self.bytes.len()`.
  - Add `#[cfg(test)] fn with_limit(reader: Option<R>, limit: usize) -> Self` (no runtime branches).
- **Test helper**: `ChunkedAsyncReader` implementing `tokio::io::AsyncRead + Unpin` that delivers a byte payload across arbitrary chunk sizes (including 1-byte chunks, multi-chunk splits, and pending-yield ticks) and records total bytes read (`consumed == payload.len()`).
- **Properties**:
  1. Across `limit in 0usize..=4096`, `payload` length `0..=8192`, and arbitrary chunk size schedule `1..=512`:
     - `drain.finish().await` returns `Ok(())` without deadlock.
     - Underlying reader is drained completely to EOF (`consumed == payload.len()`).
     - `drain.bytes == payload[..payload.len().min(limit)]`.
     - `drain.truncated == (payload.len() > limit)`.
     - `drain.reader.is_none()`.
  2. Dedicated real-cap boundary test using `Drain::new` (`MAX_OUTPUT_BYTES = 10 MiB`) with `MAX_OUTPUT_BYTES + 4096` bytes verifying exact `10 MiB` prefix retention, complete EOF drain, and `truncated == true`.

### §4.3 R3 — Path Normalization & Lifecycle Model (`src/supervisor.rs` & `src/resident_worker.rs`)
- **Historical bugs**: commits `2afc892`, `7f9f83b` (Windows `\\?\` PyInstaller temp path failure, orphaned cleanup / permit leaks / admission not closing on cleanup failure).
- **Path normalization properties**:
  - In `src/supervisor.rs` (`child_temp_path`, `:27`) and `src/resident_worker.rs` (`normalize_child_temp_path`, `:763`):
    - Generate arbitrary Windows verbatim drive paths (`\\?\C:\<seg>\...`), verbatim UNC paths (`\\?\UNC\<server>\<share>\...`), standard drive/UNC paths, and POSIX paths.
    - **Cross-platform property**: Idempotence `f(&f(p)) == f(p)` for all inputs.
    - **Windows-cfg property (`#[cfg(windows)]`)**: Output never begins with `\\?\`; `\\?\<drive>:\<rest>` maps to `<drive>:\<rest>`; `\\?\UNC\<server>\<share>\<rest>` maps to `\\<server>\<share>\<rest>`; non-verbatim paths are returned unchanged.
    - **Parity assertion**: `src/resident_worker.rs` verifies identical transformation rules as `src/supervisor.rs` on the same generated path classes.
- **Supervisor lifecycle stateful model (`src/supervisor.rs` `#[cfg(test)] mod property_tests`)**:
  - Generate sequences of `1..=12` operations with `max_concurrent in 1..=4`, each operation choosing one of: `NormalExit`, `SpawnFailure`, `CollectFailure`, `UncertainCleanup`, `TempCleanupFailure`, `AbortDropBeforeFinish` (dropping `Resources` with `finished == false` while holding a live `TempDir` and `OwnedSemaphorePermit`).
  - Drive real `AppState`, `Semaphore`, `TempDir`, and `Resources` (plus an unrelated sibling `TempDir` created before the sequence) against a pure reference model tracking `(admission_open, preserved_temp_paths)`.
  - Assert after every step:
    1. When `admission_open == false`, `state.shutdown.is_cancelled()` and `state.semaphore.is_closed()` remain `true` permanently (monotone fail-closed).
    2. When `admission_open == true`, `state.semaphore.available_permits() == max_concurrent` once the operation settles (no permit leaks).
    3. `NormalExit` and `SpawnFailure` reclaim their owned `TempDir` (`!owned_path.exists()`).
    4. `AbortDropBeforeFinish` and `UncertainCleanup` / `TempCleanupFailure` close admission AND preserve the owned temp directory (`owned_path.exists()`) rather than silently swallowing or deleting uncertain state (`process-lifecycle.md §4`).
    5. The unrelated sibling `TempDir` and its sentinel file remain intact throughout the entire sequence.

### §4.4 R4 — Cross-Language Protocol & Resident Worker Pool State Machine
- **Historical bug**: commit `658075b` + Child 1 (`cb7bc18`).
- **Part A — Rust `worker_protocol` (`tests/property_worker_protocol.rs`)**:
  - Uses ONLY public `ytdlp_http_wrapper::worker_protocol::{Frame, MessageType, ProtocolError, read_frame, write_frame, PROTOCOL_VERSION, MAX_FRAME_BYTES}`.
  - Properties (`ProptestConfig::with_cases(128)`):
    1. **Fragmented round-trip**: Arbitrary `MessageType` (all 9 variants), non-empty `request_id` (1..=64 Unicode chars), arbitrary recursive JSON `Value` (objects/arrays/strings/ints/bools/null, bounded depth <= 3), and arbitrary `chunk_sizes` (`1..=64`) -> `write_frame` into `Vec<u8>` then `read_frame` via `ChunkedAsyncReader` yields exact `Ok(Some(frame))`, and subsequent `read_frame` returns `Ok(None)`.
    2. **Truncated prefix**: Any 1..=3-byte non-empty input returns `Err(ProtocolError::TruncatedPrefix)`.
    3. **Truncated payload**: Valid 4-byte length `L` (`1..=2048`) followed by `0..L` bytes returns `Err(ProtocolError::TruncatedPayload { expected: L, received })`.
    4. **Oversized length header**: Any 4-byte length `L > MAX_FRAME_BYTES` (tested with only the 4-byte prefix + 0 payload bytes, proving pre-allocation rejection without OOM) returns `Err(ProtocolError::FrameTooLarge { length: L, limit: MAX_FRAME_BYTES })`.
    5. **Envelope validation**: Any `protocol_version != PROTOCOL_VERSION` -> `Err(VersionMismatch)`; empty `request_id` -> `Err(EmptyRequestId)`; extra unknown top-level JSON key -> `Err(Json(_))`; `frame.validate_request_id(&other)` when `other != frame.request_id` -> `Err(RequestIdMismatch)`.
- **Part B — Python `worker/ytdlp_worker.py` (`tests/test_ytdlp_worker.py`, `[ASSUMPTION A1]`)**:
  - Add a self-contained `PropertyTests(unittest.TestCase)` class using deterministic `random.Random(seed)` (default `SEED = 0x20261224`, overridable via `YTDLP_PROP_SEED` env var; 200 generated cases per property; assertion failure message always prints `seed=... case=...` for exact reproduction).
  - Properties:
    1. `test_frame_round_trip_under_arbitrary_chunk_splits`: Random `message_type` in `MESSAGE_TYPES`, random non-empty Unicode `request_id`, random nested JSON object `payload`, random 1..32-byte chunking reader -> `write_frame` / `read_frame` exact equality.
    2. `test_corrupted_truncated_and_oversized_frames_fail_closed`: Randomly generated truncated prefixes (1..3 bytes), truncated payloads, length `0`, length `> MAX_FRAME_BYTES`, wrong `protocol_version`, unknown `message_type`, empty `request_id`, non-object `payload`, extra top-level JSON fields, and invalid UTF-8 bytes -> every case raises `ytdlp_worker.ProtocolError` (never silently accepts or raises unhandled `ValueError`/`UnicodeDecodeError`/`MemoryError`).
    3. `test_bounded_text_stream_utf8_prefix_invariant`: Across 200 random `(limit_bytes in 0..=256, chunks of ASCII + multi-byte CJK/emoji strings)` -> `_BoundedTextStream.write()` never raises, returns `len(chunk)`, `out.encode("utf-8")` length `<= limit_bytes`, and equals the exact longest valid UTF-8 prefix of `"".join(chunks)` whose byte length `<= limit_bytes`.
    4. `test_request_tempdir_restore_invariant`: Across random sequences of `run` frames (succeeding and raising runtime exceptions) with distinct request tempdirs, `tempfile.gettempdir()` inside each request matches that request's owned dir and restores to the original process tempdir afterward.
- **Part C — `ResidentWorkerPool` Stateful Model (`tests/property_worker_pool.rs`, `[ASSUMPTION A3]`)**:
  - Uses ONLY public `ResidentWorkerPool`, `ResidentWorkerConfig`, `SlotState`, `PoolHealth` and fixture `tests/fixtures/resident_worker_runtime.py` (with an additive `error:business` arg branch in `run_default` returning a structured `FIXTURE_FAILURE` error frame without retiring so `DispatchBusinessError` interleaves inside the same stateful pool).
  - `ProptestConfig::with_cases(12)`: generates `pool_size in 1usize..=2` and sequences of `1..=6` `PoolOp` variants:
    - `DispatchOk` (fast echo request)
    - `DispatchBusinessError` (`error:business` arg; must return `Err("FIXTURE_FAILURE")`, keep `health.retires` unchanged, and reuse the warm worker without retiring)
    - `DispatchCrashEof` (`crash:eof` arg; must retire slot and reject request without retry)
    - `DispatchTimeout` (`sleep:5` with short `timeout = 150ms` after ensuring a warm `Idle` slot-0 precondition when slot 0 is retired; must return `Err("WORKER_TIMEOUT")` and retire slot)
    - `DispatchCancel` (`sleep:5` cancelled via `CancellationToken` after 50ms once executing in-flight; per the Child 1 CLI-parity contract at `src/resident_worker.rs:351-377` and `src/resident_worker_pool.rs:634-649`, must return `Ok(RunResponse { exit_code: -1, .. })`, record `retired_reason == Some("WORKER_CANCELLED")`, and retire slot)
    - `Shutdown` (shuts down pool)
  - Note on replacement failure coverage: dedicated deterministic `proptest`/model check with a failing-replacement config built from a `ResidentWorkerConfig` whose config-level `worker_path` points at a non-existent worker script (the struct's fields are fully public, so this is pure configuration — no test-only production seam is added) after slot retirement, verifying retired slot stays `SlotState::Retired` with `retired_reason.is_some()` and subsequent shutdown leaves zero live workers.
  - Reference model invariants asserted after **every single step** (and on final teardown):
    1. `health.capacity == pool_size` and `health.slots.len() == pool_size`.
    2. For every slot: `(slot.state == SlotState::Retired) == slot.retired_reason.is_some()`.
    3. `health.retires >= prev.retires` and `health.replacements >= prev.replacements` (monotonic counters).
    4. `DispatchBusinessError` does NOT increment `health.retires`.
    5. `DispatchCrashEof` / `DispatchTimeout` / `DispatchCancel` (when pool not shut down) increments `health.retires` by 1.
    6. After `Shutdown`: every subsequent dispatch returns `Err` with `code == "WORKER_MANAGER_SHUTTING_DOWN"` (the literal produced at baseline `b3e7adc` by `ResidentWorkerPool::ensure_accepting` at `src/resident_worker_pool.rs:669-676` and by the two `acquire_lease` TOCTOU closures at `src/resident_worker_pool.rs:421-425` and `444-450`), and ZERO slots have `SlotState::Idle` or `SlotState::Busy`.

### §4.5 R5 — Runtime Config, Schema-2 Plan, Version Comparison, Persisted Config & Identity (`src/runtime_installer.rs`)
- **Historical bugs**: commits `50a342d`, `5f66bb4`, `1d38649`.
- All 5 properties live in `src/runtime_installer.rs` `#[cfg(test)] mod property_tests`:
  1. **`validate_config`**:
     - Empty/whitespace `yt_dlp_version` -> `Err(ConfigInvalid)`.
     - Any `Some(_)` `python_release_tag` -> `Err(ConfigInvalid)`.
     - `Some(s)` with `s.trim().is_empty()` `python_request` -> `Err(ConfigInvalid)`.
     - `worker_yt_dlp_version == Some(w)` where `w != yt_dlp_version` -> `Err(VersionMismatch)`.
     - Valid non-empty `yt_dlp_version`, `python_release_tag: None`, valid `Option<python_request>`, matching `Option<worker_yt_dlp_version>` -> `Ok(())`.
  2. **`resolve_plan_file`**:
     - Valid schema-2 JSON plans (binary-only or binary+wheel in either order, mixed-case valid 64-hex `sha256`, `https://` or `file://` URL, optional boolean `offline`, optional absolute `wheelhouse`) -> `Ok(plan)` with lowercase `sha256`, `artifacts[0].kind == Binary`, and matching `offline`/`wheelhouse`.
     - Any single schema/field violation (`schema_version != 2`, presence of legacy `"python"` key, mismatched `"yt_dlp"`, non-64-hex `sha256`, `http://` or bare URL, duplicate artifact kind, unknown/PBS artifact name, non-boolean `offline`, relative `wheelhouse`) -> `Err(ConfigInvalid)`; missing binary artifact (`plan.artifact(ArtifactKind::Binary)?` at baseline `src/runtime_installer.rs:633`) -> `Err(ResolveFailure)`.
  3. **`stable_version`**:
     - For arbitrary `year in 2000u32..=2099`, `month in 1u32..=12`, `day in 1u32..=31`, with optional zero-padding (`{:02}` vs `{}`): parses to `Ok((year, month, day))`, and numeric tuple comparison preserves chronological order regardless of zero-padding (fixing string-lexicographic `2026.9.1 > 2026.10.1` bugs).
     - Out-of-range years (`< 2000`), months (`0` or `> 12`), days (`0` or `> 31`), wrong segment counts, or non-digit characters -> `Err(ResolveFailure)`.
  4. **`persisted_config`**:
     - With a real temporary `libs_dir/runtime/manifest.json`:
       - When `plan_path.is_none()` and `online_update_from == config.yt_dlp_version`, `persisted_config` adopts `manifest.plan.yt_dlp_version` (and rewrites `worker_yt_dlp_version` iff it matched `config.yt_dlp_version`).
       - When `plan_path.is_some()` OR `online_update_from != config.yt_dlp_version`, `persisted_config` returns `config.yt_dlp_version` unchanged.
  5. **`derive_runtime_id`**:
     - Deterministic (`derive_runtime_id(&plan, &h) == derive_runtime_id(&plan, &h)`) and prefixed with `format!("yt-dlp-{}-uv-", plan.yt_dlp_version)`.
     - Single-field sensitivity: mutating any one of `yt_dlp_version`, `python_request`, `offline`, `wheelhouse`, `artifacts[0].sha256`, `artifacts[0].name`, `environment`, or `worker_hash` to a distinct value strictly changes the derived runtime ID.

### §4.6 R6 — `SHA2-256SUMS` Parser & Secret URL Redaction (`src/runtime_installer.rs`)
- **Historical bug**: commit `643a5f0` (release checksum verification & avoiding credential/query leakage in curl errors).
- Both properties live in `src/runtime_installer.rs` `#[cfg(test)] mod property_tests`:
  1. **`parse_sums_sha256`**:
     - Generate arbitrary `asset_name`, valid/invalid hex tokens, optional `*` binary prefix, arbitrary whitespace (`" "`, `"  "`, `"\t"`), random distractor lines for other assets, and `match_count in 0usize..=3`:
       - Succeeds with `Ok(digest.to_ascii_lowercase())` **iff** `match_count == 1`, that entry has a valid 64-hex hash, and has no extra trailing columns.
       - `match_count == 0`, `match_count >= 2`, invalid hex length/chars, extra trailing token on matching line, or invalid UTF-8 bytes -> `Err(ResolveFailure)`.
  2. **Secret URL redaction (`curl_to_memory`)**:
     - Generate distinct high-entropy secret tokens (`user`, `pass`, `query_secret`, `frag_secret`, each prefixed e.g. `usr_`/`pwd_`/`qry_`/`frg_` + 12 random alphanumeric chars, disjoint from the safe asset basename `SHA2-256SUMS`), arbitrary curl exit codes (`1..=99`), and oversize responses, via the existing `tests::inject` command-reply hook (`src/runtime_installer.rs:3054`):
       - `curl_to_memory` returns `Err(DownloadFailure)` and `error.message` NEVER contains `user`, `pass`, `query_secret`, or `frag_secret`.
       - Verified for both URLs with a path (`https://{user}:{pass}@fixtures.invalid/dir/SHA2-256SUMS?tok={query_secret}#{frag_secret}`) and URLs without a path (`https://{user}:{pass}@fixtures.invalid?tok={query_secret}#{frag_secret}`).

### §4.7 R7 — `DENIED_ARGS` & `--update` Parser (`src/executor.rs`)
- **Historical bug**: Child 1 (`cb7bc18`, `DENIED_ARGS` CLI drop + `optparse` prefix/cluster bypasses).
- Properties live in `src/executor.rs` `#[cfg(test)] mod property_tests`:
  1. **Denied prefix & `=` closure**: For every denied flag `d` in `default_denied_args()` (and arbitrary generated `--<alpha-dash>` denied policies), every non-empty `optparse` prefix `k = &d[..prefix_len]` (`3..=d.len()`, excluding `"--downloader"` when `"--downloader"` is not itself in `denied`), optional `=val` attachment, and arbitrary surrounding benign args before `--`: `reject_denied_args(&args, &denied)` returns `Err(_)`.
  2. **Sentinel boundary**: Placing any denied flag (or prefix) strictly after `"--"` never triggers `reject_denied_args` (`Ok(())`), provided no denied flag precedes `"--"`.
  3. **Allowed distinct flags**: `"--downloader"` and `"--downloader=<val>"` always pass under `default_denied_args()`; arbitrary `--<non-prefix>` flags not prefixing any denied entry pass.
  4. **Update detection (`update_requested`)**:
     - Any short-option cluster `-<alnum>` containing `'U'` before `"--"` returns `true`.
     - Any prefix of `"--update"` or `"--update-to"` of length `>= 4` (with optional `=<val>`) before `"--"` returns `true`.
     - Any such token appearing only after `"--"`, or non-matching flags (`"--u"`, `"--upx"`, `"-v"`, `"--format"`), returns `false`.
  5. **`parse_denied_args` round-trip & fail-closed**:
     - Arbitrary `Vec<String>` round-trips via `serde_json::to_string` -> `parse_denied_args` == `Ok(vec)`.
     - Non-array JSON values (objects, numbers, bools, null, strings, arrays with non-string elements) and truncated JSON return `Err(_)`.

---

## §5 Assumptions Requiring Owner Review

All design decisions trace to `prd.md` R1–R7 / AC1–AC5 or `.trellis/spec/wrapper/backend/*.md`, except the following explicit assumptions:

- **`[ASSUMPTION A1]`**: Python property tests in `tests/test_ytdlp_worker.py` use a deterministic stdlib-only seeded property runner (200 cases/property, `YTDLP_PROP_SEED` override, zero external pip packages) instead of `hypothesis`, because `.github/workflows/ci.yml` and `scripts/ci.py:165` run bare Python `unittest` without `pip install` and local Windows Python has no `hypothesis`.
- **`[ASSUMPTION A2]`**: Private `Drain<R>` (`src/supervisor.rs:84`) adds a `limit: usize` field initialized to `MAX_OUTPUT_BYTES` in `Drain::new` (zero runtime conditional branches, zero production behavior change) plus a `#[cfg(test)] fn with_limit` constructor so R2 `proptest` executes 256 cases in milliseconds alongside one full `10 MiB` boundary test.
- **`[ASSUMPTION A3]`**: `tests/property_worker_pool.rs` bounds real-subprocess `proptest` to `12` cases × `1..=6` ops (`pool_size in 1..=2`) to keep Windows CI runtime under ~15 seconds while exercising real worker processes and shrinking.
- **`[ASSUMPTION A4]`**: `proptest = "1"` is added strictly under `[dev-dependencies]` in `Cargo.toml` and `Cargo.lock` is updated once so `--locked` gates pass cleanly.
- **`[ASSUMPTION A5]`**: AC3 mutation verification is performed manually by the Implementer in Stage 5 (temporarily mutating each of the 7 bug classes, verifying the corresponding property test fails, restoring clean code, and logging the evidence table in `review/implement-progress.md`).

---

## §6 Error Handling, Determinism & CI Performance Budget

- **No flaky timing**: Pure-logic properties (R1, R2, R3, R4a, R4b, R5, R6, R7) use zero wall-clock sleeps. Only R4c (`tests/property_worker_pool.rs`) uses real worker subprocesses with generous margins (`sleep:5` vs `150ms` timeout, `50ms` cancel delay).
- **Clippy & lint compliance**: `Cargo.toml:29-35` forbids `unsafe_code`, denies `enum_glob_use`, and warns on `unwrap_used` / `expect_used` (upgraded to errors under `cargo clippy --locked --all-targets -- -D warnings`). Integration test files follow existing repo convention (`#![allow(clippy::unwrap_used, clippy::expect_used)]` at file top where appropriate), and `#[cfg(test)]` modules inside `src/*.rs` use `#[allow(clippy::unwrap_used, clippy::expect_used)]` or `prop_assert!` / `?` without touching production lints.
- **No proptest regression files committed**: Do not create `proptest-regressions/` files in the repo; configure `ProptestConfig { failure_persistence: None, .. }` on every `proptest!` block so CI and local runs never pollute the working tree with untracked regression files!
- **Runtime budget**: Pure Rust property tests < 5s total; R4c pool stateful model < 15s; Python property tests < 3s.

---

## §7 Files & Line-Ending Discipline (Windows)

- All edited/created Rust, Python, TOML, and Markdown files MUST preserve LF (`\n`) line endings.
- All review JSON artifacts MUST be written UTF-8 without BOM.

---

## §8 Acceptance Criteria Traceability Matrix

| AC / Req | Landing Point in `design.md` | Concrete Verification Artifact | Gate Command |
|---|---|---|---|
| **AC1** (`proptest` dev-only) | `§2`, `§3.2`, `[ASSUMPTION A4]` | `Cargo.toml` `[dev-dependencies]` only (`[dependencies]` diff empty) | `git diff b3e7adc Cargo.toml` + `cargo build --locked --release` |
| **AC2 / R1** | `§4.1` | `tests/property_query_deserialization.rs` | `cargo test --locked --test property_query_deserialization` |
| **AC2 / R2** | `§4.2`, `[ASSUMPTION A2]` | `src/supervisor.rs` `property_tests` | `cargo test --locked --lib supervisor::property_tests` |
| **AC2 / R3** | `§4.3` | `src/supervisor.rs` + `src/resident_worker.rs` `property_tests` | `cargo test --locked --lib supervisor::property_tests` & `resident_worker::property_tests` |
| **AC2 / R4** | `§4.4`, `[ASSUMPTION A1, A3]` | `tests/property_worker_protocol.rs`, `tests/property_worker_pool.rs`, `tests/test_ytdlp_worker.py` (`PropertyTests`) | `cargo test --locked --test property_worker_protocol --test property_worker_pool` & `python -m unittest tests.test_ytdlp_worker -v` |
| **AC2 / R5** | `§4.5` | `src/runtime_installer.rs` `property_tests` | `cargo test --locked --lib runtime_installer::property_tests` |
| **AC2 / R6** | `§4.6` | `src/runtime_installer.rs` `property_tests` | `cargo test --locked --lib runtime_installer::property_tests` |
| **AC2 / R7** | `§4.7` | `src/executor.rs` `property_tests` | `cargo test --locked --lib executor::property_tests` |
| **AC3** (Mutation catch) | `[ASSUMPTION A5]` | 7-row mutation verification table in `review/implement-progress.md` (mutated -> caught -> reverted) | Re-verify clean working tree passes all 4 gates |
| **AC4** (Existing smoke/integration untouched AND green) | `§3.2` no-edit list (which names `tests/process_lifecycle.rs`, `tests/linux_ytdlp_smoke.rs`, `scripts/runtime-ejs-smoke.py`, `scripts/tests/test_runtime_ejs_smoke.py`) and `§9` | `git diff --name-only b3e7adc` excludes all four files; after the new proptest suites are added alongside them, `tests/process_lifecycle.rs` and `tests/linux_ytdlp_smoke.rs` remain green under `cargo test --locked`, and the Docker EJS smoke (`scripts/runtime-ejs-smoke.py` + `scripts/tests/test_runtime_ejs_smoke.py`) remains green under the `scripts/ci.py` script-tests invocation | `cargo test --locked` + `scripts/ci.py` script-tests |
| **AC5** (Full CI gates) | `§1`, `§6` | All 4 gates green on Windows | `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`, `python -m unittest tests.test_ytdlp_worker -v` |

---

## §9 Non-Goals

- Do NOT write synthetic property tests for CI YAML, Dockerfile, or release packaging commits (`a103041`, `2372c8e`, `c65124d`, `37df0e3`) (`prd.md` Non-goals).
- Do NOT replace or relax existing OS-kernel / PyInstaller / resident integration tests (`tests/process_lifecycle.rs`, `tests/linux_ytdlp_smoke.rs`, `tests/resident_*.rs`, `tests/runtime_install.rs`, `tests/run_contract.rs`).
- Do NOT perform cross-module refactoring or code deduplication (belongs to Child 3 `12-23-dedup-and-hotpath-perf`).
- Do NOT modify `worker/ytdlp_worker.py`, `scripts/ci.py`, `.github/workflows/*`, or any public production signature.
- Do NOT persist `proptest-regressions/` files into the repository.
