# Implementation progress — 12-23-history-bug-property-tests (Round 1)

## Stage 1: Dev-Dependency Setup + R1 (Query) & R7 (`DENIED_ARGS` / `--update`) — DONE

- `Cargo.toml`, `Cargo.lock`: added `proptest = "1"` strictly under `[dev-dependencies]` (`[dependencies]` untouched) and updated `Cargo.lock` for `--locked` builds.
- `tests/property_query_deserialization.rs` (design.md §4.1): added R1 `proptest!` suites (`get_query_matches_post_json` and `missing_args_or_invalid_timeout_is_bad_request`) with `ProptestConfig { failure_persistence: None, .. }`, RFC 3986 percent-encoding, and `#![allow(clippy::unwrap_used, clippy::expect_used)]`.
- `src/executor.rs` (design.md §4.7): added inline `#[cfg(test)] mod property_tests` (8 properties covering `reject_denied_args` prefixes/`=` forms, `--` sentinel, `--downloader` & unrelated long flags, `update_requested` short clusters + `--up`..`--update-to` prefixes, and `parse_denied_args` round-trip/non-array/truncated JSON) keeping private functions private and `failure_persistence: None`.
- Stage gate: `cargo test --locked --test property_query_deserialization` (2 passed), `cargo test --locked --lib executor::property_tests` (8 passed), `cargo clippy --locked --all-targets -- -D warnings` (0 warnings), `cargo fmt --check` (clean, LF).

## Stage 2: R2 (Bounded Pipe Drain) & R3 (Path Normalization + Lifecycle Model) — DONE

- `src/supervisor.rs` (design.md §4.2, §4.3): added private `limit: usize` field to `Drain<R>` (`Drain::new` initializes to `MAX_OUTPUT_BYTES`, zero runtime conditional branches) + `#[cfg(test)] fn with_limit`; added inline `#[cfg(test)] mod property_tests` with R2 `bounded_drain_keeps_exact_prefix_and_drains_to_eof` (`limit 0..=4096`, `payload 0..=8192`, chunk splits `1..=512`), `real_cap_boundary_keeps_10mib_prefix_and_drains_to_eof` (`Drain::new` over `MAX_OUTPUT_BYTES + 4096`), R3 `child_temp_path_is_idempotent_and_maps_verbatim`, and R3 `lifecycle_model_closes_admission_and_preserves_temp` (`1..=12` ops, `max_concurrent 1..=4`, driving real `AppState`/`Semaphore`/`TempDir`/`Resources` + untouched sibling sentinel, with an error-level tracing subscriber so `Resources::drop`'s `temp.keep()` inside `tracing::error!` executes).
- `src/resident_worker.rs` (design.md §4.3): added inline `#[cfg(test)] mod property_tests` with `normalize_child_temp_path_matches_supervisor_rules` parity property.
- Stage gate: `cargo test --locked --lib supervisor::property_tests` (4 passed), `cargo test --locked --lib resident_worker::property_tests` (1 passed), `cargo clippy --locked --all-targets -- -D warnings` (0 warnings), `cargo fmt --check` (clean, LF).

## Stage 3: R4 (Cross-Language Protocol + `ResidentWorkerPool` Stateful Model) — DONE

- `tests/property_worker_protocol.rs` (design.md §4.4 Part A): added 5 `proptest!` suites (128 cases, `failure_persistence: None`) using ONLY public `worker_protocol` exports (`fragmented_round_trip_preserves_every_frame`, `truncated_prefix_fails_closed`, `truncated_payload_fails_closed`, `oversized_length_header_is_rejected_before_allocation`, `malformed_envelopes_fail_closed`).
- `tests/test_ytdlp_worker.py` (design.md §4.4 Part B, `[ASSUMPTION A1]`): added stdlib-only `PropertyTests(unittest.TestCase)` (200 deterministic seeded cases per property, `SEED = 0x20261224`, `YTDLP_PROP_SEED` override) covering fragmented frame round-trip, 10 corruption/oversize/truncation categories failing closed with `ProtocolError`, `_BoundedTextStream` UTF-8-safe prefix invariant, and per-request `tempfile.tempdir` restoration; `worker/ytdlp_worker.py` untouched.
- `tests/property_worker_pool.rs` (design.md §4.4 Part C, `[ASSUMPTION A3]`): added `pool_state_machine_invariants_across_operation_sequences` (12 cases, `pool_size 1..=2`, `1..=6` ops), `business_error_reuses_worker_without_retiring` (8 cases, `worker_id = "business-error"`), and `replacement_failure_preserves_retired_slot_and_shutdown_cleans_up` (pure config-level `worker_path` copy+delete, zero production seam), asserting all 6 §4.4 Part C invariants including `"WORKER_MANAGER_SHUTTING_DOWN"`.
- Stage gate: `cargo test --locked --test property_worker_pool` (3 passed), `cargo test --locked --test property_worker_protocol` (5 passed), `python -m unittest tests.test_ytdlp_worker -v` (23 passed), `cargo clippy --locked --all-targets -- -D warnings` (0 warnings), `cargo fmt --check` (clean, LF).

## Stage 4: R5 (Runtime Config / Plan / Version / Persisted / ID) & R6 (SUMS / URL Redaction) — DONE

- `src/runtime_installer.rs` (design.md §4.5, §4.6): marked test-only `Reply`, `ResetInjections`, `inject`, `response` inside `#[cfg(test)] mod tests` as `pub(super)` (zero production code or production visibility changes); appended inline `#[cfg(test)] mod property_tests` with explicit imports (avoiding `super::Result<T>` shadowing) and `ProptestConfig { failure_persistence: None, .. }` implementing all 7 properties: `validate_config_enforces_field_and_version_invariants`, `resolve_plan_file_enforces_schema2_contract` (asserting baseline `ResolveFailure` for missing binary per `src/runtime_installer.rs:633` and `ConfigInvalid` for all 10 schema-2 config violations), `stable_version_parses_and_orders_chronologically`, `persisted_config_adopts_online_update_iff_pin_matches`, `derive_runtime_id_is_deterministic_and_field_sensitive`, `parse_sums_sha256_accepts_iff_single_valid_matching_entry`, and `curl_to_memory_redacts_credentials_query_and_fragment`.
- Stage gate: `cargo test --locked --lib runtime_installer::property_tests` (7 passed, 1.03s), `cargo clippy --locked --all-targets -- -D warnings` (0 warnings), `cargo fmt --check` (clean, LF).

## Stage 5: AC3 Mutation Verification, Full-Repo Gates & Review Handoff — DONE

### AC3 7-Class Mutation Verification Table (`design.md §5 [ASSUMPTION A5]`)

Each historical bug class was temporarily injected in memory (`try/finally` byte-exact restore), verified to fail the corresponding property test with a shrunk counterexample, and immediately restored byte-for-byte:

| Class | Historical Commit / Source | Temporary Mutation | Catching Property Test | Observed Result |
|---|---|---|---|---|
| **R1** | `5fed51a` (GET query `Vec<String>`) | `axum_extra::extract::Query` -> `axum::extract::Query` | `tests/property_query_deserialization.rs::get_query_matches_post_json` | Caught (`exit=101`, `Err(400)`) -> restored |
| **R2** | `dfc14c2` (bounded pipe drain) | Drop `self.truncated \|= keep < size;` in `src/supervisor.rs` | `supervisor::property_tests::bounded_drain_keeps_exact_prefix_and_drains_to_eof` | Caught (`exit=101`, truncated assertion failed) -> restored |
| **R3** | `2afc892`, `7f9f83b` (Windows `\\?\` path) | Disable `strip_prefix(r"\\?\")` in `src/supervisor.rs::child_temp_path` | `supervisor::property_tests::child_temp_path_is_idempotent_and_maps_verbatim` | Caught (`exit=101`, `!out.starts_with(r"\\?\")` failed) -> restored |
| **R4 (Rust)** | `658075b` (worker framing) | Disable `length > MAX_FRAME_BYTES` check in `src/worker_protocol.rs` | `tests/property_worker_protocol.rs::oversized_length_header_is_rejected_before_allocation` | Caught (`exit=101`, `FrameTooLarge` failed for `134217729`) -> restored |
| **R4 (Python)** | `658075b` + Child 1 (Python worker) | Disable `protocol_version != PROTOCOL_VERSION` in `worker/ytdlp_worker.py` | `tests/test_ytdlp_worker.py::PropertyTests::test_corrupted_truncated_and_oversized_frames_fail_closed` | Caught (`exit=1`, `wrong_protocol_version` accepted) -> restored |
| **R5** | `50a342d`, `5f66bb4`, `1d38649` (version parse) | Widen month bound `1..=12` -> `1..=99` in `src/runtime_installer.rs::stable_version` | `runtime_installer::property_tests::stable_version_parses_and_orders_chronologically` | Caught (`exit=101`, `stable_version(&invalid).is_err()` failed) -> restored |
| **R6** | `643a5f0` (SUMS ambiguity) | Drop `\|\| digest.is_some()` in `src/runtime_installer.rs::parse_sums_sha256` | `runtime_installer::property_tests::parse_sums_sha256_accepts_iff_single_valid_matching_entry` | Caught (`exit=101`, duplicate entry accepted) -> restored |
| **R7** | Child 1 `cb7bc18` (`optparse` prefixes) | Force `let abbreviated = false` in `src/executor.rs::reject_denied_args` | `executor::property_tests::denied_flags_and_optparse_prefixes_are_rejected_before_sentinel` | Caught (`exit=101`, `["--e"]` not rejected) -> restored |

- `review/responses.json` written (UTF-8 without BOM, round 1, `finding_responses: []`).
- Full-repo Windows gates (owner independently verified): `cargo fmt --check` PASS, `cargo clippy --locked --all-targets -- -D warnings` PASS (0 warnings), `cargo test --locked` PASS (all unit + property + integration suites, 0 failed), `python -m unittest tests.test_ytdlp_worker -v` PASS (23 OK), `python scripts/ci.py script-tests` PASS (37 OK incl. `test_runtime_ejs_smoke.py`); 0 forbidden files, 0 `proptest-regressions/`, 0 CRLF, `responses.json` UTF-8 without BOM.
