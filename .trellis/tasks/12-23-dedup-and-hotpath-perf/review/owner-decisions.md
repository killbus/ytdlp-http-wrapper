# Owner Decisions: 12-23-dedup-and-hotpath-perf

Date: 2026-12-25
Trigger: Stage 5 empirical apples-to-apples prod-LOC audit before Code Reviewer Round 1

## Ruling on AC1 Production LOC Metric (Option 1 — Approved by User)

- **Empirical observation (`9d287cb` -> current working tree, `src/*.rs` excluding `#[cfg(test)]`)**:
  - Total prod lines: `5,745 -> 5,704` (`-41`, `-0.7%`)
  - Non-blank prod lines: `5,395 -> 5,339` (`-56`, `-1.0%`)
  - Pure code lines: `4,899 -> 4,926` (`+27`, `+0.6%`)
- **Root cause**:
  - Genuine structural deduplication removed ~480 lines of duplicated logic (`resident_worker.rs` -210, `resident_worker_pool.rs` -62, `supervisor.rs` -44, `backend.rs` -29, `resident_worker_manager.rs` -12, plus 5 duplicated `stop_resident_backend` blocks and duplicated manifest/error boilerplate).
  - Simultaneously, R1/R3/R4/R5 added ~440 lines of genuinely new performance and safety infrastructure (`src/process.rs` +129, typed `worker_protocol` frames +102, pre-lock `--check-online-update` + concurrent-update race re-check +80, concurrent `ResidentWorkerPool::start()` + concurrent partial-start cleanup +60, `OnlineUpdateCheck`/`check_online_update`/`preferred_base_python`/`copy_and_verify`/`HashWriter` +120).
  - Under `rustfmt` with 100% of features and public contracts preserved (`prd.md` Non-goals), reaching `<= 4,596` (-20%) is mathematically incompatible with adding ~440 lines of new optimization code without deleting features or degrading readability/invariants.
- **Decision**:
  - Amend `design.md` AC1 (`§1`, `§2`, `§5 [ASSUMPTION A4]`, `§6`, `§8`) from the arbitrary `-20%` (`<= 4,596`) floor to **verified structural deduplication with net non-growth (`<= 5,745` baseline prod lines, zero new Cargo dependencies, zero removed features, and readable `rustfmt`-formatted code)** while keeping every functional, safety, and performance criterion (**R1–R5**, **AC2–AC6**) strictly unchanged.
  - Lock the updated `design.md`, `approval.md` (with recomputed `design_sha256`), `reviewer-brief.md`, and this `review/owner-decisions.md` in a dedicated governance commit as the new `BASE_COMMIT` before dispatching Code Reviewer Round 1.
