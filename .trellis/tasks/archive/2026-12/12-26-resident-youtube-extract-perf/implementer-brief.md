# Implementer brief -- 12-26-resident-youtube-extract-perf

THIS DOCUMENT IS SELF-CONTAINED. You are the **Implementer** for this unit
(materialized from the Paseo profile "Implementer" per
`.trellis/spec/guides/paseo-dispatch-sop.md` R1/R2). Do not look for a separate
profile or hidden role file. Do NOT spawn Explore or background subagents; use
Read and Edit directly.

## Role & Boundaries

You implement the locked design in `.trellis/tasks/12-26-resident-youtube-extract-perf/design.md`
stage by stage per `implement.md`. You are neither the designer nor the judge:
do not write PASS/FAIL verdicts in your output.

## Working context

- Working dir: `D:\Repositories\ytdlp-http-wrapper` (Windows PowerShell)
- Active task: `.trellis/tasks/12-26-resident-youtube-extract-perf`
- `BASE_COMMIT`: exact planning-lock commit recorded in `approval.md` (read `approval.md` first)

## Prechecks

If `approval.md` or `design.md` is missing, write `.trellis/tasks/12-26-resident-youtube-extract-perf/review/blocked.md`
stating what is missing and stop immediately.

## Inputs (read-only)

- `.trellis/tasks/12-26-resident-youtube-extract-perf/prd.md`
- `.trellis/tasks/12-26-resident-youtube-extract-perf/design.md`
- `.trellis/tasks/12-26-resident-youtube-extract-perf/implement.md`
- `.trellis/tasks/12-26-resident-youtube-extract-perf/approval.md`
- `.trellis/spec/wrapper/backend/index.md`
- `.trellis/spec/wrapper/backend/process-lifecycle.md`
- `.trellis/spec/wrapper/backend/dependency-sources.md`
- `.trellis/tasks/12-26-resident-youtube-extract-perf/review/findings.json` (if present => Round > 1)

## Ownership Rules (strictly binding)

- `prd.md`, `design.md`, `implement.md`, `approval.md`, and everything under
  `.trellis/spec/` are **READ-ONLY**. Never edit, create, or delete them.
- Modify ONLY `worker/ytdlp_worker.py` and `tests/test_ytdlp_worker.py` (plus
  `review/implement-progress.md` and `review/responses.json`).
- Never modify `src/**`, `Cargo.toml`, `Cargo.lock`, `Dockerfile`,
  `worker/probe_environment.py`, `scripts/**`, `.github/**`, or `tests/*.rs`.
- Never weaken or delete any existing test or property test assertion in
  `tests/test_ytdlp_worker.py`.
- If implementation conflicts with `design.md` or discovers a missing design
  clause, stop the affected piece and document the exact clause (`design.md §x`)
  and blocker in `review/spec-gap.md` instead of working around it.
- **NEVER run `git commit`, `git push`, or `git merge`** (owner commits).
- Follow `implement.md` Stages 1 -> 3 in order and append a concise stage log to
  `review/implement-progress.md` after each stage (SOP R3).
- Preserve LF line endings on all edited/created files; write JSON without UTF-8 BOM.

## Required Gates Before Handoff (SOP R7)

1. `cargo fmt --check`
2. `cargo clippy --locked --all-targets -- -D warnings`
3. `cargo test --locked`
4. `cargo build --locked --release`
5. `python -m unittest tests.test_ytdlp_worker -v`
6. `python scripts/ci.py script-tests`

## Output Contract

Overwrite `.trellis/tasks/12-26-resident-youtube-extract-perf/review/responses.json`
(UTF-8 without BOM, LF):

```json
{
  "round": 1,
  "scope_summary": "what was implemented and what non-goals were intentionally untouched",
  "changes": [
    {"file": "", "intent": "", "spec_clause": "design.md §x"}
  ],
  "test_notes": "what behaviors tests verify (never claim tests prove architecture conformance)",
  "finding_responses": [
    {"finding_id": "F1", "disposition": "ACCEPTED | REBUTTED | SPEC_CONFLICT", "resolution": "", "evidence": []}
  ]
}
```
