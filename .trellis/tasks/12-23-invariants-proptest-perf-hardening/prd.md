# Invariants hardening, property tests, and safe dedup/perf (Parent)

## Goal

Execute the three-phase engineering hardening roadmap for `ytdlp-http-wrapper`
while **preserving 100% of existing features and public contracts** (CLI default
backend, opt-in resident worker pool backend, native `/run --update` online
updates, and schema-2 offline runtime plans):

1. **Child 1 (`12-23-invariants-and-concurrency-fixes`)**: Close all 8 verified
   implicit-invariant counterexamples in `HEAD` (`b3901b6`) and prove key
   concurrency/lifecycle invariants.
2. **Child 2 (`12-23-history-bug-property-tests`)**: Turn all 7 property-testable
   historical bug-fix classes plus the new invariant regressions into automated
   `proptest` / `hypothesis` / stateful model tests.
3. **Child 3 (`12-23-dedup-and-hotpath-perf`)**: Safely deduplicate process
   containment, temp-directory ownership, and redundant resident layers
   (~25-35% production LOC reduction without dropping features), and eliminate
   verified boot/update/hotpath latency overhead (redundant environment probes,
   serial worker pool startup, unnecessary no-op update downtime, double JSON
   `Value` allocations).

## Global Hard Constraints (apply to all children)

- **Feature preservation**: CLI backend remains the default; resident worker
  pool backend, native `/run --update` / `-U` online updates, and schema-2
  offline runtime plans all remain supported and tested.
- **Public contract preservation**: `GET/POST /run` request/response shapes,
  10 MiB per-stream retention caps, `tests/run_contract.rs`, and the approved
  CLI-vs-resident timeout divergence in `tests/backend_contract.rs` stay intact.
- **Safety**: `#![forbid(unsafe_code)]` (from `Cargo.toml` lints) remains
  unmodified; no new third-party `yt-dlp` wrapper crate or HTTP client crate.
- **Workflow**: Each child follows the owner-managed Paseo role loop
  (`.trellis/spec/guides/paseo-dispatch-sop.md`: Design Reviewer -> Design
  Reviser -> `approval.md` -> Implementer -> Reviewer -> Owner commit) on
  Windows (UTF-8 without BOM, LF line endings).

## Child Task Map & Execution Order

| Order | Child Task | Depends On | Primary Deliverable |
|---|---|---|---|
| 1 | `12-23-invariants-and-concurrency-fixes` | None (baseline `b3901b6`) | Fix 8 verified counterexamples + concurrency/model proofs |
| 2 | `12-23-history-bug-property-tests` | Child 1 merged/committed | `proptest` + `hypothesis` + stateful pool/protocol/parser property suites |
| 3 | `12-23-dedup-and-hotpath-perf` | Child 2 merged/committed | Safe dedup (~25-35% prod LOC) + boot/update/hotpath speedups |

## Cross-Child Acceptance Criteria

- [ ] All three children pass their respective Paseo Design Review (`verdict=PASS`)
      and Code Review (`verdict=PASS`) loops before owner commits.
- [ ] All existing integration, contract, lifecycle, runtime-install, and
      Python worker tests remain green on both Windows and Linux CI.
- [ ] `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`,
      `cargo test --locked`, and `python -m unittest tests.test_ytdlp_worker -v`
      all pass after each child.
- [ ] `.trellis/spec/wrapper/backend/` is updated after each child with newly
      codified invariants and pitfalls.

## Non-goals

- Switching the default backend from `cli` to `resident` (separate rollout gate).
- Removing any existing feature to artificially hit a 50% LOC reduction target.
- Claiming 100x end-to-end `/run` speedup on external network/yt-dlp workloads.
- Converting CI YAML/Dockerfile packaging fixes into forced property tests.
