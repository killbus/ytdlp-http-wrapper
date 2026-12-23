# Deduplicate process/temp/resident layers and optimize boot/update/hotpath

## Goal

Safely reduce production code size by **~25–35%** without removing any existing
feature or weakening any contract, and eliminate verified latency bottlenecks in
runtime installation, worker pool startup, online updates, and request dispatch.

## Dependencies

- Must execute **after** Child 1 (`12-23-invariants-and-concurrency-fixes`) and
  Child 2 (`12-23-history-bug-property-tests`) are completed and committed, so
  the full property-test and concurrency-test net guards every refactor.

## Requirements

- **R1 (Process containment & temp ownership deduplication)**:
  - Extract shared process-group/JobObject spawn, SIGTERM→grace→SIGKILL→reap,
    and `wait_for_group` (with adaptive 1 ms -> 20 ms backoff instead of fixed
    20 ms sleep) shared by `supervisor.rs` and `resident_worker.rs`.
  - Unify per-request owned `TempDir` creation, Windows `\\?\` normalization,
    and explicit `close()` error reporting between CLI and resident paths.
- **R2 (Resident facade & protocol cleanup without breaking public contracts)**:
  - Consolidate `Backend::from_config*` telescoping constructors and streamline
    `ResidentWorkerManager` / `ResidentWorkerPool` delegation while preserving
    all public APIs tested by existing suites.
  - Trim dead protocol/comment bloat while keeping every documented contract
    and error code intact.
- **R3 (Boot & runtime-installer performance)**:
  - Eliminate redundant `probe_environment` invocations during install/update
    (reduce from 4 Python cold-starts to the minimum required: at most 1 pre-check
    + 1 post-publication verification, or 1 reuse check on warm boot).
  - Stream SHA-256 hashing in `verify_file` instead of loading entire ~30 MB
    binaries into heap `Vec<u8>` via `fs::read`, and avoid re-hashing identical
    copied artifacts unnecessarily.
- **R4 (Worker pool startup & no-op online update latency)**:
  - Start resident worker pool slots concurrently (`try_join_all` / bounded
    concurrent tasks) instead of serially, ensuring any failure still shuts down
    all sibling slots cleanly.
  - Check PyPI latest version *before* acquiring the exclusive write lock and
    stopping resident workers during `/run --update`, so an already-up-to-date
    check causes zero downtime and zero worker restarts.
- **R5 (Request hotpath allocation reduction)**:
  - Remove double JSON `Value` serialization in `executor.rs` (return
    `Json(RunResponse)` / `Json(ErrorResponse)` directly instead of
    `Json(serde_json::json!(...))`) and avoid unnecessary intermediate
    `serde_json::Value` allocations in `worker_protocol` where feasible.

## Acceptance Criteria

- [ ] **AC1**: Production code (`src/*.rs` excluding `#[cfg(test)]`) shrinks by
      at least 20% (target 25–35%) relative to Child 2's baseline commit, with
      zero removed features (CLI, resident pool, online update, schema-2 offline
      plan all intact).
- [ ] **AC2**: Warm/cold runtime update probe count drops from 4 to <= 2
      (verified by unit test); `verify_file` uses streaming reads (`std::io::copy`
      into `Sha256`) rather than `fs::read`.
- [ ] **AC3**: `ResidentWorkerPool::start()` with capacity N>=2 starts slots
      concurrently (verified by deterministic wall-time test with slow-start
      fixture) and still cleans up all slots if one fails.
- [ ] **AC4**: An already-up-to-date `/run --update` returns `exit_code: 0`
      without stopping or replacing active resident workers (same worker PIDs
      before and after) and without blocking concurrent requests.
- [ ] **AC5**: All Child 1 concurrency tests, Child 2 property tests, and all
      existing contract/lifecycle/runtime/Python tests pass with zero weakened
      assertions.
- [ ] **AC6**: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`,
      `cargo test --locked`, and `python -m unittest tests.test_ytdlp_worker -v`
      all pass on Windows and Linux CI.

## Non-goals

- Removing online updates, schema-2 offline plans, or either backend to chase
  an arbitrary 50% LOC number.
- Changing external HTTP API shapes, CLI flags, or error codes.
- Introducing caching of `yt-dlp` video URLs/responses across distinct user
  requests (unsafe due to expiring signatures/cookies).
