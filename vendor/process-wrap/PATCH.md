# Local process-wrap 9.1.0 correction

Source: https://crates.io/crates/process-wrap/9.1.0

- Upstream repository: https://github.com/watchexec/process-wrap
- Published VCS revision: `3d856eebd02799d025237134db51d05bbc4f1434`
- Registry archive SHA-256: `2e842efad9119158434d193c6682e2ebee4b44d6ad801d7b349623b3f57cdf55`
- Original licenses and COPYRIGHT are preserved. Source, tests and Cargo
  manifests come from that archive; no API or dependency version changes.

The source correction is `src/windows.rs::wait_on_job`: a successful
completion-port dequeue does not imply that all processes have exited. Only
`JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO` ends the wait. Blocking waits consume other
notifications and keep waiting; polling waits report `Continue`. Only the
documented wait timeout is treated as a retry; other OS errors propagate.
The job-object feature also enables `Win32_System_SystemServices` to import the
official completion message constant. Both vendored Cargo manifests record it.

Application coverage lives in `tests/resident_worker_pool.rs` (a real parent
exits while its descendant remains in the job) and the resident-worker pending
wait regression. Wrapper cleanup must preserve a handle if an earlier blocking
wait is still pending; invoking the library's cached second wait cannot prove
cleanup.

Remove this patch only when a pinned upstream version both implements these
notification/error semantics and passes the native Windows regressions, plus
the repository's Linux lifecycle checks. Do not infer that a newer version
fixes this merely from successful compilation.
