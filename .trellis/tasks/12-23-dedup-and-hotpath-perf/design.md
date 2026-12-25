# Design: 12-23-dedup-and-hotpath-perf

- **Parent Task**: `.trellis/tasks/12-23-invariants-proptest-perf-hardening`
- **Baseline Commit**: `9d287cb` (`main`, immediately after Child 2 archive)
- **Package**: `wrapper` (root Rust HTTP wrapper)
- **Prerequisites**: Child 1 (`cb7bc18`..`b3e7adc`) and Child 2 (`b22f4a2`..`9d287cb`) merged on `main`

---

## §1 Goal & Architectural Principles

Safely deduplicate process containment, temp ownership, resident pool/facade, and online-update layers without removing any feature, changing any public contract/error code, or weakening any Child 1/Child 2 invariant, keeping net production size across `src/*.rs` (excluding `#[cfg(test)]` items/modules) at or below baseline `9d287cb` (`<= 5,745` prod lines; per `review/owner-decisions.md`, ~480 lines of genuine duplication removed offset ~440 lines of newly added concurrency/streaming/fast-path infrastructure), while eliminating all five verified latency/allocation bottlenecks (`prd.md` Goal, R1–R5, AC1–AC6):

1. **Zero feature loss & zero public contract breakage**: CLI default backend, opt-in resident worker pool (`ResidentWorkerManager` + `ResidentWorkerPool` + `Backend::from_config*`), native `/run --update`, schema-2 offline plans, `#![forbid(unsafe_code)]`, and every HTTP status / error code remain intact.
2. **Zero new Cargo dependencies**: All refactors and concurrent pool startup use existing crates (`tokio`, `process-wrap`, `tempfile`, `sha2`, `serde`, `serde_json`, `axum`). `Cargo.toml` and `Cargo.lock` remain untouched.
3. **Single source of truth for process containment, temp ownership, and installer helpers**: Extract shared process/temp primitives into one private internal module `src/process.rs` (`mod process;`), deduplicate copy-pasted error/shutdown/dispatch boilerplate, and trim verbose historical narrative comments while preserving crisp invariant documentation and readable `rustfmt`-formatted code.

---

## §2 Module Boundaries & Single Responsibilities

| File / Module | Primary Responsibility | Baseline Prod LOC (`9d287cb`) | Initial Est. *(Non-Normative; AC1 governed by Total row & `owner-decisions.md`)* | Traces To |
|---|---|---:|---:|---|
| `src/lib.rs` | Crate root declarations (`mod process;` added as private; `mod supervisor;` stays private; all existing `pub mod` exports unchanged). | 11 | ~12 | R1, §3 |
| `src/process.rs` *(new, private)* | Single source of truth for child temp-path Win32 verbatim normalization (`normalize_child_temp_path`), per-request owned `TempDir` creation & explicit `close()`, `CommandWrap` containment (`KillOnDrop` + Unix `ProcessGroup::leader()` / Windows `JobObject`), adaptive `1 ms -> 20 ms` Unix `wait_for_group`, and ESRCH-tolerant SIGTERM/SIGKILL/reap helpers. | 0 | ~115 | R1, `process-lifecycle.md` |
| `src/supervisor.rs` | CLI per-request supervision, bounded `Drain<R>` pipe collection, `Resources` RAII drop guard (with unconditional `let path = temp.keep();` before `tracing::error!`), delegating containment/temp/path primitives to `crate::process`. | 404 | ~275 | R1, AC1, `[ASSUMPTION A4]` |
| `src/resident_worker.rs` | Single resident Python worker handshake, request/cancel/shutdown protocol execution via typed frames, and worker termination delegating containment/temp/path primitives to `crate::process`. | 811 | ~490 | R1, R2, R5, AC1 |
| `src/resident_worker_pool.rs` | Bounded resident worker pool with concurrent `start()` (and concurrent partial-start cleanup), shared `dispatch_inner`, shared `PoolCore::retire_slot` / `PoolSlot::set_retired_reason`, armed-before-scan `Notify` backpressure, and lock-free `PoolHealth`. | 831 | ~480 | R2, R4, AC1, AC3, `[ASSUMPTION A2]` |
| `src/resident_worker_manager.rs` | Thin compatibility facade preserving `ResidentWorkerManager` & `ResidentWorkerManagerStatus` public APIs over `ResidentWorkerPool`. | 126 | ~85 | R2, AC1, AC5 |
| `src/backend.rs` | `Backend` enum (`Cli` / `Resident`), consolidated `from_config*` constructors (keeping public signatures intact), and `reside()` cancellation/admission supervision. | 364 | ~240 | R2, AC1, AC5 |
| `src/online_update.rs` | Coordinated `/run --update` lifecycle: pre-lock supervised PyPI version check (zero downtime & zero worker restarts when already up to date), shared `stop_resident_backend` helper replacing 5 duplicate blocks, write-lock drain, bounded activation, and rollback. | 383 | ~315 | R4, AC1, AC4, `[ASSUMPTION A3]` |
| `src/runtime_installer.rs` | Immutable runtime resolution, streaming SHA-256 `verify_file` (`std::io::copy` into `Sha256`) & single-pass binary copy+verify, <= 2 probe `install_candidate` (1 on warm reuse, 2 on install/update), single-pass manifest write, concise error/dir helpers, and `check_online_update` for `--check-online-update`. | 1,842 | ~1,380 | R3, R4, AC1, AC2, AC4, `[ASSUMPTION A1]` |
| `src/executor.rs` | `/run` policy enforcement (`DENIED_ARGS`, update routing), permit/lease dispatch, and direct typed `ExecuteBody` JSON serialization (no intermediate `serde_json::Value`). | 274 | ~235 | R5, AC1 |
| `src/worker_protocol.rs` | Public `Frame` / `MessageType` / `ProtocolError` / `read_frame` / `write_frame` APIs backed by generic typed wire helpers (`write_typed_frame` / `read_typed_frame`) avoiding intermediate `serde_json::Value` allocation on resident worker hotpaths. | 198 | ~180 | R2, R5, AC1 |
| `src/main.rs`, `src/routes.rs`, `src/models.rs` | CLI parsing (adding hidden `--check-online-update` alongside `--prepare-online-update`), boot wiring, Axum router/state, and `/run` models. | 501 | ~460 | R4, AC1, AC4 |
| `tests/fixtures/resident_worker_runtime.py` | Existing test fixture; add 1-line `YTDLP_GENERATION_ID == "slow-start-pool"` trigger alongside `worker_id == "slow-start"` for deterministic multi-slot concurrent startup testing (AC3). | *(test fixture)* | *(+1 line)* | AC3, `[ASSUMPTION A2]` |
| **Total Production (`src/*.rs` excl. `#[cfg(test)]`)** | | **5,745** | **<= 5,745 (net non-growth per `review/owner-decisions.md`)** | **AC1** |

---

## §3 Dependency Direction & Cycle Policy

### §3.1 Allowed Dependencies
- `src/process.rs` is a **leaf internal module**: it depends ONLY on `std`, `tokio`, `tempfile`, `process_wrap`, and (`#[cfg(unix)]`) `nix`. It MUST NOT import any other `crate::*` module.
- `src/supervisor.rs` and `src/resident_worker.rs` -> `crate::process`.
- `src/resident_worker.rs` -> `crate::worker_protocol` (using `pub(crate)` typed frame helpers alongside public types).
- `src/resident_worker_pool.rs` -> `crate::resident_worker`.
- `src/resident_worker_manager.rs` -> `crate::resident_worker_pool`, `crate::resident_worker`.
- `src/backend.rs` -> `crate::resident_worker_manager`, `crate::resident_worker_pool`, `crate::resident_worker`, `crate::routes`, `crate::supervisor`.
- `src/online_update.rs` -> `crate::runtime_installer`, `crate::backend`, `crate::routes`, `crate::supervisor`, `crate::models`.
- `src/executor.rs` -> `crate::models`, `crate::routes`, `crate::backend`, `crate::supervisor`.

### §3.2 Forbidden Dependencies & Protected Files
- `src/process.rs` MUST NOT depend on `routes`, `supervisor`, `resident_worker`, `backend`, `executor`, `online_update`, or `runtime_installer`.
- `src/worker_protocol.rs` MUST remain a leaf protocol module (no dependency on `resident_worker`, `process`, or `routes`).
- `src/runtime_installer.rs` MUST remain a leaf module (no dependency on `routes`, `backend`, `supervisor`, or `online_update`).
- `Cargo.toml` and `Cargo.lock` MUST NOT be modified (zero new dependencies).
- Protected files MUST NOT be modified: `worker/ytdlp_worker.py`, `worker/probe_environment.py`, `scripts/ci.py`, `.github/workflows/*`, `tests/process_lifecycle.rs`, `tests/linux_ytdlp_smoke.rs`, `scripts/runtime-ejs-smoke.py`, `scripts/tests/test_runtime_ejs_smoke.py`, `tests/property_query_deserialization.rs`, `tests/property_worker_protocol.rs`, `tests/property_worker_pool.rs`, `tests/test_ytdlp_worker.py`.
- No existing test assertion in `tests/*.rs` or `src/*.rs` may be deleted or weakened (only the explicit probe-count update in `src/runtime_installer.rs:2376,2385-2398` declared under `[ASSUMPTION A1]`).

### §3.3 Cycle Policy
- Pre-existing `routes::AppState` mutual references (`routes <-> executor/backend/online_update/supervisor`) at baseline `9d287cb` remain unchanged. Child 3 introduces **zero** new cycles (`src/process.rs` is a strict leaf).

---

## §4 Detailed Technical Specifications (R1–R5)

### §4.1 R1 — Shared Process Containment & Temp Ownership (`src/process.rs`, `src/supervisor.rs`, `src/resident_worker.rs`)
1. **`src/process.rs` (`mod process;` private in `src/lib.rs`)**:
   - `pub(crate) fn normalize_child_temp_path(path: &Path) -> PathBuf`: strips Windows verbatim `\\?\UNC\` (-> `\\`) and `\\?\` prefixes; identity on non-Windows. Both `supervisor::child_temp_path` and `resident_worker::normalize_child_temp_path` delegate to it (preserving Child 2 inline `property_tests` with zero test rewrites).
   - `pub(crate) fn create_owned_temp_dir(parent: Option<&Path>, prefix: &str) -> io::Result<TempDir>`: builds a prefixed `TempDir` in `parent` (or system temp).
   - `pub(crate) fn close_temp_dir(temp: TempDir) -> Result<(), (PathBuf, io::Error)>`: captures `path = temp.path().to_path_buf()` and invokes `temp.close()`, returning `Err((path, err))` on failure (preserving the directory and surfacing its path).
   - `pub(crate) fn wrap_contained(command: &mut CommandWrap)`: applies `KillOnDrop` + `#[cfg(unix)] ProcessGroup::leader()` + `#[cfg(windows)] JobObject`.
   - `#[cfg(unix)] pub(crate) fn child_pgid(child: &dyn ChildWrapper) -> Option<i32>`: safe `child.id().and_then(|id| i32::try_from(id).ok())`.
   - `#[cfg(unix)] pub(crate) async fn wait_for_group(pgid: i32) -> io::Result<()>`: polls `killpg(Pid::from_raw(pgid), None)` until `Errno::ESRCH`, using **adaptive exponential backoff** starting at `1 ms` and doubling (`1 -> 2 -> 4 -> 8 -> 16 -> 20 ms`, capped at `20 ms`) instead of fixed `20 ms` sleep.
   - `#[cfg(unix)] pub(crate) fn send_sigterm_ignoring_esrch(child: &mut dyn ChildWrapper) -> io::Result<()>`: sends `Signal::SIGTERM`, treating `Errno::ESRCH` as `Ok(())`.
   - `pub(crate) fn start_kill_ignoring_esrch(child: &mut dyn ChildWrapper) -> io::Result<()>`: invokes `child.start_kill()`, treating Unix `Errno::ESRCH` as `Ok(())`.
   - `pub(crate) async fn wait_reaped(child: &mut dyn ChildWrapper, #[cfg(unix)] pgid: i32) -> io::Result<()>`: on Unix awaits `child.inner_mut().wait()` then `wait_for_group(pgid)`; on Windows awaits `child.wait()` (caller invokes ONLY after successful `start_kill` or graceful exit, obeying `process-lifecycle.md §7`).
2. **`src/supervisor.rs`**:
   - Replaces duplicate `child_temp_path`, `wait_for_group`, `CommandWrap` containment setup, temp create/close, and Unix/Windows kill+reap boilerplate with `crate::process::*` calls.
   - Fixes `Resources::drop` (`src/supervisor.rs:77-79`, `[ASSUMPTION A4]`): calls `let path = temp.keep();` unconditionally before `error!(path = %path.display(), ...)` so temp preservation never depends on an enabled tracing subscriber; adds a unit test proving `Resources::drop` preserves `TempDir` even without a tracing subscriber.
   - Preserves `Drain<R>` (with `limit: usize` and `#[cfg(test)] fn with_limit`), `std::mem::forget(child)` on Windows reap timeout (`src/supervisor.rs:356-361`), and all `process-lifecycle.md §4` error codes.
3. **`src/resident_worker.rs`**:
   - Replaces duplicate `RequestTemp` implementation internals, `normalize_child_temp_path`, `wait_for_group`, `CommandWrap` containment setup, and `terminate()` SIGTERM/SIGKILL/reap boilerplate with `crate::process::*` calls.
   - Keeps exact `WORKER_SPAWN_FAILURE`, `WORKER_HANDSHAKE_FAILURE`, `WORKER_PROTOCOL_FAILURE`, `WORKER_OUTPUT_LIMIT`, `WORKER_TIMEOUT`, `WORKER_CANCELLED`, `WORKER_SHUTDOWN_FAILURE`, `WORKER_TERMINATION_FAILURE`, `TEMP_FAILURE`, `TEMP_CLEANUP_FAILURE` codes and `retire_cancelled` CLI-parity `Ok(exit_code = -1)` contract.

### §4.2 R2 — Resident Facade, Pool & Protocol Cleanup (`src/backend.rs`, `src/resident_worker_manager.rs`, `src/resident_worker_pool.rs`, `src/resident_worker.rs`, `src/worker_protocol.rs`)
1. **`src/backend.rs`**:
   - Consolidate `from_config`, `from_config_with_pool_size`, and `from_runtime_config` so `from_config` and `from_config_with_pool_size` are minimal one-expression wrappers around `from_runtime_config` (all three public signatures remain intact for existing callers/tests).
   - Remove redundant duplicate `info!` completion logging inside `reside()` (keep the single authoritative structured `info!` emitted at `reside` completion carrying `request_id`, `backend`, `generation_id`, `capacity`, `queue_ms`, `supervisor_ms`, `result`, `success`) and trim repetitive comment prose.
2. **`src/resident_worker_manager.rs`**:
   - Streamline delegating methods and concise rustdoc while keeping every public type, variant, and method (`for_config`, `for_pool_size`, `pool`, `ensure_started`, `generation_id`, `worker_id`, `start`, `execute`, `execute_with_timeout`, `status`, `shutdown`, `dispatch_for_test`) 100% intact.
3. **`src/resident_worker_pool.rs`**:
   - Deduplicate `dispatch_with_cancellation` and `dispatch_unbounded` via private `dispatch_inner(request_id, args, deadline: Option<Instant>, budget: ExecutionBudget, cancel: CancellationToken)`.
   - Extract `PoolSlot::set_retired_reason(&self, reason: Option<&'static str>)` and `PoolCore::retire_slot(&self, slot_index: usize, reason: &'static str, cancelled: bool)` shared by `ResidentWorkerPool::settle` and `SlotLease::drop`.
   - Trim redundant historical `design.md section X` narrative comments (~150–180 lines) while preserving concise invariant comments (armed-before-scan, TOCTOU closure, put-back-iff-healthy, cancellation settlement).
4. **`src/resident_worker.rs` & `src/worker_protocol.rs`**:
   - Add concise private helpers in `resident_worker.rs` (`err(code)` mapping, `send_frame`, `recv_expected_frame`) eliminating ~25 repeated `.map_err(|error| ResidentWorkerError::new(...))` blocks.
   - Preserve every `MessageType` variant and `ProtocolError` variant (all 9 `MessageType` variants and 8 `ProtocolError` variants are exercised by `tests/property_worker_protocol.rs`).

### §4.3 R3 — Boot & Runtime-Installer Performance (`src/runtime_installer.rs`)
1. **Eliminate redundant `probe_environment` cold-starts (`AC2`, `[ASSUMPTION A1]`)**:
   - Add pure-Rust `preferred_base_python(root: &Path, recorded: &RuntimePlan) -> Option<PathBuf>`: when `recorded.python_request == plan.python_request`, reads `recorded.environment["base_executable"]` and `recorded.environment["base_prefix"]`, verifies `base_executable` is an existing file and both canonicalized paths lie strictly outside `root.join("runtime")` and `root.join("staging")` (matching `worker/probe_environment.py:30-35`). Zero Python subprocess spawned.
   - Extend `validate_runtime` signature with `pre_probed: Option<&JsonValue>`:
     - When `pre_probed` is `Some(observed)`: verifies `observed == &plan.environment` and extracts/validates `site_packages` containment without spawning a duplicate Python probe.
     - When `pre_probed` is `None`: invokes real `probe_environment(root, directory, &plan.yt_dlp_version)` and validates `observed == plan.environment` + `site_packages`.
   - Call sequence in `install_candidate`:
     - **Warm-boot reuse** (`request_identity(&plan) == request_identity(recorded)`): invokes `validate_runtime(&root, &destination, &plan, &runtime_id, &worker_hash, None)` directly (which verifies manifest, artifact/binary/worker hashes, and required paths BEFORE running `probe_environment`) -> **1 probe total** (down from 2).
     - **Cold install / repair / online update**:
       1. After `prepare_environment`, runs **Probe #1**: `plan.environment = probe_environment(&root, &staging.path, &plan.yt_dlp_version)?;`.
       2. Writes `manifest.json` in a **single pass** (passing `online_from.or(persisted_from)` directly into `write_manifest` instead of writing, re-reading, and rewriting the manifest).
       3. Pre-publication `validate_runtime(&root, &staging.path, &plan, &runtime_id, &worker_hash, Some(&plan.environment))` verifies manifest, all file hashes, required paths, and `site_packages` with **0 redundant probes**.
       4. Post-publication `publish(...)` invokes `validate_runtime(&staging.root, destination, plan, runtime_id, worker_hash, None)` -> **Probe #2** (real post-publication verification at final `destination`).
     - **Total probes**: **1** on warm reuse (was 2), **2** on cold install / repair / update (was 3–4).
   - Update `embedded_worker_identity_replaces_same_path_and_disarms_guard` (`src/runtime_installer.rs:2376,2385-2398`) per `[ASSUMPTION A1]` to assert `probes.len() == 2` (`(0..5)` replies = 3 uv + 2 probes: `probes[0]` = staging, `probes[1]` = installed) while keeping all argument/canonical-root assertions intact, and add a new unit test asserting warm-boot reuse executes `probes.len() == 1`.
2. **Streaming SHA-256 & single-pass binary copy (`AC2`)**:
   - Replace `fs::read(path)` in `verify_file(path, expected)` (`src/runtime_installer.rs:1846`) with streaming `File::open(path)` + `let mut hasher = Sha256::new(); std::io::copy(&mut file, &mut hasher)?;` + hex comparison (constant stack buffer, zero ~30 MB heap `Vec<u8>`).
   - In `prepare_staging` (`src/runtime_installer.rs:1261-1268`), copy `artifacts/<binary>` to `bin/<binary>` using a single streaming `copy_and_verify(&src, &dst, &binary.sha256)` loop (reading 64 KiB chunks, writing to `dst`, updating `Sha256` on the written bytes, flushing, and checking the digest) instead of `fs::copy` followed by a redundant full-file re-read.
3. **Deduplication inside `src/runtime_installer.rs` (`AC1`)**:
   - Add `RuntimeErrorCode::err(self, message: impl fmt::Display) -> RuntimeInstallError` helper replacing ~100 multi-line `RuntimeInstallError::new(RuntimeErrorCode::..., ...)` expressions.
   - Extract `create_staging_subdir(parent, name)` helper replacing 3 duplicated `create_dir_all` blocks in `prepare_staging`.
   - Consolidate `write_manifest` to accept `online_update_from: Option<&str>` directly, removing the duplicate read-modify-rewrite block in `install_candidate` (`src/runtime_installer.rs:317-327`).
   - Extract `fetch_latest_pypi_version() -> Result<(u32, u32, u32)>` shared by `prepare_online_update` and `check_online_update`.

### §4.4 R4 — Concurrent Pool Startup & Zero-Downtime No-Op Online Update (`src/resident_worker_pool.rs`, `src/online_update.rs`, `src/runtime_installer.rs`, `src/main.rs`)
1. **Concurrent `ResidentWorkerPool::start()` (`AC3`, `[ASSUMPTION A2]`)**:
   - Collect all slots where `!slot.has_worker.load(Ordering::Acquire)`.
   - Spawn one `tokio::spawn(async move { (index, worker_id, ResidentWorker::start(config).await) })` task per unstarted slot (zero new Cargo deps).
   - Await **every** `JoinHandle` in index order (so no sibling `ResidentWorker::start` future is ever abandoned mid-handshake, and the first error in deterministic slot-index order is preserved).
   - If ALL succeeded: store each worker into `slot.worker`, set `slot.has_worker.store(true, Ordering::Release)`, and call `self.core.wake.notify_waiters()`.
   - If ANY failed (or panicked): shut down ALL newly started `Ok(worker)` instances concurrently via `tokio::spawn(worker.shutdown())`, await every shutdown handle (logging warnings on shutdown error), leave every newly attempted slot at `Absent` (`has_worker = false`, `retired_reason = None`), and return `Err(WORKER_SPAWN_FAILURE)` formatted as `slot {worker_id}: {error}`.
   - **Verification test (`AC3`)**: Add `pool_starts_slots_concurrently_and_cleans_up_on_concurrent_failure` in `tests/resident_worker_pool.rs`:
     - Uses `generation_id = "slow-start-pool"` (2.0s hello delay per slot in `tests/fixtures/resident_worker_runtime.py`) with `capacity = 3`, asserting `pool.start().await` succeeds in `< 4.5s` (proving concurrency vs `>= 6.0s` serial) and all 3 slots are `Idle`.
     - Existing `partial_start_failure_shuts_down_already_started_slots` (`tests/resident_worker_pool.rs:1076`) continues to prove partial-start cleanup leaves zero live workers and `SlotState::Absent`.
2. **Zero-downtime no-op `/run --update` (`AC4`, `[ASSUMPTION A3]`)**:
   - In `src/runtime_installer.rs`: add `pub struct OnlineUpdateCheck { pub current_version: String, pub latest_version: String, pub update_available: bool }` and `pub async fn check_online_update(config: RuntimeConfig) -> Result<OnlineUpdateCheck>`:
     - Validates config (rejects `plan_path.is_some()`), reads `root/runtime/manifest.json` -> `current_version`, fetches PyPI latest via `fetch_latest_pypi_version()`, computes `update_available = latest > current`, and formats `latest_version` (`{:04}.{:02}.{:02}`).
   - In `src/main.rs`: add hidden CLI flag `#[arg(long, hide = true)] check_online_update: bool` alongside `prepare_online_update`, running `check_online_update(runtime_config(&cli)).await?` and printing JSON to stdout.
   - In `src/online_update.rs`:
     - Extract `stop_resident_backend(backend: &Backend, root: &AppState) -> Result<(), Failure>` replacing the 5 copy-pasted shutdown blocks in `update()`.
     - Extract shared `run_installer_subcommand(&self, flag: &str, root: &Arc<AppState>, duration: Duration, reply: &mut oneshot::Sender<Reply>) -> Reply` used by both `--check-online-update` and `--prepare-online-update` (full CLI supervisor containment of `curl` and `uv`).
     - In `OnlineUpdater::update` -> private `update_with_checker(root, duration, reply, checker)`:
       1. Reject `unsupported_reason` immediately (existing behavior).
       2. Check `self.config.runtime.libs_dir.join("runtime").join("manifest.json").is_file()`. When present, invoke `checker(&root, duration.saturating_sub(started.elapsed()), reply).await` **BEFORE** acquiring `self.active.write()` and **BEFORE** stopping any resident workers:
          - If check returns `Ok(check)` with `!check.update_available`: immediately return `Ok(RunResponse { exit_code: 0, stdout: format!("yt-dlp {} is already up to date.\n", check.current_version), stderr: String::new() })` — **zero write lock, zero worker stop/restart, zero request blocking**.
          - If check fails cleanly (`Err(RunResponse)` e.g. PyPI error or timeout/interrupted): return `Ok(response)` immediately **without stopping healthy workers**.
          - If supervisor containment failed (`Err(Failure)`): `root.begin_shutdown(); return Err(failure);`.
          - If `check.update_available == true`: proceed to acquire `timeout(remaining, self.active.write())`. Once holding `active`, re-check `stable_version(&check.latest_version) <= stable_version(&active.version)` (closing any concurrent-update race: if already updated while waiting, return `"yt-dlp {} is already up to date.\n"` without stopping workers!). Otherwise stop resident workers -> run `--prepare-online-update` -> bounded activate -> `finish_online_update` (unchanged rollback/recovery guarantees).
       3. When `manifest.json` does not exist (e.g., `update_timeout_waits_for_request_lease_without_stopping_backend` with uncreated `libs_dir`): skip the pre-lock check and enter `timeout(duration, self.active.write())` directly.
   - **Verification tests (`AC4`)**:
     - Unit test in `src/online_update.rs`: starts a real `ResidentWorkerManager` (`tests/fixtures/resident_worker_runtime.py`), records the active worker's PID, holds a concurrent `let _reader = updater.active.read().await;` lease, invokes `update_with_checker` with a deterministic up-to-date `OnlineUpdateCheck { current_version: "2026.10.26", latest_version: "2026.10.26", update_available: false }`, and asserts `exit_code == 0`, stdout `"yt-dlp 2026.10.26 is already up to date.\n"`, same worker PID before and after, `retires == 0`, `replacements == 0`, and worker still serves subsequent requests.
     - Unit test in `src/runtime_installer.rs`: tests `check_online_update` offline via existing `tests::inject` verifying `update_available == false` when PyPI latest `<=` installed and `true` when PyPI latest `>` installed.

### §4.5 R5 — Request Hotpath Allocation Reduction (`src/executor.rs`, `src/worker_protocol.rs`, `src/resident_worker.rs`)
1. **`src/executor.rs`**:
   - Define private `#[derive(Serialize)] #[serde(untagged)] enum ExecuteBody { Run(RunResponse), Error(ErrorResponse) }`.
   - Change `failure(...)` and both `Ok(Ok(response))` branches (`src/executor.rs:143,230,260-272`) to return `(StatusCode, Json<ExecuteBody>)` directly instead of `Json(serde_json::json!(...))`, eliminating the intermediate `serde_json::Value` DOM allocation (up to 20 MiB saved per large response) while producing byte-identical JSON wire output.
2. **`src/worker_protocol.rs` & `src/resident_worker.rs`**:
   - Keep `pub struct Frame`, `pub enum MessageType`, `pub enum ProtocolError`, `pub async fn write_frame`, and `pub async fn read_frame` signatures and semantics 100% unchanged.
   - Add `pub(crate) async fn write_typed_frame<W, P: Serialize>(writer: &mut W, message_type: MessageType, request_id: &str, payload: &P) -> Result<(), ProtocolError>` using a private borrowed serializer envelope `#[derive(Serialize)] struct OutgoingFrame<'a, P> { protocol_version: u32, message_type: MessageType, request_id: &'a str, payload: &'a P }` (`write_frame` delegates to `write_typed_frame` after `frame.validate()?`). Eliminates intermediate `serde_json::json!(...)` `Value` trees on every `Run`, `Ready`, `Cancel`, and `Shutdown` frame!
   - Add `pub(crate) async fn read_typed_frame<R, P: DeserializeOwned>(reader: &mut R) -> Result<Option<TypedFrame<P>>, ProtocolError>` sharing the exact length-prefix/truncation/size-limit reader with `read_frame` (`read_frame` delegates to `read_typed_frame::<R, Value>`).
   - In `resident_worker::execute_inner`, deserialize the worker reply directly from the wire JSON bytes into a typed `#[derive(Deserialize)] #[serde(untagged)] enum RunReplyPayload { Result(ResultPayload), Error(ErrorPayload), Other(serde_json::Value) }` via `read_typed_frame`, eliminating the 10–20 MiB intermediate `serde_json::Value` DOM allocation on every resident request result! (Strictly preserves `deny_unknown_fields` on `ResultPayload` and `ErrorPayload`, `MessageType` matching, `validate_request_id`, and `MAX_RESULT_STREAM_BYTES` enforcement!)

---

## §5 Assumptions Requiring Owner Review

All design decisions trace to `prd.md` R1–R5 / AC1–AC6 or `.trellis/spec/wrapper/backend/*.md`, except the following explicit assumptions:

- **`[ASSUMPTION A1]`**: Existing unit test `embedded_worker_identity_replaces_same_path_and_disarms_guard` (`src/runtime_installer.rs:2376,2385-2398`) currently hardcodes the pre-optimization probe count `probes.len() == 4` and `(0..7)` injected replies. Updating it to `probes.len() == 2` and `(0..5)` replies (`probes[0]` = staging, `probes[1]` = post-publication installed) while preserving every argument/canonical-root assertion is required to satisfy `prd.md` AC2 ("probe count drops from 4 to <= 2 (verified by unit test)").
- **`[ASSUMPTION A2]`**: Concurrent `ResidentWorkerPool::start()` uses `tokio::spawn` (already in `tokio` `full`) instead of adding the `futures` crate, keeping `Cargo.toml` and `Cargo.lock` untouched. `tests/fixtures/resident_worker_runtime.py` adds a 1-line additive `or os.environ.get("YTDLP_GENERATION_ID") == "slow-start-pool"` branch on line 58 so multi-slot pools (`worker-1..worker-N`) can exercise the 2.0s slow-start delay thread-safely for AC3 without mutating global env vars.
- **`[ASSUMPTION A3]`**: Pre-lock PyPI version check (`--check-online-update`) runs only when `libs_dir/runtime/manifest.json` exists (preserving existing `update_timeout_waits_for_request_lease_without_stopping_backend` which uses an uncreated `libs_dir`). `OnlineUpdater::update` delegates to a private monomorphized `update_with_checker` helper so AC4 is deterministically tested offline with real resident workers and an active concurrent read lease, with zero `#[cfg(test)]` production branches.
- **`[ASSUMPTION A4]`**: AC1 production LOC is measured mechanically as lines in `src/*.rs` excluding `#[cfg(test)]` / `#[cfg(all(test, ...))]` items/modules against baseline `9d287cb` (5,745 lines). Per `review/owner-decisions.md` (2026-12-25), because R1/R3/R4/R5 add ~440 lines of new concurrency/streaming/fast-path infrastructure while retaining 100% of existing features and public APIs, AC1 requires verified structural deduplication (`src/process.rs` shared containment/temp, unified `dispatch_inner`/`retire_slot`, unified `stop_resident_backend`, consolidated `from_config*`/logs) with net non-growth (`<= 5,745` prod lines, zero new Cargo dependencies, readable `rustfmt`-formatted code). Also includes the 1-line hardening fix in `src/supervisor.rs:78` (`Resources::drop` evaluates `let path = temp.keep();` unconditionally before `tracing::error!`) closing the latent Child 2 baseline observation.

---

## §6 Error Handling, Invariants & Performance Verification

- **All Child 1 invariants preserved**: `DENIED_ARGS` boot fail-fast & `optparse` prefix/`--` closure; `update_requested` short clusters & prefixes; armed-before-scan `Notify` in `ResidentWorkerPool`; `shutting_down` TOCTOU closure; `CancellationToken` cooperative cancel + bounded reap; `TEMP_CLEANUP_FAILURE` / `WORKER_TERMINATION_FAILURE` closing admission; `unique_retired_path`; bounded `start_backend_bounded`; `worker/ytdlp_worker.py` untouched.
- **All Child 2 property suites preserved**: All 7 R1–R7 property/stateful suites remain untouched and green, with `failure_persistence: None` and zero `proptest-regressions/` artifacts.
- **Mechanical LOC check**: Verified in Stage 5 via Python AST/brace-balanced counter script comparing `src/*.rs` prod LOC vs baseline `9d287cb` (`5,745` lines), recorded in `review/implement-progress.md`.
- **CI gates**: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`, `cargo build --locked --release`, `python -m unittest tests.test_ytdlp_worker -v`, and `python scripts/ci.py script-tests` (including `test_runtime_ejs_smoke.py`).

---

## §7 Files & Line-Ending Discipline (Windows)

- All edited/created Rust, Python, and Markdown files MUST preserve LF (`\n`) line endings.
- All review JSON artifacts MUST be written UTF-8 without BOM.

---

## §8 Acceptance Criteria Traceability Matrix

| AC / Req | Landing Point in `design.md` | Concrete Verification Artifact | Gate Command |
|---|---|---|---|
| **AC1** (Structural dedup, net non-growth `<= 5,745` prod lines per `review/owner-decisions.md`, zero removed features) | `§1`, `§2`, `[ASSUMPTION A4]` | Apples-to-apples per-file prod LOC comparison table (`9d287cb`: 5,745 -> `<= 5,745`) in `review/implement-progress.md`; `Cargo.toml`/`Cargo.lock` diff empty | Python prod-LOC audit + `cargo build --locked --release` |
| **AC2 / R3** (Probe count 4 -> <= 2; streaming `verify_file`) | `§4.3`, `[ASSUMPTION A1]` | `src/runtime_installer.rs`: updated `embedded_worker_identity_replaces_same_path_and_disarms_guard` (`probes.len() == 2`), new warm-reuse probe test (`probes.len() == 1`), streaming `io::copy` into `Sha256` in `verify_file` + `copy_and_verify` | `cargo test --locked --lib runtime_installer::tests` |
| **AC3 / R4a** (Concurrent `ResidentWorkerPool::start()` + partial failure cleanup) | `§4.4 #1`, `[ASSUMPTION A2]` | `tests/resident_worker_pool.rs`: new `pool_starts_slots_concurrently_and_cleans_up_on_concurrent_failure` (`capacity = 3`, `slow-start-pool` 2.0s delay completing `< 4.5s`) + existing `partial_start_failure_shuts_down_already_started_slots` | `cargo test --locked --test resident_worker_pool` |
| **AC4 / R4b** (Zero-downtime no-op `/run --update`, same PIDs, no request blocking) | `§4.4 #2`, `[ASSUMPTION A3]` | `src/online_update.rs`: new `noop_update_keeps_resident_workers_and_never_blocks_readers` (real worker PID before == after while holding `active.read().await`, `retires == 0`); `src/runtime_installer.rs`: new `check_online_update` unit test | `cargo test --locked --lib online_update::tests` & `runtime_installer::tests` |
| **R1** (Process/temp dedup + adaptive `wait_for_group`) | `§4.1`, `[ASSUMPTION A4]` | `src/process.rs` shared by `src/supervisor.rs` & `src/resident_worker.rs`; `Resources::drop` subscriber-independent preservation test | `cargo test --locked --lib supervisor` & `--test process_lifecycle` |
| **R2** (Facade/pool/protocol cleanup) | `§4.2` | `src/backend.rs`, `src/resident_worker_manager.rs`, `src/resident_worker_pool.rs`, `src/resident_worker.rs`, `src/worker_protocol.rs` | `cargo test --locked --test resident_backend --test resident_worker_manager --test backend_contract` |
| **R5** (Hotpath direct JSON & typed protocol frames) | `§4.5` | `src/executor.rs` (`ExecuteBody`, zero `serde_json::json!`), `src/worker_protocol.rs` (`write_typed_frame` / `read_typed_frame`), `src/resident_worker.rs` (`RunReplyPayload`) | `cargo test --locked --test run_contract --test property_worker_protocol --test property_worker_pool` |
| **AC5** (All Child 1, Child 2, existing tests pass with zero weakened assertions) | `§3.2`, `§6`, `[ASSUMPTION A1]` | Protected files unchanged (`git diff --name-only 9d287cb`); all suites green | `cargo test --locked` + `python scripts/ci.py script-tests` |
| **AC6** (Full Windows & Linux CI gates) | `§6`, `§7` | All 6 Windows gates green + clean LF/UTF-8 hygiene (Linux CI verified on push/PR) | `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`, `cargo build --locked --release`, `python -m unittest tests.test_ytdlp_worker -v`, `python scripts/ci.py script-tests` |

---

## §9 Non-Goals

- Do NOT remove online updates, schema-2 offline plans, CLI backend, resident worker pool, or `ResidentWorkerManager` public APIs to chase an arbitrary 50% LOC target.
- Do NOT change external HTTP routes, JSON field names, status codes, CLI flags (other than the hidden internal `--check-online-update` mirroring `--prepare-online-update`), or error codes.
- Do NOT add video/URL response caching across distinct user requests.
- Do NOT add new Cargo crates or modify `Cargo.toml` / `Cargo.lock`.
- Do NOT edit `worker/ytdlp_worker.py`, `worker/probe_environment.py`, `scripts/ci.py`, `.github/workflows/*`, `tests/process_lifecycle.rs`, `tests/linux_ytdlp_smoke.rs`, `scripts/runtime-ejs-smoke.py`, or `scripts/tests/test_runtime_ejs_smoke.py`.
