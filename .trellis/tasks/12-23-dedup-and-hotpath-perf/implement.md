# Implementation Plan: 12-23-dedup-and-hotpath-perf

Execute stages in strict order against locked `design.md` and `BASE_COMMIT` (recorded in `approval.md`). After each stage, append concise verification notes to `review/implement-progress.md` and run the targeted gate before advancing.

## Stage 1 — R1: Shared `src/process.rs`, `src/supervisor.rs`, and `src/resident_worker.rs` containment/temp dedup
- Create private leaf `src/process.rs` and register `mod process;` in `src/lib.rs` (no `crate::*` imports in `src/process.rs`).
- Implement `normalize_child_temp_path`, `create_owned_temp_dir`, `close_temp_dir`, `wrap_contained`, Unix `child_pgid`, adaptive `1 ms -> 20 ms` `wait_for_group`, `send_sigterm_ignoring_esrch`, `start_kill_ignoring_esrch`, and `wait_reaped`.
- Refactor `src/supervisor.rs` to delegate path/temp/containment/reap to `crate::process`, fix `Resources::drop` (`let path = temp.keep();` unconditionally before `tracing::error!`), and add unit test verifying preservation without a tracing subscriber.
- Refactor `src/resident_worker.rs` to delegate path/temp/containment/reap to `crate::process` and extract concise error/frame helpers.
- Gate: `cargo test --locked --lib supervisor --lib resident_worker` + `cargo test --locked --test process_lifecycle` + `cargo clippy --locked --all-targets -- -D warnings`.

## Stage 2 — R5 & R2: Hotpath JSON/Protocol & Facade/Pool Dedup + Concurrent Pool Startup (R4a / AC3)
- `src/executor.rs`: replace `Json(serde_json::json!(...))` with direct `Json(ExecuteBody::Run(..))` / `Json(ExecuteBody::Error(..))`.
- `src/worker_protocol.rs` & `src/resident_worker.rs`: add `pub(crate)` `write_typed_frame` and `read_typed_frame` backing `write_frame` / `read_frame`, and deserialize `execute_inner` replies directly into `RunReplyPayload` (zero 10–20 MiB intermediate `serde_json::Value`).
- `src/backend.rs` & `src/resident_worker_manager.rs`: consolidate `from_config*` constructors, remove duplicate `reside()` completion log, streamline delegators and comments without changing public APIs.
- `src/resident_worker_pool.rs`: deduplicate `dispatch_inner`, share `PoolCore::retire_slot` & `PoolSlot::set_retired_reason`, trim redundant historical narrative comments, and upgrade `ResidentWorkerPool::start()` to concurrent `tokio::spawn` with concurrent partial-start cleanup.
- `tests/fixtures/resident_worker_runtime.py` + `tests/resident_worker_pool.rs`: add 1-line `YTDLP_GENERATION_ID == "slow-start-pool"` slow-start trigger and add AC3 test `pool_starts_slots_concurrently_and_cleans_up_on_concurrent_failure`.
- Gate: `cargo test --locked --test run_contract --test backend_contract --test resident_backend --test resident_worker_manager --test resident_worker_pool --test property_worker_protocol --test property_worker_pool`.

## Stage 3 — R3: `src/runtime_installer.rs` Probe Reduction, Streaming SHA-256 & Dedup (AC2)
- Implement `preferred_base_python(root, recorded)` in pure Rust (zero Python cold-start).
- Add `pre_probed: Option<&JsonValue>` to `validate_runtime` so warm-boot reuse runs **1** probe and cold install/repair/update runs **2** probes (`staging` once + post-publication `destination` once).
- Replace `fs::read` in `verify_file` with streaming `File::open` + `std::io::copy(&mut file, &mut hasher)` into `Sha256`; implement single-pass streaming `copy_and_verify` in `prepare_staging`.
- Consolidate `write_manifest` (accepting `online_update_from: Option<&str>`), `RuntimeErrorCode::err`, `create_staging_subdir`, and `fetch_latest_pypi_version` + `check_online_update`.
- Update `embedded_worker_identity_replaces_same_path_and_disarms_guard` per `[ASSUMPTION A1]` (`probes.len() == 2`, `(0..5)` replies), and add unit tests for warm-boot 1-probe reuse and `check_online_update`.
- Gate: `cargo test --locked --lib runtime_installer` + `cargo test --locked --test runtime_install`.

## Stage 4 — R4b: Zero-Downtime No-Op `/run --update` (`src/main.rs`, `src/online_update.rs`, AC4)
- Add hidden `--check-online-update` CLI flag in `src/main.rs`.
- In `src/online_update.rs`: extract `stop_resident_backend` (replacing 5 duplicate blocks) and `run_installer_subcommand`, add pre-lock check via `update_with_checker` (skipping write lock and worker stop when `update_available == false`, and re-checking version after acquiring write lock to close concurrent-update races).
- Add offline deterministic AC4 unit test `noop_update_keeps_resident_workers_and_never_blocks_readers` proving identical PID before/after, `retires == 0`, `replacements == 0`, and success while a concurrent `active.read().await` lease is held.
- Gate: `cargo test --locked --lib online_update` + `cargo test --locked --bin ytdlp-http-wrapper`.

## Stage 5 — AC1 LOC Verification, Full Gates & Handoff
- Measure exact production LOC across `src/*.rs` (excluding `#[cfg(test)]`) vs baseline `9d287cb` (5,745 lines) and record the per-file table in `review/implement-progress.md` verifying `>= 20%` reduction (`<= 4,596` lines, targeting 25–35%).
- Verify zero edits to protected files (`Cargo.toml`, `Cargo.lock`, `worker/*`, `scripts/*`, `.github/*`, protected tests), LF-only endings, UTF-8 without BOM JSON, and zero `proptest-regressions/` files.
- Run ALL 6 Windows gates:
  1. `cargo fmt --check`
  2. `cargo clippy --locked --all-targets -- -D warnings`
  3. `cargo test --locked`
  4. `cargo build --locked --release`
  5. `python -m unittest tests.test_ytdlp_worker -v`
  6. `python scripts/ci.py script-tests`
- Write `.trellis/tasks/12-23-dedup-and-hotpath-perf/review/responses.json` (UTF-8 without BOM, LF).
