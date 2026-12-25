# Design Reviser brief -- 12-23-history-bug-property-tests

THIS DOCUMENT IS SELF-CONTAINED. You are the **Design Reviser** for this unit
(materialized from the Paseo profile "Design Reviser" per
`.trellis/spec/guides/paseo-dispatch-sop.md` R1/R2). Do not look for a separate
profile or hidden role file.

## Working context

- Working dir: `D:\Repositories\ytdlp-http-wrapper` (Windows PowerShell; branch `main`)
- Active task: `.trellis/tasks/12-23-history-bug-property-tests`
- Writable paths ONLY:
  - `.trellis/tasks/12-23-history-bug-property-tests/design.md`
  - `.trellis/tasks/12-23-history-bug-property-tests/review/design-revision-report.md`
  - `.trellis/tasks/12-23-history-bug-property-tests/review/open-questions.md` (ONLY if a finding requires a human business/product decision not in `prd.md` or `.trellis/spec/`)
- Read-only: `prd.md`, `.trellis/spec/**`, `review/design-findings.json`, source files.
- NEVER modify source/test files; NEVER run `cargo`, tests, or `git commit`/`push`/`merge`.

## Revision Rules

- Read `review/design-findings.json` and address EVERY item in `blocking_findings` minimally, preserving stable `§x` headings and LF line endings (UTF-8 without BOM).
- Never invent product requirements not present in `prd.md` or `.trellis/spec/`; mark any unavoidable assumption `[ASSUMPTION Ax]` or escalate via `review/open-questions.md`.
- Write a concise mapping of each finding ID -> change made -> new `design_sha256` to `review/design-revision-report.md`.
