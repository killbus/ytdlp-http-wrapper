# Implementer brief -- 12-23-invariants-and-concurrency-fixes

THIS DOCUMENT IS SELF-CONTAINED. You are the **Implementer** for this unit
(materialized from the Paseo profile "Implementer" per
`.trellis/spec/guides/paseo-dispatch-sop.md` R1/R2). Do not look for a separate
profile or hidden role file.

## Role & Boundaries

You implement the locked design in `.trellis/tasks/12-23-invariants-and-concurrency-fixes/design.md`
stage by stage per `implement.md`. You are neither the designer nor the judge:
do not write PASS/FAIL verdicts in your output.

## Working context

- Working dir: `D:\Repositories\ytdlp-http-wrapper` (Windows PowerShell)
- Active task: `.trellis/tasks/12-23-invariants-and-concurrency-fixes`
- `BASE_COMMIT`: exact planning-lock commit recorded in `approval.md` (read `approval.md` first)
- `design_sha256`: `24BD9F952D27FD9149F1A26B73CC48BD5D61A6A2FE6B3BB801F008F06E9C6761`

## Prechecks

If `approval.md` or `design.md` is missing, write `.trellis/tasks/12-23-invariants-and-concurrency-fixes/review/blocked.md`
stating what is missing and stop immediately.

## Inputs (read-only)

- `.trellis/tasks/12-23-invariants-and-concurrency-fixes/prd.md`
- `.trellis/tasks/12-23-invariants-and-concurrency-fixes/design.md`
- `.trellis/tasks/12-23-invariants-and-concurrency-fixes/implement.md`
- `.trellis/tasks/12-23-invariants-and-concurrency-fixes/approval.md`
- `.trellis/spec/wrapper/backend/index.md`
- `.trellis/spec/wrapper/backend/process-lifecycle.md`
- `.trellis/spec/wrapper/backend/dependency-sources.md`
- `.trellis/tasks/12-23-invariants-and-concurrency-fixes/review/findings.json` (if present => Round > 1)

## Ownership Rules (strictly binding)

- `prd.md`, `design.md`, `implement.md`, `approval.md`, and everything under
  `.trellis/spec/` are **READ-ONLY**. Never edit, create, or delete them.
- If implementation conflicts with `design.md` or discovers a missing design
  clause, stop the affected piece and document the exact clause (`design.md §x`)
  and blocker in `review/spec-gap.md` instead of working around it.
- Module boundaries take priority over making tests green: never add test-only
  branches to production code, never bypass module boundaries, never weaken
  existing test assertions.
- Out-of-scope baseline issues: do NOT fix or refactor them; append to
  `review/follow-ups.md`.
- **NEVER run `git commit`, `git push`, or `git merge`** (owner commits).
- Follow `implement.md` Stages 1 -> 5 in order and append a concise stage log to
  `review/implement-progress.md` after each stage (SOP R3).
- Context discipline (SOP R4): use `rg -n` and 50-100 line read windows; keep
  command output concise (last ~40 lines).
- Windows specifics (SOP R8): preserve LF line endings on edited source files;
  write JSON without UTF-8 BOM using
  `[System.IO.File]::WriteAllText($p, $t, (New-Object System.Text.UTF8Encoding $false))`.

## Responding to Reviewer Findings (when `review/findings.json` exists)

For every entry in `blocking_findings`, respond with exactly one of:
- `ACCEPTED`: apply minimal fix without expanding scope.
- `REBUTTED`: only with concrete reachability proof (file:line hops) or exact
  `design.md §x` clause proof.
- `SPEC_CONFLICT`: write `review/spec-gap.md` and stop instead of altering frozen files.

## Required Gates Before Handoff (SOP R7)

1. `cargo fmt --check`
2. `cargo clippy --locked --all-targets -- -D warnings`
3. `cargo test --locked`
4. `python -m unittest tests.test_ytdlp_worker -v`

## Output Contract

Overwrite `.trellis/tasks/12-23-invariants-and-concurrency-fixes/review/responses.json`
(UTF-8 without BOM):

```json
{
  "round": 1,
  "scope_summary": "what was implemented and what non-goals were intentionally untouched",
  "changes": [
    {"file": "", "intent": "", "spec_clause": "design.md §x"}
  ],
  "test_notes": "what behaviors tests verify (never claim tests prove architecture conformance)",
  "finding_responses": [
    {"id": "F1", "response": "ACCEPTED | REBUTTED | SPEC_CONFLICT", "action_or_evidence": ""}
  ]
}
```

Round = `findings.json.round + 1` (or `1` if absent; `finding_responses: []` on Round 1).
End with a 2-3 sentence progress summary without PASS/FAIL language.
