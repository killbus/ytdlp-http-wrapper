//! A handler may disappear; ownership of its process and temporary files must not.
use std::{io, process::ExitStatus, process::Stdio, sync::Arc, time::Duration};

use process_wrap::tokio::{ChildWrapper, CommandWrap};
use tempfile::TempDir;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{oneshot, OwnedSemaphorePermit},
    time::{timeout, Instant},
};
use tracing::{error, info, warn};

use crate::{models::RunResponse, process::*, routes::AppState};

const MAX_OUTPUT_BYTES: usize = 10 * 1024 * 1024;
#[cfg(unix)]
const TERMINATION_GRACE: Duration = Duration::from_secs(3);
const REAP_TIMEOUT: Duration = Duration::from_secs(2);

// Canonical paths stay authoritative for ownership checks; children receive
// Win32 syntax (PyInstaller constraint, see `crate::process`). This private
// delegate keeps the existing inline tests intact.
fn child_temp_path(path: &std::path::Path) -> std::path::PathBuf {
    normalize_child_temp_path(path)
}

pub struct Failure {
    pub code: String,
    pub message: String,
}

impl Failure {
    pub(crate) fn new(code: impl Into<String>, error: impl std::fmt::Display) -> Self {
        Self {
            code: code.into(),
            message: error.to_string(),
        }
    }
}

pub type Reply = Result<RunResponse, Failure>;

pub(crate) struct ExecutionBudget {
    pub duration: Duration,
    pub work_deadline: Option<Instant>,
}

fn interrupted_response() -> RunResponse {
    RunResponse {
        exit_code: -1,
        stdout: String::new(),
        stderr: String::new(),
    }
}

// Drop is a last resort, not successful cleanup. Preserve files and close admission
// if a panic/runtime abort interrupts the supervised path.
struct Resources {
    child: Option<Box<dyn ChildWrapper>>,
    temp: Option<TempDir>,
    state: Arc<AppState>,
    _permit: OwnedSemaphorePermit,
    finished: bool,
    kill_sent: bool,
}

impl Drop for Resources {
    fn drop(&mut self) {
        if !self.finished {
            self.state.begin_shutdown();
            if !self.kill_sent {
                if let Some(child) = self.child.as_mut() {
                    let _ = child.start_kill();
                }
            }
            if let Some(temp) = self.temp.take() {
                // keep() runs unconditionally: the preserved directory is the
                // safety net, not the (possibly disabled) log line.
                let path = temp.keep();
                error!(path = %path.display(), "Incomplete process cleanup; temporary directory preserved and admission closed");
            }
        }
    }
}

struct Drain<R> {
    reader: Option<R>,
    bytes: Vec<u8>,
    truncated: bool,
    limit: usize,
}

impl<R: AsyncRead + Unpin> Drain<R> {
    fn new(reader: Option<R>) -> Self {
        Self {
            reader,
            bytes: Vec::new(),
            truncated: false,
            limit: MAX_OUTPUT_BYTES,
        }
    }

    #[cfg(test)]
    fn with_limit(reader: Option<R>, limit: usize) -> Self {
        Self {
            reader,
            bytes: Vec::new(),
            truncated: false,
            limit,
        }
    }

    // Cancellation-safe reads keep the captured prefix across termination stages.
    async fn finish(&mut self) -> io::Result<()> {
        if let Some(reader) = self.reader.as_mut() {
            let mut chunk = [0; 8192];
            loop {
                let size = reader.read(&mut chunk).await?;
                if size == 0 {
                    break;
                }
                let keep = size.min(self.limit - self.bytes.len());
                self.bytes.extend_from_slice(&chunk[..keep]);
                self.truncated |= keep < size;
            }
        }
        self.reader = None;
        Ok(())
    }

    fn output(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

async fn collect(
    child: &mut dyn ChildWrapper,
    stdout: &mut Drain<tokio::process::ChildStdout>,
    stderr: &mut Drain<tokio::process::ChildStderr>,
) -> io::Result<ExitStatus> {
    // Wrapper wait() can start an uncancellable blocking group/job reaper.
    // Execution deadlines only wait on Tokio's direct child and the two pipes.
    let (status, out, err) =
        tokio::join!(child.inner_mut().wait(), stdout.finish(), stderr.finish());
    out?;
    err?;
    status
}

pub(crate) async fn supervise(
    request_id: String,
    args: Vec<String>,
    budget: ExecutionBudget,
    queue_ms: u64,
    state: Arc<AppState>,
    permit: OwnedSemaphorePermit,
    mut reply: oneshot::Sender<Reply>,
) {
    let started = Instant::now();
    let mut resources = Resources {
        child: None,
        temp: None,
        state: state.clone(),
        _permit: permit,
        finished: false,
        kill_sent: false,
    };
    let result = run(&request_id, &args, budget, &mut resources, &mut reply).await;
    let result_kind = match &result {
        Ok(response) if response.exit_code == -1 => "interrupted",
        Ok(_) => "completed",
        Err(failure) => failure.code.as_str(),
    };
    info!(
        request_id = %request_id,
        backend = "cli",
        queue_ms,
        supervisor_ms = started.elapsed().as_millis() as u64,
        result = result_kind,
        success = result.is_ok(),
        "yt-dlp supervision finished (including cleanup)"
    );
    if let Err(failure) = &result {
        error!(
            request_id = %request_id,
            backend = "cli",
            code = failure.code,
            error = %failure.message,
            "yt-dlp supervision failed"
        );
    }
    // Release the permit before publishing the response, but only after cleanup.
    drop(resources);
    let _ = reply.send(result);
}

async fn run(
    request_id: &str,
    args: &[String],
    budget: ExecutionBudget,
    resources: &mut Resources,
    reply: &mut oneshot::Sender<Reply>,
) -> Reply {
    let acquisition_started = Instant::now();
    if resources.state.shutdown.is_cancelled() || reply.is_closed() {
        resources.finished = true;
        info!(
            request_id,
            backend = "cli",
            acquisition_ms = acquisition_started.elapsed().as_millis() as u64,
            result = "shutting_down",
            "CLI backend acquisition stopped before process start"
        );
        return Err(Failure::new(
            "SHUTTING_DOWN",
            "Request cancelled before process start",
        ));
    }
    if budget
        .work_deadline
        .is_some_and(|deadline| deadline <= Instant::now())
    {
        resources.finished = true;
        return Ok(interrupted_response());
    }
    let temp = match create_owned_temp_dir(resources.state.temp_dir.as_deref(), "ytdlp-request-") {
        Ok(temp) => temp,
        Err(e) => {
            resources.finished = true;
            return Err(Failure::new("TEMP_FAILURE", e));
        }
    };
    let temp_path = temp.path().canonicalize();
    resources.temp = Some(temp);
    let temp_path = match temp_path {
        Ok(path) => path,
        Err(e) => {
            close_temp(resources)?;
            return Err(Failure::new("TEMP_FAILURE", e));
        }
    };
    let mut command = CommandWrap::with_new(&resources.state.binary_path, |cmd| {
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in ["TMPDIR", "TMP", "TEMP"] {
            cmd.env(key, child_temp_path(&temp_path));
        }
    });
    wrap_contained(&mut command);
    if budget
        .work_deadline
        .is_some_and(|deadline| deadline <= Instant::now())
    {
        close_temp(resources)?;
        return Ok(interrupted_response());
    }

    match command.spawn() {
        Ok(child) => resources.child = Some(child),
        Err(e) => {
            close_temp(resources)?;
            info!(
                request_id,
                backend = "cli",
                acquisition_ms = acquisition_started.elapsed().as_millis() as u64,
                result = "spawn_failure",
                "CLI backend acquisition failed"
            );
            return Err(Failure::new("SPAWN_FAILURE", e));
        }
    }
    let acquisition_ms = acquisition_started.elapsed().as_millis() as u64;
    let execution_started = Instant::now();
    let deadline = budget
        .work_deadline
        .map_or(execution_started + budget.duration, |work| {
            work.min(execution_started + budget.duration)
        });
    let child = resources
        .child
        .as_mut()
        .ok_or_else(|| Failure::new("SPAWN_FAILURE", "Missing child"))?;
    #[cfg(unix)]
    let pgid = child_pgid(child.as_mut())
        .ok_or_else(|| Failure::new("SPAWN_FAILURE", "Missing process group ID"))?;
    let mut stdout = Drain::new(child.stdout().take());
    let mut stderr = Drain::new(child.stderr().take());
    let (completed, reason) = tokio::select! {
        biased;
        _ = resources.state.shutdown.cancelled() => (None, "shutdown"),
        _ = reply.closed() => (None, "handler_cancelled"),
        result = tokio::time::timeout_at(deadline, collect(child.as_mut(), &mut stdout, &mut stderr)) => {
            match result {
                Ok(result) => (Some(result), "completed"),
                Err(_) => (None, "timeout"),
            }
        },
    };
    let interrupted = completed.is_none();
    let execution_ms = execution_started.elapsed().as_millis() as u64;
    let cleanup_started = Instant::now();
    if interrupted {
        warn!(
            request_id,
            backend = "cli",
            reason,
            "Terminating yt-dlp process tree"
        );
        #[cfg(unix)]
        {
            if let Err(e) = send_sigterm_ignoring_esrch(child.as_mut()) {
                warn!(
                    request_id,
                    backend = "cli",
                    error = %e,
                    "SIGTERM failed; escalating"
                );
            }
            let _ = timeout(TERMINATION_GRACE, async {
                let status = collect(child.as_mut(), &mut stdout, &mut stderr).await?;
                wait_for_group(pgid).await?;
                Ok::<_, io::Error>(status)
            })
            .await;
        }
    }
    // Even a successful leader may leave descendants with closed stdout/stderr.
    start_kill_ignoring_esrch(child.as_mut()).map_err(|e| Failure::new("CLEANUP_FAILURE", e))?;
    resources.kill_sent = true;
    let cleanup = timeout(REAP_TIMEOUT, async {
        let collected = collect(child.as_mut(), &mut stdout, &mut stderr).await;
        #[cfg(unix)]
        wait_for_group(pgid).await?;
        #[cfg(windows)]
        child.wait().await?; // Only after successful TerminateJobObject.
        collected
    })
    .await;
    let status = match cleanup {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => return Err(Failure::new("CLEANUP_FAILURE", e)),
        Err(e) => {
            #[cfg(windows)]
            if let Some(child) = resources.child.take() {
                // process-wrap may be polling a raw completion-port handle on a
                // blocking thread. Keep it valid if the OS cannot finish the kill.
                std::mem::forget(child);
            }
            return Err(Failure::new("CLEANUP_FAILURE", e));
        }
    };
    if stdout.truncated || stderr.truncated {
        warn!(
            request_id,
            backend = "cli",
            stdout_truncated = stdout.truncated,
            stderr_truncated = stderr.truncated,
            limit = MAX_OUTPUT_BYTES,
            "Process output truncated"
        );
    }
    resources.child.take();
    close_temp(resources)?;
    info!(
        request_id,
        backend = "cli",
        acquisition_ms,
        execution_ms,
        cleanup_ms = cleanup_started.elapsed().as_millis() as u64,
        result = reason,
        reason,
        interrupted,
        "yt-dlp execution phases completed"
    );
    if let Some(Err(e)) = completed {
        return Err(Failure::new("COLLECT_FAILURE", e));
    }
    Ok(RunResponse {
        exit_code: if interrupted {
            -1
        } else {
            status.code().unwrap_or(-1)
        },
        stdout: stdout.output(),
        stderr: stderr.output(),
    })
}

#[cfg(all(test, windows))]
mod path_tests {
    use super::child_temp_path;
    use std::path::{Path, PathBuf};

    #[test]
    fn pyinstaller_temp_uses_win32_paths() {
        assert_eq!(
            child_temp_path(Path::new(r"\\?\D:\some path\temp")),
            PathBuf::from(r"D:\some path\temp")
        );
        assert_eq!(
            child_temp_path(Path::new(r"\\?\UNC\server\share\temp")),
            PathBuf::from(r"\\server\share\temp")
        );
        assert_eq!(
            child_temp_path(Path::new(r"D:\temp")),
            PathBuf::from(r"D:\temp")
        );
    }
}

fn close_temp(resources: &mut Resources) -> Result<(), Failure> {
    if let Some(temp) = resources.temp.take() {
        close_temp_dir(temp).map_err(|(path, e)| {
            Failure::new("TEMP_CLEANUP_FAILURE", format!("{}: {e}", path.display()))
        })?;
    }
    resources.finished = true;
    Ok(())
}

#[cfg(test)]
mod property_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{child_temp_path, close_temp, AppState, Drain, Resources, MAX_OUTPUT_BYTES};
    use proptest::prelude::*;
    use std::collections::VecDeque;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::task::{Context, Poll};
    use tempfile::TempDir;
    use tokio::io::{AsyncRead, ReadBuf};

    fn prop_config() -> ProptestConfig {
        ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    /// Delivers a payload across arbitrary chunk sizes (including 1-byte
    /// chunks, multi-chunk splits, and pending-yield ticks) and records the
    /// total bytes delivered, surviving `Drain::finish` dropping the reader.
    struct ChunkedAsyncReader {
        payload: Vec<u8>,
        offset: usize,
        chunks: VecDeque<usize>,
        consumed: Arc<AtomicUsize>,
        polls: u64,
    }

    impl ChunkedAsyncReader {
        fn new(payload: Vec<u8>, chunks: Vec<usize>, consumed: Arc<AtomicUsize>) -> Self {
            Self {
                payload,
                offset: 0,
                chunks: chunks.into(),
                consumed,
                polls: 0,
            }
        }
    }

    impl AsyncRead for ChunkedAsyncReader {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            this.polls += 1;
            if this.polls.is_multiple_of(64) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let remaining = this.payload.len() - this.offset;
            if remaining == 0 {
                return Poll::Ready(Ok(()));
            }
            let size = this.chunks.pop_front().unwrap_or(8192);
            let take = remaining.min(size).min(buf.remaining());
            let end = this.offset + take;
            buf.put_slice(&this.payload[this.offset..end]);
            this.offset = end;
            this.consumed.fetch_add(take, Ordering::Relaxed);
            Poll::Ready(Ok(()))
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio current-thread runtime")
    }

    fn path_segment() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                6 => prop::char::range('a', 'z'),
                2 => prop::char::range('0', '9'),
                1 => Just('-'),
            ],
            1..=10,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    /// Windows verbatim drive / verbatim UNC / standard drive / standard UNC /
    /// POSIX temp-path shapes, exercising every branch of `child_temp_path`.
    fn any_temp_path_text() -> impl Strategy<Value = String> {
        (
            prop::sample::select(vec![
                "verbatim_drive",
                "verbatim_unc",
                "drive",
                "unc",
                "posix",
            ]),
            prop::collection::vec(path_segment(), 1..=4),
        )
            .prop_map(|(class, segments)| {
                let joined = segments.join("\\");
                match class {
                    "verbatim_drive" => format!(r"\\?\C:\{joined}"),
                    "verbatim_unc" => format!(r"\\?\UNC\server\share\{joined}"),
                    "drive" => format!(r"C:\{joined}"),
                    "unc" => format!(r"\\server\share\{joined}"),
                    _ => format!("/tmp/{joined}"),
                }
            })
    }

    #[derive(Debug, Clone, Copy)]
    enum LifecycleOp {
        NormalExit,
        SpawnFailure,
        CollectFailure,
        UncertainCleanup,
        TempCleanupFailure,
        AbortDropBeforeFinish,
    }

    fn lifecycle_op() -> impl Strategy<Value = LifecycleOp> {
        prop::sample::select(vec![
            LifecycleOp::NormalExit,
            LifecycleOp::SpawnFailure,
            LifecycleOp::CollectFailure,
            LifecycleOp::UncertainCleanup,
            LifecycleOp::TempCleanupFailure,
            LifecycleOp::AbortDropBeforeFinish,
        ])
    }

    /// Exercises the `tracing::error!` path in `Resources::drop` under a real
    /// subscriber, matching production. `temp.keep()` itself runs
    /// unconditionally, subscriber or not (see the dedicated NoSubscriber test).
    fn enable_error_logging() -> tracing::subscriber::DefaultGuard {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::ERROR)
            .with_writer(std::io::sink)
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    fn assert_lifecycle_invariants(
        state: &AppState,
        admission_open: bool,
        max_concurrent: usize,
        sentinel: &Path,
    ) {
        if admission_open {
            assert_eq!(state.semaphore.available_permits(), max_concurrent);
            assert!(!state.shutdown.is_cancelled());
        } else {
            assert!(state.shutdown.is_cancelled());
            assert!(state.semaphore.is_closed());
        }
        assert!(
            sentinel.is_file(),
            "unrelated sibling temp dir must survive"
        );
    }

    proptest! {
        #![proptest_config(prop_config())]

        #[test]
        fn bounded_drain_keeps_exact_prefix_and_drains_to_eof(
            limit in 0usize..=4096,
            payload in prop::collection::vec(any::<u8>(), 0..=8192),
            chunk_sizes in prop::collection::vec(1usize..=512, 1..=64),
        ) {
            let consumed = Arc::new(AtomicUsize::new(0));
            let reader = ChunkedAsyncReader::new(
                payload.clone(),
                chunk_sizes,
                Arc::clone(&consumed),
            );
            let mut drain = Drain::with_limit(Some(reader), limit);
            let runtime = runtime();
            runtime.block_on(async {
                drain.finish().await.unwrap();
            });
            let expected_len = payload.len().min(limit);
            prop_assert_eq!(drain.bytes.len(), expected_len);
            prop_assert_eq!(&drain.bytes, &payload[..expected_len]);
            prop_assert_eq!(drain.truncated, payload.len() > limit);
            prop_assert!(drain.reader.is_none());
            prop_assert_eq!(consumed.load(Ordering::Relaxed), payload.len());
        }

        #[test]
        fn child_temp_path_is_idempotent_and_maps_verbatim(text in any_temp_path_text()) {
            let once = child_temp_path(Path::new(&text));
            #[cfg(windows)]
            let out = once.to_string_lossy().into_owned();
            let twice = child_temp_path(&once);
            prop_assert_eq!(twice, once);

            #[cfg(windows)]
            {
                prop_assert!(!out.starts_with(r"\\?\"));
                if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                    prop_assert_eq!(out, format!(r"\\{rest}"));
                } else if let Some(rest) = text.strip_prefix(r"\\?\") {
                    prop_assert_eq!(out, rest);
                } else {
                    prop_assert_eq!(out, text);
                }
            }
        }

        #[test]
        fn lifecycle_model_closes_admission_and_preserves_temp(
            ops in prop::collection::vec(lifecycle_op(), 1..=12),
            max_concurrent in 1usize..=4,
        ) {
            let state = Arc::new(AppState::new(
                PathBuf::from("yt-dlp-placeholder"),
                max_concurrent,
                None,
            ));
            let sibling = TempDir::new().unwrap();
            let sentinel = sibling.path().join("sentinel.txt");
            std::fs::write(&sentinel, b"survivor").unwrap();
            let mut admission_open = true;
            // Temp dirs preserved across iterations (UncertainCleanup,
            // AbortDropBeforeFinish, TempCleanupFailure) are reclaimed
            // best-effort after the final lifecycle assertions.
            let mut preserved_dirs: Vec<PathBuf> = Vec::new();
            #[cfg(windows)]
            let mut preserved_locks: Vec<std::fs::File> = Vec::new();
            #[cfg(unix)]
            let mut preserved_locked_dirs: Vec<PathBuf> = Vec::new();

            let _logging = enable_error_logging();
            let runtime = runtime();
            runtime.block_on(async {
                for op in &ops {
                    assert_lifecycle_invariants(
                        &state,
                        admission_open,
                        max_concurrent,
                        &sentinel,
                    );

                    let permit = match Arc::clone(&state.semaphore).acquire_owned().await {
                        Ok(permit) => permit,
                        Err(_) => {
                            assert!(!admission_open, "open admission must never fail to acquire");
                            continue;
                        }
                    };
                    assert!(admission_open);

                    let owned = TempDir::new().unwrap();
                    let owned_path = owned.path().to_path_buf();
                    let mut resources = Resources {
                        child: None,
                        temp: Some(owned),
                        state: Arc::clone(&state),
                        _permit: permit,
                        finished: false,
                        kill_sent: matches!(
                            op,
                            LifecycleOp::CollectFailure | LifecycleOp::UncertainCleanup
                        ),
                    };

                    match op {
                        LifecycleOp::NormalExit | LifecycleOp::SpawnFailure | LifecycleOp::CollectFailure => {
                            close_temp(&mut resources).ok().expect("settled cleanup must succeed");
                            assert!(resources.finished);
                            drop(resources);
                            assert!(
                                !owned_path.exists(),
                                "settled cleanup must reclaim the owned temp dir"
                            );
                        }
                        LifecycleOp::UncertainCleanup | LifecycleOp::AbortDropBeforeFinish => {
                            drop(resources);
                            assert!(
                                owned_path.exists(),
                                "uncertain cleanup must preserve the owned temp dir"
                            );
                        }
                        LifecycleOp::TempCleanupFailure => {
                            // Hold an OS-level cleanup blocker while Resources
                            // still owns the TempDir, so the real close_temp
                            // fails at the OS layer without ever calling
                            // temp.keep() or resources.temp.take().
                            #[cfg(windows)]
                            {
                                use std::os::windows::fs::OpenOptionsExt;
                                let lock = std::fs::OpenOptions::new()
                                    .write(true)
                                    .create(true)
                                    .truncate(true)
                                    .share_mode(0)
                                    .open(owned_path.join("lock"))
                                    .unwrap();
                                preserved_locks.push(lock);
                            }
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                let locked = owned_path.join("locked");
                                std::fs::create_dir(&locked).unwrap();
                                std::fs::write(locked.join("lock"), b"").unwrap();
                                let mut perms = std::fs::metadata(&locked).unwrap().permissions();
                                perms.set_mode(0o555);
                                std::fs::set_permissions(&locked, perms).unwrap();
                                preserved_locked_dirs.push(locked);
                            }

                            let failure = close_temp(&mut resources)
                                .expect_err("blocked temp cleanup must fail");
                            assert_eq!(failure.code, "TEMP_CLEANUP_FAILURE");
                            assert!(
                                !resources.finished,
                                "failed temp cleanup must not mark resources finished"
                            );
                            drop(resources);
                            assert!(
                                owned_path.exists(),
                                "failed temp removal must preserve the directory"
                            );
                        }
                    }

                    if matches!(
                        op,
                        LifecycleOp::UncertainCleanup
                            | LifecycleOp::TempCleanupFailure
                            | LifecycleOp::AbortDropBeforeFinish
                    ) {
                        admission_open = false;
                        preserved_dirs.push(owned_path);
                    }

                    assert_lifecycle_invariants(
                        &state,
                        admission_open,
                        max_concurrent,
                        &sentinel,
                    );
                }
                assert_lifecycle_invariants(&state, admission_open, max_concurrent, &sentinel);
            });

            // Post-assertion cleanup: release OS blockers and reclaim the
            // preserved temp dirs best-effort. On unix the read-only `locked`
            // subdir must be restored to 0o700 before remove_dir_all can
            // succeed; on windows dropping the share_mode(0) handles releases
            // the delete lock.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for dir in &preserved_locked_dirs {
                    let mut perms = std::fs::metadata(dir).unwrap().permissions();
                    perms.set_mode(0o700);
                    std::fs::set_permissions(dir, perms).unwrap();
                }
            }
            #[cfg(windows)]
            {
                preserved_locks.clear();
            }
            for dir in preserved_dirs {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn resources_drop_preserves_temp_dir_without_subscriber() {
        let state = Arc::new(AppState::new(PathBuf::from("yt-dlp-placeholder"), 1, None));
        let owned = TempDir::new().unwrap();
        let owned_path = owned.path().to_path_buf();
        let runtime = runtime();
        runtime.block_on(async {
            let permit = Arc::clone(&state.semaphore).acquire_owned().await.unwrap();
            let resources = Resources {
                child: None,
                temp: Some(owned),
                state: Arc::clone(&state),
                _permit: permit,
                finished: false,
                kill_sent: false,
            };
            // Force the no-subscriber case explicitly: `temp.keep()` must run
            // even though `tracing::error!` field expressions are skipped.
            {
                let _no_subscriber =
                    tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::new());
                drop(resources);
            }
        });
        assert!(
            owned_path.exists(),
            "Resources::drop must preserve the owned temp dir without a tracing subscriber"
        );
        let _ = std::fs::remove_dir_all(owned_path);
    }

    #[test]
    fn real_cap_boundary_keeps_10mib_prefix_and_drains_to_eof() {
        let payload: Vec<u8> = (0..MAX_OUTPUT_BYTES + 4096)
            .map(|i| (i % 251) as u8)
            .collect();
        let consumed = Arc::new(AtomicUsize::new(0));
        let reader = ChunkedAsyncReader::new(payload.clone(), vec![8192; 4], Arc::clone(&consumed));
        let mut drain = Drain::new(Some(reader));
        runtime().block_on(async {
            drain.finish().await.unwrap();
        });
        assert_eq!(drain.bytes.len(), MAX_OUTPUT_BYTES);
        assert_eq!(&drain.bytes, &payload[..MAX_OUTPUT_BYTES]);
        assert!(drain.truncated);
        assert!(drain.reader.is_none());
        assert_eq!(consumed.load(Ordering::Relaxed), payload.len());
    }
}
