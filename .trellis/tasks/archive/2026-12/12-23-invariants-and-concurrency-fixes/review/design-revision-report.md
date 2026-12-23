# Design Revision Report — Round 1 (G1)

Task: `.trellis/tasks/12-23-invariants-and-concurrency-fixes`
Scope: `design.md` §3 only, closing blocking finding **G1** (criterion D2) from `review/design-findings.json`.

## Finding addressed

**G1**: §3 declared "Allowed module dependency DAG" while the graph contained mutual `routes <-> executor`, `routes <-> backend`, and `routes <-> online_update` edges, and line 69 asserted an unqualified "No dependency cycles anywhere in `src/`." Baseline `b3901b6` genuinely contains these cycles (`src/routes.rs:12` ↔ `src/executor.rs:11`, `src/routes.rs:19` ↔ `src/backend.rs:17`, `src/routes.rs:20` ↔ `src/online_update.rs:10`, plus `src/supervisor.rs:17 ──> routes::AppState` closing longer cycles), so §3 was internally inconsistent and downstream could not tell whether the mutual references were approved invariants or defects to break.

## Edits made (design.md §3)

1. Retitled the graph lead-in from "Allowed module dependency DAG" to "Module dependency graph (edges unchanged from baseline `b3901b6`)" so the diagram no longer claims to be a DAG.
2. Inserted a **Cycle policy** block between the graph and the forbidden-reverse-dependency list that:
   - names `routes::AppState` as the shared runtime container causing the mutual references;
   - enumerates all three pre-existing 2-cycles with baseline file:line evidence (`routes.rs:12`/`executor.rs:11`, `routes.rs:19`/`backend.rs:17`, `routes.rs:20`/`online_update.rs:10`);
   - notes `supervisor.rs:17 ──> routes::AppState` closes longer cycles through executor/backend/online_update;
   - declares these pre-existing cycles intentionally retained and the **only** permitted cycles in `src/` (every baseline cycle passes through `routes::AppState`);
   - states breaking them (extracting `AppState` to a leaf module) is out of scope (§1, §9), deferred to Child 3.
3. Replaced the blanket "No dependency cycles anywhere in `src/`." bullet with: no **NEW** dependency cycles may be introduced — the enumerated `routes::AppState` mutual references are the only permitted cycles, and no change may add an edge creating a cycle absent from baseline `b3901b6`.

## Verification

- All baseline `use crate::` edges re-checked against `b3901b6` working tree via grep (routes.rs, executor.rs, backend.rs, online_update.rs, supervisor.rs, resident_worker*.rs, models.rs); the enumerated cycles match actual imports.
- Remaining forbidden-reverse-dependency bullets are unchanged and remain consistent with the cycle policy (they forbid edges into leaves / upward modules, not the retained `AppState` cycles).
- No other section in design.md references a zero-cycle claim (grep for "DAG"/"cycle" confirms §3 is the only location).
- No new `[ASSUMPTION]` needed: every added detail traces to baseline `b3901b6` imports and the existing §1/§9 scope statements.
- Encoding preserved: UTF-8 without BOM, LF-only line endings (0 CR bytes).

## Out-of-scope gaps

None. No product-ambiguity requiring `review/open-questions.md`.
