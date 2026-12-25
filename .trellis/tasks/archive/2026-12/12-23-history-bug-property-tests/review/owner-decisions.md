# Owner Decisions: 12-23-history-bug-property-tests

Date: 2026-12-25
Trigger: Code Reviewer Round 1 (`review/findings.json`, verdict `FAIL`, findings F1-F5)

## Ruling on SPEC_CONFLICT Findings (Option 1 — Approved by User)

Child 2 is strictly a property-test hardening task with zero production behavior changes (`prd.md` Non-goals, `design.md` §1). Where `design.md` inadvertently diverged from the verified baseline `b3e7adc`, the yardstick is amended to match the baseline and assertions are tightened to enforce the exact single baseline outcome (no permissive `||` fallbacks).

### F1 — `resolve_plan_file` missing binary artifact (`src/runtime_installer.rs:633`)
- **Decision**: Amend `design.md §4.5 #2` to specify `Err(RuntimeErrorCode::ResolveFailure)` for missing binary artifact (matching baseline `plan.artifact(ArtifactKind::Binary)?` at `src/runtime_installer.rs:633`), while retaining `Err(RuntimeErrorCode::ConfigInvalid)` for all other 9 schema-2 violations.
- **Rationale**: Preserves zero production behavior change in Child 2 while keeping the property assertion strict (exact single error code; mutating `ResolveFailure` fails the test). Unifying missing-binary to `ConfigInvalid`, if ever desired, belongs to an explicit future behavior-change task rather than a test-only task.

### F3 — In-flight `DispatchCancel` return shape (`src/resident_worker.rs:351-377`, `src/resident_worker_pool.rs:634-649`)
- **Decision**: Amend `design.md §4.4 Part C` to specify the Child-1-approved CLI-parity contract for in-flight `DispatchCancel`:
  1. Returns `Ok(RunResponse { exit_code: -1, .. })` (not `Err("WORKER_CANCELLED")`, which applies only to pre-execution cancellation or termination failure).
  2. Retires the slot with `retired_reason == Some("WORKER_CANCELLED")` and increments `health.retires` by 1.
- **Rationale**: `src/resident_worker.rs:351-377` explicitly implements Child 1's owner-approved decision (`review/owner-decisions.md` finding 1 in Child 1) mirroring CLI supervisor HTTP 200 + `exit_code: -1` semantics. Changing production to return `Err("WORKER_CANCELLED")` would break Child 1's contract. Test assertion MUST be tightened to require `Ok(exit_code == -1)` + `retired_reason == Some("WORKER_CANCELLED")` + `retires == prev + 1` (removing the permissive `Ok(-1) || Err(WORKER_CANCELLED)` branch).

## Ruling on Accepted Test-Quality Findings (F2, F4, F5)

- **F2 (ACCEPTED)**: Before `DispatchTimeout` when `!shut_down`, establish a warm `Idle` slot precondition (via a generous-deadline `probe` when all slots are retired) and strictly assert `Err("WORKER_TIMEOUT")` + `retires == prev + 1` (remove `WORKER_POOL_SATURATED` acceptance).
- **F4 (ACCEPTED)**: Drive real `close_temp(&mut resources)` into an actual OS cleanup failure while `Resources` still owns `TempDir` (Windows: exclusive `share_mode(0)` file handle inside `owned_path`; Unix: read-only subdirectory preventing child unlink), assert `Err(Failure { code: "TEMP_CLEANUP_FAILURE", .. })`, `!resources.finished`, admission closure on drop, and `owned_path.exists()` without ever pre-calling `temp.keep()`. Release the lock and remove temporary directories during post-assertion cleanup.
- **F5 (ACCEPTED)**: Allow a minimal, additive `error:business` argument branch in `tests/fixtures/resident_worker_runtime.py` (`run_default`, emitting a `FIXTURE_FAILURE` error frame without retiring; not in `design.md §3.2`'s forbidden-edit list). Add `PoolOp::DispatchBusinessError` into `PoolOp` and `any_op()` in `tests/property_worker_pool.rs` and assert `Err("FIXTURE_FAILURE")`, unchanged `retires`, and healthy slot reuse interleaved with crash/timeout/cancel/shutdown.

## Governance Lock

- `design.md` amended minimally for F1, F3, and F5 fixture note.
- `approval.md` updated with the new `design_sha256`.
- Only `design.md`, `approval.md`, and `review/owner-decisions.md` are committed together as the new `BASE_COMMIT` for Code Reviewer Round 2 so `git diff --name-only <BASE_COMMIT>` contains strictly implementation/test changes.
