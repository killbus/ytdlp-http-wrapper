# Implementation Progress: 12-23-dedup-and-hotpath-perf

## Stage 1 — R1 Shared `src/process.rs`, `src/supervisor.rs`, `src/resident_worker.rs`
- Created strict private leaf `src/process.rs` (zero `crate::*` imports) registered via `mod process;` in `src/lib.rs`: `normalize_child_temp_path`, `create_owned_temp_dir`, `close_temp_dir`, `wrap_contained`, Unix `child_pgid`, adaptive `1 ms -> 20 ms` `wait_for_group`, `send_sigterm_ignoring_esrch`, `start_kill_ignoring_esrch`, and `wait_reaped`.
- Refactored `src/supervisor.rs` to delegate to `crate::process::*`; fixed `Resources::drop` to execute `let path = temp.keep();` unconditionally before `tracing::error!` (`[ASSUMPTION A4]`), verified by new `resources_drop_preserves_temp_dir_without_subscriber` unit test.
- Refactored `src/resident_worker.rs` to delegate path normalization, `RequestTemp`, `CommandWrap` containment, and `terminate()` to `crate::process::*` and unified error/frame helpers (`811 -> 505` prod lines, `-306`).

## Stage 2 — R5 Hotpath, R2 Facade/Pool Dedup, R4a Concurrent Pool Startup (AC3)
- `src/executor.rs`: replaced `Json(serde_json::json!(...))` with private `#[derive(Serialize)] #[serde(untagged)] enum ExecuteBody` and preserved `pub async fn execute(...) -> impl IntoResponse` (`274 -> 223` prod lines, `-51`).
- `src/worker_protocol.rs` & `src/resident_worker.rs`: added `pub(crate)` `TypedFrame<P>`, `write_typed_frame`, and `read_typed_frame` backing public `write_frame`/`read_frame`; `resident_worker::execute_inner` deserializes replies directly into `RunReplyPayload` without intermediate `serde_json::Value` DOM trees.
- `src/backend.rs` & `src/resident_worker_manager.rs`: preserved all public constructors and APIs, merged duplicate `reside()` completion `info!` into one structured log, tightened delegators and narrative comments (`backend.rs` `364 -> 287`, `-77`; `resident_worker_manager.rs` `126 -> 111`, `-15`).
- `src/resident_worker_pool.rs`: deduplicated `dispatch_inner`, shared `PoolCore::retire_slot` + `PoolSlot::set_retired_reason`, trimmed redundant historical comments, and upgraded `ResidentWorkerPool::start()` to concurrent `tokio::spawn` with concurrent partial-start cleanup (`831 -> 714`, `-117`).
- `tests/fixtures/resident_worker_runtime.py` (+1 line `slow-start-pool`) & `tests/resident_worker_pool.rs`: added AC3 test `pool_starts_slots_concurrently_and_cleans_up_on_concurrent_failure` (capacity 3 × 2s handshakes completing `< 4.5s`, plus concurrent failure cleanup).

## Stage 3 — R3 Probe Reduction, Streaming SHA-256 & Installer Dedup (AC2)
- `src/runtime_installer.rs`:
  - Added pure-Rust `preferred_base_python(root, recorded)` (validates canonical `base_executable` & `base_prefix` outside `root/runtime` and `root/staging` with zero Python spawn).
  - Added `pre_probed: Option<&JsonValue>` to `validate_runtime` so warm-boot reuse runs **1** probe (was 2) and cold install/repair/update runs **2** probes (`staging` once + post-publication `destination` once; was 4).
  - Replaced `fs::read` in `verify_file` with streaming `File::open` + `std::io::copy(&mut file, &mut HashWriter(Sha256::new()))`; added single-pass streaming `copy_and_verify` for binary staging.
  - Added `RuntimeErrorCode::err`, `create_staging_subdir`, single-pass `write_manifest(..., online_update_from)`, `fetch_latest_pypi_version`, `pub(crate) fn stable_version`, `pub struct OnlineUpdateCheck`, and `pub async fn check_online_update`.
  - Updated `embedded_worker_identity_replaces_same_path_and_disarms_guard` per `[ASSUMPTION A1]` (`probes.len() == 2`, `(0..5)` replies, preserving all arg/root checks), and added `warm_boot_reuse_probes_the_destination_once` (`probes.len() == 1`) and `check_online_update_compares_pypi_latest_against_installed_pin`.

## Stage 4 — R4b Zero-Downtime No-Op Online Update (AC4)
- `src/main.rs`: added hidden `--check-online-update` CLI flag invoking `runtime_installer::check_online_update`.
- `src/online_update.rs`: extracted `stop_resident_backend` (replacing 5 duplicated shutdown blocks) and `run_installer_subcommand`, added pre-lock version check via `update_with_checker` (skipping write lock and worker stop when already up to date, re-checking version after acquiring write lock to close concurrent-update races, preserving lease-first behavior when `manifest.json` is absent).
- Added offline deterministic AC4 test `noop_update_keeps_resident_workers_and_never_blocks_readers` (real Python worker PID identical before/after while holding `active.read().await`, `retires == 0`, `replacements == 0`).

## Stage 5 — Apples-to-Apples AC1 Prod LOC Audit & Full Windows Verification Gates

Measured with the same brace-balanced Python counter script on baseline `9d287cb` vs final working tree (`src/*.rs` excluding `#[cfg(test)]` / `#[cfg(all(test, ...))]`):

| File | Base Total | Cur Total | Delta | Base Non-Blank | Cur Non-Blank | Base Code | Cur Code |
|---|---:|---:|---:|---:|---:|---:|---:|
| `backend.rs` | 364 | 287 | -77 | 344 | 268 | 269 | 231 |
| `executor.rs` | 274 | 223 | -51 | 259 | 208 | 239 | 198 |
| `lib.rs` | 11 | 12 | +1 | 11 | 12 | 11 | 12 |
| `main.rs` | 348 | 357 | +9 | 314 | 323 | 304 | 313 |
| `models.rs` | 20 | 20 | 0 | 17 | 17 | 17 | 17 |
| `online_update.rs` | 383 | 463 | +80 | 363 | 437 | 340 | 396 |
| `process.rs` | 0 | 129 | +129 | 0 | 115 | 0 | 96 |
| `resident_worker.rs` | 811 | 505 | -306 | 751 | 474 | 703 | 463 |
| `resident_worker_manager.rs` | 126 | 111 | -15 | 110 | 95 | 83 | 82 |
| `resident_worker_pool.rs` | 831 | 714 | -117 | 791 | 674 | 562 | 554 |
| `routes.rs` | 133 | 133 | 0 | 120 | 120 | 116 | 116 |
| `runtime_installer.rs` | 1,842 | 1,842 | 0 | 1,749 | 1,738 | 1,705 | 1,683 |
| `supervisor.rs` | 404 | 360 | -44 | 382 | 339 | 369 | 324 |
| `worker_protocol.rs` | 198 | 300 | +102 | 184 | 277 | 181 | 269 |
| **TOTAL** | **5,745** | **5,456** | **-289 (-5.0%)** | **5,395** | **5,097 (-5.5%)** | **4,899** | **4,754 (-3.0%)** |

Per `review/owner-decisions.md` (2026-12-25), AC1 net non-growth (`5,456 <= 5,745`, -5.0% total / -5.5% non-blank / -3.0% pure code) and structural deduplication are met with zero new Cargo dependencies, zero removed features, and readable `rustfmt`-formatted code.

### Verification Gates (Windows)
- `cargo fmt --check`: PASS
- `cargo clippy --locked --all-targets -- -D warnings`: PASS
- `cargo test --locked`: PASS
- `cargo build --locked --release`: PASS
- `python -m unittest tests.test_ytdlp_worker -v`: PASS
- `python scripts/ci.py script-tests`: PASS (37 OK incl. `test_runtime_ejs_smoke.py`)
- Hygiene: 0 CRLF, JSON UTF-8 without BOM, 0 `proptest-regressions/`, 0 edits to `Cargo.toml`/`Cargo.lock` or any protected file.
