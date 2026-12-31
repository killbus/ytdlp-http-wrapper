//! Service-level yt-dlp updates, using the existing contained CLI supervisor.
use std::{path::PathBuf, sync::Arc, time::Duration};

use tokio::sync::{oneshot, RwLock};
use tokio::time::{timeout, Instant};

use crate::{
    backend::Backend,
    models::RunResponse,
    routes::AppState,
    runtime_installer::{
        self, stable_version, OnlineUpdate, OnlineUpdateCheck, RuntimeConfig, RuntimePaths,
    },
    supervisor::{Failure, Reply},
};

pub struct UpdateConfig {
    pub runtime: RuntimeConfig,
    pub pool_size: usize,
    pub extra_python_paths: Vec<PathBuf>,
    pub unsupported_reason: Option<String>,
}

pub(crate) struct ActiveRuntime {
    pub state: Arc<AppState>,
    paths: RuntimePaths,
    version: String,
}

pub struct OnlineUpdater {
    config: UpdateConfig,
    pub(crate) active: Arc<RwLock<ActiveRuntime>>,
}

struct UpdateGuard {
    state: Arc<AppState>,
    finished: bool,
}

impl Drop for UpdateGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.state.begin_shutdown();
        }
    }
}

impl OnlineUpdater {
    pub(crate) fn new(
        config: UpdateConfig,
        state: Arc<AppState>,
        paths: RuntimePaths,
        version: String,
    ) -> Self {
        Self {
            config,
            active: Arc::new(RwLock::new(ActiveRuntime {
                state,
                paths,
                version,
            })),
        }
    }

    fn backend(
        &self,
        old: &ActiveRuntime,
        paths: &RuntimePaths,
        version: &str,
    ) -> Result<Backend, String> {
        let mut python_paths = paths.python_path_entries.clone();
        python_paths.extend(self.config.extra_python_paths.clone());
        Backend::from_runtime_config(
            old.state.backend.name(),
            paths.python_path.clone(),
            paths.worker_path.clone(),
            python_paths,
            version,
            old.state.temp_dir.clone(),
            self.config.pool_size,
            &paths.runtime_id,
        )
    }

    pub(crate) async fn run(
        &self,
        root: Arc<AppState>,
        duration: Duration,
        mut reply: oneshot::Sender<Reply>,
    ) {
        let mut guard = UpdateGuard {
            state: root.clone(),
            finished: false,
        };
        let result = self.update(root, duration, &mut reply).await;
        guard.finished = true;
        let _ = reply.send(result);
    }

    async fn update(
        &self,
        root: Arc<AppState>,
        duration: Duration,
        reply: &mut oneshot::Sender<Reply>,
    ) -> Reply {
        let checker =
            async |root: Arc<AppState>, remaining: Duration, reply: &mut oneshot::Sender<Reply>| {
                self.run_installer_subcommand("--check-online-update", &root, remaining, reply)
                    .await
            };
        self.update_with_checker(root, duration, reply, checker)
            .await
    }

    async fn update_with_checker<C>(
        &self,
        root: Arc<AppState>,
        duration: Duration,
        reply: &mut oneshot::Sender<Reply>,
        checker: C,
    ) -> Reply
    where
        C: AsyncFnOnce(Arc<AppState>, Duration, &mut oneshot::Sender<Reply>) -> Reply,
    {
        if let Some(reason) = &self.config.unsupported_reason {
            return Ok(failed(reason));
        }
        let started = Instant::now();
        // Pre-lock PyPI comparison (design.md section 4.4): while a manifest
        // exists, the version check runs before the write lease so healthy
        // workers keep serving when yt-dlp is already current. A missing
        // manifest (fresh libs_dir) preserves the lease-first behavior.
        let manifest = self
            .config
            .runtime
            .libs_dir
            .join("runtime")
            .join("manifest.json");
        let mut latest = None;
        if manifest.is_file() {
            match checker(
                root.clone(),
                duration.saturating_sub(started.elapsed()),
                &mut *reply,
            )
            .await
            {
                Ok(response) if response.exit_code == 0 => {
                    match parse_reply::<OnlineUpdateCheck>(&response, "update check") {
                        Ok(check) if !check.update_available => {
                            return Ok(already_up_to_date(&check.current_version));
                        }
                        Ok(check) => latest = Some(check.latest_version),
                        Err(response) => return Ok(response),
                    }
                }
                // A clean check failure (PyPI outage, timeout) must not stop
                // healthy workers: surface it like any yt-dlp execution result.
                Ok(response) => return Ok(response),
                Err(failure) => {
                    // Supervision could not establish quiescence.
                    root.begin_shutdown();
                    return Err(failure);
                }
            }
        }
        // A write lease drains running requests; new requests cannot spawn
        // against a runtime being replaced. No global execution permit is held.
        let mut active = tokio::select! {
            result = timeout(duration.saturating_sub(started.elapsed()), self.active.write()) => match result {
                Ok(lease) => lease,
                Err(_) => return Ok(interrupted()),
            },
            _ = root.shutdown.cancelled() => return Ok(interrupted()),
            _ = reply.closed() => return Ok(interrupted()),
        };
        if root.shutdown.is_cancelled() || reply.is_closed() {
            return Ok(interrupted());
        }
        // Close the concurrent-update race: another update may have activated
        // a runtime at or above the checked version while this one waited.
        if let Some(latest) = &latest {
            if !version_is_newer(latest, &active.version) {
                return Ok(already_up_to_date(&active.version));
            }
        }
        stop_resident_backend(&active.state.backend, &root).await?;

        let result = self
            .run_installer_subcommand(
                "--prepare-online-update",
                &root,
                duration.saturating_sub(started.elapsed()),
                reply,
            )
            .await;
        let update = match result {
            Ok(response) if response.exit_code == 0 => {
                parse_reply::<OnlineUpdate>(&response, "installer result")
            }
            Ok(response) => Err(response),
            Err(error) => {
                // Supervision could not establish quiescence. Do not touch files.
                root.begin_shutdown();
                return Err(error);
            }
        };
        let response = match update {
            Ok(update)
                if !root.shutdown.is_cancelled()
                    && !reply.is_closed()
                    && started.elapsed() < duration =>
            {
                match self.backend(&active, &update.paths, &update.version) {
                    Ok(backend) => {
                        // Activation is bounded by the update's remaining
                        // budget (design.md section 4.6): a slow-starting
                        // backend must not run past `duration`; it is stopped
                        // and rolled back like any other interrupted update.
                        let remaining = duration.saturating_sub(started.elapsed());
                        match start_backend_bounded(&backend, remaining).await {
                            Activation::Started
                                if root.shutdown.is_cancelled()
                                    || reply.is_closed()
                                    || started.elapsed() >= duration =>
                            {
                                stop_resident_backend(&backend, &root).await?;
                                interrupted()
                            }
                            Activation::Started => {
                                if let Err(error) = runtime_installer::finish_online_update(
                                    &self.config.runtime.libs_dir,
                                ) {
                                    stop_resident_backend(&backend, &root).await?;
                                    failed(&error.to_string())
                                } else {
                                    let response = update_response(&update);
                                    active.state = execution_state(&root, &update.paths, backend);
                                    active.paths = update.paths;
                                    active.version = update.version;
                                    return Ok(response);
                                }
                            }
                            Activation::StartError(error) => {
                                // start() can have started earlier slots. Stop
                                // them before restoring paths used by those
                                // processes (baseline contract preserved).
                                stop_resident_backend(&backend, &root).await?;
                                failed(&error)
                            }
                            Activation::TimedOut => {
                                // Timeout during activation: stop the partial
                                // backend and fall through to
                                // recover_online_update + old-backend restart
                                // (design.md section 4.6).
                                stop_resident_backend(&backend, &root).await?;
                                interrupted()
                            }
                        }
                    }
                    Err(error) => failed(&error),
                }
            }
            Ok(_) => interrupted(),
            Err(response) => response,
        };

        if let Err(error) = runtime_installer::recover_online_update(&self.config.runtime.libs_dir)
        {
            root.begin_shutdown();
            return Err(Failure::new("UPDATE_ROLLBACK_FAILURE", error));
        }
        if !root.shutdown.is_cancelled() {
            let backend = self
                .backend(&active, &active.paths, &active.version)
                .map_err(|e| Failure::new("UPDATE_RESTART_FAILURE", e));
            match backend {
                Ok(backend) => match backend.start().await {
                    Ok(()) => active.state = execution_state(&root, &active.paths, backend),
                    Err(error) => {
                        backend.shutdown().await;
                        root.begin_shutdown();
                        return Err(Failure::new("UPDATE_RESTART_FAILURE", error));
                    }
                },
                Err(error) => {
                    root.begin_shutdown();
                    return Err(error);
                }
            }
        }
        // Update errors use the same exit-code contract as yt-dlp execution.
        Ok(response)
    }

    /// Runs this binary's installer subprocess (`--check-online-update` or
    /// `--prepare-online-update`) under full CLI supervisor containment of
    /// `curl` and `uv`.
    async fn run_installer_subcommand(
        &self,
        flag: &str,
        root: &Arc<AppState>,
        duration: Duration,
        reply: &mut oneshot::Sender<Reply>,
    ) -> Reply {
        if duration.is_zero() || root.shutdown.is_cancelled() || reply.is_closed() {
            return Ok(interrupted());
        }
        let config = &self.config.runtime;
        let mut args = vec![
            flag.to_owned(),
            "--libs-dir".to_owned(),
            config.libs_dir.to_string_lossy().into_owned(),
            "--runtime-yt-dlp-version".to_owned(),
            config.yt_dlp_version.clone(),
            "--runtime-uv".to_owned(),
            config.uv_path.to_string_lossy().into_owned(),
        ];
        if let Some(request) = &config.python_request {
            args.extend(["--runtime-python".to_owned(), request.clone()]);
        }
        let tool = std::env::current_exe().map_err(|e| Failure::new("UPDATE_SPAWN_FAILURE", e))?;
        let mut state = AppState::new(tool, 1, root.temp_dir.clone());
        state.shutdown = root.shutdown.clone();
        let permit = state
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| Failure::new("SHUTTING_DOWN", e))?;
        let (sender, mut receiver) = oneshot::channel();
        let task = root.tasks.spawn(crate::supervisor::supervise(
            "runtime-update".to_owned(),
            args,
            crate::supervisor::ExecutionBudget {
                duration,
                work_deadline: None,
            },
            0,
            Arc::new(state),
            permit,
            sender,
        ));
        let result = tokio::select! {
            result = &mut receiver => result.map_err(|e| Failure::new("UPDATE_SUPERVISOR_FAILURE", e))?,
            _ = reply.closed() => { drop(receiver); Ok(interrupted()) },
        };
        task.await
            .map_err(|e| Failure::new("UPDATE_SUPERVISOR_FAILURE", e))?;
        if root.shutdown.is_cancelled() {
            return Err(Failure::new(
                "UPDATE_INTERRUPTED",
                "service shutdown; update recovery will run at next boot",
            ));
        }
        result
    }
}

/// Deserializes a successful installer subprocess reply; a malformed payload
/// is a clean CLI-level failure, not a supervisor fault.
fn parse_reply<T: serde::de::DeserializeOwned>(
    response: &RunResponse,
    stage: &str,
) -> Result<T, RunResponse> {
    serde_json::from_str(&response.stdout)
        .map_err(|error| failed(&format!("Invalid {stage} result: {error}")))
}

/// Orders two yt-dlp versions; an unparseable candidate is treated as newer
/// so the prepare subprocess makes the final call.
fn version_is_newer(candidate: &str, active: &str) -> bool {
    match (stable_version(candidate), stable_version(active)) {
        (Ok(candidate), Ok(active)) => candidate > active,
        _ => true,
    }
}

fn already_up_to_date(version: &str) -> RunResponse {
    RunResponse {
        exit_code: 0,
        stdout: format!("yt-dlp {version} is already up to date.\n"),
        stderr: String::new(),
    }
}

fn update_response(update: &OnlineUpdate) -> RunResponse {
    if update.previous_version == update.version {
        already_up_to_date(&update.version)
    } else {
        RunResponse {
            exit_code: 0,
            stdout: format!(
                "Updated yt-dlp {} -> {}.\n",
                update.previous_version, update.version
            ),
            stderr: String::new(),
        }
    }
}

/// Stops the resident backend, mapping a shutdown failure to
/// UPDATE_STOP_FAILURE and closing admission (shared by every update phase).
async fn stop_resident_backend(backend: &Backend, root: &AppState) -> Result<(), Failure> {
    if let Backend::Resident(Some(manager)) = backend {
        if let Err(error) = manager.shutdown().await {
            root.begin_shutdown();
            return Err(Failure::new("UPDATE_STOP_FAILURE", error));
        }
    }
    Ok(())
}

fn execution_state(root: &AppState, paths: &RuntimePaths, backend: Backend) -> Arc<AppState> {
    Arc::new(AppState {
        binary_path: paths.binary_path.clone(),
        semaphore: root.semaphore.clone(),
        temp_dir: root.temp_dir.clone(),
        backend,
        denied_args: root.denied_args.clone(),
        argument_schema: Arc::new(paths.argument_schema.clone()),
        updater: None,
        shutdown: root.shutdown.clone(),
        tasks: root.tasks.clone(),
    })
}

/// Activation outcome for the bounded backend start (design.md section 4.6).
enum Activation {
    Started,
    /// The backend rejected its configuration or failed its handshake.
    StartError(String),
    /// The remaining update budget was exhausted before the backend became
    /// ready; indistinguishable from an interrupted update.
    TimedOut,
}

/// Bounds the backend activation by the update's remaining budget: a
/// slow-starting backend must not run past `duration`; a zero budget never
/// starts one at all.
async fn start_backend_bounded(backend: &Backend, remaining: Duration) -> Activation {
    if remaining.is_zero() {
        return Activation::TimedOut;
    }
    match timeout(remaining, backend.start()).await {
        Ok(Ok(())) => Activation::Started,
        Ok(Err(error)) => Activation::StartError(error),
        Err(_elapsed) => Activation::TimedOut,
    }
}

fn failed(message: &str) -> RunResponse {
    RunResponse {
        exit_code: 1,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    }
}

fn interrupted() -> RunResponse {
    RunResponse {
        exit_code: -1,
        stdout: String::new(),
        stderr: "yt-dlp update interrupted; no update was acknowledged.\n".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::resident_worker::ResidentWorkerConfig;
    use crate::resident_worker_manager::ResidentWorkerManager;

    #[tokio::test]
    async fn update_timeout_waits_for_request_lease_without_stopping_backend() {
        let root = tempfile::tempdir().unwrap();
        let config = RuntimeConfig {
            libs_dir: root.path().join("uncreated"),
            plan_path: None,
            yt_dlp_version: "2026.10.26".into(),
            python_release_tag: None,
            python_request: None,
            uv_path: "uv".into(),
            worker_yt_dlp_version: None,
        };
        let paths = RuntimePaths {
            binary_path: "unused".into(),
            python_path: "unused".into(),
            worker_path: "unused".into(),
            python_path_entries: vec![],
            runtime_id: "old".into(),
            argument_schema: crate::arguments::test_schema(),
        };
        let state = Arc::new(
            AppState::new(paths.binary_path.clone(), 1, None).with_updates(
                UpdateConfig {
                    runtime: config.clone(),
                    pool_size: 1,
                    extra_python_paths: vec![],
                    unsupported_reason: None,
                },
                paths,
                config.yt_dlp_version.clone(),
            ),
        );
        let updater = state.updater.as_ref().unwrap();
        let lease = updater.active.read().await;
        let (mut sender, _receiver) = oneshot::channel();
        let result = updater
            .update(state.clone(), Duration::from_millis(10), &mut sender)
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(result.exit_code, -1);
        assert_eq!(lease.version, "2026.10.26");
        assert!(!state.shutdown.is_cancelled());
        assert!(!config.libs_dir.exists());
        assert_eq!(state.semaphore.available_permits(), 1);
    }

    #[test]
    fn execution_state_preserves_configured_denied_args() {
        let root =
            AppState::new("unused".into(), 1, None).with_denied_args(vec!["--version".into()]);
        let paths = RuntimePaths {
            binary_path: "next-binary".into(),
            python_path: "unused".into(),
            worker_path: "unused".into(),
            python_path_entries: vec![],
            runtime_id: "new".into(),
            argument_schema: crate::arguments::test_schema(),
        };
        let state = execution_state(&root, &paths, Backend::default_backend());
        assert_eq!(state.denied_args.as_ref(), &["--version".to_string()]);
        assert_eq!(state.argument_schema.as_ref(), &paths.argument_schema);
    }

    #[test]
    fn activation_and_rollback_take_grammar_from_the_selected_paths() {
        let root = AppState::new("root".into(), 1, None);
        let old = RuntimePaths {
            binary_path: "old".into(),
            python_path: "unused".into(),
            worker_path: "unused".into(),
            python_path_entries: vec![],
            runtime_id: "old".into(),
            argument_schema: crate::arguments::test_schema(),
        };
        let mut next = old.clone();
        next.binary_path = "new".into();
        next.argument_schema = crate::arguments::ArgumentSchema::from_json(serde_json::json!({
            "version": 1, "allow_interspersed_args": true,
            "options": [{"names": ["--new-option"], "nargs": 0, "update": false, "dynamic": false}]
        }))
        .unwrap();
        let state = execution_state(&root, &next, Backend::default_backend());
        assert_eq!(state.binary_path, next.binary_path);
        assert!(state
            .argument_schema
            .analyze(&["--new-option".into()], &[])
            .is_ok());
        assert!(state
            .argument_schema
            .analyze(&["--version".into()], &[])
            .is_err());
        let restored = execution_state(&root, &old, Backend::default_backend());
        assert_eq!(restored.binary_path, old.binary_path);
        assert!(restored
            .argument_schema
            .analyze(&["--version".into()], &[])
            .is_ok());
        assert!(restored
            .argument_schema
            .analyze(&["--new-option".into()], &[])
            .is_err());
    }

    /// AC7b (design.md section 8): a slow-starting resident backend during
    /// activation must be bounded by the remaining update budget — the start
    /// times out (`Activation::TimedOut`) instead of running unbounded, and
    /// the caller then stops the partial backend and rolls back.
    #[tokio::test]
    async fn bounded_activation_times_out_a_slow_starting_backend() {
        let Some(python) = resident_python() else {
            eprintln!("skipping bounded activation test because Python is unavailable");
            return;
        };
        let runtime_dir = tempfile::tempdir().unwrap();
        let slow_start_config = || ResidentWorkerConfig {
            python_path: python.clone(),
            // The `slow-start` fixture delays hello by 2s, so a 300ms
            // activation budget must time out while a 30s budget completes.
            worker_path: PathBuf::from("tests/fixtures/resident_worker_runtime.py"),
            python_path_entries: vec![PathBuf::from("tests/fixtures")],
            generation_id: "generation-bounded-activation".into(),
            worker_id: "slow-start".into(),
            expected_yt_dlp_version: "fixture-version".into(),
            temp_dir: Some(runtime_dir.path().to_path_buf()),
        };

        // Long enough budget: the slow start completes within it.
        let backend = Backend::Resident(Some(std::sync::Arc::new(
            ResidentWorkerManager::for_pool_size(slow_start_config(), 1),
        )));
        let started = Instant::now();
        assert!(matches!(
            start_backend_bounded(&backend, Duration::from_secs(30)).await,
            Activation::Started
        ));
        assert!(started.elapsed() < Duration::from_secs(30));
        backend.shutdown().await;

        // Short budget on a FRESH backend (a shutdown pool never re-accepts):
        // activation times out instead of hanging.
        let backend = Backend::Resident(Some(std::sync::Arc::new(
            ResidentWorkerManager::for_pool_size(slow_start_config(), 1),
        )));
        let started = Instant::now();
        assert!(
            matches!(
                start_backend_bounded(&backend, Duration::from_millis(300)).await,
                Activation::TimedOut
            ),
            "a 300ms budget must time out a 2s slow start"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        backend.shutdown().await;
    }

    #[tokio::test]
    async fn bounded_activation_never_starts_with_a_zero_budget() {
        let Some(python) = resident_python() else {
            eprintln!("skipping zero-budget activation test because Python is unavailable");
            return;
        };
        let config = ResidentWorkerConfig {
            python_path: python,
            worker_path: PathBuf::from("tests/fixtures/resident_worker_runtime.py"),
            python_path_entries: vec![PathBuf::from("tests/fixtures")],
            generation_id: "generation-zero-budget".into(),
            worker_id: "worker-zero".into(),
            expected_yt_dlp_version: "fixture-version".into(),
            temp_dir: None,
        };
        let backend = Backend::Resident(Some(std::sync::Arc::new(
            ResidentWorkerManager::for_pool_size(config, 1),
        )));
        // A zero budget must not even attempt the start (no worker process).
        assert!(matches!(
            start_backend_bounded(&backend, Duration::ZERO).await,
            Activation::TimedOut
        ));
        backend.shutdown().await;
    }

    /// AC4 (design.md section 4.4): an up-to-date online update returns
    /// before taking the write lease, so the resident worker keeps serving,
    /// concurrent readers are never blocked, and no worker is retired,
    /// replaced, or restarted.
    #[tokio::test]
    async fn noop_update_keeps_resident_workers_and_never_blocks_readers() {
        let Some(python) = resident_python() else {
            eprintln!("skipping no-op update test because Python is unavailable");
            return;
        };
        let runtime_dir = tempfile::tempdir().unwrap();
        let libs_dir = runtime_dir.path().join("libs");
        // Only the manifest's existence gates the pre-lock check; the
        // deterministic checker below stands in for the PyPI comparison.
        std::fs::create_dir_all(libs_dir.join("runtime")).unwrap();
        std::fs::write(libs_dir.join("runtime").join("manifest.json"), "{}").unwrap();
        let config = RuntimeConfig {
            libs_dir: libs_dir.clone(),
            plan_path: None,
            yt_dlp_version: "2026.10.26".into(),
            python_release_tag: None,
            python_request: None,
            uv_path: "uv".into(),
            worker_yt_dlp_version: None,
        };
        let manager = Arc::new(ResidentWorkerManager::for_pool_size(
            ResidentWorkerConfig {
                python_path: python,
                worker_path: PathBuf::from("tests/fixtures/resident_worker_runtime.py"),
                python_path_entries: vec![PathBuf::from("tests/fixtures")],
                generation_id: "generation-noop-update".into(),
                worker_id: "worker-noop-update".into(),
                expected_yt_dlp_version: "fixture-version".into(),
                temp_dir: Some(runtime_dir.path().to_path_buf()),
            },
            1,
        ));
        manager.ensure_started().await.unwrap();
        async fn worker_pid(
            manager: &ResidentWorkerManager,
            dir: &std::path::Path,
            label: &str,
        ) -> String {
            let pid_path = dir.join(format!("{label}.pid"));
            let result = manager
                .execute(label, vec![format!("report-pid:{}", pid_path.display())])
                .await
                .unwrap();
            assert_eq!(result.exit_code, 0);
            std::fs::read_to_string(pid_path).unwrap()
        }
        let pid_before = worker_pid(&manager, runtime_dir.path(), "noop-before").await;

        let paths = RuntimePaths {
            binary_path: "unused".into(),
            python_path: "unused".into(),
            worker_path: "unused".into(),
            python_path_entries: vec![],
            runtime_id: "old".into(),
            argument_schema: crate::arguments::test_schema(),
        };
        let state = Arc::new(
            AppState::new(paths.binary_path.clone(), 1, None)
                .with_backend(Backend::Resident(Some(manager.clone())))
                .with_updates(
                    UpdateConfig {
                        runtime: config,
                        pool_size: 1,
                        extra_python_paths: vec![],
                        unsupported_reason: None,
                    },
                    paths,
                    "2026.10.26".into(),
                ),
        );
        let updater = state.updater.as_ref().unwrap();
        // A concurrent reader lease must survive the entire no-op update.
        let reader = updater.active.read().await;
        let result = timeout(Duration::from_secs(30), {
            let state = state.clone();
            tokio::spawn(async move {
                let updater = state.updater.as_ref().unwrap();
                let check = OnlineUpdateCheck {
                    current_version: "2026.10.26".into(),
                    latest_version: "2026.10.26".into(),
                    update_available: false,
                };
                let checker =
                    async move |_root: Arc<AppState>,
                                _remaining: Duration,
                                _reply: &mut oneshot::Sender<Reply>| {
                        Ok(RunResponse {
                            exit_code: 0,
                            stdout: serde_json::to_string(&check).unwrap(),
                            stderr: String::new(),
                        })
                    };
                let (mut reply, _receiver) = oneshot::channel();
                updater
                    .update_with_checker(
                        state.clone(),
                        Duration::from_secs(30),
                        &mut reply,
                        checker,
                    )
                    .await
                    .unwrap_or_else(|error| panic!("{}", error.message))
            })
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reader.version, "2026.10.26");
        drop(reader);
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "yt-dlp 2026.10.26 is already up to date.\n");
        assert_eq!(result.stderr, "");
        assert!(!state.shutdown.is_cancelled());
        assert_eq!(state.semaphore.available_permits(), 1);
        let health = manager.pool().health();
        assert_eq!(health.retires, 0);
        assert_eq!(health.replacements, 0);
        // The same worker process still serves requests after the no-op.
        let pid_after = worker_pid(&manager, runtime_dir.path(), "noop-after").await;
        assert_eq!(pid_after, pid_before);
    }

    #[tokio::test]
    async fn bounded_activation_reaps_partial_process_trees_before_restart() {
        let Some(python) = resident_python() else {
            return;
        };
        let runtime_dir = tempfile::tempdir().unwrap();
        let settings = runtime_dir.path().join("settings.json");
        std::fs::write(&settings, r#"{"delays": {"worker-2": 30}}"#).unwrap();
        let config = ResidentWorkerConfig {
            python_path: python,
            worker_path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/resident_worker_start_lifecycle.py"),
            python_path_entries: vec![],
            generation_id: runtime_dir.path().to_str().unwrap().into(),
            worker_id: "worker-1".into(),
            expected_yt_dlp_version: "fixture-version".into(),
            temp_dir: None,
        };
        let backend = Backend::Resident(Some(Arc::new(ResidentWorkerManager::for_pool_size(
            config.clone(),
            2,
        ))));
        assert!(matches!(
            start_backend_bounded(&backend, Duration::from_secs(5)).await,
            Activation::TimedOut
        ));
        assert!(runtime_dir.path().join("worker-1.ready").exists());
        let root = AppState::new("unused".into(), 1, None);
        stop_resident_backend(&backend, &root)
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        assert!(!root.shutdown.is_cancelled());
        for worker in ["worker-1", "worker-2"] {
            for suffix in ["pid", "child.pid"] {
                let pid =
                    std::fs::read_to_string(runtime_dir.path().join(format!("{worker}.{suffix}")))
                        .unwrap();
                assert!(
                    !activation_process_exists(pid.trim()),
                    "{worker}.{suffix} survived cleanup"
                );
            }
            let heartbeat = runtime_dir.path().join(format!("{worker}.heartbeat"));
            let stopped = std::fs::read(&heartbeat).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(std::fs::read(heartbeat).unwrap(), stopped);
        }
        // Model the old runtime becoming available after the cleanup gate:
        // a fresh backend must be able to serve the following request.
        std::fs::write(settings, "{}").unwrap();
        let restored = ResidentWorkerManager::for_config(config);
        restored.ensure_started().await.unwrap();
        let response = restored.execute("after-rollback", vec![]).await.unwrap();
        assert_eq!(response.exit_code, 0);
        restored.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn activation_cleanup_failure_closes_admission_and_stays_failed() {
        let Some(python) = resident_python() else {
            return;
        };
        let runtime_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            runtime_dir.path().join("settings.json"),
            r#"{"invalid_shutdown": true}"#,
        )
        .unwrap();
        let backend = Backend::Resident(Some(Arc::new(ResidentWorkerManager::for_config(
            ResidentWorkerConfig {
                python_path: python,
                worker_path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/resident_worker_start_lifecycle.py"),
                python_path_entries: vec![],
                generation_id: runtime_dir.path().to_str().unwrap().into(),
                worker_id: "worker-1".into(),
                expected_yt_dlp_version: "fixture-version".into(),
                temp_dir: None,
            },
        ))));
        backend.start().await.unwrap();
        let root = AppState::new("unused".into(), 1, None);
        for _ in 0..2 {
            let failure = stop_resident_backend(&backend, &root).await.err().unwrap();
            assert_eq!(failure.code, "UPDATE_STOP_FAILURE");
            assert!(root.shutdown.is_cancelled());
            assert!(root.semaphore.is_closed());
        }
    }

    fn activation_process_exists(pid: &str) -> bool {
        #[cfg(windows)]
        {
            let output = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
        }
        #[cfg(not(windows))]
        {
            std::process::Command::new("kill")
                .args(["-0", pid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        }
    }

    /// Locates a Python interpreter for resident-backend test setups.
    fn resident_python() -> Option<PathBuf> {
        ["python", "python3"].into_iter().find_map(|candidate| {
            std::process::Command::new(candidate)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .ok()
                .filter(|status| status.success())
                .map(|_| PathBuf::from(candidate))
        })
    }
}
