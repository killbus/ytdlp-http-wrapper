# Process Lifecycle

- Each admitted request owns a randomly named `tempfile::TempDir`, a process group (Unix) or JobObject (Windows), and a semaphore permit. Set only the child's TMPDIR/TMP/TEMP; never change the wrapper's environment globally.
- Windows ownership checks retain canonical paths, but child TMPDIR/TMP/TEMP
  use normal Win32 syntax (drive paths or UNC without the `\\?\` prefix).
  PyInstaller fails to create extraction directories with verbatim TEMP paths.
- Hold resources in a tracked supervisor, independently of the HTTP handler. A closed reply channel requests cancellation; do not assume every network disconnect cancels the handler.
- Unix termination uses process-wrap's safe `ChildWrapper::signal` API, first SIGTERM then SIGKILL after a bounded grace period. Windows uses immediate JobObject termination.
- process-wrap 9.1.0 `KillOnDrop` only sets Tokio's direct-child kill-on-drop on Unix. A separate guard must invoke group termination if supervisor cleanup is interrupted.
- Retain at most 10 MiB per pipe while continuing to drain excess output. Include pipe completion in deadlines; a descendant can keep a pipe open after its parent exits.
- Terminate remaining group/job members before removing the owned temporary directory and returning the permit. Never sweep unrelated `_MEI*` directories by age.
- SIGKILL/default fatal signals do not run Rust destructors. Use container tmpfs for abrupt-death containment; it does not perform ongoing garbage collection and consumes memory.
- Shutdown explicitly cancels queued and active work, stops admission, and awaits tracked cleanup. The HTTP timeout response remains `200` with `exit_code: -1`; grace/cleanup can add latency.

## 1. Scope / Trigger
Root wrapper subprocess, cancellation, temp storage, admission and deployment changes.

## 2. Signatures
- AppState::new(binary_path: PathBuf, max_concurrent: usize, temp_dir: Option<PathBuf>)
- AppState::begin_shutdown(); async AppState::wait_for_cleanup()
- execute(RunRequest, Arc<AppState>) -> impl IntoResponse
- CLI --temp-dir / YTDLP_TEMP_DIR: existing parent directory, canonicalized at startup.

## 3. Contracts
GET/POST /run continues to accept args and optional timeout_seconds. Timeout is
clamped to 1..300 (default 30), excludes queueing and includes pipe completion.
HTTP 200 returns exit_code/stdout/stderr; timeout/cancellation uses exit_code -1.
Only the child's TMPDIR/TMP/TEMP change. Retain 10 MiB of raw bytes per stream,
discard excess while draining, and preserve the captured prefix across grace.
SIGTERM grace is 3 seconds; post-kill process/pipe cleanup deadline is 2 seconds.
Filesystem cleanup is explicit but not hard bounded. Total supervisor logs
include cleanup time. Hold the permit until that cleanup returns.

## 4. Validation & Error Matrix
| Condition | HTTP / code | Resource behavior |
|---|---|---|
| Denied argument | 422 ARG_REJECTED | No permit/process/temp directory |
| Invalid/unresolved argument structure | 422 ARG_PARSE | No permit/process/temp directory |
| Runtime argument metadata unavailable | 503 ARGUMENT_SCHEMA_UNAVAILABLE | No permit/process/temp directory |
| Admission closed or shutdown before spawn | 503 SHUTTING_DOWN | No process |
| Temp creation/resolution fails | 500 TEMP_FAILURE | No process; permit returned |
| Spawn fails | 500 SPAWN_FAILURE | Owned directory explicitly removed |
| Output collection fails | 500 COLLECT_FAILURE | Terminate and clean before reporting |
| Process/pipe cleanup uncertain | 500 CLEANUP_FAILURE | Preserve temp, close admission |
| Directory removal fails | 500 TEMP_CLEANUP_FAILURE | Log path, close admission |
| Supervisor panic | 500 SUPERVISOR_FAILURE | Guard requests kill, preserves temp, closes admission |
| Timeout, cleanup succeeds | 200 exit_code=-1 | Captured output returned; no owned residue |

## 5. Good / Base / Bad Cases
Good: concurrent requests use different directories; cancelling one leaves the
other's files intact. Base: normal exit and spawn error both remove owned temp.
Bad: Windows file sharing prevents removal; fail closed and retain the error/path.
A fatal wrapper signal cannot run cleanup: tmpfs is the abrupt-death fallback.

## 6. Tests Required
Use tests/process_lifecycle.rs native subprocess fixtures for lifecycle changes.
Assert response, directory reclamation, permit lifetime and stopped descendant
heartbeats. Windows locked-file regression proves cleanup errors close admission.
Unix cases must prove SIGTERM cooperation, ignored SIGTERM fallback, and cancellation
while grace is active. tests/linux_ytdlp_smoke.rs observes real _MEI extraction
before asserting three timeout cycles reclaim it. CI runs both OSes; never infer
Linux behavior from a Windows pass.

## 7. Wrong vs Correct
Wrong: handler owns TempDir, Drop triggers deletion immediately; read.take(limit)
stops draining; assume KillOnDrop kills the whole Unix group or Axum handles SIGTERM.
Correct: tracked supervisor owns process/temp/permit, explicit signal handling and
bounded termination precede deletion, and excess output is drained to EOF.

Dependency caveat: do not call process-wrap group/job wait during cancellable
execution. Unix polls group disappearance using safe killpg(None). Windows waits
on the JobObject only after successful termination. If that wait times out,
preserve the wrapper/handle because process-wrap may have a raw-handle blocking
waiter. Close admission; the executable bounds runtime blocking-thread teardown.
Once a resident Job wait has timed out, do not re-enter the library's cached
wait and reinterpret success as proof of cleanup. Keep the pending handle alive
and propagate `WORKER_TERMINATION_FAILURE` / `UPDATE_STOP_FAILURE`.
A functioning Unix init reaper is required, including for zombie group members.

## 8. Resident Worker Pool & Python Worker Invariants
- `--rm-cache-dir` is `ParsedOptions.options.rm_cachedir`, never a `ydl_opts` entry. Clear the current worker's data/JS-info caches and call upstream `Cache.remove()` before a requested download; removal alone must not download or refill caches. `--no-cache-dir` bypasses player data/preprocessed caches; extractor structure, JS-info and transport reuse remain independent. Disk removal with cache disabled follows upstream behavior. No cross-worker clearing is implied.
- A cached player failure may retry without that cache exactly once. The fallback must sit outside the initial attempt's exception handler; its exception propagates. Buffer the initial responses until deciding whether to use them, and restore execution scope/instance flags in `finally`. Test against real `ParsedOptions`, cache and EJS interfaces as well as fault-injection fakes.
- `ResidentWorkerPool` waiters (`acquire_lease` and `shutdown`) must arm `Notify::notified()` via `tokio::pin!` + `.enable()` before scanning slot state; `SlotLease::release_inner()` must call `wake.notify_waiters()` on every exit path (normal release, error, or future drop).
- `acquire_lease` must re-check `shutting_down` after claiming an `Absent`/`Idle` slot. Register startup and dispatch owners with the pool under the same synchronization used to close admission. Caller cancellation signals these owners; it does not drop handshake/cleanup futures or detach untracked tasks. Start slots concurrently, await every result and settle all partial starts before reporting completion. Shutdown cancels and awaits all owners plus ready workers, prevents late publication, and retains uncertain cleanup failures for later callers. Aborting the shutdown caller must not abort the cleanup owner. Initial activation and lazy replacement obey the same ownership rules.
- Shared containment, temp ownership, Win32 verbatim path stripping, and Unix adaptive `1 ms -> 20 ms` `wait_for_group` live in private leaf `src/process.rs` (zero `crate::*` imports), reused by `supervisor.rs` and `resident_worker.rs`. `supervisor::Resources::drop` must evaluate `temp.keep()` unconditionally before `tracing::error!` so preservation never depends on an enabled tracing subscriber.
- Resident request cancellation must cancel via `CancellationToken` (`dispatch_with_cancellation`) and await settlement before dropping temp ownership or releasing the permit. `TEMP_CLEANUP_FAILURE` and `WORKER_TERMINATION_FAILURE` must close admission (`begin_shutdown()`). Windows verbatim `\\?\` / `\\?\UNC\` prefixes must be stripped from `request_temp` passed to Python workers.
- `worker/ytdlp_worker.py` must save, set, and idempotently restore `tempfile.tempdir` alongside `cwd` and `TMPDIR`/`TMP`/`TEMP` per request; `main()` must duplicate OS fd 1/2 into dedicated protocol/diagnostic streams and redirect fd 1/2 to `os.devnull`; `YtDlpRuntime.execute` must bound stdout/stderr capture to 10 MiB UTF-8-safe prefixes (`_BoundedTextStream`) without raising into `yt-dlp`.
- `worker/ytdlp_worker.py` resident-worker latency optimizations (`_ResidentCacheState`, `_LruCache`, `_ACTIVE_EXECUTION`) must remain strictly per-`YtDlpRuntime`, idempotently feature-detected, and zero-auth-cache (never cache cookies, `ytcfg`, authenticated responses, video pages/API responses/signed URLs, or introduce a Deno pool; never guess third-party cookie semantics): bound all in-memory caches (`preprocessed_players <= 8` and `<= 16 MiB` UTF-8 with zero `player:*` disk writes and evict+retry self-healing; `player_data <= 128` for `sts`/`sigfuncs` with list-copy isolation; transport-only `_PooledRequestsHTTPAdapter <= 8` with 55s idle TTL, fresh per-request `RequestsSession`/`cookiejar`, bypass on `client_cert`/`verbose`, non-zero-exit eviction, and `close_pool()` on eviction/shutdown; `JsRuntime._info <= 16` validated by binary `os.stat` and `PATH`; lazy default-only `add_default_info_extractors` with fresh `UnsupportedURLIE`), honor `--no-cache-dir` / `--rm-cache-dir`, restore `_ACTIVE_EXECUTION` unconditionally in `finally:`, and call `runtime.close()` in `Worker.run()` `finally:`.
