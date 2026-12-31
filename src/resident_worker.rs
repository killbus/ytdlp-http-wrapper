use process_wrap::tokio::{ChildWrapper, CommandWrap};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::time::{timeout, Duration};
use tokio_util::sync::CancellationToken;

use crate::{models::RunResponse, process::*, worker_protocol::*};

const STARTUP_ID: &str = "startup";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const CANCELLATION_GRACE: Duration = Duration::from_millis(500);
const TERMINATION_GRACE: Duration = Duration::from_secs(3);
const REAP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DIAGNOSTIC_BYTES: usize = 10 * 1024 * 1024;
const MAX_RESULT_STREAM_BYTES: usize = 10 * 1024 * 1024;
const UNHEALTHY: &str = "worker has been retired and cannot accept another request";
const CANCELLED: &str = "resident worker request was cancelled before completion";
const TIMED_OUT: &str = "resident worker request exceeded its deadline";
const OUTPUT_LIMIT: &str = "worker result exceeded the 10 MiB per-stream limit";
#[cfg(unix)]
const REAP_WHAT: &str = "worker process group was not reaped before deadline";
#[cfg(not(unix))]
const REAP_WHAT: &str = "worker job was not reaped before deadline";

fn err(code: &'static str, message: impl fmt::Display) -> ResidentWorkerError {
    ResidentWorkerError::new(code, message)
}
fn serr(e: impl fmt::Display) -> ResidentWorkerError {
    err("WORKER_SPAWN_FAILURE", e)
}
fn sherr(e: impl fmt::Display) -> ResidentWorkerError {
    err("WORKER_SHUTDOWN_FAILURE", e)
}
fn herr(e: impl fmt::Display) -> ResidentWorkerError {
    err("WORKER_HANDSHAKE_FAILURE", e)
}
fn terr(e: impl fmt::Display) -> ResidentWorkerError {
    err("WORKER_TERMINATION_FAILURE", e)
}

#[derive(Clone, Debug)]
pub struct ResidentWorkerConfig {
    pub python_path: PathBuf,
    pub worker_path: PathBuf,
    pub python_path_entries: Vec<PathBuf>,
    pub generation_id: String,
    pub worker_id: String,
    pub expected_yt_dlp_version: String,
    /// Per-request temp parent (CLI `--temp-dir` parity); `None` = system temp.
    pub temp_dir: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct ResidentWorkerError {
    code: String,
    message: String,
}

#[rustfmt::skip]
impl ResidentWorkerError {
    fn new(code: impl Into<String>, message: impl fmt::Display) -> Self {
        Self { code: code.into(), message: message.to_string() }
    }
    pub(crate) fn manager_error(code: impl Into<String>, message: impl fmt::Display) -> Self {
        Self::new(code, message)
    }
    pub fn code(&self) -> &str { &self.code }
    pub fn message(&self) -> &str { &self.message }
}

impl fmt::Display for ResidentWorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ResidentWorkerError {}

impl From<ProtocolError> for ResidentWorkerError {
    fn from(error: ProtocolError) -> Self {
        Self::new("WORKER_PROTOCOL_FAILURE", error)
    }
}

#[derive(Debug)]
pub struct ResidentWorker {
    child: Option<Box<dyn ChildWrapper>>,
    reaped: bool,
    #[cfg(windows)]
    reaper_pending: bool,
    #[cfg(unix)]
    pgid: i32,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: ChildStderr,
    diagnostics: Vec<u8>,
    generation_id: String,
    worker_id: String,
    healthy: bool,
    temp_dir: Option<PathBuf>,
}

#[rustfmt::skip]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelloPayload {
    protocol_version: u32, yt_dlp_version: String, python_version: String,
    generation_id: String, worker_id: String,
}
#[rustfmt::skip]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultPayload { exit_code: i32, stdout: String, stderr: String }
#[rustfmt::skip]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorPayload { code: String, message: String }
#[rustfmt::skip]
#[derive(Serialize)]
struct RunRequestPayload<'a> { args: &'a [String], request_temp: &'a str }

// Untagged wire read; shape mismatches fall to `Other`, rejected by dispatch.
#[rustfmt::skip]
#[derive(Deserialize)]
#[serde(untagged)]
enum RunReplyPayload {
    Result(ResultPayload), Error(ErrorPayload), #[expect(dead_code)] Other(Value),
}

// Deadline expiry and caller cancellation both retire via cancel-then-terminate.

fn retires_on(error: &ResidentWorkerError) -> bool {
    let code = error.code();
    code == "WORKER_PROTOCOL_FAILURE" || code == "WORKER_OUTPUT_LIMIT"
}

async fn recv_typed_from<P, R, D>(
    stdout: &mut R,
    stderr: &mut D,
    diagnostics: &mut Vec<u8>,
    error_code: &'static str,
    allow_stderr_eof: bool,
) -> Result<Option<TypedFrame<P>>, ResidentWorkerError>
where
    P: DeserializeOwned,
    R: AsyncRead + Unpin,
    D: AsyncRead + Unpin,
{
    let mut diagnostic = [0_u8; 8192];
    // A clean shutdown can close stderr between any two stdout reads. Retain
    // this decoder's prefix/payload progress when continuing after that EOF.
    let frame = read_typed_frame(stdout);
    tokio::pin!(frame);
    tokio::select! {
        biased;
        result = stderr.read(&mut diagnostic) => {
            let size = result.map_err(|error| err(error_code, error))?;
            if size == 0 && allow_stderr_eof {
                return frame
                    .await
                    .map_err(|error| err(error_code, error));
            }
            append_diagnostics(diagnostics, &diagnostic[..size]);
            let message = match size {
                0 => "worker closed stderr before completing the protocol exchange",
                _ => "worker wrote diagnostics during the protocol exchange",
            };
            Err(err(error_code, message))
        }
        result = &mut frame => {
            result.map_err(|error| err(error_code, error))
        }
    }
}

fn append_diagnostics(diagnostics: &mut Vec<u8>, bytes: &[u8]) {
    let remaining = MAX_DIAGNOSTIC_BYTES.saturating_sub(diagnostics.len());
    diagnostics.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
}

#[cfg(test)]
mod startup_deadline_tests {
    use super::*;

    #[tokio::test]
    async fn expired_startup_deadline_rejects_before_spawn() {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let cfg = ResidentWorkerConfig {
            python_path: temp.path().join("missing-executable"),
            worker_path: "unused".into(),
            python_path_entries: vec![],
            generation_id: "unused".into(),
            worker_id: "unused".into(),
            expected_yt_dlp_version: "unused".into(),
            temp_dir: Some(temp.path().into()),
        };
        let result = ResidentWorker::start_with_work_deadline(
            cfg,
            Some(tokio::time::Instant::now()),
            CancellationToken::new(),
        )
        .await;
        let error = result
            .err()
            .unwrap_or_else(|| panic!("expired startup unexpectedly succeeded"));
        assert_eq!(error.code(), "WORKER_STARTUP_TIMEOUT");
        assert_eq!(
            std::fs::read_dir(temp.path())
                .unwrap_or_else(|error| panic!("{error}"))
                .count(),
            0
        );
    }
}

impl ResidentWorker {
    pub async fn start(config: ResidentWorkerConfig) -> Result<Self, ResidentWorkerError> {
        Self::start_with_cancellation(config, CancellationToken::new()).await
    }

    /// Keep the pool-owned startup future alive through cancellation cleanup.
    pub(crate) async fn start_with_cancellation(
        config: ResidentWorkerConfig,
        cancel: CancellationToken,
    ) -> Result<Self, ResidentWorkerError> {
        Self::start_with_work_deadline(config, None, cancel).await
    }

    pub(crate) async fn start_with_work_deadline(
        config: ResidentWorkerConfig,
        deadline: Option<tokio::time::Instant>,
        cancel: CancellationToken,
    ) -> Result<Self, ResidentWorkerError> {
        if cancel.is_cancelled() {
            return Err(err(
                "WORKER_CANCELLED",
                "resident startup cancelled before spawn",
            ));
        }
        if deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
            return Err(err(
                "WORKER_STARTUP_TIMEOUT",
                "resident work deadline expired before spawn",
            ));
        }
        let python_path = join_python_path(&config.python_path_entries)?;
        let mut command = CommandWrap::with_new(&config.python_path, |command| {
            command
                .arg(&config.worker_path)
                .env("YTDLP_GENERATION_ID", &config.generation_id)
                .env("YTDLP_WORKER_ID", &config.worker_id)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(python_path) = python_path.as_ref() {
                command.env("PYTHONPATH", python_path);
            }
        });
        wrap_contained(&mut command);
        // Configuration/path preparation must not let an already-expired work
        // slip through to spawn after the entry check above.
        if cancel.is_cancelled() {
            return Err(err(
                "WORKER_CANCELLED",
                "resident startup cancelled before spawn",
            ));
        }
        if deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
            return Err(err(
                "WORKER_STARTUP_TIMEOUT",
                "resident work deadline expired before spawn",
            ));
        }
        fn piped<E>(pipe: Option<E>, name: &str) -> Result<E, ResidentWorkerError> {
            pipe.ok_or_else(|| serr(format!("worker {name} was not piped")))
        }
        let mut child = command.spawn().map_err(serr)?;
        #[cfg(unix)]
        let pgid = child_pgid(&*child)
            .ok_or_else(|| serr("worker process ID was unavailable after spawn"))?;
        let stdin = piped(child.stdin().take(), "stdin")?;
        let stdout = piped(child.stdout().take(), "stdout")?;
        let stderr = piped(child.stderr().take(), "stderr")?;
        let mut worker = Self {
            child: Some(child),
            reaped: false,
            #[cfg(windows)]
            reaper_pending: false,
            #[cfg(unix)]
            pgid,
            stdin,
            stdout,
            stderr,
            diagnostics: Vec::new(),
            generation_id: config.generation_id,
            worker_id: config.worker_id,
            healthy: true,
            temp_dir: config.temp_dir,
        };
        if let Some(process_id) = worker.process_id() {
            tracing::info!(worker_id = %worker.worker_id, process_id, "resident startup spawned; beginning handshake");
        }
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(err("WORKER_CANCELLED", "resident startup cancelled during handshake")),
            _ = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => Err(err("WORKER_STARTUP_TIMEOUT", "resident work deadline expired during handshake")),
            result = worker.handshake(&config.expected_yt_dlp_version) => result,
        };
        if let Err(error) = result {
            tracing::info!(worker_id = %worker.worker_id, reason = error.code(), "resident startup interrupted; beginning containment cleanup");
            return Err(worker.terminate_preserving(error).await);
        }
        if deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
            return Err(worker.retire_expired_startup().await);
        }
        Ok(worker)
    }

    pub(crate) async fn retire_expired_startup(&mut self) -> ResidentWorkerError {
        self.healthy = false;
        self.terminate_preserving(err(
            "WORKER_STARTUP_TIMEOUT",
            "resident work deadline expired before dispatch",
        ))
        .await
    }

    pub fn process_id(&self) -> Option<u32> {
        self.child.as_ref().and_then(|child| child.id())
    }
    pub fn is_healthy(&self) -> bool {
        self.healthy
    }

    pub async fn execute(
        &mut self,
        request_id: &str,
        args: Vec<String>,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.execute_with_deadline(request_id, args, None, CancellationToken::new())
            .await
    }
    pub async fn execute_with_timeout(
        &mut self,
        request_id: &str,
        args: Vec<String>,
        duration: Duration,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.execute_with_deadline(request_id, args, Some(duration), CancellationToken::new())
            .await
    }

    /// Bounded-deadline dispatch that also observes caller-owned cancellation.
    pub async fn execute_with_cancellation(
        &mut self,
        request_id: &str,
        args: Vec<String>,
        duration: Duration,
        cancel: CancellationToken,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.execute_with_deadline(request_id, args, Some(duration), cancel)
            .await
    }

    pub(crate) async fn execute_with_deadline(
        &mut self,
        request_id: &str,
        args: Vec<String>,
        duration: Option<Duration>,
        cancel: CancellationToken,
    ) -> Result<RunResponse, ResidentWorkerError> {
        if !self.healthy {
            return Err(err("WORKER_UNHEALTHY", UNHEALTHY));
        }
        let temp = create_owned_temp_dir(self.temp_dir.as_deref(), "ytdlp-worker-request-")
            .map_err(|error| err("TEMP_FAILURE", error))?;
        // Retirement runs after the select race so the cancel grace is never dropped.
        // The select yields Result(_, cancelled); the cancelled side retires below.
        let dispatched = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(true),
            dispatched = async {
                let inner = self.execute_inner(request_id, args, temp.path());
                match duration {
                    Some(duration) => timeout(duration, inner)
                        .await
                        .map_or(Err(false), Ok),
                    None => Ok(inner.await),
                }
            } => dispatched,
        };
        let result = match dispatched {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) if !retires_on(&error) => Err(error),
            Ok(Err(error)) => {
                self.healthy = false;
                Err(self.terminate_preserving(error).await)
            }
            // Always retired: the adapter cannot prove cancel-frame completion.
            Err(cancelled) => {
                self.healthy = false;
                // A partially written Run frame can fill stdin when the worker
                // stops reading. Bound the cancel write as well as its reply,
                // and count this cooperative exchange against TERM grace.
                let grace_deadline = tokio::time::Instant::now() + TERMINATION_GRACE;
                let _ = timeout(CANCELLATION_GRACE, async {
                    if self
                        .send_empty(MessageType::Cancel, request_id)
                        .await
                        .is_ok()
                    {
                        let _ = self
                            .recv_typed::<Value>("WORKER_PROTOCOL_FAILURE", false)
                            .await;
                    }
                })
                .await;
                let (code, message) = if cancelled {
                    ("WORKER_CANCELLED", CANCELLED)
                } else {
                    ("WORKER_TIMEOUT", TIMED_OUT)
                };
                let preserved = self
                    .terminate_preserving_before(err(code, message), grace_deadline)
                    .await;
                if cancelled && preserved.code() == "WORKER_CANCELLED" {
                    Ok(RunResponse {
                        exit_code: -1,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                } else {
                    Err(preserved)
                }
            }
        };
        let cleanup = close_temp_dir(temp).err().map(|(path, error)| {
            err(
                "TEMP_CLEANUP_FAILURE",
                format!("{}: {error}", path.display()),
            )
        });
        match (result, cleanup) {
            (Ok(response), None) => Ok(response),
            (Ok(_), Some(cleanup)) => Err(cleanup),
            (Err(error), None) => Err(error),
            (Err(error), Some(cleanup)) => Err(err(
                "TEMP_CLEANUP_FAILURE",
                format!("original failure: {error}; {cleanup}"),
            )),
        }
    }
    async fn execute_inner(
        &mut self,
        request_id: &str,
        args: Vec<String>,
        request_temp: &Path,
    ) -> Result<RunResponse, ResidentWorkerError> {
        // Borrowed temp dir; verbatim prefixes stripped for PyInstaller.
        let temp = normalize_child_temp_path(request_temp)
            .to_string_lossy()
            .into_owned();
        let payload = RunRequestPayload {
            args: &args,
            request_temp: &temp,
        };
        write_typed_frame(&mut self.stdin, MessageType::Run, request_id, &payload).await?;
        let reply = self
            .recv_typed::<RunReplyPayload>("WORKER_PROTOCOL_FAILURE", false)
            .await?;
        let reply = reply.ok_or_else(|| {
            err(
                "WORKER_PROTOCOL_FAILURE",
                "worker closed stdout during request",
            )
        })?;
        reply.validate_request_id(request_id)?;
        match (reply.message_type, reply.payload) {
            (MessageType::Result, RunReplyPayload::Result(result)) => {
                if result.stdout.len() > MAX_RESULT_STREAM_BYTES
                    || result.stderr.len() > MAX_RESULT_STREAM_BYTES
                {
                    return Err(err("WORKER_OUTPUT_LIMIT", OUTPUT_LIMIT));
                }
                Ok(RunResponse {
                    exit_code: result.exit_code,
                    stdout: result.stdout,
                    stderr: result.stderr,
                })
            }
            (MessageType::Error, RunReplyPayload::Error(error)) => {
                Err(ResidentWorkerError::new(error.code, error.message))
            }
            (MessageType::Result, _) | (MessageType::Error, _) => Err(err(
                "WORKER_PROTOCOL_FAILURE",
                "reply payload did not match its message type",
            )),
            (message_type, _) => Err(err(
                "WORKER_PROTOCOL_FAILURE",
                format!("unexpected response message: {message_type:?}"),
            )),
        }
    }

    pub async fn shutdown(mut self) -> Result<(), ResidentWorkerError> {
        match self.exchange().await {
            Ok(()) => Ok(()),
            Err(error) => Err(self.terminate_preserving(error).await),
        }
    }

    async fn exchange(&mut self) -> Result<(), ResidentWorkerError> {
        self.send_empty(MessageType::Shutdown, "shutdown").await?;
        // A clean worker writes the shutdown ack and exits immediately, so
        // stderr EOF can race ahead of reading the buffered stdout ack frame.
        let reply = self.recv_typed::<Value>("WORKER_PROTOCOL_FAILURE", true);
        let reply = timeout(SHUTDOWN_TIMEOUT, reply).await.map_err(sherr)??;
        let reply =
            reply.ok_or_else(|| sherr("worker closed stdout before shutdown acknowledgement"))?;
        reply.validate_request_id("shutdown")?;
        let acknowledged = reply.payload == json!({"shutdown": true});
        if reply.message_type != MessageType::Result || !acknowledged {
            return Err(sherr("worker returned an invalid shutdown acknowledgement"));
        }
        self.stdin.shutdown().await.map_err(sherr)?;
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| sherr("worker child is unavailable"))?;
        let status = timeout(SHUTDOWN_TIMEOUT, child.inner_mut().wait())
            .await
            .map_err(sherr)?
            .map_err(sherr)?;
        #[cfg(unix)]
        timeout(REAP_TIMEOUT, wait_for_group(self.pgid))
            .await
            .map_err(|_| sherr("worker descendants remained after graceful shutdown"))?
            .map_err(sherr)?;
        #[cfg(windows)]
        {
            self.reaper_pending = true;
            timeout(REAP_TIMEOUT, wait_reaped(&mut **child))
                .await
                .map_err(sherr)?
                .map_err(sherr)?;
            self.reaper_pending = false;
        }
        self.reaped = true;
        let mut buffer = [0_u8; 8192];
        while let size @ 1.. = self.stderr.read(&mut buffer).await.map_err(sherr)? {
            self.append_diagnostics(&buffer[..size]);
        }
        if !status.success() {
            return Err(sherr(format!(
                "worker exited with {status}; diagnostics: {}",
                String::from_utf8_lossy(&self.diagnostics)
            )));
        }
        if !self.diagnostics.is_empty() {
            return Err(err(
                "WORKER_PROTOCOL_FAILURE",
                "worker wrote diagnostics during a clean lifecycle",
            ));
        }
        Ok(())
    }

    async fn handshake(&mut self, expected: &str) -> Result<(), ResidentWorkerError> {
        let hello = self.recv_typed::<HelloPayload>("WORKER_HANDSHAKE_FAILURE", false);
        let hello = timeout(STARTUP_TIMEOUT, hello).await.map_err(herr)??;
        let hello = hello.ok_or_else(|| herr("worker closed stdout before hello"))?;
        if hello.message_type != MessageType::Hello {
            return Err(herr("worker's first frame was not hello"));
        }
        hello.validate_request_id(STARTUP_ID).map_err(herr)?;
        let payload = hello.payload;
        if payload.protocol_version != PROTOCOL_VERSION
            || payload.generation_id != self.generation_id
            || payload.worker_id != self.worker_id
            || payload.yt_dlp_version != expected
            || payload.python_version.is_empty()
        {
            return Err(herr(
                "worker identity or runtime metadata did not match configuration",
            ));
        }
        self.send_empty(MessageType::Ready, STARTUP_ID)
            .await
            .map_err(herr)
    }

    async fn send_empty(&mut self, msg: MessageType, request: &str) -> Result<(), ProtocolError> {
        write_typed_frame(&mut self.stdin, msg, request, &serde_json::Map::new()).await
    }

    // Reads the next frame, racing stderr: any diagnostics byte is a failure.
    // When `allow_stderr_eof` is true (graceful shutdown), a clean 0-byte
    // stderr EOF falls through to drain any buffered reply frame from stdout.
    async fn recv_typed<P: DeserializeOwned>(
        &mut self,
        error_code: &'static str,
        allow_stderr_eof: bool,
    ) -> Result<Option<TypedFrame<P>>, ResidentWorkerError> {
        recv_typed_from(
            &mut self.stdout,
            &mut self.stderr,
            &mut self.diagnostics,
            error_code,
            allow_stderr_eof,
        )
        .await
    }

    fn append_diagnostics(&mut self, bytes: &[u8]) {
        append_diagnostics(&mut self.diagnostics, bytes);
    }

    async fn terminate_preserving(&mut self, original: ResidentWorkerError) -> ResidentWorkerError {
        self.terminate_preserving_before(original, tokio::time::Instant::now() + TERMINATION_GRACE)
            .await
    }

    async fn terminate_preserving_before(
        &mut self,
        original: ResidentWorkerError,
        grace_deadline: tokio::time::Instant,
    ) -> ResidentWorkerError {
        match self.terminate(grace_deadline).await {
            Ok(()) => original,
            Err(cleanup) => terr(format!(
                "original failure: {original}; containment failure: {cleanup}"
            )),
        }
    }

    async fn terminate(
        &mut self,
        grace_deadline: tokio::time::Instant,
    ) -> Result<(), ResidentWorkerError> {
        #[cfg(not(unix))]
        let _ = grace_deadline;
        self.healthy = false;
        if self.reaped {
            return Ok(());
        }
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| terr("worker child is unavailable"))?;
        #[cfg(unix)]
        send_sigterm_ignoring_esrch(&mut **child).map_err(terr)?;
        #[cfg(unix)]
        if matches!(
            tokio::time::timeout_at(grace_deadline, wait_reaped(&mut **child, self.pgid)).await,
            Ok(Ok(()))
        ) {
            self.reaped = true;
            return Ok(());
        }
        start_kill_ignoring_esrch(&mut **child).map_err(terr)?;
        #[cfg(windows)]
        if self.reaper_pending {
            // process-wrap caches the direct child's Exited status before
            // its blocking JobObject reaper finishes. A second wait may
            // return that cached status without waiting for the job, so it
            // cannot establish quiescence or make the old port safe to close.
            return Err(terr(
                "worker job reaper is still pending; process handle retained",
            ));
        }
        // Wrapper wait is safe only after a successful kill or graceful exit.
        #[cfg(unix)]
        let reaped = timeout(REAP_TIMEOUT, wait_reaped(&mut **child, self.pgid)).await;
        #[cfg(windows)]
        {
            self.reaper_pending = true;
        }
        #[cfg(not(unix))]
        let reaped = timeout(REAP_TIMEOUT, wait_reaped(&mut **child)).await;
        reaped
            .map_err(|error| terr(format!("{REAP_WHAT}: {error}")))?
            .map_err(|error| terr(format!("{REAP_WHAT}: {error}")))?;
        self.reaped = true;
        #[cfg(windows)]
        {
            self.reaper_pending = false;
        }
        Ok(())
    }
}

impl Drop for ResidentWorker {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if let Some(mut child) = self.child.take() {
            // Last resort for panic/runtime teardown. This requests group/job
            // termination; only the explicit async path proves reclamation.
            if let Err(error) = start_kill_ignoring_esrch(&mut *child) {
                tracing::warn!(worker_id = %self.worker_id, %error, "last-resort worker termination failed");
            }
            #[cfg(windows)]
            if self.reaper_pending {
                // process-wrap's blocking waiter may still use the completion
                // port. Preserve its handle just like the CLI supervisor.
                std::mem::forget(child);
            }
        }
    }
}

// Private delegate keeps the inline and property tests intact.
fn normalize_child_temp_path(path: &Path) -> PathBuf {
    crate::process::normalize_child_temp_path(path)
}

fn join_python_path(entries: &[PathBuf]) -> Result<Option<OsString>, ResidentWorkerError> {
    if entries.is_empty() {
        return Ok(None);
    }
    std::env::join_paths(entries)
        .map(Some)
        .map_err(|error| err("WORKER_CONFIG_FAILURE", error))
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::normalize_child_temp_path;
    use crate::worker_protocol::{read_frame, write_typed_frame, MessageType};
    use serde_json::{json, Map};
    use std::path::{Path, PathBuf};

    #[derive(Default)]
    struct SplitReadState {
        paused: bool,
        released: bool,
    }

    struct SplitFrameReader {
        bytes: Vec<u8>,
        position: usize,
        pause_at: usize,
        state: std::sync::Arc<std::sync::Mutex<SplitReadState>>,
    }

    impl tokio::io::AsyncRead for SplitFrameReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let mut state = self.state.lock().unwrap();
            if self.position == self.pause_at && !state.released {
                state.paused = true;
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            let end = if state.released {
                self.bytes.len()
            } else {
                self.pause_at
            };
            drop(state);
            let count = buffer.remaining().min(end - self.position);
            buffer.put_slice(&self.bytes[self.position..self.position + count]);
            self.position += count;
            std::task::Poll::Ready(Ok(()))
        }
    }

    struct EofAfterSplit(std::sync::Arc<std::sync::Mutex<SplitReadState>>);

    impl tokio::io::AsyncRead for EofAfterSplit {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let mut state = self.0.lock().unwrap();
            if state.paused {
                state.released = true;
                std::task::Poll::Ready(Ok(()))
            } else {
                std::task::Poll::Pending
            }
        }
    }

    async fn shutdown_ack_after_split(pause_at: usize) {
        let encoded = serde_json::to_vec(
            &crate::worker_protocol::Frame::new(
                MessageType::Result,
                "shutdown",
                json!({"shutdown": true}),
            )
            .unwrap(),
        )
        .unwrap();
        let mut bytes = (encoded.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(&encoded);
        let state = std::sync::Arc::new(std::sync::Mutex::new(SplitReadState::default()));
        let mut stdout = SplitFrameReader {
            bytes,
            position: 0,
            pause_at,
            state: state.clone(),
        };
        let mut stderr = EofAfterSplit(state.clone());
        let mut diagnostics = Vec::new();
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            super::recv_typed_from::<serde_json::Value, _, _>(
                &mut stdout,
                &mut stderr,
                &mut diagnostics,
                "WORKER_PROTOCOL_FAILURE",
                true,
            ),
        )
        .await
        .unwrap()
        .unwrap_or_else(|error| panic!("split at {pause_at}: {error}"))
        .unwrap();
        reply.validate_request_id("shutdown").unwrap();
        assert_eq!(reply.message_type, MessageType::Result);
        assert_eq!(reply.payload, json!({"shutdown": true}));
        assert!(state.lock().unwrap().released);
        assert!(diagnostics.is_empty());
    }

    #[tokio::test]
    async fn stderr_eof_preserves_shutdown_frame_prefix_progress() {
        for pause_at in 1..=3 {
            shutdown_ack_after_split(pause_at).await;
        }
    }

    #[tokio::test]
    async fn stderr_eof_preserves_shutdown_frame_payload_progress() {
        for pause_at in [4, 5, 32] {
            shutdown_ack_after_split(pause_at).await;
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pending_job_wait_is_not_reentered_and_its_handle_is_preserved() {
        use super::{ResidentWorker, ResidentWorkerConfig};
        use process_wrap::tokio::ChildWrapper;
        use std::{
            future::Future,
            io,
            pin::Pin,
            process::ExitStatus,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Arc,
            },
        };

        #[derive(Debug)]
        struct PendingJob {
            inner: Box<dyn ChildWrapper>,
            waits: Arc<AtomicUsize>,
            drops: Arc<AtomicUsize>,
        }
        impl Drop for PendingJob {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        impl ChildWrapper for PendingJob {
            fn inner(&self) -> &dyn ChildWrapper {
                self.inner.inner()
            }
            fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
                self.inner.inner_mut()
            }
            fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
                unreachable!("the pending reaper must retain its wrapper")
            }
            fn start_kill(&mut self) -> io::Result<()> {
                self.inner.start_kill()
            }
            fn wait(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
                if self.waits.fetch_add(1, Ordering::SeqCst) == 0 {
                    Box::pin(std::future::pending())
                } else {
                    // Models process-wrap's cached-parent-exit shortcut.
                    self.inner.wait()
                }
            }
        }
        let Some(python) = ["python", "python3"].into_iter().find(|candidate| {
            std::process::Command::new(candidate)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }) else {
            return;
        };
        let mut worker = ResidentWorker::start(ResidentWorkerConfig {
            python_path: python.into(),
            worker_path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/resident_worker_runtime.py"),
            python_path_entries: vec![],
            generation_id: "pending-reaper".into(),
            worker_id: "worker-1".into(),
            expected_yt_dlp_version: "fixture-version".into(),
            temp_dir: None,
        })
        .await
        .unwrap();
        let waits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        worker.child = Some(Box::new(PendingJob {
            inner: worker.child.take().unwrap(),
            waits: waits.clone(),
            drops: drops.clone(),
        }));
        let error = worker.shutdown().await.unwrap_err();
        assert_eq!(error.code(), "WORKER_TERMINATION_FAILURE");
        assert_eq!(
            waits.load(Ordering::SeqCst),
            1,
            "a cached exit must not be used as job-reap evidence"
        );
        assert_eq!(
            drops.load(Ordering::SeqCst),
            0,
            "the pending waiter may still reference the handle"
        );
    }

    #[tokio::test]
    async fn cancellation_uses_envelope_request_id_and_empty_payload() {
        let (mut client, mut server) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            write_typed_frame(&mut client, MessageType::Cancel, "request-42", &Map::new()).await
        });
        let frame = read_frame(&mut server).await.unwrap().unwrap();
        writer.await.unwrap().unwrap();

        assert_eq!(frame.message_type, MessageType::Cancel);
        assert_eq!(frame.request_id, "request-42");
        assert_eq!(frame.payload, json!({}));
    }

    #[test]
    fn child_temp_path_normalization_strips_windows_verbatim_prefixes() {
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_child_temp_path(Path::new(r"C:\tmp\req")),
                PathBuf::from(r"C:\tmp\req")
            );
            assert_eq!(
                normalize_child_temp_path(Path::new(r"\\?\C:\tmp\req")),
                PathBuf::from(r"C:\tmp\req")
            );
            assert_eq!(
                normalize_child_temp_path(Path::new(r"\\?\UNC\server\share\req")),
                PathBuf::from(r"\\server\share\req")
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                normalize_child_temp_path(Path::new("/tmp/req")),
                PathBuf::from("/tmp/req")
            );
        }
    }
}

#[cfg(test)]
mod property_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::normalize_child_temp_path;
    use proptest::prelude::*;
    use std::path::Path;

    fn prop_config() -> ProptestConfig {
        ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        }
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

    /// The same path classes the CLI supervisor's `child_temp_path` handles:
    /// verbatim drive, verbatim UNC, standard drive, standard UNC, and POSIX.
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

    proptest! {
        #![proptest_config(prop_config())]

        #[test]
        fn normalize_child_temp_path_matches_supervisor_rules(text in any_temp_path_text()) {
            let once = normalize_child_temp_path(Path::new(&text));
            #[cfg(windows)]
            let out = once.to_string_lossy().into_owned();
            let twice = normalize_child_temp_path(&once);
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
    }
}
