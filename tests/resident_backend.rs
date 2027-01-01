#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "fixtures/arguments.rs"]
mod arguments;
use arguments::state as test_state;

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    response::IntoResponse,
};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::time::{sleep, timeout};
use tower::ServiceExt;
use ytdlp_http_wrapper::resident_worker_pool::SlotState;
use ytdlp_http_wrapper::{
    backend::Backend,
    executor,
    models::RunRequest,
    resident_worker::ResidentWorkerConfig,
    resident_worker_manager::{ResidentWorkerManager, ResidentWorkerManagerStatus},
    routes::{self, AppState},
};

fn find_python() -> Option<PathBuf> {
    ["python", "python3"].into_iter().find_map(|candidate| {
        std::process::Command::new(candidate)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
            .filter(|status| status.success())
            .map(|_| PathBuf::from(candidate))
    })
}

#[derive(Clone)]
struct StartupReceipt {
    bytes: Arc<std::sync::Mutex<Vec<u8>>>,
    signal_ms: Arc<std::sync::atomic::AtomicU64>,
    spawn_pid: Arc<std::sync::atomic::AtomicU64>,
    started: tokio::time::Instant,
}
impl std::io::Write for StartupReceipt {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut log = self
            .bytes
            .lock()
            .map_err(|_| std::io::Error::other("receipt lock poisoned"))?;
        log.extend_from_slice(bytes);
        let text = String::from_utf8_lossy(&log);
        if let Some(line) = text
            .lines()
            .find(|line| line.contains("resident startup spawned; beginning handshake"))
        {
            if let Some(pid) = line
                .split("process_id=")
                .nth(1)
                .and_then(|value| value.split_whitespace().next())
                .and_then(|value| value.parse::<u64>().ok())
            {
                let _ = self.spawn_pid.compare_exchange(
                    0,
                    pid,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
        }
        if String::from_utf8_lossy(&log)
            .contains("resident startup interrupted; beginning containment cleanup")
        {
            let _ = self.signal_ms.compare_exchange(
                0,
                self.started.elapsed().as_millis() as u64,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            );
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn new_startup_pid(receipt: &StartupReceipt) -> u32 {
    timeout(Duration::from_secs(1), async {
        loop {
            let pid = receipt.spawn_pid.load(std::sync::atomic::Ordering::SeqCst);
            if pid != 0 {
                return u32::try_from(pid).expect("OS child PID must fit u32");
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect(
        "Rust owner must report spawned child before the work deadline; Python need not initialize",
    )
}

fn startup_config(
    python: PathBuf,
    mode: &str,
    pid_path: &Path,
    temp: &Path,
) -> ResidentWorkerConfig {
    let mut cfg = runtime_fixture_config(python, "startup-fixture");
    cfg.generation_id = format!("startup-proof:{mode}:{}", pid_path.display());
    cfg.temp_dir = Some(temp.into());
    cfg
}

#[tokio::test]
async fn work_deadline_bounds_lazy_startup_of_absent_and_retired_slots() {
    let python = find_python().expect("Python required for hermetic startup regression");
    for retired in [false, true] {
        let mut delays = vec!["delayed", "missing"];
        if cfg!(unix) {
            delays.push("missing-ignore-term");
        }
        for delay in delays {
            let temp = tempfile::tempdir().unwrap();
            let observations = tempfile::tempdir().unwrap();
            let pid_path = observations.path().join("worker.pid");
            let mode = if retired {
                format!("{delay}-after-first")
            } else {
                delay.into()
            };
            let manager = Arc::new(ResidentWorkerManager::for_config(startup_config(
                python.clone(),
                &mode,
                &pid_path,
                temp.path(),
            )));
            let state = Arc::new(
                test_state("unused".into(), 1, Some(temp.path().into()))
                    .with_backend(Backend::Resident(Some(manager.clone()))),
            );
            if retired {
                manager.ensure_started().await.unwrap();
                let old_pid = wait_for_pid_file(&pid_path).await;
                let response = executor::execute(
                    RunRequest {
                        args: vec!["crash:eof".into()],
                        timeout_seconds: Some(30),
                        work_timeout_seconds: None,
                    },
                    state.clone(),
                )
                .await
                .into_response();
                assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(manager.pool().health().slots[0].state, SlotState::Retired);
                assert!(!process_exists(old_pid));
            }
            let prior = manager.pool().health();
            let receipt = StartupReceipt {
                bytes: Arc::new(std::sync::Mutex::new(Vec::new())),
                signal_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                spawn_pid: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                started: tokio::time::Instant::now(),
            };
            let writer = receipt.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(move || writer.clone())
                .finish();
            let _logging = tracing::subscriber::set_default(subscriber);
            let active_state = state.clone();
            let active = tokio::spawn(async move {
                executor::execute(
                    RunRequest {
                        args: vec!["probe".into()],
                        timeout_seconds: Some(30),
                        work_timeout_seconds: Some(1),
                    },
                    active_state,
                )
                .await
                .into_response()
            });
            let pid = new_startup_pid(&receipt).await;
            assert_eq!(state.semaphore.available_permits(), 0);
            assert_eq!(manager.pool().health().slots[0].state, SlotState::Busy);
            tokio::time::sleep_until(receipt.started + Duration::from_millis(1200)).await;
            let signal_ms = receipt.signal_ms.load(std::sync::atomic::Ordering::SeqCst);
            assert!((1000..1200).contains(&signal_ms), "startup must begin tracked cleanup at the explicit deadline; observed {signal_ms}ms");
            if delay == "missing-ignore-term" {
                assert!(
                    !active.is_finished(),
                    "ignored TERM must retain ownership throughout grace"
                );
                assert!(process_exists(pid));
            }
            if !active.is_finished() {
                assert_eq!(
                    state.semaphore.available_permits(),
                    0,
                    "permit must remain held during startup containment"
                );
                assert_eq!(manager.pool().health().slots[0].state, SlotState::Busy);
            }
            let response = timeout(Duration::from_secs(5), active)
                .await
                .unwrap()
                .unwrap();
            let elapsed_ms = receipt.started.elapsed().as_millis() as u64;
            assert!(
                elapsed_ms - signal_ms < 5000,
                "cleanup must settle within five seconds of the signal"
            );
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let payload: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                    .unwrap();
            assert_eq!(payload["code"], "WORKER_POOL_SATURATED");
            assert_eq!(state.semaphore.available_permits(), 1);
            assert!(
                !process_exists(pid),
                "started child must be reaped before the permit/result is returned"
            );
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
            let final_health = manager.pool().health();
            assert_eq!(
                final_health.slots, prior.slots,
                "expired startup must preserve Retired/Absent"
            );
            assert_eq!(
                final_health.replacements, prior.replacements,
                "expired request cannot warm a replacement"
            );
            assert_eq!(final_health.retires, prior.retires);
            eprintln!("W1 retired={retired} mode={delay} signal_ms={signal_ms} observed_result_ms={elapsed_ms} replacements={} permits=1 child_reaped=true temp_entries=0", final_health.replacements);
            manager.pool().shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn absent_work_field_preserves_legacy_lazy_startup_budget_and_warm_replacement() {
    let python = find_python().expect("Python required for legacy startup regression");
    for execution in [1, 30] {
        let temp = tempfile::tempdir().unwrap();
        let observations = tempfile::tempdir().unwrap();
        let pid_path = observations.path().join("worker.pid");
        let manager = Arc::new(ResidentWorkerManager::for_config(startup_config(
            python.clone(),
            "delayed",
            &pid_path,
            temp.path(),
        )));
        let state = Arc::new(
            test_state("unused".into(), 1, Some(temp.path().into()))
                .with_backend(Backend::Resident(Some(manager.clone()))),
        );
        let started = tokio::time::Instant::now();
        let active_state = state.clone();
        let active = tokio::spawn(async move {
            executor::execute(
                RunRequest {
                    args: vec!["legacy".into()],
                    timeout_seconds: Some(execution),
                    work_timeout_seconds: None,
                },
                active_state,
            )
            .await
            .into_response()
        });
        tokio::time::sleep_until(started + Duration::from_millis(1200)).await;
        assert!(
            !active.is_finished(),
            "old no-work-field startup must not be reinterpreted as a one-second total deadline"
        );
        assert_eq!(state.semaphore.available_permits(), 0);
        let response = timeout(Duration::from_secs(5), active)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            response.status(),
            if execution == 1 {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        );
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert_eq!(manager.pool().health().slots[0].state, SlotState::Idle);
        assert_eq!(manager.pool().health().replacements, 1);
        assert_eq!(state.semaphore.available_permits(), 1);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        manager.pool().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn queued_resident_work_expiry_never_spawns_an_absent_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let observations = tempfile::tempdir().unwrap();
    let pid_path = observations.path().join("worker.pid");
    let manager = Arc::new(ResidentWorkerManager::for_config(startup_config(
        find_python().expect("Python required"),
        "missing",
        &pid_path,
        temp.path(),
    )));
    let state = Arc::new(
        test_state("unused".into(), 1, Some(temp.path().into()))
            .with_backend(Backend::Resident(Some(manager.clone()))),
    );
    let held = state.semaphore.clone().acquire_owned().await.unwrap();
    let response = timeout(
        Duration::from_secs(2),
        executor::execute(
            RunRequest {
                args: vec!["probe".into()],
                timeout_seconds: Some(30),
                work_timeout_seconds: Some(1),
            },
            state.clone(),
        ),
    )
    .await
    .unwrap()
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!pid_path.exists());
    assert_eq!(manager.pool().health().slots[0].state, SlotState::Absent);
    assert_eq!(manager.pool().health().replacements, 0);
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    assert_eq!(state.semaphore.available_permits(), 0);
    drop(held);
    assert_eq!(state.semaphore.available_permits(), 1);
}

#[tokio::test]
async fn explicit_work_budget_allows_startup_and_reuses_only_a_ready_worker() {
    let temp = tempfile::tempdir().unwrap();
    let observations = tempfile::tempdir().unwrap();
    let pid_path = observations.path().join("worker.pid");
    let manager = Arc::new(ResidentWorkerManager::for_config(startup_config(
        find_python().expect("Python required"),
        "normal",
        &pid_path,
        temp.path(),
    )));
    let state = Arc::new(
        test_state("unused".into(), 1, Some(temp.path().into()))
            .with_backend(Backend::Resident(Some(manager.clone()))),
    );
    for budget in [3, 1] {
        let response = timeout(
            Duration::from_secs(5),
            executor::execute(
                RunRequest {
                    args: vec!["ready".into()],
                    timeout_seconds: Some(30),
                    work_timeout_seconds: Some(budget),
                },
                state.clone(),
            ),
        )
        .await
        .unwrap()
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(manager.pool().health().slots[0].state, SlotState::Idle);
        assert_eq!(manager.pool().health().replacements, 1);
        assert_eq!(state.semaphore.available_permits(), 1);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }
    manager.pool().shutdown().await.unwrap();
}

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn worker_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("worker")
        .join("ytdlp_worker.py")
}

fn config(python: PathBuf, worker_id: &str) -> ResidentWorkerConfig {
    ResidentWorkerConfig {
        python_path: python,
        worker_path: worker_path(),
        python_path_entries: vec![fixture_path()],
        generation_id: "generation-fixture".into(),
        worker_id: worker_id.into(),
        expected_yt_dlp_version: "fixture-version".into(),
        temp_dir: None,
    }
}

/// The `request-timeout` and `business-error` behaviors exist only in the
/// scripted runtime fixture, so those tests must not use the real worker.
fn runtime_fixture_config(python: PathBuf, worker_id: &str) -> ResidentWorkerConfig {
    let mut config = config(python, worker_id);
    config.worker_path = fixture_path().join("resident_worker_runtime.py");
    config
}

/// Polls the manager until it reports `expected`, so retirement (which is
/// bounded but asynchronous) can be asserted without sleeping on a guess.
async fn wait_for_status(
    manager: &ResidentWorkerManager,
    expected: ResidentWorkerManagerStatus,
) -> ResidentWorkerManagerStatus {
    loop {
        let status = manager.status().await;
        if status == expected {
            return status;
        }
        sleep(Duration::from_millis(10)).await;
    }
}

fn state_with(
    manager: Option<Arc<ResidentWorkerManager>>,
    temp_dir: Option<PathBuf>,
) -> Arc<AppState> {
    let state = test_state(PathBuf::from("non-existent-yt-dlp"), 2, temp_dir)
        .with_backend(Backend::Resident(manager));
    Arc::new(state)
}

async fn post_run(state: &Arc<AppState>, body: &str) -> (StatusCode, Value) {
    let response = routes::app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/run")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn resident_backend_processes_requests_and_reclaims_temp_dirs() {
    let Some(python) = find_python() else {
        eprintln!("skipping resident backend test because Python is unavailable");
        return;
    };
    let parent = tempfile::tempdir().unwrap();
    let manager = Arc::new(ResidentWorkerManager::for_config(config(
        python,
        "resident-backend",
    )));
    let state = state_with(Some(manager), Some(parent.path().into()));
    state.backend.start().await.unwrap();

    let (status, payload) =
        post_run(&state, r#"{"args":["--version"],"timeout_seconds":45}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["exit_code"], 0);
    assert_eq!(
        payload["stdout"],
        "fixture-instance-1:--version:--version\n"
    );

    // A second request reuses the same worker with a fresh yt-dlp instance.
    let (status, payload) = post_run(&state, r#"{"args":["second"],"timeout_seconds":45}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["stdout"], "fixture-instance-2:second:second\n");

    // The controller-owned per-request temp directories are reclaimed.
    let owned = std::fs::read_dir(parent.path())
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        owned.is_empty(),
        "owned request temp directories must be removed after the request"
    );

    state.backend.shutdown().await;
}

#[tokio::test]
async fn resident_backend_timeout_is_an_infrastructure_failure_without_retry() {
    let Some(python) = find_python() else {
        eprintln!("skipping resident backend test because Python is unavailable");
        return;
    };
    let manager = Arc::new(ResidentWorkerManager::for_config(runtime_fixture_config(
        python,
        "request-timeout",
    )));
    let state = state_with(Some(manager.clone()), None);
    state.backend.start().await.unwrap();

    let (status, payload) = post_run(&state, r#"{"args":["fixture"],"timeout_seconds":2}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(payload["code"], "WORKER_TIMEOUT");
    // The timed-out worker is retired and replaced only for the next request.
    assert_eq!(manager.status().await, ResidentWorkerManagerStatus::Empty);
    state.backend.shutdown().await;
}

#[tokio::test]
async fn resident_backend_business_error_keeps_worker_and_surfaces_code() {
    let Some(python) = find_python() else {
        eprintln!("skipping resident backend test because Python is unavailable");
        return;
    };
    let manager = Arc::new(ResidentWorkerManager::for_config(runtime_fixture_config(
        python,
        "business-error",
    )));
    let state = state_with(Some(manager.clone()), None);
    state.backend.start().await.unwrap();

    let (status, payload) = post_run(&state, r#"{"args":["fixture"],"timeout_seconds":45}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(payload["code"], "FIXTURE_FAILURE");
    // A structured business error does not retire the worker.
    assert_eq!(manager.status().await, ResidentWorkerManagerStatus::Ready);
    state.backend.shutdown().await;
}

/// A dropped client must cancel the resident request instead of letting it run
/// to its deadline while holding the only warm worker. This mirrors the CLI
/// supervisor's `reply.closed()` branch and is the round-1 review finding 1 fix
/// (see `.trellis/tasks/11-03-resident-worker-runtime-upgrade/review/
/// owner-decisions.md`, option (a)).
#[tokio::test]
async fn resident_backend_client_cancellation_retires_the_active_worker() {
    let Some(python) = find_python() else {
        eprintln!("skipping resident backend test because Python is unavailable");
        return;
    };
    let parent = tempfile::tempdir().unwrap();
    let pid_dir = tempfile::tempdir().unwrap();
    let pid_path = pid_dir.path().join("worker.pid");
    let manager = Arc::new(ResidentWorkerManager::for_config(runtime_fixture_config(
        python,
        "request-slow",
    )));
    // One permit: the cancelled request must release admission again, and only
    // after its worker and temp directory are reclaimed.
    let state = Arc::new(
        test_state(
            PathBuf::from("non-existent-yt-dlp"),
            1,
            Some(parent.path().into()),
        )
        .with_backend(Backend::Resident(Some(manager.clone()))),
    );
    state.backend.start().await.unwrap();

    let active = tokio::spawn(executor::execute(
        RunRequest {
            args: vec![
                "fixture".into(),
                // The slow fixture reports its pid here, so the assertions
                // below can prove the worker OS process actually exited after
                // cancellation instead of only reading manager status (AC5).
                format!("report-pid:{}", pid_path.display()),
            ],
            // Far longer than the test's own bound: if cancellation is not
            // observed, the request would run for two minutes.
            timeout_seconds: Some(120),
            work_timeout_seconds: None,
        },
        state.clone(),
    ));
    timeout(
        Duration::from_secs(20),
        wait_for_status(&manager, ResidentWorkerManagerStatus::Busy),
    )
    .await
    .expect("the slow fixture request should lease the worker");
    // The pid report lands once the run frame is being executed, so the abort
    // below deterministically cancels an in-flight request.
    let worker_pid = wait_for_pid_file(&pid_path).await;

    // Dropping the handler closes the reply channel, exactly like a client that
    // disconnects mid-request.
    active.abort();
    let _ = active.await;

    timeout(
        Duration::from_secs(20),
        wait_for_status(&manager, ResidentWorkerManagerStatus::Empty),
    )
    .await
    .expect("a cancelled request must retire its worker instead of running to the deadline");
    assert_eq!(manager.status().await, ResidentWorkerManagerStatus::Empty);
    // The worker OS process was terminated and reaped by the cancellation
    // containment (AC5: worker PID exited, not just slot retirement).
    wait_for_process_exit(worker_pid).await;

    // Cleanup finished before admission was released, and the owned per-request
    // temp directory was reclaimed.
    timeout(
        Duration::from_secs(10),
        wait_for_permits(state.semaphore.clone(), 1),
    )
    .await
    .expect("the cancelled request must release its admission permit");
    let owned = std::fs::read_dir(parent.path())
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        owned.is_empty(),
        "the cancelled request's owned temp directory must be removed"
    );

    state.backend.shutdown().await;
}

async fn wait_for_permits(semaphore: Arc<tokio::sync::Semaphore>, expected: usize) {
    while semaphore.available_permits() != expected {
        sleep(Duration::from_millis(10)).await;
    }
}

/// Polls until the process with `pid` no longer exists (bounded), so the
/// cancellation test can assert the worker's OS process actually exited
/// instead of only reading manager status (design.md section 8, AC5).
async fn wait_for_process_exit(pid: u32) {
    for _ in 0..300 {
        if !process_exists(pid) {
            return;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("process {pid} was still alive 30s after it should have been terminated");
}

/// Waits for a worker's pid report and parses it (bounded).
async fn wait_for_pid_file(path: &Path) -> u32 {
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "worker did not report its pid within 10s: {}",
        path.display()
    );
}

#[cfg(windows)]
fn process_exists(pid: u32) -> bool {
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
        .expect("tasklist must be available on Windows");
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

#[cfg(not(windows))]
fn process_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// AC5 (design.md section 8, Windows): a worker holding an open handle inside
/// the controller-owned request directory makes `RequestTemp::settle()` fail
/// with `TEMP_CLEANUP_FAILURE`; the resident bridge must close admission
/// (`state.begin_shutdown()`), mirroring the CLI supervisor contract.
#[cfg(windows)]
#[tokio::test]
async fn resident_temp_cleanup_failure_closes_admission() {
    let Some(python) = find_python() else {
        eprintln!("skipping resident temp-cleanup test because Python is unavailable");
        return;
    };
    let parent = tempfile::tempdir().unwrap();
    let manager = Arc::new(ResidentWorkerManager::for_config(runtime_fixture_config(
        python,
        "resident-lock-temp",
    )));
    let state = state_with(Some(manager), Some(parent.path().into()));
    state.backend.start().await.unwrap();

    let (status, payload) =
        post_run(&state, r#"{"args":["lock-temp"],"timeout_seconds":45}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(payload["code"], "TEMP_CLEANUP_FAILURE");
    // Admission is closed, exactly like the CLI supervisor's cleanup-failure
    // contract. `state.shutdown` is pub(crate), so the closure is observed
    // through the public `shutdown_requested()` waiter.
    let closed = timeout(Duration::from_secs(5), state.shutdown_requested()).await;
    assert!(closed.is_ok(), "TEMP_CLEANUP_FAILURE must close admission");
    state.backend.shutdown().await;
}
#[tokio::test]
async fn unavailable_resident_backend_rejects_without_cli_fallback() {
    let state = state_with(None, None);

    let (status, payload) =
        post_run(&state, r#"{"args":["--version"],"timeout_seconds":45}"#).await;
    // The CLI backend is not used as a fallback (which would report
    // SPAWN_FAILURE here); the request is rejected explicitly.
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(payload["code"], "SHUTTING_DOWN");
}

#[tokio::test]
async fn resident_backend_configuration_failures_are_explicit() {
    let Some(python) = find_python() else {
        eprintln!("skipping resident backend test because Python is unavailable");
        return;
    };

    // Unknown backend values are startup errors, not a silent CLI default.
    let unknown = Backend::from_config(
        "bogus",
        python.clone(),
        worker_path(),
        vec![fixture_path()],
        "fixture-version",
        None,
    );
    assert!(unknown.is_err());

    // Resident without a pinned yt-dlp version fails at configuration.
    let missing_version = Backend::from_config(
        "resident",
        python.clone(),
        worker_path(),
        vec![fixture_path()],
        "",
        None,
    );
    assert!(missing_version.is_err());

    // A handshake that reports the wrong yt-dlp version fails at boot,
    // before any request is admitted.
    let mismatched = Backend::from_config(
        "resident",
        python.clone(),
        worker_path(),
        vec![fixture_path()],
        "expected-version",
        None,
    )
    .unwrap();
    assert!(mismatched.start().await.is_err());

    // The default backend stays the CLI backend.
    assert_eq!(Backend::default_backend().name(), "cli");
}
