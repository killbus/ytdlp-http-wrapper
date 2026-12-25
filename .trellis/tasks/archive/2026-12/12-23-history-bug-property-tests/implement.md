# Execution Plan: 12-23-history-bug-property-tests

## Ordered Implementation Stages

Implementers must proceed stage by stage and append a concise entry to
`review/implement-progress.md` after each stage (SOP R3). Every `proptest!`
config MUST set `failure_persistence: None` so no `proptest-regressions/` files
are created.

### Stage 1: Dev-Dependency Setup + R1 (Query) & R7 (`DENIED_ARGS` / `--update`)
- Files: `Cargo.toml`, `Cargo.lock`, `tests/property_query_deserialization.rs`, `src/executor.rs`
- Add `proptest = "1"` strictly under `[dev-dependencies]` in `Cargo.toml` and
  update `Cargo.lock` (`cargo generate-lockfile` / `cargo update -p` or `cargo check --tests`).
  Verify `[dependencies]` is untouched.
- Implement R1 GET/POST query round-trip & invalid-query `proptest` in
  `tests/property_query_deserialization.rs` (`design.md §4.1`).
- Implement R7 `DENIED_ARGS` & `--update` `proptest` in `src/executor.rs`
  `#[cfg(test)] mod property_tests` (`design.md §4.7`).
- Stage gate: `cargo test --locked --test property_query_deserialization --lib executor::property_tests`.

### Stage 2: R2 (Bounded Pipe Drain) & R3 (Path Normalization + Lifecycle Model)
- Files: `src/supervisor.rs`, `src/resident_worker.rs`
- Add private `limit: usize` field to `Drain<R>` (`Drain::new` initializes to
  `MAX_OUTPUT_BYTES`; `#[cfg(test)] fn with_limit` for fast testing) (`design.md §4.2`).
- Implement R2 bounded-drain `proptest` + real `10 MiB` boundary test in
  `src/supervisor.rs` `#[cfg(test)] mod property_tests`.
- Implement R3 `child_temp_path` & supervisor lifecycle stateful model `proptest`
  in `src/supervisor.rs`, and `normalize_child_temp_path` parity `proptest` in
  `src/resident_worker.rs` (`design.md §4.3`).
- Stage gate: `cargo test --locked --lib supervisor::property_tests` and
  `cargo test --locked --lib resident_worker::property_tests`.

### Stage 3: R4 (Cross-Language Protocol + `ResidentWorkerPool` Stateful Model)
- Files: `tests/property_worker_protocol.rs`, `tests/property_worker_pool.rs`,
  `tests/test_ytdlp_worker.py`
- Implement R4a Rust `worker_protocol` fragmentation & fail-closed corruption
  `proptest` in `tests/property_worker_protocol.rs` (`design.md §4.4 Part A`).
- Implement R4b Python stdlib seeded `PropertyTests` in `tests/test_ytdlp_worker.py`
  covering frame round-trip, corruption fail-closed, `_BoundedTextStream` UTF-8
  prefix bound, and per-request `tempfile.tempdir` restoration (`design.md §4.4 Part B`).
- Implement R4c `ResidentWorkerPool` stateful operation-sequence `proptest`
  (`ProptestConfig::with_cases(12)`) + replacement-failure check in
  `tests/property_worker_pool.rs` (`design.md §4.4 Part C`).
- Stage gate: `cargo test --locked --test property_worker_protocol --test property_worker_pool`
  and `python -m unittest tests.test_ytdlp_worker -v`.

### Stage 4: R5 (Runtime Config / Plan / Version / Persisted / ID) & R6 (SUMS / URL Redaction)
- Files: `src/runtime_installer.rs`
- Implement R5 (`validate_config`, `resolve_plan_file`, `stable_version`,
  `persisted_config`, `derive_runtime_id`) and R6 (`parse_sums_sha256`,
  secret URL redaction in `curl_to_memory` via existing `tests::inject`) in
  `src/runtime_installer.rs` `#[cfg(test)] mod property_tests` (`design.md §4.5, §4.6`).
- Stage gate: `cargo test --locked --lib runtime_installer::property_tests`.

### Stage 5: AC3 Mutation Verification, Full-Repo Gates & Review Handoff
1. Perform AC3 mutation verification (`design.md §5 [ASSUMPTION A5]`): for each
   of the 7 bug classes (R1–R7), briefly inject the historical bug locally, run
   its property test to verify failure, immediately restore the exact clean code,
   and record the 7-row mutation table in `review/implement-progress.md`.
2. Verify zero leftover mutations, zero `proptest-regressions/` files, LF line
   endings on all modified/added files, and zero edits to frozen files.
3. Run all 4 required gates in order (SOP R7):
   - `cargo fmt --check`
   - `cargo clippy --locked --all-targets -- -D warnings`
   - `cargo test --locked`
   - `python -m unittest tests.test_ytdlp_worker -v`
4. Write `review/responses.json` (Round 1, UTF-8 without BOM) before handing off
   to Code Reviewer.

## Hard Rules (binding for Implementer)
- Never edit `prd.md`, `design.md`, `implement.md`, `approval.md`, or `.trellis/spec/*`.
- Never run `git commit`, `git push`, or `git merge` (owner commits).
- Never modify `worker/ytdlp_worker.py`, `scripts/ci.py`, `.github/workflows/*`,
  `tests/process_lifecycle.rs`, or `tests/linux_ytdlp_smoke.rs`.
- Preserve LF line endings on all edited/created files; write JSON without UTF-8 BOM.
- Keep all existing test assertions intact.
