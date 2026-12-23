# Execution Plan: 12-23-invariants-and-concurrency-fixes

## Ordered Implementation Stages

Implementers must proceed stage by stage and append a concise entry to
`review/implement-progress.md` after each stage (per SOP R3).

### Stage 1: `DENIED_ARGS` CLI Wiring & `optparse` Bypass Closure (R1, R2)
- Files: `src/executor.rs`, `src/routes.rs`, `src/main.rs`, `src/online_update.rs`
- Implement `parse_denied_args`, `default_denied_args` (expanded aliases),
  `AppState::denied_args` + `with_denied_args`, boot-time validation in `main.rs`,
  propagation in `with_updates` & `online_update::execution_state`.
- Update `reject_denied_args` (prefix matching before `--` with `--downloader`
  exemption) and `update_requested` (short cluster `-U` & `--up`..`--update-to`).
- Add tests covering AC1 & AC2 in `src/main.rs`, `src/executor.rs`, and
  `tests/run_contract.rs`.
- Stage gate: `cargo test --locked --test run_contract --bin ytdlp-http-wrapper`.

### Stage 2: `ResidentWorkerPool` Concurrency, Cancellation & Temp Parity (R3, R4, R5, R8)
- Files: `src/resident_worker_pool.rs`, `src/resident_worker.rs`, `src/backend.rs`
- Fix `Notify::notified()` (`pin!` + `enable()`) in `acquire_lease` and `shutdown`.
- Move `wake.notify_waiters()` into `SlotLease::release_inner()`.
- Add post-CAS `shutting_down` re-check in `acquire_lease` and `notify_waiters()`
  after `shutting_down.store(true, Ordering::SeqCst)` in `shutdown()`.
- Clean up slots `0..k` on partial failure in `ResidentWorkerPool::start()`.
- Add `dispatch_with_cancellation` on `ResidentWorkerPool`, wire `backend.rs` to
  cancel via `CancellationToken` and await settlement, close admission on
  `TEMP_CLEANUP_FAILURE` / `WORKER_TERMINATION_FAILURE`, and normalize Windows
  `\\?\` temp paths in `resident_worker.rs`.
- Add deterministic concurrency & cancellation tests covering AC3, AC4, AC5.
- Stage gate: `cargo test --locked --test resident_worker_pool --test resident_backend --test resident_worker --test backend_contract`.

### Stage 3: Resident Python Worker Isolation & Output Bound (R6)
- Files: `worker/ytdlp_worker.py`, `tests/test_ytdlp_worker.py`
- Save/set/restore `tempfile.tempdir` per request; make `_restore()` idempotent.
- Isolate protocol stdout and diagnostic fds from OS fd 1/2 in `main()`.
- Bound stdout/stderr capture to 10 MiB in `YtDlpRuntime.execute`.
- Add unit + subprocess tests covering AC6 in `tests/test_ytdlp_worker.py`.
- Stage gate: `python -m unittest tests.test_ytdlp_worker -v` and
  `cargo test --locked --test worker_protocol_interop --test resident_worker`.

### Stage 4: Online Update Unique Retired Path & Bounded Activation Timeout (R7)
- Files: `src/runtime_installer.rs`, `src/online_update.rs`
- Replace static `update-retired-{pid}` with unique monotonic sibling naming in
  `finish_online_update`.
- Wrap `backend.start().await` in `timeout(remaining, ...)` inside
  `OnlineUpdater::update`, stopping partial backend and rolling back on timeout.
- Add tests covering AC7 in `src/runtime_installer.rs` and `src/online_update.rs`.
- Stage gate: `cargo test --locked --lib runtime_installer --lib online_update`.

### Stage 5: Full-Repo Gates & Review Handoff
Run all required gates in order (SOP R7):
1. `cargo fmt --check`
2. `cargo clippy --locked --all-targets -- -D warnings`
3. `cargo test --locked`
4. `python -m unittest tests.test_ytdlp_worker -v`

Write `review/responses.json` (UTF-8 without BOM) before handing off to Code Reviewer.

## Hard Rules (binding for Implementer)
- Never edit `prd.md`, `design.md`, `implement.md`, `approval.md`, or `.trellis/spec/*`.
- Never run `git commit`, `git push`, or `git merge` (owner commits).
- Preserve LF line endings on all modified files; write JSON without UTF-8 BOM.
- Keep all existing test assertions intact (no relaxing or deleting assertions to make tests pass).
- On Windows, verify `git diff --stat` and line endings before finishing.

## Rollback Points
- Each stage is independently reversible at the file level without breaking prior
  stages; `git status` / `git diff BASE_COMMIT` stays scoped strictly to the files
  listed above plus tests and `review/` artifacts.
