# Implementation progress — 12-23-invariants-and-concurrency-fixes (Round 1)

## Stage 1: DENIED_ARGS CLI Wiring & optparse Bypass Closure (R1, R2) — DONE

- `src/executor.rs`: expanded `default_denied_args()` with `--config-location`, `--ppa`, `--netrc-cmd`; added pub `parse_denied_args` (strict JSON array-of-strings, actionable error) and `denied_args_from_env_or_default` (A2); removed the `OnceLock` global; `reject_denied_args(args, denied)` now scans before `--` with exact + optparse prefix matching and the `--downloader` exemption; extracted `update_requested` covering `-U`, short clusters containing `U` (`-Uv`, `-vU`), and `--up`..`--update-to` prefixes (min length 4). Added unit tests for the blocklist, parser, prefix matching, sentinel, and update detection.
- `src/routes.rs`: added `pub denied_args: Arc<Vec<String>>` to `AppState`; `AppState::new` initializes via `denied_args_from_env_or_default()` (signature unchanged); added `with_denied_args`; `with_updates` copies `denied_args` into the execution state.
- `src/main.rs`: boot-time validation — `--denied-args` parsed via `parse_denied_args` (clap precedence over `DENIED_ARGS` env), invalid JSON fails fast before runtime install/bind; validated vector injected via `.with_denied_args(...)`. Added `denied_args_policy_is_validated_at_boot` test.
- `src/online_update.rs`: `execution_state` propagates `root.denied_args`; added `execution_state_preserves_configured_denied_args` test.
- `tests/run_contract.rs`: added `configured_denied_args_policy_is_enforced_from_state` (AC1 wiring), `default_policy_blocks_new_aliases_and_optparse_prefixes` (AC2), `abbreviated_update_requests_are_rejected_before_dispatch` (AC2). No existing assertions changed.
- Stage gate: `cargo test --locked --test run_contract --bin ytdlp-http-wrapper` — 6 bin + 7 integration tests passed.

## Stage 2: ResidentWorkerPool Concurrency, Cancellation & Temp Parity (R3, R4, R5, R8) — DONE

- Verified the prior implementer's on-disk Stage 2 code against design.md §4.3/§4.4: armed-before-scan `Notify::notified()` (`pin!` + `enable()`) in `acquire_lease_with_cancellation` and `shutdown`; `wake.notify_waiters()` moved into `SlotLease::release_inner()` (every exit path); post-CAS `shutting_down` re-check + `notify_waiters()` in `shutdown()`; `started_slots` cleanup on partial `start()` failure; `dispatch_with_cancellation` with queue/start/execute cancellation racing; backend bridge in `src/backend.rs` (`tokio::select! { biased; ... }` on `reply.closed()`/`state.shutdown.cancelled()` -> `cancel.cancel()` + await dispatch to completion; `WORKER_CANCELLED` -> `Ok(exit_code=-1)`; `TEMP_CLEANUP_FAILURE`/`WORKER_TERMINATION_FAILURE` -> `begin_shutdown()`); `normalize_child_temp_path` (`\\?\` / `\\?\UNC\`) applied to `request_temp` with unit test.
- Fixed the single leftover compile error: missing `.unwrap()` on `active_result` (tests/resident_worker_pool.rs:860) — one-line completion, no logic change.
- Closed design-mandated coverage gaps (design.md §8 AC3/AC4/AC5):
  - AC3 future-drop trigger: new test `aborting_active_dispatch_wakes_queued_waiter_promptly` aborts the active dispatch future (no token), asserting prompt waiter wake, slot retirement (`retires == 1` via `SlotLease::drop`), and worker process exit.
  - AC4b process evidence: `partial_start_failure_shuts_down_already_started_slots` now waits for slot 1's pid file and asserts the process exited (`wait_for_process_exit`), in addition to `SlotState::Absent`.
  - AC5 process evidence: `resident_backend_client_cancellation_retires_the_active_worker` now passes a `report-pid:<path>` arg, waits for the pid file, and asserts the worker OS process exited after cancellation, in addition to manager status/permit/temp-dir assertions.
  - Fixture additions (additive only): `report_pid()` helper + `report-pid:<path>` arg in `tests/fixtures/resident_worker_runtime.py`; generation-keyed pid report in `tests/fixtures/resident_worker_partial_boot.py` (slot 1, before hello). No existing fixture scenario changed.
- Stage gate: `cargo test --locked --test resident_worker_pool --test resident_backend --test resident_worker --test backend_contract` — 38 tests passed (4 suites), exit 0.

## Stage 3: Resident Python Worker Isolation & Output Bound (R6) — DONE

- `worker/ytdlp_worker.py` (design.md §4.5):
  - Added `MAX_CAPTURE_BYTES` (10 MiB) and `_BoundedTextStream` (never raises into yt-dlp; retains the UTF-8-safe prefix up to the byte budget, discards excess after saturation; `write`/`flush`/`getvalue`/`isatty`/`encoding`); `YtDlpRuntime.execute` now captures through two bounded streams instead of unbounded `io.StringIO`. The Rust-side `MAX_RESULT_STREAM_BYTES` check stays as defense-in-depth.
  - `_handle_run` now saves/restores `tempfile.tempdir` alongside cwd + TMPDIR/TMP/TEMP per request; `_restore()` is idempotent via a `restored` guard so the `except` and `finally` paths never execute it twice.
  - `main()` isolates protocol/diagnostic fds from OS fd 1/2: dup fd 1 -> `proto_out` ("wb"), dup fd 2 -> `diag_out` (utf-8, replace), then redirect fd 1/2 to `os.devnull`. The `Worker(...)` unit-test constructor is unchanged.
- `tests/test_ytdlp_worker.py` (AC6): `test_sequential_requests_observe_distinct_request_tempdirs` (two sequential requests resolve `tempfile.gettempdir()` to distinct owned dirs; process-wide temp state restored after each), `FdIsolationTests.test_os_fd_writes_during_run_cannot_corrupt_the_protocol` (subprocess worker writes garbage to OS fd 1/2 during `run`; protocol frames stay intact, diagnostics empty, Python-level output still captured), and three `_BoundedTextStream` unit tests (10 MiB cap keeps prefix without raising; multibyte-safe trim; write-length/stream-protocol contract).
- Stage gates: `python -m unittest tests.test_ytdlp_worker -v` — 19 tests OK; `cargo test --locked --test worker_protocol_interop --test resident_worker` — 18 tests passed.

## Stage 4: Online Update Unique Retired Path & Bounded Activation Timeout (R7) — DONE

- `src/runtime_installer.rs` (design.md §4.6.1): `finish_online_update` now allocates a collision-free `update-retired-{pid}-{seq}` sibling via `unique_retired_path` (atomic process-local counter + PID, bounded 1024-attempt loop, overflow fallback) instead of the static per-PID name that errored on pre-existing leftovers; a failed retired-tree cleanup logs and returns `Ok(())` as before, and the next update picks a fresh `seq`. Added `online_update_commit_uses_unique_retired_paths_and_survives_leftovers` (AC7a): a pre-existing `update-retired-{pid}` tree no longer wedges the commit, is not deleted (unrelated leftover), and a second commit in the same process succeeds cleanly.
- `src/online_update.rs` (design.md §4.6.2): extracted `start_backend_bounded(backend, remaining)` returning `Activation::{Started, StartError, TimedOut}`; `update()` wraps activation in `timeout(remaining, backend.start())` with the pre-start zero-budget check. `Ok(Err(e))` keeps the baseline contract (`failed(&e)` response after manager stop); `TimedOut` stops the partial backend (`UPDATE_STOP_FAILURE` on stop failure) and falls through to `recover_online_update` + old-backend restart. Added `bounded_activation_times_out_a_slow_starting_backend` (AC7b: `slow-start` fixture, 30s budget starts, 300ms budget on a fresh backend times out well under the deadline) and `bounded_activation_never_starts_with_a_zero_budget`.
- Stage gate: `cargo test --locked --lib` — 46 tests passed.

## Stage 5: Full-Repo Gates & Review Handoff — DONE

- Gate 1 `cargo fmt --check`: clean (formatting applied to Stage 1-4 edits first; clippy `err_expect` lint in tests/resident_worker_pool.rs fixed via `expect_err`).
- Gate 2 `cargo clippy --locked --all-targets -- -D warnings`: no issues.
- Gate 3 `cargo test --locked`: 139 passed, 6 ignored (14 suites), exit 0.
- Gate 4 `python -m unittest tests.test_ytdlp_worker -v`: 19 tests OK.
- Line endings verified pure LF on all 15 modified/added source files; `git diff 4b987d5 --stat` stays scoped to the implement.md file list plus `tests/fixtures/resident_worker_partial_boot.py` and this progress log. `review/responses.json` written (UTF-8 without BOM, round 1, `finding_responses: []`).
