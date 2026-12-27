#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Deterministic pool acceptance tests for AC1-AC6 of the worker-pool unit
//! (task 11-04-worker-pool-supervision, design.md section 10). The
//! single-worker regression surface (AC6) is covered by the existing
//! `resident_backend` / `resident_worker_manager` / `resident_worker`
//! suites running green with the default capacity of 1; this file adds the
//! dedicated multi-slot assertions.
//!
//! The fixture's default scenario reports its `YTDLP_WORKER_ID` in-band on
//! every result (the result frame's `stdout` field) and supports
//! `sleep:<seconds>` / `crash:eof` request args, so concurrency, saturation,
//! and retirement tests pick their timing margins through request args
//! without new worker-id scenarios. The `slow-start` scenario delays hello
//! to exercise replacement deadlines.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use ytdlp_http_wrapper::{
    backend::Backend,
    resident_worker::{ResidentWorkerConfig, ResidentWorkerError},
    resident_worker_manager::ResidentWorkerManager,
    resident_worker_pool::{ResidentWorkerPool, SlotHealth, SlotState, WORKER_POOL_SATURATED},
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

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

/// All pool scenarios run against the scripted runtime fixture.
fn base_config(python: PathBuf) -> ResidentWorkerConfig {
    ResidentWorkerConfig {
        python_path: python,
        worker_path: fixture_path().join("resident_worker_runtime.py"),
        python_path_entries: vec![fixture_path()],
        generation_id: "generation-fixture".into(),
        worker_id: "worker-1".into(),
        expected_yt_dlp_version: "fixture-version".into(),
        temp_dir: None,
    }
}

async fn pool_with(python: PathBuf, capacity: usize) -> Arc<ResidentWorkerManager> {
    let manager = Arc::new(ResidentWorkerManager::for_pool_size(
        base_config(python),
        capacity,
    ));
    manager.ensure_started().await.unwrap();
    manager
}

/// The fixture's default-scenario result stdout is
/// `"<worker_id>:<arg>:<arg>...\n"` — the in-band worker identity
/// (design.md section 10: the worker id must never travel as plain-text
/// stdout, which is the binary protocol channel).
fn served_by(stdout: &str, arg: &str) -> String {
    let suffix = format!(":{arg}\n");
    assert!(
        stdout.ends_with(&suffix),
        "unexpected fixture result stdout: {stdout:?}"
    );
    stdout
        .strip_suffix(&suffix)
        .expect("worker id prefix")
        .to_owned()
}

/// Bounded, absolute-deadline dispatch (the production path shape): the
/// deadline is anchored at call time, so queue time counts against it.
/// Returns the in-band serving worker id plus the wall time.
async fn dispatch_at(
    manager: &Arc<ResidentWorkerManager>,
    request_id: &str,
    arg: &str,
    deadline: Duration,
) -> (String, Duration) {
    let started = std::time::Instant::now();
    let response = manager
        .pool()
        .dispatch(
            request_id,
            vec![arg.to_owned()],
            tokio::time::Instant::now() + deadline,
        )
        .await
        .unwrap();
    (served_by(&response.stdout, arg), started.elapsed())
}

/// Runs a boot probe with a real timeout: the probe must exit on its own
/// (a validation failure exits before the server binds), so a hang means the
/// process reached admission, which is exactly the regression this guards.
fn run_boot_check(mut command: Command) -> Output {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(command.output());
    });
    receiver
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| {
            panic!("boot probe did not exit within 30s; boot validation must fail before admission")
        })
        .unwrap()
}

/// Polls until the process with `pid` no longer exists (bounded), so tests
/// can assert a worker's OS process actually exited instead of only reading
/// slot health (design.md section 8, AC4/AC5).
async fn wait_for_process_exit(pid: u32) {
    for _ in 0..300 {
        if !process_exists(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("process {pid} was still alive 30s after it should have been terminated");
}

#[cfg(windows)]
fn process_exists(pid: u32) -> bool {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
        .expect("tasklist must be available on Windows");
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

#[cfg(not(windows))]
fn process_exists(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Waits for a worker's pid report and parses it (bounded).
async fn wait_for_pid_file(path: &Path) -> u32 {
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "worker did not report its pid within 10s: {}",
        path.display()
    );
}

#[tokio::test]
async fn pool_size_zero_or_non_numeric_fails_boot_validation_before_admission() {
    let Some(python) = find_python() else {
        eprintln!("skipping pool size boot validation test because Python is unavailable");
        return;
    };
    let Some(exe) = std::env::var_os("CARGO_BIN_EXE_ytdlp-http-wrapper") else {
        eprintln!("skipping pool size boot validation test because the binary is unavailable");
        return;
    };
    let exe = PathBuf::from(exe);
    let fixture = fixture_path().join("resident_worker_runtime.py");
    let common_args: &[&str] = &[
        "--host",
        "127.0.0.1",
        "--port",
        "1",
        "--backend",
        "resident",
        "--worker-python",
        python.to_str().unwrap(),
        "--worker-path",
        fixture.to_str().unwrap(),
        "--worker-yt-dlp-version",
        "fixture-version",
    ];

    // AC1 (flag, value 0): the boot gate rejects a below-1 pool size with an
    // actionable error before any request is admitted (the fixture paths keep
    // the resident configuration otherwise valid, so the pool size is the
    // only failure).
    let mut probe = Command::new(&exe);
    probe
        .args(common_args)
        .args(["--worker-pool-size", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_boot_check(probe);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("worker-pool-size must be at least 1"),
        "the boot error must name the offending configuration: {stderr:?}"
    );
    assert!(
        !stderr.contains("HTTP server started"),
        "validation must fail before the server admits requests: {stderr:?}"
    );

    // AC1 (env WORKER_POOL_SIZE, value 0): the same gate via the env variable.
    let mut probe = Command::new(&exe);
    probe
        .args(common_args)
        .env("WORKER_POOL_SIZE", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_boot_check(probe);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("worker-pool-size must be at least 1"),
        "the env variable must reach the same boot gate: {stderr:?}"
    );

    // AC1 (non-numeric): rejected at CLI parse time, before serve() runs.
    let mut probe = Command::new(&exe);
    probe
        .args(common_args)
        .args(["--worker-pool-size", "abc"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_boot_check(probe);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid value"),
        "non-numeric pool sizes must be rejected: {stderr:?}"
    );

    // AC1 (default): an unconfigured resident backend is a pool of capacity 1
    // that preserves the base config's single-worker identity.
    let backend = Backend::from_config(
        "resident",
        python,
        fixture,
        vec![fixture_path()],
        "fixture-version",
        None,
    )
    .unwrap();
    let Backend::Resident(Some(manager)) = &backend else {
        panic!("expected the resident backend");
    };
    assert_eq!(manager.pool().capacity(), 1);
    assert_eq!(manager.worker_id(), "worker-1");
}

#[tokio::test]
async fn pool_size_two_runs_requests_concurrently_with_per_slot_serialization() {
    let Some(python) = find_python() else {
        eprintln!("skipping pool concurrency test because Python is unavailable");
        return;
    };
    let manager = pool_with(python, 2).await;
    let pool = manager.pool();
    assert_eq!(pool.capacity(), 2);

    // AC2: two concurrent requests complete on two DISTINCT worker ids (read
    // via the in-band fixture channel) and overlap across slots. The third
    // request starts while both slots are busy, so it must queue behind a
    // worker instead of running on it concurrently (per-slot
    // serialization): its wall time covers the queue wait plus its own full
    // 1.5s sleep, far above one single sleep.
    let manager_c = manager.clone();
    let (first, second, queued) = tokio::join!(
        dispatch_at(&manager, "request-a", "sleep:1.5", Duration::from_secs(10)),
        dispatch_at(&manager, "request-b", "sleep:1.5", Duration::from_secs(10)),
        async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            dispatch_at(
                &manager_c,
                "request-c",
                "sleep:1.5",
                Duration::from_secs(10),
            )
            .await
        }
    );

    assert_eq!(first.0, "worker-1");
    assert_eq!(second.0, "worker-2");
    // Each holder ran its full 1.5s sleep, and the pair overlapped: each
    // stayed well under the 3.0s two serial slots would take.
    assert!(
        first.1 >= Duration::from_millis(1500),
        "first request did not run its full sleep: {:?}",
        first.1
    );
    assert!(
        second.1 >= Duration::from_millis(1500),
        "second request did not run its full sleep: {:?}",
        second.1
    );
    assert!(
        first.1.max(second.1) < Duration::from_millis(2500),
        "the two concurrent requests must overlap across slots: first {:?}, second {:?}",
        first.1,
        second.1
    );
    // Per-slot serialization: the queued request waited for a busy worker to
    // finish, then ran its own full sleep on top (>= (1.5 - 0.4) + 1.5 = 2.6s
    // in the fast case; assert a 1.9s floor so a few milliseconds of instant
    // skew between the join arms cannot flip it, while it stays far above a
    // single 1.5s sleep).
    assert!(
        matches!(queued.0.as_str(), "worker-1" | "worker-2"),
        "the queued request must run on one of the pool workers: {:?}",
        queued.0
    );
    assert!(
        queued.1 >= Duration::from_millis(1900),
        "the queued request must wait out a busy slot before running its own sleep: {:?}",
        queued.1
    );

    // The contention retired nothing; both slots are idle again.
    let health = pool.health();
    assert_eq!(
        health
            .slots
            .iter()
            .map(|slot| slot.state)
            .collect::<Vec<_>>(),
        vec![SlotState::Idle, SlotState::Idle]
    );
    assert_eq!(health.retires, 0);
    assert_eq!(health.replacements, 0);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn pool_size_two_backpressures_third_request_within_its_deadline() {
    // AC3, deterministic "slot frees within its deadline" branch: the third
    // request's 5s deadline is generous relative to the 1.2s slot contention,
    // so it MUST proceed after a slot frees instead of being rejected.
    let Some(python) = find_python() else {
        eprintln!("skipping pool backpressure test because Python is unavailable");
        return;
    };
    let manager = pool_with(python, 2).await;
    let pool = manager.pool();

    let (first, second, third) = tokio::join!(
        dispatch_at(&manager, "request-1", "sleep:1.2", Duration::from_secs(5)),
        dispatch_at(&manager, "request-2", "sleep:1.2", Duration::from_secs(5)),
        dispatch_at(&manager, "request-3", "sleep:1.2", Duration::from_secs(5)),
    );

    // All three completed: the third was backpressured, not rejected. With
    // two slots and three requests, exactly two distinct workers serve, one
    // of them serving twice (the backpressured request reusing a freed slot).
    let distinct: BTreeSet<String> = [first.0.clone(), second.0.clone(), third.0.clone()]
        .into_iter()
        .collect();
    assert_eq!(
        distinct,
        BTreeSet::from(["worker-1".to_owned(), "worker-2".to_owned()]),
        "three requests across two slots must use exactly the two pool workers"
    );
    // Each request ran its full 1.2s sleep; the backpressured third one also
    // queued first, so it took at least queue + sleep.
    assert!(
        first.1 >= Duration::from_millis(1200),
        "first request did not run its full sleep: {:?}",
        first.1
    );
    assert!(
        second.1 >= Duration::from_millis(1200),
        "second request did not run its full sleep: {:?}",
        second.1
    );
    assert!(
        third.1 >= Duration::from_millis(2000),
        "the third request must queue behind a busy slot before its own sleep: {:?}",
        third.1
    );
    // Two of the three sleeps serialized on one slot, so the whole batch
    // covers at least 2 x 1.2s (sleeps never run short); the floor keeps a
    // 50ms margin for the per-arm instant skew, far above the ~1.2s a fully
    // parallel (non-serialized) batch would take.
    let batch = first.1.max(second.1.max(third.1));
    assert!(
        batch >= Duration::from_millis(2350),
        "with two slots, three 1.2s requests must serialize at least two sleeps: {:?}",
        batch
    );

    let health = pool.health();
    assert_eq!(
        health
            .slots
            .iter()
            .map(|slot| slot.state)
            .collect::<Vec<_>>(),
        vec![SlotState::Idle, SlotState::Idle]
    );
    assert_eq!(health.retires, 0);
    assert_eq!(health.replacements, 0);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn pool_size_two_saturates_third_request_when_deadline_expires_queued() {
    // AC3, deterministic "deadline expires while queued" branch: the third
    // request's 500ms deadline expires long before either 1.5s slot holder
    // releases, so it MUST be rejected with WORKER_POOL_SATURATED (HTTP 503
    // in the executor) without ever running.
    let Some(python) = find_python() else {
        eprintln!("skipping pool saturation test because Python is unavailable");
        return;
    };
    let manager = pool_with(python, 2).await;
    let pool = manager.pool();

    let manager_c = manager.clone();
    let (first, second, (third, third_elapsed)) = tokio::join!(
        dispatch_at(&manager, "request-1", "sleep:1.5", Duration::from_secs(10)),
        dispatch_at(&manager, "request-2", "sleep:1.5", Duration::from_secs(10)),
        async move {
            let started = std::time::Instant::now();
            let result = manager_c
                .pool()
                .dispatch(
                    "request-3",
                    vec!["sleep:1.5".to_owned()],
                    tokio::time::Instant::now() + Duration::from_millis(500),
                )
                .await;
            (result, started.elapsed())
        }
    );

    let saturated: ResidentWorkerError = third
        .err()
        .expect("the third request must be rejected while queued");
    assert_eq!(saturated.code(), WORKER_POOL_SATURATED);
    // The rejection is the bounded wait: it arrives at its 500ms deadline,
    // long before the 1.5s slot holders finish.
    assert!(
        third_elapsed < Duration::from_millis(1400),
        "the saturation rejection must come from the bounded queue wait, not a slow rejection: {:?}",
        third_elapsed
    );
    // Both holders complete on distinct workers with their full sleeps.
    assert_eq!(first.0, "worker-1");
    assert_eq!(second.0, "worker-2");
    assert!(
        first.1 >= Duration::from_millis(1500),
        "first holder did not run its full sleep: {:?}",
        first.1
    );
    assert!(
        second.1 >= Duration::from_millis(1500),
        "second holder did not run its full sleep: {:?}",
        second.1
    );

    // The rejection retires and replaces nothing.
    let health = pool.health();
    assert_eq!(
        health
            .slots
            .iter()
            .map(|slot| slot.state)
            .collect::<Vec<_>>(),
        vec![SlotState::Idle, SlotState::Idle]
    );
    assert_eq!(health.retires, 0);
    assert_eq!(health.replacements, 0);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn pool_replaces_retired_slot_and_reports_per_slot_health() {
    // AC4 + AC5: a crash (EOF on the result) retires exactly the crashed
    // slot; the next dispatch replenishes it lazily in place; health reports
    // per-slot state, reason, and counters throughout the sequence.
    let Some(python) = find_python() else {
        eprintln!("skipping pool replenishment test because Python is unavailable");
        return;
    };
    let manager = pool_with(python, 2).await;
    let pool = manager.pool();

    // Both slots are live from boot. Crash the first-available slot (slot 0 /
    // worker-1 — selection is deterministic, slot index order) with the in-band
    // EOF abort: the result frame never arrives.
    let crashed = manager
        .pool()
        .dispatch(
            "crash-1",
            vec!["crash:eof".to_owned()],
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await
        .err()
        .expect("the crashed worker must fail the request");
    assert_eq!(crashed.code(), "WORKER_PROTOCOL_FAILURE");

    // AC5 (retired state): slot 0 is Retired with the protocol-failure
    // reason, slot 1 is still the warm worker-2, retires == 1, and no
    // replacement has happened yet.
    let health = pool.health();
    assert_eq!(health.capacity, 2);
    assert_eq!(
        health.slots,
        vec![
            SlotHealth {
                worker_id: "worker-1".to_owned(),
                state: SlotState::Retired,
                retired_reason: Some("WORKER_PROTOCOL_FAILURE"),
            },
            SlotHealth {
                worker_id: "worker-2".to_owned(),
                state: SlotState::Idle,
                retired_reason: None,
            },
        ]
    );
    assert_eq!(health.retires, 1);
    assert_eq!(health.replacements, 0);

    // AC4: the next dispatch replenishes the retired slot in place (lazy
    // replacement before the execution deadline is re-measured) and the
    // replacement reuses the slot's stable worker id.
    let (served, _) = dispatch_at(
        &manager,
        "after-crash",
        "post-crash",
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(served, "worker-1");

    // AC5 (replenished state): the reason is cleared, the slot is Idle,
    // replacements == 1 while retires stays 1.
    let health = pool.health();
    assert_eq!(
        health.slots,
        vec![
            SlotHealth {
                worker_id: "worker-1".to_owned(),
                state: SlotState::Idle,
                retired_reason: None,
            },
            SlotHealth {
                worker_id: "worker-2".to_owned(),
                state: SlotState::Idle,
                retired_reason: None,
            },
        ]
    );
    assert_eq!(health.retires, 1);
    assert_eq!(health.replacements, 1);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn pool_replacement_preserves_absolute_execution_deadline() {
    let Some(python) = find_python() else {
        eprintln!("skipping delayed replacement test because Python is unavailable");
        return;
    };
    let mut config = base_config(python);
    config.worker_id = "slow-start".into();
    let manager = ResidentWorkerManager::start(config).await.unwrap();
    let pool = manager.pool();

    let crashed = pool
        .dispatch(
            "crash-before-delayed-replacement",
            vec!["crash:eof".to_owned()],
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await
        .err()
        .expect("the crashed worker must fail the request");
    assert_eq!(crashed.code(), "WORKER_PROTOCOL_FAILURE");
    assert_eq!(pool.health().slots[0].state, SlotState::Retired);

    // A 2s execution fits the original 3s budget, but not the <=1s left
    // after the fixture's 2s handshake. Cleanup may extend response latency.
    let expired = pool
        .dispatch(
            "deadline-includes-replacement",
            vec!["sleep:2.0".to_owned()],
            tokio::time::Instant::now() + Duration::from_secs(3),
        )
        .await
        .err()
        .expect("replacement must not renew the original execution budget");
    assert!(
        matches!(expired.code(), "WORKER_TIMEOUT" | WORKER_POOL_SATURATED),
        "unexpected delayed replacement error: {expired}"
    );
    assert_eq!(pool.health().replacements, 1);

    // If a heavily loaded host used the whole budget in the handshake, the
    // replacement is healthy; retire it so the generous case also replaces.
    if pool.health().slots[0].state == SlotState::Idle {
        let crashed = pool
            .dispatch(
                "crash-before-generous-replacement",
                vec!["crash:eof".to_owned()],
                tokio::time::Instant::now() + Duration::from_secs(10),
            )
            .await
            .err()
            .expect("the crashed worker must fail the request");
        assert_eq!(crashed.code(), "WORKER_PROTOCOL_FAILURE");
    }
    assert_eq!(pool.health().slots[0].state, SlotState::Retired);

    // 10s allows the same 2s handshake plus 2s execution with 6s headroom.
    let response = pool
        .dispatch(
            "generous-delayed-replacement",
            vec!["sleep:2.0".to_owned()],
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(response.exit_code, 0);
    assert_eq!(served_by(&response.stdout, "sleep:2.0"), "slow-start");
    let health = pool.health();
    assert_eq!(health.replacements, 2);
    assert_eq!(health.retires, 2);
    assert_eq!(health.slots[0].state, SlotState::Idle);
    assert_eq!(health.slots[0].retired_reason, None);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn pool_replacement_exhausting_deadline_saturates_without_retirement() {
    let Some(python) = find_python() else {
        eprintln!("skipping exhausted replacement test because Python is unavailable");
        return;
    };
    let mut config = base_config(python);
    config.worker_id = "slow-start".into();
    let manager = ResidentWorkerManager::start(config).await.unwrap();
    let pool = manager.pool();

    let crashed = pool
        .dispatch(
            "crash-before-exhausted-replacement",
            vec!["crash:eof".to_owned()],
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await
        .err()
        .expect("the crashed worker must fail the request");
    assert_eq!(crashed.code(), "WORKER_PROTOCOL_FAILURE");

    // The 2s handshake exhausts the 500ms budget before any run is sent.
    // Sending this crash request would retire the otherwise healthy worker.
    let expired = pool
        .dispatch(
            "no-execution-after-expiry",
            vec!["crash:eof".to_owned()],
            tokio::time::Instant::now() + Duration::from_millis(500),
        )
        .await
        .err()
        .expect("a handshake that exhausts the deadline must saturate");
    assert_eq!(expired.code(), WORKER_POOL_SATURATED);
    let health = pool.health();
    assert_eq!(health.replacements, 1);
    assert_eq!(health.retires, 1);
    assert_eq!(health.slots[0].state, SlotState::Idle);
    assert_eq!(health.slots[0].retired_reason, None);

    let response = pool
        .dispatch(
            "reuse-after-expiry",
            vec!["still-healthy".to_owned()],
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(served_by(&response.stdout, "still-healthy"), "slow-start");
    assert_eq!(pool.health(), health);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn pool_unbounded_replacement_keeps_relative_execution_timeout() {
    let Some(python) = find_python() else {
        eprintln!("skipping relative replacement test because Python is unavailable");
        return;
    };
    let mut config = base_config(python);
    config.worker_id = "slow-start".into();
    let manager = ResidentWorkerManager::start(config).await.unwrap();
    let pool = manager.pool();

    let crashed = pool
        .dispatch_unbounded(
            "crash-before-relative-replacement",
            vec!["crash:eof".to_owned()],
            Some(Duration::from_secs(10)),
        )
        .await
        .err()
        .expect("the crashed worker must fail the request");
    assert_eq!(crashed.code(), "WORKER_PROTOCOL_FAILURE");

    // Unlike bounded dispatch, the compatibility timeout covers only the
    // 2s execution, not the additional 2s replacement handshake.
    let response = pool
        .dispatch_unbounded(
            "relative-delayed-replacement",
            vec!["sleep:2.0".to_owned()],
            Some(Duration::from_secs(3)),
        )
        .await
        .unwrap();
    assert_eq!(response.exit_code, 0);
    assert_eq!(served_by(&response.stdout, "sleep:2.0"), "slow-start");
    let health = pool.health();
    assert_eq!(health.replacements, 1);
    assert_eq!(health.retires, 1);
    assert_eq!(health.slots[0].state, SlotState::Idle);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn default_pool_size_one_preserves_single_worker_identity() {
    // AC6 (dedicated minimal assertion): the default capacity is 1, the base
    // worker id is preserved verbatim (the single-worker compatibility
    // surface), and the one slot serves under that id. The broader
    // single-worker regression baseline (status semantics, error codes, lazy
    // replacement, existing suites) stays covered by the unchanged tests.
    let Some(python) = find_python() else {
        eprintln!("skipping pool default capacity test because Python is unavailable");
        return;
    };
    let manager = pool_with(python, 1).await;
    let pool = manager.pool();

    assert_eq!(pool.capacity(), 1);
    assert_eq!(manager.worker_id(), "worker-1");
    let (served, _) = dispatch_at(&manager, "single-1", "solo", Duration::from_secs(10)).await;
    assert_eq!(served, "worker-1");

    let health = pool.health();
    assert_eq!(health.capacity, 1);
    assert_eq!(
        health.slots,
        vec![SlotHealth {
            worker_id: "worker-1".to_owned(),
            state: SlotState::Idle,
            retired_reason: None,
        }]
    );
    assert_eq!(health.retires, 0);
    assert_eq!(health.replacements, 0);
    manager.shutdown().await.unwrap();
}

/// AC3 (design.md section 8): cancelling the ACTIVE slot-0 dispatch through
/// the caller's token must wake a request queued in `acquire_lease` promptly
/// (well before the waiter's own deadline) instead of stranding it.
#[tokio::test]
async fn cancelling_active_dispatch_wakes_queued_waiter_promptly() {
    let Some(python) = find_python() else {
        eprintln!("skipping pool cancellation test because Python is unavailable");
        return;
    };
    let manager = pool_with(python, 1).await;
    let cancel = CancellationToken::new();

    let manager_active = manager.clone();
    let active_cancel = cancel.clone();
    let active = tokio::spawn(async move {
        manager_active
            .pool()
            .dispatch_with_cancellation(
                "active",
                vec!["sleep:30".to_owned()],
                tokio::time::Instant::now() + Duration::from_secs(40),
                active_cancel,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        while manager.pool().health().slots[0].state != SlotState::Busy {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the active dispatch must lease the slot");

    // The waiter queues behind the single busy slot with its own 10s budget.
    let manager_waiter = manager.clone();
    let waiter_started = std::time::Instant::now();
    let waiter = tokio::spawn(async move {
        manager_waiter
            .pool()
            .dispatch_with_cancellation(
                "waiter",
                vec!["waiter".to_owned()],
                tokio::time::Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    cancel.cancel();
    let active_result = tokio::time::timeout(Duration::from_secs(20), active)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(active_result.exit_code, -1);

    let waiter_result = tokio::time::timeout(Duration::from_secs(15), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(served_by(&waiter_result.stdout, "waiter"), "worker-1");
    assert!(
        waiter_started.elapsed() < Duration::from_secs(10),
        "the waiter must wake before its deadline, not hang: {:?}",
        waiter_started.elapsed()
    );
    manager.shutdown().await.unwrap();
}

/// AC3: cancelling the ACTIVE dispatch must also wake a `shutdown()` drain
/// waiting on the slot's busy flag, so shutdown returns promptly after the
/// worker tree is reaped (design.md section 4.3).
#[tokio::test]
async fn cancelling_active_dispatch_wakes_shutdown_drain_promptly() {
    let Some(python) = find_python() else {
        eprintln!("skipping pool shutdown-race test because Python is unavailable");
        return;
    };
    let manager = pool_with(python, 1).await;
    let cancel = CancellationToken::new();

    let manager_active = manager.clone();
    let active_cancel = cancel.clone();
    let active = tokio::spawn(async move {
        manager_active
            .pool()
            .dispatch_with_cancellation(
                "active",
                vec!["sleep:30".to_owned()],
                tokio::time::Instant::now() + Duration::from_secs(40),
                active_cancel,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        while manager.pool().health().slots[0].state != SlotState::Busy {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the active dispatch must lease the slot");

    let manager_shutdown = manager.clone();
    let shutdown = tokio::spawn(async move { manager_shutdown.pool().shutdown().await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cancelled_at = std::time::Instant::now();
    cancel.cancel();

    let shutdown_result = tokio::time::timeout(Duration::from_secs(20), shutdown)
        .await
        .unwrap()
        .unwrap();
    shutdown_result.unwrap();
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(10),
        "shutdown must wake on the cancelled lease release: {:?}",
        cancelled_at.elapsed()
    );
    let active_result = tokio::time::timeout(Duration::from_secs(20), active)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(active_result.exit_code, -1);
    assert!(manager.pool().is_shutting_down());
    manager.shutdown().await.unwrap();
}

/// AC3 (design.md section 8): dropping the ACTIVE dispatch future — the
/// second cancellation trigger besides `CancellationToken` — must wake a
/// queued waiter promptly after its tracked owner retires and reaps the
/// worker, retaining the lease throughout containment cleanup.
#[tokio::test]
async fn aborting_active_dispatch_wakes_queued_waiter_promptly() {
    let Some(python) = find_python() else {
        eprintln!("skipping pool future-drop test because Python is unavailable");
        return;
    };
    let manager = pool_with(python, 1).await;
    let pid_dir = tempfile::tempdir().unwrap();
    let pid_path = pid_dir.path().join("worker.pid");

    let manager_active = manager.clone();
    let active_pid_path = pid_path.clone();
    let active = tokio::spawn(async move {
        manager_active
            .pool()
            .dispatch_with_cancellation(
                "active",
                vec![
                    "sleep:30".to_owned(),
                    format!("report-pid:{}", active_pid_path.display()),
                ],
                tokio::time::Instant::now() + Duration::from_secs(40),
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        while manager.pool().health().slots[0].state != SlotState::Busy {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the active dispatch must lease the slot");
    // The worker reports its pid once the run frame is being executed, so the
    // abort below deterministically lands on the leased-and-running path
    // instead of the lazy-start race.
    let pid = wait_for_pid_file(&pid_path).await;

    let manager_waiter = manager.clone();
    let waiter_started = std::time::Instant::now();
    let waiter = tokio::spawn(async move {
        manager_waiter
            .pool()
            .dispatch_with_cancellation(
                "waiter",
                vec!["waiter".to_owned()],
                tokio::time::Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Aborting the caller requests cancellation of the tracked owner, which
    // must finish retirement and reap before releasing the queued waiter.
    active.abort();

    let waiter_result = tokio::time::timeout(Duration::from_secs(15), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(served_by(&waiter_result.stdout, "waiter"), "worker-1");
    assert!(
        waiter_started.elapsed() < Duration::from_secs(10),
        "the waiter must wake before its deadline, not hang: {:?}",
        waiter_started.elapsed()
    );
    // The tracked owner retired the slot before releasing it for the waiter.
    assert_eq!(manager.pool().health().retires, 1);
    // Explicit containment cleanup reaped the worker before releasing it.
    wait_for_process_exit(pid).await;
    manager.shutdown().await.unwrap();
}

/// AC4 (design.md section 8): deterministic interleaving of concurrent
/// `dispatch` + `shutdown` + cancellation across repeated iterations. No
/// iteration may hang, and no live worker may survive `shutdown()` Ok.
#[tokio::test]
async fn concurrent_dispatch_shutdown_and_cancel_leave_no_live_worker() {
    let Some(python) = find_python() else {
        eprintln!("skipping pool interleaving test because Python is unavailable");
        return;
    };
    for _iteration in 0..8 {
        let manager = Arc::new(ResidentWorkerManager::for_pool_size(
            base_config(python.clone()),
            2,
        ));
        manager.ensure_started().await.unwrap();
        let cancel = CancellationToken::new();

        let mut tasks = Vec::new();
        for index in 0..4 {
            let manager_c = manager.clone();
            let cancel_c = cancel.clone();
            tasks.push(tokio::spawn(async move {
                manager_c
                    .pool()
                    .dispatch_with_cancellation(
                        &format!("stress-{index}"),
                        vec!["sleep:5".to_owned()],
                        tokio::time::Instant::now() + Duration::from_secs(15),
                        cancel_c,
                    )
                    .await
            }));
        }
        // Two slots lease the sleeps; the other two queue.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let manager_shutdown = manager.clone();
        let shutdown = tokio::spawn(async move { manager_shutdown.pool().shutdown().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();

        for task in tasks {
            let result = tokio::time::timeout(Duration::from_secs(30), task)
                .await
                .unwrap()
                .unwrap();
            match result {
                Ok(response) => {
                    assert_eq!(
                        response.exit_code, -1,
                        "cancelled in-flight work must report interruption"
                    );
                }
                Err(error) => assert!(
                    matches!(
                        error.code(),
                        "WORKER_MANAGER_SHUTTING_DOWN" | "WORKER_CANCELLED"
                    ),
                    "unexpected stress error: {error}"
                ),
            }
        }
        let shutdown_result = tokio::time::timeout(Duration::from_secs(30), shutdown)
            .await
            .unwrap()
            .unwrap();
        shutdown_result.unwrap();

        let health = manager.pool().health();
        for slot in &health.slots {
            assert!(
                matches!(slot.state, SlotState::Retired | SlotState::Absent),
                "no live worker may survive shutdown: {slot:?}"
            );
        }
    }
}

/// AC4: partial boot failure at slot 2 must shut down the already-started
/// slot 1's worker and leave zero live workers behind (design.md section 4.3).
#[tokio::test]
async fn partial_start_failure_shuts_down_already_started_slots() {
    let Some(python) = find_python() else {
        eprintln!("skipping partial boot test because Python is unavailable");
        return;
    };
    let mut config = base_config(python);
    config.worker_path = fixture_path().join("resident_worker_partial_boot.py");
    // The fixture reports slot 1's pid to a generation-keyed file so the test
    // can assert the cleanup actually terminated the started worker's process
    // (design.md section 8, AC4) instead of only observing slot health.
    config.generation_id = format!("partial-boot-{}", std::process::id());
    let pool = ResidentWorkerPool::for_config(&config, 2);
    let pid_path =
        std::env::temp_dir().join(format!("ytdlp-partial-boot-{}.pid", config.generation_id));
    let _ = std::fs::remove_file(&pid_path);

    let error = pool
        .start()
        .await
        .expect_err("slot 2's pre-hello exit must fail the start");
    assert_eq!(error.code(), "WORKER_SPAWN_FAILURE");

    // Slot 0's started worker process was terminated during cleanup; slot 1
    // never started. Neither slot holds a live worker or a retirement record.
    let pid = wait_for_pid_file(&pid_path).await;
    wait_for_process_exit(pid).await;
    let health = pool.health();
    assert_eq!(health.slots[0].state, SlotState::Absent);
    assert_eq!(health.slots[1].state, SlotState::Absent);
    assert_eq!(health.retires, 0);
    pool.shutdown().await.unwrap();
}

/// AC3 (design.md section 4.4): concurrent `start()`. Three slots whose
/// handshakes each pay the fixture's 2s slow-start delay must overlap, so
/// `start()` completes in well under the >= 6s a serial start would take
/// (4.5s bound), and all three slots end `Idle`. The failure phase then
/// proves the concurrent partial-start cleanup: with every spawn failing,
/// `start()` returns `WORKER_SPAWN_FAILURE` and leaves every attempted slot
/// `Absent` (no live worker, no retirement record).
#[tokio::test]
async fn pool_starts_slots_concurrently_and_cleans_up_on_concurrent_failure() {
    let Some(python) = find_python() else {
        eprintln!("skipping pool concurrent-start test because Python is unavailable");
        return;
    };
    // Success phase: all three 2s handshakes run concurrently.
    let mut config = base_config(python.clone());
    config.generation_id = "slow-start-pool".into();
    let pool = ResidentWorkerPool::for_config(&config, 3);
    let started = std::time::Instant::now();
    pool.start().await.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(4500),
        "three 2s slow-start handshakes must overlap (serial start would take >= 6s): {:?}",
        elapsed
    );
    let health = pool.health();
    assert_eq!(
        health.slots,
        vec![
            SlotHealth {
                worker_id: "worker-1".to_owned(),
                state: SlotState::Idle,
                retired_reason: None,
            },
            SlotHealth {
                worker_id: "worker-2".to_owned(),
                state: SlotState::Idle,
                retired_reason: None,
            },
            SlotHealth {
                worker_id: "worker-3".to_owned(),
                state: SlotState::Idle,
                retired_reason: None,
            },
        ]
    );
    assert_eq!(health.retires, 0);
    assert_eq!(health.replacements, 0);
    pool.shutdown().await.unwrap();

    // Failure phase: every concurrent spawn fails (invalid python path), so
    // cleanup must shut down all started workers concurrently and leave every
    // attempted slot `Absent`.
    let mut failing = base_config(python);
    failing.generation_id = "slow-start-pool".into();
    failing.python_path = PathBuf::from("definitely-not-a-python-executable");
    let pool = ResidentWorkerPool::for_config(&failing, 3);
    let error = pool
        .start()
        .await
        .expect_err("all slots failing must fail the start");
    assert_eq!(error.code(), "WORKER_SPAWN_FAILURE");
    let health = pool.health();
    assert_eq!(
        health
            .slots
            .iter()
            .map(|slot| slot.state)
            .collect::<Vec<_>>(),
        vec![SlotState::Absent, SlotState::Absent, SlotState::Absent]
    );
    assert_eq!(health.retires, 0);
    pool.shutdown().await.unwrap();
}

fn lifecycle_pool(
    python: PathBuf,
    root: &Path,
    settings: serde_json::Value,
    capacity: usize,
) -> Arc<ResidentWorkerPool> {
    std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
    let mut config = base_config(python);
    config.worker_path = fixture_path().join("resident_worker_start_lifecycle.py");
    config.generation_id = root.to_str().unwrap().to_owned();
    Arc::new(ResidentWorkerPool::for_config(&config, capacity))
}

async fn wait_for_file(path: &Path) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("fixture did not create {}", path.display()));
}

async fn assert_startup_tree_stopped(root: &Path, worker_id: &str) {
    let parent = wait_for_pid_file(&root.join(format!("{worker_id}.pid"))).await;
    let child = wait_for_pid_file(&root.join(format!("{worker_id}.child.pid"))).await;
    // Check at the shutdown boundary, rather than eventually accepting a
    // process that outlived the cleanup result.
    assert!(!process_exists(parent), "parent {parent} survived shutdown");
    assert!(
        !process_exists(child),
        "descendant {child} survived shutdown"
    );
    let heartbeat = root.join(format!("{worker_id}.heartbeat"));
    let stopped = std::fs::read(&heartbeat).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(std::fs::read(heartbeat).unwrap(), stopped);
}

#[tokio::test]
async fn dropping_start_waits_for_handshaking_process_trees_during_shutdown() {
    let Some(python) = find_python() else { return };
    let root = tempfile::tempdir().unwrap();
    let pool = lifecycle_pool(
        python,
        root.path(),
        serde_json::json!({
            "delays": {"worker-1": 30, "worker-2": 30}
        }),
        2,
    );
    let starting_pool = pool.clone();
    let start = tokio::spawn(async move { starting_pool.start().await });
    for id in ["worker-1", "worker-2"] {
        wait_for_file(&root.path().join(format!("{id}.heartbeat"))).await;
    }
    start.abort();
    assert!(start.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(15), pool.shutdown())
        .await
        .unwrap()
        .unwrap();
    for id in ["worker-1", "worker-2"] {
        assert_startup_tree_stopped(root.path(), id).await;
    }
    assert!(pool
        .health()
        .slots
        .iter()
        .all(|slot| slot.state == SlotState::Absent));
}

#[tokio::test]
async fn shutdown_cancels_partial_start_without_late_worker_publication() {
    let Some(python) = find_python() else { return };
    let root = tempfile::tempdir().unwrap();
    let pool = lifecycle_pool(
        python,
        root.path(),
        serde_json::json!({
            "delays": {"worker-2": 30}
        }),
        2,
    );
    let starting_pool = pool.clone();
    let start = tokio::spawn(async move { starting_pool.start().await });
    wait_for_file(&root.path().join("worker-1.ready")).await;
    wait_for_file(&root.path().join("worker-1.heartbeat")).await;
    wait_for_file(&root.path().join("worker-2.heartbeat")).await;
    tokio::time::timeout(Duration::from_secs(15), pool.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(start.await.unwrap().is_err());
    for id in ["worker-1", "worker-2"] {
        assert_startup_tree_stopped(root.path(), id).await;
    }
    assert_eq!(
        pool.start().await.unwrap_err().code(),
        "WORKER_MANAGER_SHUTTING_DOWN"
    );
    assert!(pool
        .health()
        .slots
        .iter()
        .all(|slot| slot.state == SlotState::Absent));
}

#[tokio::test]
async fn cancelled_lazy_start_is_reaped_before_releasing_the_slot() {
    let Some(python) = find_python() else { return };
    for drop_caller in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let pool = lifecycle_pool(
            python.clone(),
            root.path(),
            serde_json::json!({
                "delays": {"worker-1": 30}
            }),
            1,
        );
        let dispatch_pool = pool.clone();
        let cancel = CancellationToken::new();
        let dispatch_cancel = cancel.clone();
        let dispatch = tokio::spawn(async move {
            dispatch_pool
                .dispatch_with_cancellation(
                    "lazy",
                    vec![],
                    tokio::time::Instant::now() + Duration::from_secs(60),
                    dispatch_cancel,
                )
                .await
        });
        wait_for_file(&root.path().join("worker-1.heartbeat")).await;
        if drop_caller {
            dispatch.abort();
            assert!(dispatch.await.err().unwrap().is_cancelled());
        } else {
            cancel.cancel();
            assert_eq!(
                dispatch.await.unwrap().err().unwrap().code(),
                "WORKER_CANCELLED"
            );
            assert_startup_tree_stopped(root.path(), "worker-1").await;
        }
        tokio::time::timeout(Duration::from_secs(15), pool.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert_startup_tree_stopped(root.path(), "worker-1").await;
    }
}

#[tokio::test]
async fn shutdown_failure_remains_visible_to_subsequent_shutdown_callers() {
    let Some(python) = find_python() else { return };
    let root = tempfile::tempdir().unwrap();
    let pool = lifecycle_pool(
        python,
        root.path(),
        serde_json::json!({
            "invalid_shutdown": true
        }),
        1,
    );
    pool.start().await.unwrap();
    let first = pool.shutdown().await.unwrap_err();
    let repeated = pool.shutdown().await.unwrap_err();
    assert_eq!(first.code(), repeated.code());
    assert_eq!(first.message(), repeated.message());
}

#[tokio::test]
async fn partial_start_cleanup_failure_survives_caller_cancellation() {
    let Some(python) = find_python() else { return };
    let root = tempfile::tempdir().unwrap();
    let pool = lifecycle_pool(
        python,
        root.path(),
        serde_json::json!({
            "delays": {"worker-2": 30}, "invalid_shutdown": true
        }),
        2,
    );
    let starting_pool = pool.clone();
    let start = tokio::spawn(async move { starting_pool.start().await });
    wait_for_file(&root.path().join("worker-1.ready")).await;
    wait_for_file(&root.path().join("worker-1.heartbeat")).await;
    wait_for_file(&root.path().join("worker-2.heartbeat")).await;
    start.abort();
    assert!(start.await.unwrap_err().is_cancelled());
    let error = pool.shutdown().await.unwrap_err();
    assert_eq!(error.code(), "WORKER_SHUTDOWN_FAILURE");
    assert_eq!(
        pool.shutdown().await.unwrap_err().message(),
        error.message()
    );
    for id in ["worker-1", "worker-2"] {
        assert_startup_tree_stopped(root.path(), id).await;
    }
}

#[tokio::test]
async fn dropping_shutdown_caller_keeps_cleanup_owned_by_the_pool() {
    let Some(python) = find_python() else { return };
    let root = tempfile::tempdir().unwrap();
    let pool = lifecycle_pool(
        python,
        root.path(),
        serde_json::json!({
            "delays": {"worker-1": 30}
        }),
        1,
    );
    let starting_pool = pool.clone();
    let start = tokio::spawn(async move { starting_pool.start().await });
    wait_for_file(&root.path().join("worker-1.heartbeat")).await;
    let stopping_pool = pool.clone();
    let stop = tokio::spawn(async move { stopping_pool.shutdown().await });
    while !pool.is_shutting_down() {
        tokio::task::yield_now().await;
    }
    stop.abort();
    let _ = stop.await;
    pool.shutdown().await.unwrap();
    assert!(start.await.unwrap().is_err());
    assert_startup_tree_stopped(root.path(), "worker-1").await;
}

#[cfg(windows)]
#[tokio::test]
async fn pending_job_reaper_never_turns_a_cached_parent_exit_into_cleanup_success() {
    let Some(python) = find_python() else { return };
    let root = tempfile::tempdir().unwrap();
    let pool = lifecycle_pool(
        python,
        root.path(),
        serde_json::json!({
            "leave_child_on_shutdown": true
        }),
        1,
    );
    pool.start().await.unwrap();
    wait_for_file(&root.path().join("worker-1.heartbeat")).await;
    let descendant = wait_for_pid_file(&root.path().join("worker-1.child.pid")).await;
    let error = pool.shutdown().await.unwrap_err();
    assert_eq!(error.code(), "WORKER_TERMINATION_FAILURE");
    assert!(error.message().contains("job reaper is still pending"));
    assert_eq!(
        pool.shutdown().await.unwrap_err().message(),
        error.message()
    );
    assert!(pool.is_shutting_down());
    // A kill was still requested. Its eventual effect is useful evidence,
    // but cannot retroactively prove the timed-out reaper completed safely.
    wait_for_process_exit(descendant).await;
    assert_startup_tree_stopped(root.path(), "worker-1").await;
}
