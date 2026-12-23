# Fix verified invariant counterexamples and concurrency bugs

## Goal

Close all 8 concrete implicit-invariant counterexamples discovered in baseline
`b3901b6` across security policy enforcement, resident worker pool concurrency,
resident worker isolation/cleanup, and online update lifecycle—while preserving
100% of existing features (CLI default backend, resident pool backend, online
updates, schema-2 offline plans) and public HTTP/CLI contracts.

## Requirements

- **R1 (`DENIED_ARGS` CLI wiring & boot validation)**:
  - `--denied-args` (and `DENIED_ARGS` env via clap precedence) must actually
    control `executor::execute`'s argument rejection rather than being dropped
    after startup logging.
  - Malformed JSON in `--denied-args` / `DENIED_ARGS` must fail fast at boot
    before runtime installation or server bind (no silent fallback to defaults).
  - Online update state swaps (`OnlineUpdater`) must preserve the configured
    `denied_args` policy on the replacement `AppState`.
  - Keep `AppState::new(binary_path, max_concurrent, temp_dir)` backward
    compatible for existing tests and callers.

- **R2 (`DENIED_ARGS` & `--update` optparse bypass closure)**:
  - Extend the default `DENIED_ARGS` blocklist to cover known dangerous `yt-dlp`
    aliases/commands omitted today: `--config-location`, `--ppa`, and
    `--netrc-cmd`.
  - Reject unambiguous Python `optparse` prefix abbreviations of denied `--flag`
    entries (before the `--` end-of-options sentinel, splitting on `=`) without
    falsely blocking distinct valid flags (specifically `--downloader` must
    remain allowed when `--downloader-args` is denied).
  - Catch bundled short-option clusters containing `U` (e.g. `-Uv`, `-vU`) and
    `--update` / `--update-to` prefix abbreviations before `--` in
    `update_requested` so they never fall through to the download backend and
    instead return `422 UPDATE_ARGUMENTS` when not standalone `["--update"]` or
    `["-U"]`.

- **R3 (`ResidentWorkerPool` lost-wakeup & deadlock closure)**:
  - `SlotLease::drop` must notify pool waiters (`wake.notify_waiters()`) after
    releasing `busy` so cancellation never strands queued `acquire_lease`
    callers or `shutdown()`.
  - Both `acquire_lease` and `shutdown` must register (`pin!` + `enable()`) the
    `Notify::notified()` future *before* inspecting `slot.busy` / `shutting_down`
    so concurrent releases cannot lose wakeups.

- **R4 (`ResidentWorkerPool` shutdown TOCTOU & partial-start cleanup)**:
  - `acquire_lease` must re-check `shutting_down` after atomically acquiring
    `slot.busy`; `shutdown()` must store `shutting_down = true` and wake
    waiters before draining slots, guaranteeing zero workers are spawned or
    retained after `shutdown()` returns `Ok(())`.
  - `ResidentWorkerPool::start()` must shut down any already-started slots
    `0..k` if slot `k` fails to start, preventing leaked worker processes on
    partial boot failure.

- **R5 (Resident worker cancellation containment & temp-dir parity)**:
  - `backend::reside` cancellation (`reply.closed()` / `shutdown.cancelled()`)
    must cancel through a `CancellationToken` threaded into the pool and
    `ResidentWorker::execute_with_cancellation` rather than blindly dropping
    the dispatch future, ensuring the worker process group/JobObject is
    terminated and reaped *before* `RequestTemp::settle()` removes the owned
    directory.
  - Temp-directory removal failures (`TEMP_CLEANUP_FAILURE`) on the resident
    cancellation/execution path must close admission (`state.begin_shutdown()`),
    mirroring the CLI supervisor contract.
  - Strip Windows verbatim `\\?\` / `\\?\UNC\` prefixes from `request_temp`
    passed to the resident worker (matching CLI supervisor's `child_temp_path`).

- **R6 (Resident Python worker isolation & output bounding)**:
  - In `worker/ytdlp_worker.py`, reset and restore `tempfile.tempdir` alongside
    `TMPDIR`/`TMP`/`TEMP` on every request so CPython's global `tempfile` cache
    cannot point Request 2+ at Request 1's deleted temp directory; ensure
    `_restore()` is idempotent and runs once.
  - Isolate the binary protocol channel and diagnostic channel from OS fd 1/2
    in `main()` (duplicating private fds for protocol stdout and diagnostics,
    redirecting OS fd 1/2 during execution) so stray C-extension or child
    writes to fd 1/2 cannot corrupt framing or spuriously kill a healthy worker.
  - Bound Python-side captured stdout/stderr in `YtDlpRuntime.execute` so an
    unbounded output stream cannot OOM the worker before Rust checks the
    10 MiB limit.

- **R7 (Repeated online updates & bounded activation timeout)**:
  - `runtime_installer::finish_online_update` must use a collision-free unique
    retired path name (not deterministic `update-retired-{pid}`) so a prior
    best-effort deletion warning cannot permanently break subsequent online
    updates in the same process.
  - `online_update::OnlineUpdater::update` must bound `backend.start().await`
    by the remaining request `duration`, stopping any partially started backend
    and rolling back cleanly if startup exceeds the deadline.

- **R8 (Concurrency / invariant verification)**:
  - Provide deterministic concurrency tests (including an exhaustive
    interleaving test or model check for `ResidentWorkerPool` acquire/drop/
    shutdown races) and targeted regression tests proving each of the 8
    counterexamples is closed.

## Acceptance Criteria

- [ ] **AC1**: Booting with `--denied-args '["--version"]'` rejects `--version`
      with `422 ARG_REJECTED` (even when `DENIED_ARGS` env is unset); booting
      with `--denied-args '[]'` allows `--exec`; booting with invalid JSON
      `--denied-args 'not-json'` fails at boot before bind; online update state
      swap preserves configured `denied_args`.
- [ ] **AC2**: Default policy rejects `--exe`, `--exec-b`, `--config-location`,
      `--ppa`, `--netrc-cmd`, and `--downloader-a` with `422 ARG_REJECTED`,
      while still allowing `--downloader` (e.g. `["--downloader", "aria2c"]`)
      and `--cookies`. `-Uv`, `-vU`, and `--upd` return `422 UPDATE_ARGUMENTS`.
- [ ] **AC3**: Cancelling an active resident dispatch while a second request
      waits in `acquire_lease` (or while `pool.shutdown()` waits) wakes the
      waiter promptly (well before deadline / without hanging).
- [ ] **AC4**: Deterministic concurrency/interleaving test proves that under
      concurrent `dispatch` + `shutdown` + cancellation, no lost wakeup occurs
      and no worker is spawned or left live after `shutdown()` returns `Ok(())`;
      partial failure in `ResidentWorkerPool::start()` leaves zero live workers
      from earlier slots.
- [ ] **AC5**: Cancelling an in-flight resident request terminates and reaps the
      worker process tree before removing `ytdlp-worker-request-*`, leaves zero
      temp-dir residue, and closes admission if `TEMP_CLEANUP_FAILURE` occurs;
      Windows verbatim `\\?\` temp paths are normalized before passing to the
      worker.
- [ ] **AC6**: Python worker unit tests prove: (a) two sequential requests that
      call `tempfile.gettempdir()` observe each request's distinct `request_temp`
      (no stale cached Request 1 path); (b) writing to OS fd 1/2 during
      execution does not corrupt protocol frames or trigger worker diagnostic
      failure; (c) >10 MiB output in `YtDlpRuntime.execute` is bounded in memory
      without OOM and respects the contract.
- [ ] **AC7**: `finish_online_update` succeeds across repeated updates in the
      same process even when a previous `update-retired-*` directory remains on
      disk; `OnlineUpdater` enforces the remaining request timeout around
      `backend.start().await` and rolls back cleanly on timeout.
- [ ] **AC8**: Existing `tests/run_contract.rs`, `tests/backend_contract.rs`,
      `tests/process_lifecycle.rs`, `tests/resident_*.rs`, `tests/runtime_install.rs`,
      and `tests/test_ytdlp_worker.py` remain green without weakening existing
      assertions.
- [ ] **AC9**: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`,
      `cargo test --locked`, and `python -m unittest tests.test_ytdlp_worker -v`
      all pass on Windows.

## Non-goals

- Changing the default backend from `cli` to `resident`.
- Changing the approved `200 exit_code=-1` (CLI) vs `500 WORKER_TIMEOUT`
  (resident) timeout contract in `tests/backend_contract.rs`.
- Adding the full `proptest`/`hypothesis` historical bug property-test suite
  (owned by Child 2).
- Deduplicating `supervisor.rs` / `resident_worker.rs` or optimizing boot/hotpath
  latency (owned by Child 3).
- Adding `unsafe` code or new runtime HTTP client crates.
