# Runtime optimization audit corrections — 2026-12-27

Audit range: `4b987d569dcaa53d9156f1770457ae424f0ae6aa..5e6f24a5b48e3d508587f51e869cb93d0ee86e03`.
This report is versioned alongside the correction code. It records verified
evidence and outstanding gates; it is not a release or performance acceptance.

## Corrected behavior

1. Runtime preparation exports the installed yt-dlp option grammar. `/run`
   scans values, aliases, abbreviations and short clusters under the same
   runtime lease used for execution. This closes `-o -- --exec ...`, permits
   attached output/user values containing `U`, and permits full `--netrc`.
   Unknown, incomplete and dynamically expanded structures fail before admission.
2. The pool owns startup/dispatch/cleanup tasks until settlement, independently
   of HTTP/start/shutdown callers. Cancellation includes lazy replacement and
   partial startup. Cleanup uncertainty remains visible and prevents rollback.
3. Cache removal reads `ParsedOptions.options.rm_cachedir`, clears the current
   worker's data caches, and calls upstream disk removal. Removal alone does not
   download or immediately refill caches.
4. A failing cached-player attempt receives at most one uncached retry; a
   fallback exception propagates without another attempt or duplicated initial
   results.
5. Native review uncovered an additional Windows dependency defect: process-wrap
   9.1.0 considered any completion-port event proof of job completion. Its local
   patch now requires `ACTIVE_PROCESS_ZERO` and propagates non-timeout errors.
   A previous timed-out job waiter cannot be replaced with a cached second wait
   as evidence of cleanup. Provenance and removal criteria are in
   `vendor/process-wrap/PATCH.md`; dependency versions remain unchanged.

## Verified evidence

- Added Python regressions fail against the audited worker in isolated memory
  and pass after correction: standalone removal incorrectly downloaded, and
  cached error plus fallback exception previously attempted
  `cached → uncached → uncached`.
- Python fake worker tests: 36 passed. Boot orchestration tests: 9 passed.
- Real locally cached yt-dlp 2026.07.04: 8 integration tests passed. These use
  real ParsedOptions/cache/EJS types and solver flow; network and JS subprocess
  boundaries are replaced. They do not prove live CDN signatures work.
- The same real parser supplied 5,244 argument cases matching Rust consumption.
  Option actions are observed without executing downloads, commands, config
  loading or credential prompts.
- HTTP argument/resource contract tests: 10 passed. Argument unit/property
  tests: 6 passed. Activation/rollback schema selection test passed.
- Real offline installer fixtures passed warm reuse, embedded worker replacement
  and candidate installation/rollback with the new probe metadata.
- Windows native tests prove cancelled initial/partial/lazy startup reaps real
  parent and descendant PIDs and stops heartbeats, with no late publication.
  The added job-notification regression failed before the dependency patch
  (shutdown wrongly succeeded in about 0.57s), and passed after it (about 3.67s).
  A separate fault-injected pending-wait test verifies no second wait and no
  premature handle close.
- After the dependency patch, the Windows pool suite passed 22/22; the CLI
  exited-parent regression also passed with both open-pipe and quiet descendants.
- Incremental library Clippy/type checking, final formatting and whitespace
  checks passed.

## Current optimization boundaries

The audited/current worker has **no ytcfg cache**. Its preprocessed-player cache
holds at most **8 entries**, each at most **16 MiB** UTF-8; player metadata is
bounded at 128 entries. A new YoutubeDL and cookiejar are created per request.
No final media URLs, cookies or authenticated responses are cached.

`--no-cache-dir` bypasses player data/preprocessed caches; JS runtime information,
extractor structure and HTTP transports are separate. `--rm-cache-dir` clears
the current worker only; it does not broadcast. Verbose requests bypass the
HTTP adapter pool, so verbose timing cannot establish normal pooled performance.

Archived acceptance that described a ytcfg cache or a 4 MiB player bound is
historical evidence about a different implementation. It is preserved, and is
not evidence that this correction passes its gates.

## Outstanding gates and limitations

- Full locked Clippy/all-target tests/release build and Linux/Windows CI remain
  required. The Docker gate now invokes the real installed worker's dependency
  tests and safe HTTP parameter cases on both backends; that container gate has
  not yet been executed for this correction.
- CI now includes the real-parser differential gate on both operating systems,
  using the repository's configured initial yt-dlp version 2026.10.26.
- Helper and fixture tests prove schema propagation and rollback; there is no
  end-to-end concurrent HTTP test spanning a live version switch yet.
- Same-dependency, same-account, same-egress performance A/B has not been run.
  No p50/p95, resource-stability or optional-hook benefit claim is made. The
  planned gate still requires at least 5 cold and 20 warm samples per selected
  case, identity/format equivalence, bounded media Range validation, player/JS
  counts, connection reuse and RSS/handle or FD measurements.
- A downstream indexedMedia `source_stale` result is not repaired or attributed
  by these tests. Its owner maps several source HTTP rejection codes to one
  error. Determining an optimization regression requires source status/track,
  deployed instance identity and controlled cold/warm comparisons.

GitHub preparation was blocked when the sandbox could not read the existing
gh login and the automatic approval service failed with an expired/invalid
refresh token. No push, PR, deployment or production configuration change is
represented by this report.
