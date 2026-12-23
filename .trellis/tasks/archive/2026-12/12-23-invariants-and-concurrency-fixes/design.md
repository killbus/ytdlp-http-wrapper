# Design: Fix verified invariant counterexamples and concurrency bugs

Baseline commit: `b3901b6`
Task: `.trellis/tasks/12-23-invariants-and-concurrency-fixes`
Parent: `.trellis/tasks/12-23-invariants-proptest-perf-hardening`

---

## §1 Scope & Architectural Summary

This design closes 8 verified implicit-invariant counterexamples in baseline
`b3901b6` (requirements R1–R8 in `prd.md`) while keeping every existing product
feature (CLI default backend, opt-in resident worker pool, native `/run --update`
online updates, schema-2 offline plans) and public HTTP/CLI contract intact.

No broad refactoring or module collapse is performed in this task (dedup and
performance refactors belong to Child 3; full historical property-test suite
belongs to Child 2). Every change is tightly scoped to the violated invariant
and its regression/concurrency verification.

---

## §2 Module Boundaries & Single Responsibilities (D1)

Every touched module retains exactly one primary responsibility:

| Module | Single Primary Responsibility | Changes in This Task |
|---|---|---|
| `src/main.rs` | CLI/env parsing, boot-time config validation, runtime bootstrap, server lifecycle | Parse & validate `cli.denied_args` at boot (fail-fast on invalid JSON), pass to `AppState::with_denied_args` (R1). |
| `src/routes.rs` | HTTP router construction and `AppState` shared runtime container | Hold validated `denied_args: Arc<Vec<String>>` in `AppState`, preserve `AppState::new` compatibility, add `AppState::with_denied_args`, propagate `denied_args` into `with_updates` execution state (R1). |
| `src/executor.rs` | Request admission, argument policy enforcement, update routing, backend dispatch | Enforce `state.denied_args` (replacing global `OnceLock` env lookup); add default aliases (`--config-location`, `--ppa`, `--netrc-cmd`), `optparse` prefix-abbreviation matching with exact-flag exemption (`--downloader`), and short-cluster `-U` / `--update` prefix detection (R1, R2); close admission on resident `TEMP_CLEANUP_FAILURE` if surfaced (R5). |
| `src/backend.rs` | Backend selection (`Cli` vs `Resident`) and resident request supervision bridge | Pass a `CancellationToken` into `ResidentWorkerPool::dispatch_with_cancellation` on `reply.closed()` / `state.shutdown.cancelled()` instead of dropping the dispatch future; close admission (`state.begin_shutdown()`) on `TEMP_CLEANUP_FAILURE` (R5). |
| `src/resident_worker_pool.rs` | Bounded slot leasing, backpressure queueing, slot health/retirement, pool lifecycle | Fix `Notify::notified()` registration (`pin!` + `enable()`) in `acquire_lease` and `shutdown`; add `wake.notify_waiters()` in `SlotLease::drop`; fix `shutdown`/`acquire_lease` TOCTOU; clean up slots `0..k` on partial `start()` failure; add `dispatch_with_cancellation` (R3, R4, R5, R8). |
| `src/resident_worker.rs` | Single resident worker process supervision, protocol framing exchange, per-request `RequestTemp` | Normalize Windows verbatim `\\?\` / `\\?\UNC\` paths on `request_temp` before sending `run` frame; ensure `execute_with_cancellation` preserves `TEMP_CLEANUP_FAILURE` and retires worker cleanly (R5). |
| `src/online_update.rs` | Service-level online update coordination (exclusive lease, installer supervision, rollback) | Propagate `root.denied_args` in `execution_state` (R1); bound `backend.start().await` with `timeout(remaining, ...)` and stop/rollback on timeout (R7). |
| `src/runtime_installer.rs` | Immutable runtime resolution, staging, verification, publication, and online-update commit/recovery | Generate collision-free unique retired directory names in `finish_online_update` instead of static `update-retired-{pid}` (R7). |
| `worker/ytdlp_worker.py` | Isolated resident Python worker loop and `yt-dlp` execution adapter | Reset/restore `tempfile.tempdir` per request and make `_restore()` idempotent; isolate protocol/diagnostic OS fds from fd 1/2 in `main()`; cap captured stdout/stderr bytes in `YtDlpRuntime.execute` (R6). |

---

## §3 Dependency Direction & Forbidden Reverse Dependencies (D2)

Module dependency graph (edges unchanged from baseline `b3901b6`):

```text
main
 ├──> routes
 ├──> backend
 ├──> online_update
 └──> runtime_installer

routes ──> executor, backend, online_update, models
executor ──> routes (AppState), models, supervisor, backend, online_update
online_update ──> routes (AppState), backend, runtime_installer, supervisor, models
backend ──> routes (AppState), resident_worker_manager, resident_worker_pool, resident_worker, supervisor, models
resident_worker_manager ──> resident_worker_pool, resident_worker, models
resident_worker_pool ──> resident_worker, models
resident_worker ──> worker_protocol, models
supervisor ──> routes (AppState), models
runtime_installer ──> (leaf; std + serde + sha2 only)
worker_protocol ──> (leaf; std + tokio + serde only)
```

**Cycle policy — pre-existing `routes::AppState` mutual references**: the graph
above is not a strict DAG. `routes::AppState` is the shared runtime container
passed into `executor`, `backend`, `online_update`, and `supervisor`, while
`routes` itself depends on those same modules to construct the router; baseline
`b3901b6` therefore contains the following pre-existing mutual references:

- `routes ──> executor` + `executor ──> routes (AppState)`
  (`src/routes.rs:12`, `src/executor.rs:11`)
- `routes ──> backend` + `backend ──> routes (AppState)`
  (`src/routes.rs:19`, `src/backend.rs:17`)
- `routes ──> online_update` + `online_update ──> routes (AppState)`
  (`src/routes.rs:20`, `src/online_update.rs:10`)
- `executor` / `backend` / `online_update ──> supervisor` +
  `supervisor ──> routes (AppState)` (`src/supervisor.rs:17`), which closes
  longer cycles through the three modules above

These cycles are intentionally retained by this task and are the only permitted
dependency cycles in `src/`; every baseline cycle passes through
`routes::AppState`. Breaking them would require extracting `AppState` into its
own leaf module, which is out of scope for this task (§1, §9) and deferred to
Child 3.

Forbidden reverse dependencies:
- `runtime_installer` MUST NOT depend on `routes`, `executor`, `backend`, `supervisor`, `online_update`, or `resident_worker*`.
- `worker_protocol` MUST NOT depend on `resident_worker*`, `backend`, or `routes`.
- `resident_worker` and `resident_worker_pool` MUST NOT depend on `routes::AppState`, `executor`, or `online_update`.
- `worker/ytdlp_worker.py` MUST NOT depend on Rust internals or mutate `runtime/` / `libs/`.
- No NEW dependency cycles may be introduced anywhere in `src/`: the
  pre-existing `routes::AppState` mutual references enumerated above are the
  only permitted cycles, and no change in this task may add a dependency edge
  that creates a cycle absent from baseline `b3901b6`.

Note on `child_temp_path`: to respect `D2` without introducing a reverse
dependency from `resident_worker` to `supervisor` (which imports `routes::AppState`),
`resident_worker` keeps its own small `normalize_child_temp_path` helper in
Child 1; extracting a shared leaf utility is explicitly deferred to Child 3 (`D8`).
`[ASSUMPTION A1]`

---

## §4 Detailed Design by Invariant Area

### §4.1 `DENIED_ARGS` Wiring & Boot Validation (traces to prd R1, `.trellis/spec/wrapper/backend/index.md`)

1. Expose `pub fn default_denied_args() -> Vec<String>` and
   `pub fn parse_denied_args(raw: &str) -> Result<Vec<String>, String>` in
   `src/executor.rs`.
   - `parse_denied_args` parses a JSON array of strings (`serde_json::from_str::<Vec<String>>`)
     and rejects malformed JSON with an actionable error message (no silent fallback).
2. In `src/routes.rs`:
   - Add `pub denied_args: Arc<Vec<String>>` to `AppState`.
   - `AppState::new(binary_path, max_concurrent, temp_dir)` keeps its exact
     baseline signature (preserving `tests/run_contract.rs` and all existing
     integration tests) and initializes `denied_args` via
     `Arc::new(executor::denied_args_from_env_or_default())` so existing tests
     and direct `AppState::new` callers continue to observe default (or env)
     policy without signature breakage. `[ASSUMPTION A2]`
   - Add `pub fn with_denied_args(mut self, denied_args: Vec<String>) -> Self`
     on `AppState`.
   - Copy `denied_args: self.denied_args.clone()` inside `AppState::with_updates`
     and `online_update::execution_state` (`src/online_update.rs:301`).
3. In `src/main.rs`:
   - Before runtime installation or bind, validate `cli.denied_args`:
     - If `Some(ref raw)` (populated by clap from `--denied-args` with precedence
       over `DENIED_ARGS` env): call `executor::parse_denied_args(raw)?` so
       invalid JSON fails fast at boot with exit != 0.
     - If `None`: use `executor::default_denied_args()`.
   - Pass the validated `Vec<String>` into `AppState::new(...).with_denied_args(denied_args)`.
4. In `src/executor.rs`:
   - Remove the process-global `static DENIED: OnceLock<Vec<String>>`.
   - `reject_denied_args(args: &[String], denied: &[String]) -> Result<(), String>`
     reads directly from `state.denied_args`.

### §4.2 `DENIED_ARGS` & `--update` `optparse` Bypass Closure (traces to prd R2, `SPECS.md §3.1`)

1. **Default blocklist expansion**: `default_denied_args()` contains:
   `--exec`, `--exec-before-download`, `--alias`, `--config-locations`,
   `--config-location`, `--load-info-json`, `--plugin-dirs`,
   `--ffmpeg-location`, `--downloader-args`, `--postprocessor-args`, `--ppa`,
   `--netrc-cmd`.
2. **Option-matching rule** (`reject_denied_args`):
   - Iterate `args.iter().take_while(|arg| arg.as_str() != "--")` so positional
     arguments after the `--` end-of-options sentinel (which Python `optparse`
     never parses as flags) are not falsely rejected. `[ASSUMPTION A3]`
   - Extract `key = arg.split('=').next().unwrap_or(arg)`.
   - Match if:
     - Exact match: `denied.iter().any(|d| d == key)` (covers both short and long
       denied entries), OR
     - Long-option prefix abbreviation: `key.starts_with("--") && key.len() > 2`
       AND `!is_distinct_allowed_long_flag(key)` AND
       `denied.iter().any(|d| d.starts_with("--") && d.starts_with(key))`.
   - `is_distinct_allowed_long_flag(key)` returns `true` only for exact known
     distinct safe `yt-dlp` flags that are strict prefixes of a default denied
     flag: specifically `"--downloader"` (distinct option from
     `--downloader-args`), unless `"--downloader"` itself is explicitly present
     in `denied` (handled by exact match first). `[ASSUMPTION A4]`
   - Rejection error message continues to include `key` and return HTTP `422`
     with code `"ARG_REJECTED"` (preserving `tests/run_contract.rs:77-80`).
3. **`update_requested` closure** (`src/executor.rs:80-91`):
   - Scan `payload.args.iter().take_while(|arg| arg.as_str() != "--")`.
   - An argument requests an update if any of:
     - `key == "-U"` or `arg` is a short-option cluster (`arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('U')`, e.g. `-Uv`, `-vU`);
     - `key.starts_with("--") && key.len() >= 4` (i.e. `--up` or longer) and
       (`"--update".starts_with(key)` || `"--update-to".starts_with(key)`).
       (`--u` / `--up` — check: `--username` starts with `--us`, `--use-extractors`
       starts with `--us`, `--update` starts with `--up`; no safe `yt-dlp` flag
       starts with `--up`! Using `key.len() >= 4` avoids matching `--u` against
       `--username` while blocking `--up`, `--upd`, `--upda`, `--updat`,
       `--update`, `--update-`, `--update-t`, `--update-to`.) `[ASSUMPTION A5]`
   - When `update_requested` is true, require `payload.args.len() == 1 && matches!(payload.args[0].as_str(), "--update" | "-U")`, else return `422 UPDATE_ARGUMENTS` (preserving `tests/run_contract.rs:111-146`).

### §4.3 `ResidentWorkerPool` Lost-Wakeup & Shutdown TOCTOU Closure (traces to prd R3, R4, R8)

1. **Armed-before-scan notification invariant**:
   - In `acquire_lease` (`src/resident_worker_pool.rs:357`):
     ```rust
     loop {
         let notified = core.wake.notified();
         tokio::pin!(notified);
         notified.as_mut().enable();
         self.ensure_accepting()?;
         // scan slots ...
         // after CAS(false -> true) on slot.busy:
         // if shutting_down is now true, release slot + notify_waiters + return WORKER_MANAGER_SHUTTING_DOWN
         ...
     }
     ```
   - In `shutdown` (`src/resident_worker_pool.rs:557`):
     - First: `self.core.shutting_down.store(true, Ordering::SeqCst);`
     - Immediately call `self.core.wake.notify_waiters();` so every task blocked
       in `acquire_lease` wakes immediately and observes `shutting_down == true`.
     - For each slot, drain `busy` using the same armed-before-check pattern:
       ```rust
       loop {
           let notified = self.core.wake.notified();
           tokio::pin!(notified);
           notified.as_mut().enable();
           if !slot.busy.load(Ordering::SeqCst) {
               break;
           }
           notified.await;
       }
       ```
2. **Release wakeup on EVERY exit path**:
   - In `SlotLease::release_inner` (called by both `lease.release()` and
     `SlotLease::drop`):
     - `active_leases.fetch_sub(1, Ordering::AcqRel);`
     - `slot.busy.store(false, Ordering::SeqCst);`
     - `self.core.wake.notify_waiters();`
   - Moving `notify_waiters()` into `release_inner()` guarantees that normal
     completion, error exit, cancellation, AND panic drop all wake waiters
     atomically after `busy` becomes `false`.
3. **TOCTOU proof sketch (mutual exclusion between `dispatch` lease and `shutdown` drain)**:
   - `acquire_lease` executes: (A1) `slot.busy.CAS(false -> true, SeqCst)`, then
     (A2) `shutting_down.load(SeqCst)`. If (A2) reads `true`, it immediately
     calls `release_inner()` (setting `busy = false` + `notify_waiters()`) and
     returns `Err(WORKER_MANAGER_SHUTTING_DOWN)` without ever touching
     `slot.worker` or spawning a replacement.
   - `shutdown` executes: (S1) `shutting_down.store(true, SeqCst)`, then
     (S2) `slot.busy.load(SeqCst)` until `false`, then (S3) `slot.worker.lock().take()`
     and `worker.shutdown()`.
   - Under `SeqCst` total order: either (A1) precedes (S2) (so `shutdown` sees
     `busy == true` and waits until the lease finishes and releases before (S3)),
     or (S1) precedes (A2) (so `acquire_lease` sees `shutting_down == true`,
     releases `busy`, and never spawns or uses a worker). Therefore no worker can
     be spawned or left live after `shutdown()` returns.
4. **Partial `start()` cleanup**:
   - In `ResidentWorkerPool::start()` (`src/resident_worker_pool.rs:263`):
     Track indices started during this `start()` call (`started_slots: Vec<usize>`).
     If slot `k` fails to start, iterate `started_slots`, take each worker out,
     set `has_worker = false`, and await `worker.shutdown().await` (logging any
     secondary shutdown warning) before returning `Err(WORKER_SPAWN_FAILURE)`.

### §4.4 Resident Cancellation Containment & Temp Parity (traces to prd R5, `.trellis/spec/wrapper/backend/process-lifecycle.md`)

1. **Pool cancellation-aware dispatch**:
   - Add `pub async fn dispatch_with_cancellation(&self, request_id: &str, args: Vec<String>, deadline: Instant, cancel: CancellationToken) -> Result<RunResponse, ResidentWorkerError>`
     on `ResidentWorkerPool`.
   - Keep `dispatch(request_id, args, deadline)` calling
     `dispatch_with_cancellation(..., CancellationToken::new())` (zero breakage to
     existing tests/callers).
   - Inside `acquire_lease_with_cancellation`: race `notified` against
     `cancel.cancelled()`; if `cancel` fires while queued, return
     `Err(ResidentWorkerError::manager_error("WORKER_CANCELLED", ...))`.
   - Inside `run_leased`:
     - During lazy replacement `ResidentWorker::start`, race against
       `cancel.cancelled()`; if cancelled mid-start, drop/retire without leaking
       the lease.
     - During execution, pass `cancel` into `worker.execute_with_cancellation(request_id, args, remaining, cancel)` (or `execute_with_deadline` for unbounded).
   - `ResidentWorker::retire_cancelled` (`src/resident_worker.rs:358`) already
     marks `self.healthy = false`, runs bounded `cancel_active_request`, runs
     `terminate_preserving` (SIGTERM -> grace -> SIGKILL -> reap process group /
     JobObject), and returns `Ok(RunResponse { exit_code: -1, .. })` when
     reaping succeeds or `Err(WORKER_TERMINATION_FAILURE)` when containment
     fails — and `execute_with_deadline` runs `temp.settle()` ONLY AFTER
     `run_request` (including process reap!) completes.
   - In `pool::settle`: when `worker.is_healthy()` is `false` after a cancelled
     request (`Ok(response)` with `exit_code == -1`), record retirement reason
     `"WORKER_CANCELLED"` (or `"WORKER_PROTOCOL_FAILURE"` if `SlotLease::drop`
     fired from an external future drop) and increment `retires`.
2. **Backend bridge (`src/backend.rs:290-321`)**:
   - In `dispatch_with_cancellation`: create a per-request `cancel = CancellationToken::new()`,
     spawn or drive a watcher via `tokio::select!`? Even simpler and zero-spawn:
     use `tokio::select!` with a cancellation forwarder loop OR poll `dispatch`
     concurrently with triggering `cancel.cancel()` when `reply.closed()` or
     `state.shutdown.cancelled()` fires, **then continue awaiting `dispatch` to
     completion** so `terminate_preserving` + `RequestTemp::settle()` + `pool::settle()`
     ALWAYS finish before `permit` is dropped and `reside` returns!
   - Specifically:
     ```rust
     let cancel = CancellationToken::new();
     let dispatch = pool.dispatch_with_cancellation(request_id, args, deadline, cancel.clone());
     tokio::pin!(dispatch);
     let result = tokio::select! {
         biased;
         result = &mut dispatch => result,
         _ = reply.closed() => {
             cancel.cancel();
             dispatch.await
         }
         _ = state.shutdown.cancelled() => {
             cancel.cancel();
             dispatch.await
         }
     };
     ```
     - If `result` is `Err(e)` with `e.code() == "WORKER_CANCELLED"` (cancelled
       while queued before execution), map to `Ok(RunResponse { exit_code: -1, stdout: "", stderr: "" })`
       matching existing cancelled contract.
     - If `result` is `Err(e)` with `e.code() == "TEMP_CLEANUP_FAILURE"` or
       `"WORKER_TERMINATION_FAILURE"`, call `state.begin_shutdown()` (closing
       admission, matching `.trellis/spec/wrapper/backend/process-lifecycle.md`
       Section 4!) before returning the `Failure`.
3. **Windows `\\?\` normalization in `ResidentWorker`**:
   - In `src/resident_worker.rs`, add `normalize_child_temp_path(path: &Path) -> PathBuf`
     (stripping `\\?\UNC\` -> `\\` and `\\?\` -> `` on Windows, identity on
     Unix) and pass the normalized path string in the `"request_temp"` JSON field
     of `execute_inner`.

### §4.5 Resident Python Worker Isolation & Output Bound (traces to prd R6)

1. **`tempfile.tempdir` reset & idempotent `_restore()` (`worker/ytdlp_worker.py:273-320`)**:
   - Import `tempfile`.
   - When `request_temp is not None`:
     - Save `previous_cwd = os.getcwd()`, `previous_env = ...`,
       `previous_tempdir = tempfile.tempdir`.
     - Set `os.environ["TMPDIR"/"TMP"/"TEMP"] = request_temp` and
       `tempfile.tempdir = request_temp`.
   - Guard `_restore()` with a boolean `restored = False` so `except` +
     `finally` never executes `_restore()` twice, and restore `tempfile.tempdir = previous_tempdir`,
     `os.environ`, and `os.chdir(previous_cwd)`.
2. **OS fd 1 / fd 2 isolation (`worker/ytdlp_worker.py:333-346`)**:
   - In `main()` (the production entrypoint; leaving `Worker(...)` unit-test
     constructor unchanged):
     - Flush `sys.stdout` and `sys.stderr`.
     - Duplicate OS fd 1 (`proto_out_fd = os.dup(1)`) and OS fd 2
       (`diag_fd = os.dup(2)`).
     - Redirect OS fd 1 and fd 2 to `os.devnull` via `os.dup2(devnull_fd, 1)`
       and `os.dup2(devnull_fd, 2)` (closing `devnull_fd`).
     - Open `proto_out = os.fdopen(proto_out_fd, "wb")` and
       `diag_out = os.fdopen(diag_fd, "w", encoding="utf-8", errors="replace")`.
     - Pass `(sys.stdin.buffer, proto_out, diag_out)` into `Worker(...)`.
   - Result: Python-level `sys.stdout`/`sys.stderr` remain captured per-request
     by `contextlib.redirect_stdout`/`redirect_stderr`, while any C-level or
     child-process writes to inherited OS fd 1 or fd 2 go safely to `os.devnull`
     and can never corrupt binary framing or spuriously trigger
     `read_frame_or_diagnostic` in Rust. `[ASSUMPTION A6]`
3. **Bounded stdout/stderr capture (`worker/ytdlp_worker.py:131-169`)**:
   - Replace unbounded `io.StringIO()` in `YtDlpRuntime.execute` with a
     `_BoundedTextStream(limit_bytes=10 * 1024 * 1024)` implementing
     `write(s)` / `flush()` / `getvalue()` / `isatty()` / `encoding`.
   - Track accumulated UTF-8 byte count; once `limit_bytes` is reached, keep
     accepting writes (never raising `BrokenPipe` or `IOError` into `yt-dlp`)
     while discarding excess bytes beyond the UTF-8-safe prefix up to
     `limit_bytes` (matching CLI supervisor's `Drain` prefix-retention contract).
   - Rust's `MAX_RESULT_STREAM_BYTES` (10 MiB) check in `resident_worker.rs:435`
     remains in place as defense-in-depth against non-conforming/scripted workers.

### §4.6 Online Update Collision & Startup Timeout Closure (traces to prd R7, `.trellis/spec/wrapper/backend/dependency-sources.md`)

1. **Unique retired directory name (`src/runtime_installer.rs:470-496`)**:
   - In `finish_online_update`, allocate a unique sibling name inside `root`
     using an atomic counter + PID (e.g., `update-retired-{pid}-{seq}` looping
     while `retired.exists()`, bounded by e.g. 1024 attempts) instead of static
     `update-retired-{pid}`.
   - If removing the retired tree fails, log the warning and return `Ok(())` as
     before; the next online update picks a fresh `seq` and succeeds cleanly.
2. **Bounded `backend.start()` during update activation (`src/online_update.rs:149-208`)**:
   - Compute `remaining = duration.saturating_sub(started.elapsed())`.
   - If `remaining.is_zero()` -> `interrupted()`.
   - Wrap `backend.start().await` in `timeout(remaining, backend.start())`:
     - `Ok(Ok(()))` -> existing post-start cancellation/deadline check and commit.
     - `Ok(Err(error))` -> existing `backend.shutdown().await` + `failed(&error)` + rollback.
     - `Err(_elapsed)` -> call `backend.shutdown().await` (if shutdown fails,
       close admission and return `UPDATE_STOP_FAILURE`), then return
       `interrupted()` which flows directly into `recover_online_update` and
       old-backend restart at lines 216–239.

---

## §5 Compatibility & Contract Preservation (D7)

- **CLI default backend**: untouched; `BACKEND` still defaults to `"cli"`.
- **`GET/POST /run` contract**: `tests/run_contract.rs` passes without modifying
  any existing assertion.
- **CLI vs Resident timeout divergence**: `tests/backend_contract.rs` approved
  divergence (`200 exit_code=-1` vs `500 WORKER_TIMEOUT`) is preserved unchanged.
- **`AppState::new` signature**: preserved unchanged; `with_denied_args` is
  strictly additive.
- **`ResidentWorkerPool::dispatch` signature**: preserved unchanged;
  `dispatch_with_cancellation` is strictly additive.
- **Schema-2 offline plans & `RUNTIME_PLAN` / `uv` ownership**: untouched.
- **No `unsafe`**: `#![forbid(unsafe_code)]` remains enforced.

---

## §6 Assumptions Register (D4)

Every design decision not directly mandated by `prd.md` or `.trellis/spec/` is
explicitly listed here and tagged inline at its bite point:

- **[ASSUMPTION A1]** (`§3`): `resident_worker.rs` introduces a local
  `normalize_child_temp_path` helper rather than importing `supervisor::child_temp_path`
  or introducing a new shared module in Child 1, preserving D2 dependency
  direction and D8 scope control (consolidation deferred to Child 3).
- **[ASSUMPTION A2]** (`§4.1`): `AppState::new` initializes `denied_args` from
  `DENIED_ARGS` env (falling back to `default_denied_args()` if unset/invalid)
  solely to preserve backward compatibility for direct library/test callers
  that bypass `main.rs`; `main.rs` always validates `--denied-args`/`DENIED_ARGS`
  strictly at boot and injects via `with_denied_args`.
- **[ASSUMPTION A3]** (`§4.2`): `reject_denied_args` stops scanning at the `--`
  end-of-options sentinel (matching `update_requested` and Python `optparse`),
  so positional URLs/titles after `--` are never misclassified as flags.
- **[ASSUMPTION A4]** (`§4.2`): `--downloader` is exempt from prefix-matching
  against `--downloader-args` because `--downloader` is a distinct valid
  `yt-dlp` option (exact match still blocks `--downloader` if explicitly added
  to `DENIED_ARGS`).
- **[ASSUMPTION A5]** (`§4.2`): `--update` / `--update-to` prefix matching uses
  minimum length 4 (`--up`), preventing false positives on unrelated `--u*`
  flags such as `--username` or `--use-extractors`.
- **[ASSUMPTION A6]** (`§4.5`): Redirecting OS fd 1/2 to `os.devnull` in
  `worker/ytdlp_worker.py::main()` assumes `yt-dlp` captures its own child
  process output (e.g. `ffmpeg`/`deno`) through Python pipes rather than
  relying on inherited worker fd 1/2 for user-visible output.

---

## §7 Error & Failure Matrix

| Condition | HTTP / Error Code | Admission / Resource Behavior |
|---|---|---|
| Invalid JSON in `--denied-args` / `DENIED_ARGS` | Boot error (exit != 0) | Fails before runtime install or bind |
| Denied flag, alias, or `optparse` prefix | `422 ARG_REJECTED` | No permit, process, or temp dir |
| Bundled `-Uv` or `--upd` non-standalone update | `422 UPDATE_ARGUMENTS` | No permit, process, or temp dir |
| Queued resident request cancelled | `200 exit_code=-1` | Slot never leased or cleanly released + `notify_waiters()` |
| In-flight resident request cancelled | `200 exit_code=-1` | Process tree reaped -> `RequestTemp::settle()` -> slot retired + `notify_waiters()` |
| Resident `TEMP_CLEANUP_FAILURE` or `WORKER_TERMINATION_FAILURE` | `500` | Admission closed (`state.begin_shutdown()`) |
| `dispatch` racing with `pool.shutdown()` | `503 SHUTTING_DOWN` (`WORKER_MANAGER_SHUTTING_DOWN`) | Zero workers spawned/retained after `shutdown()` returns |
| Partial `Pool::start()` failure at slot `k` | Boot error / `WORKER_SPAWN_FAILURE` | Slots `0..k` explicitly shut down before returning |
| Online update `backend.start()` exceeds remaining timeout | `200 exit_code=-1` | Partial new backend stopped -> `recover_online_update` -> old backend restarted |

---

## §8 Acceptance Criteria Traceability Matrix (D6)

| PRD AC | Design Clause | Mechanical Offline Verification |
|---|---|---|
| **AC1** | `§4.1` | Unit/integration tests in `src/main.rs` & `tests/run_contract.rs`: boot CLI `--denied-args '["--version"]'`, `--denied-args '[]'`, invalid JSON boot exit != 0, and `online_update` `execution_state` preserves `denied_args`. |
| **AC2** | `§4.2` | Unit/integration tests in `tests/run_contract.rs` & `src/executor.rs`: assert `422 ARG_REJECTED` for `--exe`, `--exec-b`, `--config-location`, `--ppa`, `--netrc-cmd`, `--downloader-a`; assert `--downloader` & `--cookies` pass validation; assert `-Uv`, `-vU`, `--upd` return `422 UPDATE_ARGUMENTS`. |
| **AC3** | `§4.3` | Deterministic async test in `tests/resident_worker_pool.rs`: cancel active slot-0 dispatch (via `CancellationToken` AND via future drop) while waiter / `shutdown()` is waiting; assert wake completes in < 1s (well below 10s deadline). |
| **AC4** | `§4.3` | Deterministic concurrency stress/interleaving tests (in `src/resident_worker_pool.rs` / `tests/resident_worker_pool.rs`): (a) concurrent `dispatch` + `shutdown` + cancel across many iterations asserting zero hangs and zero workers alive after `shutdown()`; (b) 2-slot pool where slot 2 fails handshake asserts slot 1 process is terminated & `slots[0].state == Absent`. |
| **AC5** | `§4.4` | Integration tests in `tests/resident_backend.rs` / `tests/resident_worker.rs`: cancel in-flight resident request -> verify worker PID exited AND `ytdlp-worker-request-*` removed; locked-file `TEMP_CLEANUP_FAILURE` closes admission (`state.shutdown.is_cancelled()`); unit test for Windows `\\?\` & `\\?\UNC\` normalization. |
| **AC6** | `§4.5` | Python tests in `tests/test_ytdlp_worker.py`: (a) two sequential requests calling `tempfile.gettempdir()` return distinct `request_temp` dirs; (b) subprocess/fd-level test writing bytes to OS fd 1 & fd 2 during `run` succeeds with intact protocol frame and empty diagnostics; (c) writing >10 MiB to stdout in `YtDlpRuntime.execute` caps buffer at 10 MiB without raising. |
| **AC7** | `§4.6` | Unit tests in `src/runtime_installer.rs` & `src/online_update.rs`: (a) pre-populate `update-retired-{pid}` (locked/non-removable or existing) and run `finish_online_update` twice -> both succeed using distinct retired dirs; (b) slow-starting resident backend during `OnlineUpdater::update` with short timeout returns `exit_code: -1`, rolls back `update-backup`, and leaves old runtime active. |
| **AC8** | `§5` | Run full existing test suites (`tests/run_contract.rs`, `tests/backend_contract.rs`, `tests/process_lifecycle.rs`, `tests/resident_*.rs`, `tests/runtime_install.rs`, `tests/test_ytdlp_worker.py`) with zero weakened assertions. |
| **AC9** | `§8` | Gate commands: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`, `python -m unittest tests.test_ytdlp_worker -v`. |

---

## §9 Non-Goals (D3)

- Do NOT switch default `BACKEND` from `cli` to `resident`.
- Do NOT alter the approved CLI-vs-resident timeout status divergence in
  `tests/backend_contract.rs`.
- Do NOT introduce `proptest` or `hypothesis` suites in this task (Child 2).
- Do NOT merge `supervisor.rs` and `resident_worker.rs` or remove
  `ResidentWorkerManager` in this task (Child 3).
- Do NOT introduce `unsafe` code, new runtime HTTP crates, or third-party
  `yt-dlp` Rust crates.
- Do NOT modify `.trellis/spec/` during implementation (spec updates happen in
  Phase 3.3 after code review passes).
