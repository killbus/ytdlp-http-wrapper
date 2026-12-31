//! Backend abstraction for `/run`: CLI (default) or a bounded resident pool;
//! never a silent fallback mid-dispatch (that could duplicate side effects).

use std::path::PathBuf;

use tokio::sync::{oneshot, OwnedSemaphorePermit};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::models::RunResponse;
use crate::resident_worker::{ResidentWorkerConfig, ResidentWorkerError};
use crate::resident_worker_manager::ResidentWorkerManager;
use crate::resident_worker_pool::ResidentWorkerPool;
use crate::routes::AppState;
use crate::supervisor::Failure;

pub(crate) type Reply = crate::supervisor::Reply;

pub(crate) struct ResidentBudget {
    pub deadline: Instant,
    pub work_deadline: Option<Instant>,
}

/// Selected backend (an enum so it clones cheaply across the HTTP layer).
/// `None` inside `Resident` means its workers failed to start: requests are
/// rejected with 503 rather than falling back to the CLI backend.
#[derive(Clone)]
pub enum Backend {
    Cli,
    Resident(Option<std::sync::Arc<ResidentWorkerManager>>),
}

impl Backend {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Resident(_) => "resident",
        }
    }

    /// CLI stays the default until the resident backend passes its gates.
    pub fn default_backend() -> Self {
        Self::Cli
    }

    /// Only `resident` enables the resident backend; unknown values are a
    /// startup error rather than a silent CLI default.
    pub fn from_config(
        value: &str,
        python_path: PathBuf,
        worker_path: PathBuf,
        python_path_entries: Vec<PathBuf>,
        expected_yt_dlp_version: &str,
        temp_dir: Option<PathBuf>,
    ) -> Result<Self, String> {
        Self::from_config_with_pool_size(
            value,
            python_path,
            worker_path,
            python_path_entries,
            expected_yt_dlp_version,
            temp_dir,
            1,
        )
    }

    /// `from_config` plus the resident pool capacity (boot-validated >= 1,
    /// fixed for the process lifetime).
    pub fn from_config_with_pool_size(
        value: &str,
        python_path: PathBuf,
        worker_path: PathBuf,
        python_path_entries: Vec<PathBuf>,
        expected_yt_dlp_version: &str,
        temp_dir: Option<PathBuf>,
        pool_size: usize,
    ) -> Result<Self, String> {
        Self::from_runtime_config(
            value,
            python_path,
            worker_path,
            python_path_entries,
            expected_yt_dlp_version,
            temp_dir,
            pool_size,
            "resident",
        )
    }

    /// `from_config_with_pool_size` plus the runtime identity reported in the
    /// handshake (the installer's runtime-id, shared with request logs).
    #[allow(clippy::too_many_arguments)]
    pub fn from_runtime_config(
        value: &str,
        python_path: PathBuf,
        worker_path: PathBuf,
        python_path_entries: Vec<PathBuf>,
        expected_yt_dlp_version: &str,
        temp_dir: Option<PathBuf>,
        pool_size: usize,
        generation_id: &str,
    ) -> Result<Self, String> {
        match value {
            "cli" | "" => Ok(Self::Cli),
            "resident" => {
                if expected_yt_dlp_version.is_empty() {
                    return Err(
                        "backend=resident requires --worker-yt-dlp-version (the pinned yt-dlp \
                         version the worker handshake must report)"
                            .into(),
                    );
                }
                let config = ResidentWorkerConfig {
                    python_path,
                    worker_path,
                    python_path_entries,
                    generation_id: generation_id.into(),
                    worker_id: "worker-1".into(),
                    expected_yt_dlp_version: expected_yt_dlp_version.into(),
                    temp_dir,
                };
                Ok(Self::Resident(Some(std::sync::Arc::new(
                    ResidentWorkerManager::for_pool_size(config, pool_size),
                ))))
            }
            other => Err(format!(
                "unknown backend '{other}' (expected cli or resident)"
            )),
        }
    }

    /// Starts the resident workers at boot so bad configuration fails before
    /// any request is admitted.
    pub async fn start(&self) -> Result<(), String> {
        match self {
            Self::Resident(Some(manager)) => manager
                .ensure_started()
                .await
                .map_err(|error| format!("resident worker failed to start: {error}")),
            _ => Ok(()),
        }
    }

    /// Stops the resident workers gracefully; the CLI backend has nothing to stop.
    pub async fn shutdown(&self) {
        if let Self::Resident(Some(manager)) = self {
            if let Err(error) = manager.shutdown().await {
                warn!(%error, "resident worker shutdown failed");
            }
        }
    }
}

/// Executes one admitted request on the resident backend, mirroring
/// `supervisor::supervise` for the CLI backend. `deadline` is the absolute
/// request-start deadline (queue time counts against it); a request still
/// queued when it passes is rejected with `WORKER_POOL_SATURATED` (HTTP 503).
pub(crate) async fn reside(
    request_id: String,
    args: Vec<String>,
    budget: ResidentBudget,
    queue_ms: u64,
    state: std::sync::Arc<AppState>,
    permit: OwnedSemaphorePermit,
    mut reply: oneshot::Sender<Reply>,
) {
    let started = Instant::now();

    // Pre-dispatch cancellation check, mirroring the CLI supervisor: a service
    // shutdown or disconnected client stops the request before it leases a worker.
    if state.shutdown.is_cancelled() || reply.is_closed() {
        info!(
            request_id = %request_id, backend = "resident", queue_ms,
            result = "shutting_down", "resident backend acquisition stopped before dispatch"
        );
        let _ = reply.send(Err(Failure::new(
            "SHUTTING_DOWN",
            "Request cancelled before dispatch",
        )));
        return;
    }

    let (generation_id, capacity, result) = match &state.backend {
        Backend::Resident(Some(manager)) => {
            let pool = manager.pool();
            let result =
                dispatch_with_cancellation(pool, &request_id, args, budget, &state, &mut reply)
                    .await;
            (manager.generation_id(), pool.capacity(), result)
        }
        Backend::Resident(None) => (
            "unknown",
            0,
            Err(Failure::new(
                "SHUTTING_DOWN",
                "resident backend is unavailable",
            )),
        ),
        // The executor routes the CLI backend to `supervisor::supervise`.
        Backend::Cli => unreachable!("CLI requests are dispatched to the CLI supervisor"),
    };

    let result_kind = match &result {
        Ok(response) if response.exit_code == -1 => "interrupted",
        Ok(_) => "completed",
        Err(failure) => failure.code.as_str(),
    };
    // The single authoritative completion log for the resident backend.
    info!(
        request_id = %request_id, backend = "resident", generation_id = %generation_id,
        capacity, queue_ms, supervisor_ms = started.elapsed().as_millis() as u64,
        result = result_kind, success = result.is_ok(),
        "resident backend supervision finished"
    );
    if let Err(failure) = &result {
        tracing::error!(
            request_id = %request_id, backend = "resident", code = failure.code,
            error = %failure.message, "resident worker request failed"
        );
    }
    // Release the permit only after cleanup, before publishing the response.
    drop(permit);
    let _ = reply.send(result);
}

/// Dispatches against the pool while observing client and service
/// cancellation through a per-request `CancellationToken`: the dispatch future
/// is NEVER dropped before completion. On `reply.closed()` or service shutdown
/// the token is cancelled and the backend CONTINUES awaiting so the pool's
/// containment sequence (cancel frame, bounded grace, process-group reaping,
/// temp settle, slot retirement) always finishes before the permit drops.
/// `TEMP_CLEANUP_FAILURE` / `WORKER_TERMINATION_FAILURE` close admission via
/// `state.begin_shutdown()` (process-lifecycle.md section 4).
async fn dispatch_with_cancellation(
    pool: &ResidentWorkerPool,
    request_id: &str,
    args: Vec<String>,
    budget: ResidentBudget,
    state: &std::sync::Arc<AppState>,
    reply: &mut oneshot::Sender<Reply>,
) -> Reply {
    let cancel = CancellationToken::new();
    let dispatch = pool.dispatch_with_work_deadline(
        request_id,
        args,
        budget.deadline,
        budget.work_deadline,
        cancel.clone(),
    );
    tokio::pin!(dispatch);

    let result = tokio::select! {
        biased;
        result = &mut dispatch => result,
        _ = reply.closed() => { cancel.cancel(); dispatch.await }
        _ = state.shutdown.cancelled() => { cancel.cancel(); dispatch.await }
    };
    match result {
        Ok(response) => Ok(response),
        // Cancelled while queued (never leased): CLI-shaped cancelled result.
        Err(error) if error.code() == "WORKER_CANCELLED" => {
            info!(
                request_id = %request_id, backend = "resident", result = "cancelled_before_dispatch",
                "resident request cancelled while waiting for a worker slot"
            );
            Ok(RunResponse {
                exit_code: -1,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        Err(error) => {
            let failure = failure_from_worker_error(&error);
            if failure.code == "TEMP_CLEANUP_FAILURE"
                || failure.code == "WORKER_TERMINATION_FAILURE"
            {
                // Containment or temp cleanup failed: close admission exactly
                // like the CLI supervisor's cleanup-failure contract.
                state.begin_shutdown();
            }
            Err(failure)
        }
    }
}

/// Maps a worker error to the public `Failure` shape, normalizing the pool's
/// internal shutting-down code (the executor maps both to HTTP 503).
pub(crate) fn failure_from_worker_error(error: &ResidentWorkerError) -> Failure {
    let code = match error.code() {
        "WORKER_MANAGER_SHUTTING_DOWN" => "SHUTTING_DOWN".to_owned(),
        other => other.to_owned(),
    };
    Failure {
        code,
        message: error.to_string(),
    }
}
