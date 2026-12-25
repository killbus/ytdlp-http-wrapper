# Convert historical bug fixes and invariants into property tests

## Goal

Build a durable property-based and stateful model test suite (currently 0
property tests in the repo) that encodes all 7 property-testable historical bug
classes from git history (`fb29047..HEAD`) plus the invariants fixed in Child 1.

## Dependencies

- Must execute **after** Child 1 (`12-23-invariants-and-concurrency-fixes`) is
  completed and committed on `main` (or the working branch), so the property
  tests run against the fixed concurrency/security/isolation invariants rather
  than failing on known Child 1 bugs.

## Requirements

- **R1 (GET/POST query round-trip — commit `5fed51a`)**: Add `proptest`
  generating arbitrary `Vec<String>` args and `Option<u64>` timeouts verifying
  URL-encoded `GET /run` deserialization via `axum_extra::extract::Query`
  matches `POST /run` JSON identically.
- **R2 (Bounded pipe drain — commit `dfc14c2`)**: Add `proptest` verifying
  `Drain::finish()` never deadlocks, always drains to EOF, retains exact first
  `min(len, MAX_OUTPUT_BYTES)` bytes, and sets `truncated == (len > MAX_OUTPUT_BYTES)`
  under arbitrary stream sizes and chunk splits.
- **R3 (Path normalization & lifecycle model — commits `2afc892`, `7f9f83b`)**:
  Add `proptest` for `child_temp_path` (idempotence, no `\\?\` prefix output on
  Windows, UNC preservation) and a stateful model test for supervisor resource
  cleanup / admission-closing invariants.
- **R4 (Cross-language protocol & pool state machine — commit `658075b` + Child 1)**:
  Add `proptest` (Rust) + `hypothesis` (Python) tests for `worker_protocol`
  round-trip under arbitrary chunk fragmentation, corrupted/truncated/oversized
  frames, and a stateful `ResidentWorkerPool` operation-sequence test covering
  dispatch, cancel, timeout, business error, protocol error, replacement fail,
  and shutdown.
- **R5 (Runtime config, schema-2 plan, version comparison, identity — commits `50a342d`, `5f66bb4`, `1d38649`)**:
  Add `proptest` for `validate_config`, `resolve_plan_file`, `stable_version`,
  `persisted_config`, and `derive_runtime_id` field sensitivity.
- **R6 (`SHA2-256SUMS` parser & secret URL redaction — commit `643a5f0`)**:
  Add `proptest` proving `parse_sums_sha256` succeeds iff exactly one valid
  64-hex entry matches the asset name, and proving error strings never contain
  credentials, query parameters, or fragments from input URLs.
- **R7 (`DENIED_ARGS` & `--update` parser — Child 1)**:
  Add `proptest` proving no `optparse` prefix abbreviation or `=`-attached form
  of a denied flag or `-U`/`--update` cluster slips past validation while
  non-conflicting flags (including `--downloader`) pass.

## Acceptance Criteria

- [ ] **AC1**: `proptest` is added strictly under `[dev-dependencies]` in
      `Cargo.toml` (zero production binary or runtime dependency impact).
- [ ] **AC2**: All 7 property-test categories (R1–R7) exist, run under
      `cargo test --locked` (and Python tests under `unittest` / `pytest`
      without requiring network), and complete within reasonable CI time.
- [ ] **AC3**: Deliberately reintroducing any of the 7 bug classes is caught
      by the corresponding property test (verified during development).
- [ ] **AC4**: Existing integration/OS-kernel smoke tests (`tests/process_lifecycle.rs`,
      `tests/linux_ytdlp_smoke.rs`, Docker EJS smoke) remain untouched and green.
- [ ] **AC5**: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`,
      `cargo test --locked`, and Python worker tests all pass on Windows and Linux CI.

## Non-goals

- Forcing CI YAML / Dockerfile / packaging commits (`a103041`, `2372c8e`,
  `c65124d`, `37df0e3`) into synthetic property tests.
- Replacing real OS process/PyInstaller integration tests with mocks.
- Refactoring production modules beyond minimal visibility/test-seam adjustments
  needed to test pure logic (broad dedup belongs in Child 3).
