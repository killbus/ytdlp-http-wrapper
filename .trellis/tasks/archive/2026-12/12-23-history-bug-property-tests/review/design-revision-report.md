# Design Revision Report — 12-23-history-bug-property-tests

Round 1 reviewer verdict: FAIL (blocking findings G1, G2). Both addressed below.

- **Old `design_sha256`** (pre-revision): not captured before the edits were applied (design.md is untracked, so the pre-revision hash cannot be recovered from git)
- **New `design_sha256`** (post-revision): `6e9be1e979ad0ce78645b6c177c8f291a2d88c4c16825609b05d8c2e183d1ed5`
- Encoding/line endings re-verified after edit: UTF-8 without BOM, zero CR bytes (pure LF).

## Finding → Change Mapping

### G2 (D7) — §4.4 Part C invariant 6, error-code literal

- **Change**: Replaced the non-existent `"WORKER_SHUTDOWN"` literal with `"WORKER_MANAGER_SHUTTING_DOWN"`, matching the actual baseline `b3e7adc` code paths (`ResidentWorkerPool::ensure_accepting` at `src/resident_worker_pool.rs:669-676`; the two `acquire_lease` TOCTOU closures at `src/resident_worker_pool.rs:421-425` and `444-450`; verified via grep: the literal appears at lines 423, 448, 672). The invariant now cites those exact code paths so a post-Shutdown dispatch assertion can be falsified against unmodified baseline code. No new error code is introduced; this is not a contract change.
- **Also (per reviewer assumption note)**: Expanded the §4.4 Part C replacement-failure note to state the failing-replacement config is a `ResidentWorkerConfig` whose config-level `worker_path` points at a non-existent worker script (fields are fully public), explicitly noting no test-only production seam is added.

### G1 (D6) — AC4 landing point / EJS smoke coverage

- **Change (§3.2 Forbidden Dependencies)**: The no-edit list now explicitly names `scripts/runtime-ejs-smoke.py` and `scripts/tests/test_runtime_ejs_smoke.py` (Docker EJS smoke, driven by `scripts/ci.py` script-tests) alongside `tests/process_lifecycle.rs`, `tests/linux_ytdlp_smoke.rs`, `scripts/ci.py`, `.github/workflows/*`, and `worker/ytdlp_worker.py`.
- **Change (§8 Acceptance Criteria Traceability Matrix, AC4 row)**: AC4 is now titled "Existing smoke/integration untouched AND green". Its landing point names §3.2's no-edit list (with all four files listed inline) and §9. Its verification artifact asserts (a) `git diff --name-only b3e7adc` excludes all four files, and (b) after the new proptest suites are added alongside them, `tests/process_lifecycle.rs` and `tests/linux_ytdlp_smoke.rs` remain green under `cargo test --locked` and the Docker EJS smoke remains green under the `scripts/ci.py` script-tests invocation. Gate command updated to `cargo test --locked` + `scripts/ci.py` script-tests.

## Untouched

All stable `§1`–`§9` headings, the §1–§6 tables, `[ASSUMPTION A1]`–`[ASSUMPTION A5]`, and §9 Non-Goals wording are unchanged except the two AC4-referencing additions above. No source or test files were modified; no `cargo`/`git` commands run.

## Assumptions taken

None beyond the existing `[ASSUMPTION A1]`–`[ASSUMPTION A5]`; no new `[ASSUMPTION]` and no escalation to `review/open-questions.md` was required.
