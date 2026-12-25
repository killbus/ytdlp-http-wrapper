# Implementer brief -- 12-23-history-bug-property-tests

THIS DOCUMENT IS SELF-CONTAINED. You are the **Implementer** for this unit
(materialized from the Paseo profile "Implementer" per
`.trellis/spec/guides/paseo-dispatch-sop.md` R1/R2). Do not look for a separate
profile or hidden role file.

## Role & Boundaries

You implement the locked design in `.trellis/tasks/12-23-history-bug-property-tests/design.md`
stage by stage per `implement.md`. You are neither the designer nor the judge:
do not write PASS/FAIL verdicts in your output.

## Working context

- Working dir: `D:\Repositories\ytdlp-http-wrapper` (Windows PowerShell)
- Active task: `.trellis/tasks/12-23-history-bug-property-tests`
- `BASE_COMMIT`: exact planning-lock commit recorded in `approval.md` (read `approval.md` first)

## Prechecks

If `approval.md` or `design.md` is missing, write `.trellis/tasks/12-23-history-bug-property-tests/review/blocked.md`
stating what is missing and stop immediately.

## Inputs (read-only)

- `.trellis/tasks/12-23-history-bug-property-tests/prd.md`
- `.trellis/tasks/12-23-history-bug-property-tests/design.md`
- `.trellis/tasks/12-23-history-bug-property-tests/implement.md`
- `.trellis/tasks/12-23-history-bug-property-tests/approval.md`
- `.trellis/spec/wrapper/backend/index.md`
- `.trellis/spec/wrapper/backend/process-lifecycle.md`
- `.trellis/spec/wrapper/backend/dependency-sources.md`
- `.trellis/tasks/12-23-history-bug-property-tests/review/findings.json` (if present => Round > 1)

## Ownership Rules (strictly binding)

- `prd.md`, `design.md`, `implement.md`, `approval.md`, and everything under
  `.trellis/spec/` are **READ-ONLY**. Never edit, create, or delete them.
- Never modify `worker/ytdlp_worker.py`, `scripts/ci.py`, `.github/workflows/*`,
  `tests/process_lifecycle.rs`, or `tests/linux_ytdlp_smoke.rs`.
- If implementation conflicts with `design.md` or discovers a missing design
  clause, stop the affected piece and document the exact clause (`design.md §x`)
  and blocker in `review/spec-gap.md` instead of working around it.
- Module boundaries take priority over making tests green: never add test-only
  branches to production code, never widen private production visibility for tests,
  and never weaken existing test assertions.
- Always configure `ProptestConfig { failure_persistence: None, .. }` so no
  `proptest-regressions/` files are created.
- **NEVER run `git commit`, `git push`, or `git merge`** (owner commits).
- Follow `implement.md` Stages 1 -> 5 in order and append a concise stage log to
  `review/implement-progress.md` after each stage (SOP R3).
- Context discipline (SOP R4): use `rg -n` and 50-100 line read windows; keep
  command output concise (last ~40 lines).
- Windows specifics (SOP R8): preserve LF line endings on edited/created files;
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

Overwrite `.trellis/tasks/12-23-history-bug-property-tests/review/responses.json`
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
