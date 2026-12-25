#![allow(clippy::unwrap_used, clippy::expect_used)]

//! R4 Part C property tests (design.md §4.4 Part C, `[ASSUMPTION A3]`): the
//! resident worker pool must hold its slot state machine invariants across
//! arbitrary operation sequences built from dispatch, crash/EOF, request
//! timeout, cancellation, and shutdown steps, using only the public pool API
//! and the scripted `resident_worker_runtime.py` fixture.
//!
//! After every step the reference model is re-checked: capacity and slot count
//! are stable, `Retired` pairs with a retirement reason, the retire/replacement
//! counters are monotonic, crash/timeout/cancel retire exactly one worker,
//! shutdown rejects every later dispatch with `WORKER_MANAGER_SHUTTING_DOWN`,
//! and a shut-down pool has no `Idle`/`Busy` slots left.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;
use tokio_util::sync::CancellationToken;
use ytdlp_http_wrapper::{
    models::RunResponse,
    resident_worker::{ResidentWorkerConfig, ResidentWorkerError},
    resident_worker_pool::{PoolHealth, ResidentWorkerPool, SlotState},
};

fn prop_config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

/// Generous deadline for dispatches whose slot may need a lazy replacement
/// boot (a fresh Python process) before the request can run.
const GENEROUS: Duration = Duration::from_secs(10);

/// The deliberate short request deadline: a warm worker must surface
/// `WORKER_TIMEOUT` against `sleep:5` long before the 5s sleep completes.
const TIMEOUT_DEADLINE: Duration = Duration::from_millis(150);

/// One generated pool operation (design.md §4.4 Part C).
#[derive(Clone, Copy, Debug)]
enum PoolOp {
    DispatchOk,
    DispatchCrashEof,
    DispatchTimeout,
    DispatchCancel,
    DispatchBusinessError,
    Shutdown,
}

fn any_op() -> impl Strategy<Value = PoolOp> {
    prop_oneof![
        3 => Just(PoolOp::DispatchOk),
        2 => Just(PoolOp::DispatchCrashEof),
        2 => Just(PoolOp::DispatchTimeout),
        2 => Just(PoolOp::DispatchCancel),
        2 => Just(PoolOp::DispatchBusinessError),
        1 => Just(PoolOp::Shutdown),
    ]
}

fn find_python() -> Option<PathBuf> {
    ["python", "python3"].into_iter().find_map(|candidate| {
        Command::new(candidate)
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

fn base_config(python: PathBuf, worker_id: &str) -> ResidentWorkerConfig {
    ResidentWorkerConfig {
        python_path: python,
        worker_path: fixture_path().join("resident_worker_runtime.py"),
        python_path_entries: vec![fixture_path()],
        generation_id: "generation-property".into(),
        worker_id: worker_id.into(),
        expected_yt_dlp_version: "fixture-version".into(),
        temp_dir: None,
    }
}

async fn started_pool(
    python: PathBuf,
    worker_id: &str,
    capacity: usize,
) -> Arc<ResidentWorkerPool> {
    let pool = ResidentWorkerPool::for_config(&base_config(python, worker_id), capacity);
    pool.start().await.unwrap();
    Arc::new(pool)
}

fn deadline_in(duration: Duration) -> tokio::time::Instant {
    tokio::time::Instant::now() + duration
}

fn describe(result: &Result<RunResponse, ResidentWorkerError>) -> String {
    match result {
        Ok(response) => format!("Ok(exit_code={})", response.exit_code),
        Err(error) => format!("Err(code={} message={})", error.code(), error.message()),
    }
}

/// Reference-model invariants asserted after EVERY step (design.md §4.4 Part
/// C): stable capacity and slot count, `Retired` iff a reason is retained,
/// monotonic counters, and — once shutdown happened — zero live slots.
/// Returns the fresh snapshot so the caller can assert relative deltas.
fn check_health(
    pool: &ResidentWorkerPool,
    pool_size: usize,
    prev: &PoolHealth,
    zero_live: bool,
) -> Result<PoolHealth, proptest::test_runner::TestCaseError> {
    let health = pool.health();
    prop_assert_eq!(health.capacity, pool_size);
    prop_assert_eq!(health.slots.len(), pool_size);
    for slot in &health.slots {
        let retired = slot.state == SlotState::Retired;
        prop_assert!(
            retired == slot.retired_reason.is_some(),
            "slot {} must pair Retired with a retirement reason: state={:?} reason={:?}",
            slot.worker_id,
            slot.state,
            slot.retired_reason
        );
    }
    prop_assert!(
        health.retires >= prev.retires,
        "retires must be monotonic: {} < {}",
        health.retires,
        prev.retires
    );
    prop_assert!(
        health.replacements >= prev.replacements,
        "replacements must be monotonic: {} < {}",
        health.replacements,
        prev.replacements
    );
    if zero_live {
        for slot in &health.slots {
            let live = slot.state == SlotState::Idle || slot.state == SlotState::Busy;
            prop_assert!(
                !live,
                "slot {} must not be live after shutdown: state={:?}",
                slot.worker_id,
                slot.state
            );
        }
    }
    Ok(health)
}

/// Every dispatch after shutdown must be rejected with the shutting-down code
/// and must not retire anything (the rejection fires before any lease).
fn assert_shutting_down(
    result: &Result<RunResponse, ResidentWorkerError>,
    retires_before: u64,
    pool: &ResidentWorkerPool,
) -> Result<(), proptest::test_runner::TestCaseError> {
    prop_assert!(
        result.is_err(),
        "dispatch after shutdown must be rejected: {}",
        describe(result)
    );
    let error = result.as_ref().err().unwrap();
    prop_assert_eq!(error.code(), "WORKER_MANAGER_SHUTTING_DOWN");
    prop_assert!(
        pool.health().retires == retires_before,
        "shutting-down rejection must not retire (before={}, after={})",
        retires_before,
        pool.health().retires
    );
    Ok(())
}

/// Waits until the dispatched `sleep:5` request is executing in a worker
/// rather than still booting a lazy replacement: the leased slot is `Busy`
/// and either the slot was warm before the dispatch or the replacement
/// counter has advanced. Dispatches are sequential, so the lease always
/// lands on slot 0.
async fn wait_until_executing(pool: &ResidentWorkerPool) -> bool {
    let replacements_before = pool.health().replacements;
    let warm = pool.health().slots[0].state == SlotState::Idle;
    for _ in 0..2000 {
        let health = pool.health();
        let busy = health
            .slots
            .iter()
            .any(|slot| slot.state == SlotState::Busy);
        let replaced = health.replacements > replacements_before;
        if busy && (warm || replaced) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    false
}

proptest! {
    #![proptest_config(prop_config(12))]

    #[test]
    fn pool_state_machine_invariants_across_operation_sequences(
        pool_size in 1usize..=2,
        ops in prop::collection::vec(any_op(), 1..=6),
    ) {
        let Some(python) = find_python() else {
            eprintln!("skipping property_worker_pool because Python is unavailable");
            return Ok(());
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let pool = started_pool(python, "property-worker", pool_size).await;
            let mut prev = check_health(&pool, pool_size, &PoolHealth::default(), false)?;
            let mut shut_down = false;
            for (index, op) in ops.into_iter().enumerate() {
                let request_id = format!("property-{index}");
                match op {
                    PoolOp::DispatchOk => {
                        let result = pool
                            .dispatch(&request_id, vec!["probe".to_owned()], deadline_in(GENEROUS))
                            .await;
                        if shut_down {
                            assert_shutting_down(&result, prev.retires, &pool)?;
                        } else {
                            prop_assert!(
                                result.is_ok(),
                                "DispatchOk must succeed: {}",
                                describe(&result)
                            );
                        }
                    }
                    PoolOp::DispatchCrashEof => {
                        let result = pool
                            .dispatch(
                                &request_id,
                                vec!["crash:eof".to_owned()],
                                deadline_in(GENEROUS),
                            )
                            .await;
                        if shut_down {
                            assert_shutting_down(&result, prev.retires, &pool)?;
                        } else {
                            prop_assert!(
                                result.is_err(),
                                "crash:eof must fail the request: {}",
                                describe(&result)
                            );
                            prop_assert_eq!(pool.health().retires, prev.retires + 1);
                        }
                    }
                    PoolOp::DispatchTimeout => {
                        if shut_down {
                            let result = pool
                                .dispatch(
                                    &request_id,
                                    vec!["sleep:5".to_owned()],
                                    deadline_in(TIMEOUT_DEADLINE),
                                )
                                .await;
                            assert_shutting_down(&result, prev.retires, &pool)?;
                        } else {
                            // Timeout retirement requires the leased slot to be
                            // warm: a cold slot spends the whole 150ms budget on
                            // a lazy replacement boot, which never surfaces
                            // WORKER_TIMEOUT. When slot 0 is not Idle, first
                            // run a generous probe to establish the Idle
                            // precondition, exactly like production dispatch
                            // warms the slot before a real request.
                            if pool.health().slots[0].state != SlotState::Idle {
                                let probe = pool
                                    .dispatch(
                                        &format!("{request_id}-probe"),
                                        vec!["probe".to_owned()],
                                        deadline_in(GENEROUS),
                                    )
                                    .await;
                                prop_assert!(
                                    probe.is_ok(),
                                    "the warming probe must succeed: {}",
                                    describe(&probe)
                                );
                                prev = check_health(&pool, pool_size, &prev, false)?;
                            }
                            let result = pool
                                .dispatch(
                                    &request_id,
                                    vec!["sleep:5".to_owned()],
                                    deadline_in(TIMEOUT_DEADLINE),
                                )
                                .await;
                            prop_assert!(
                                matches!(
                                    &result,
                                    Err(error) if error.code() == "WORKER_TIMEOUT"
                                ),
                                "150ms timeout against sleep:5 on a warm slot must yield WORKER_TIMEOUT: {}",
                                describe(&result)
                            );
                            prop_assert_eq!(pool.health().retires, prev.retires + 1);
                        }
                    }
                    PoolOp::DispatchCancel => {
                        if shut_down {
                            let cancel = CancellationToken::new();
                            let result = pool
                                .dispatch_with_cancellation(
                                    &request_id,
                                    vec!["sleep:5".to_owned()],
                                    deadline_in(GENEROUS),
                                    cancel,
                                )
                                .await;
                            assert_shutting_down(&result, prev.retires, &pool)?;
                        } else {
                            let cancel = CancellationToken::new();
                            let task_cancel = cancel.clone();
                            let task_pool = Arc::clone(&pool);
                            let task_request_id = request_id.clone();
                            let handle = tokio::spawn(async move {
                                task_pool
                                    .dispatch_with_cancellation(
                                        &task_request_id,
                                        vec!["sleep:5".to_owned()],
                                        deadline_in(GENEROUS),
                                        task_cancel,
                                    )
                                    .await
                            });
                            let executing = wait_until_executing(&pool).await;
                            prop_assert!(
                                executing,
                                "the cancelled request never reached worker execution"
                            );
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            cancel.cancel();
                            let result = handle.await.unwrap();
                            // Child-1 contract: in-flight cancellation surfaces
                            // as Ok(exit_code == -1) and retires the slot with
                            // reason WORKER_CANCELLED.
                            match &result {
                                Ok(response) => prop_assert_eq!(response.exit_code, -1),
                                other => panic!(
                                    "in-flight cancellation must return Ok(exit_code=-1): {:?}",
                                    other.as_ref().err().map(|e| e.code())
                                ),
                            }
                            prop_assert_eq!(pool.health().retires, prev.retires + 1);
                            let health = pool.health();
                            prop_assert_eq!(health.slots[0].state, SlotState::Retired);
                            prop_assert_eq!(
                                health.slots[0].retired_reason,
                                Some("WORKER_CANCELLED")
                            );
                        }
                    }
                    PoolOp::DispatchBusinessError => {
                        let result = pool
                            .dispatch(
                                &request_id,
                                vec!["error:business".to_owned()],
                                deadline_in(GENEROUS),
                            )
                            .await;
                        if shut_down {
                            assert_shutting_down(&result, prev.retires, &pool)?;
                        } else {
                            prop_assert!(
                                result.is_err(),
                                "error:business must fail the request: {}",
                                describe(&result)
                            );
                            prop_assert_eq!(
                                result.as_ref().err().unwrap().code(),
                                "FIXTURE_FAILURE"
                            );
                            prop_assert_eq!(pool.health().retires, prev.retires);
                            prop_assert_eq!(
                                pool.health().slots[0].state,
                                SlotState::Idle
                            );
                        }
                    }
                    PoolOp::Shutdown => {
                        pool.shutdown().await.unwrap();
                        shut_down = true;
                    }
                }
                prev = check_health(&pool, pool_size, &prev, shut_down)?;
            }
            pool.shutdown().await.unwrap();
            check_health(&pool, pool_size, &prev, true)?;
            Ok(())
        })?;
    }

    #[test]
    fn business_error_reuses_worker_without_retiring(
        dispatches in 1usize..=4,
        do_shutdown in any::<bool>(),
    ) {
        let Some(python) = find_python() else {
            eprintln!("skipping property_worker_pool because Python is unavailable");
            return Ok(());
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let pool = started_pool(python, "business-error", 1).await;
            let mut prev = check_health(&pool, 1, &PoolHealth::default(), false)?;
            for index in 0..dispatches {
                let result = pool
                    .dispatch(
                        &format!("business-{index}"),
                        vec!["probe".to_owned()],
                        deadline_in(GENEROUS),
                    )
                    .await;
                prop_assert!(
                    result.is_err(),
                    "business-error request must fail: {}",
                    describe(&result)
                );
                prop_assert_eq!(result.as_ref().err().unwrap().code(), "FIXTURE_FAILURE");
                let health = pool.health();
                prop_assert!(
                    health.retires == 0,
                    "a structured business error must not retire the warm worker"
                );
                prop_assert_eq!(health.slots[0].state, SlotState::Idle);
                prev = check_health(&pool, 1, &prev, false)?;
            }
            if do_shutdown {
                pool.shutdown().await.unwrap();
            }
            let result = pool
                .dispatch("after-shutdown", vec!["probe".to_owned()], deadline_in(GENEROUS))
                .await;
            if do_shutdown {
                assert_shutting_down(&result, prev.retires, &pool)?;
            } else {
                prop_assert!(
                    result.is_err(),
                    "business-error request must fail: {}",
                    describe(&result)
                );
                prop_assert_eq!(result.as_ref().err().unwrap().code(), "FIXTURE_FAILURE");
                let health = pool.health();
                prop_assert!(
                    health.retires == 0,
                    "a structured business error must not retire the warm worker"
                );
                prop_assert_eq!(health.slots[0].state, SlotState::Idle);
            }
            prev = check_health(&pool, 1, &prev, do_shutdown)?;
            pool.shutdown().await.unwrap();
            check_health(&pool, 1, &prev, true)?;
            Ok(())
        })?;
    }
}

/// Deterministic replacement-failure check (design.md §4.4 Part C note): a
/// retired slot whose worker script is gone keeps its `Retired` state and
/// reason across a failed replacement start, and shutdown cleans it up.
#[tokio::test]
async fn replacement_failure_preserves_retired_slot_and_shutdown_cleans_up() {
    let Some(python) = find_python() else {
        eprintln!("skipping replacement-failure test because Python is unavailable");
        return;
    };
    let script_dir = tempfile::tempdir().unwrap();
    let copied_script = script_dir.path().join("resident_worker_runtime.py");
    std::fs::copy(
        fixture_path().join("resident_worker_runtime.py"),
        &copied_script,
    )
    .unwrap();

    let config = ResidentWorkerConfig {
        python_path: python,
        worker_path: copied_script.clone(),
        python_path_entries: vec![fixture_path()],
        generation_id: "generation-property".into(),
        worker_id: "replacement-failure".into(),
        expected_yt_dlp_version: "fixture-version".into(),
        temp_dir: None,
    };
    let pool = ResidentWorkerPool::for_config(&config, 1);
    pool.start().await.unwrap();

    let result = pool
        .dispatch(
            "retire-0",
            vec!["crash:eof".to_owned()],
            deadline_in(GENEROUS),
        )
        .await;
    assert!(
        result.is_err(),
        "crash:eof must fail the request: {}",
        describe(&result)
    );
    let health = pool.health();
    assert_eq!(
        health.retires, 1,
        "crash:eof must retire exactly one worker"
    );
    assert_eq!(health.slots[0].state, SlotState::Retired);
    assert!(health.slots[0].retired_reason.is_some());

    std::fs::remove_file(&copied_script).unwrap();

    let result = pool
        .dispatch("replace-0", vec!["probe".to_owned()], deadline_in(GENEROUS))
        .await;
    assert!(
        result.is_err(),
        "dispatch onto a missing worker script must fail: {}",
        describe(&result)
    );
    let health = pool.health();
    assert_eq!(
        health.retires, 1,
        "a failed replacement start must not record a second retirement"
    );
    assert_eq!(health.slots[0].state, SlotState::Retired);
    assert!(health.slots[0].retired_reason.is_some());

    pool.shutdown().await.unwrap();
    let health = pool.health();
    for slot in &health.slots {
        assert_ne!(slot.state, SlotState::Idle);
        assert_ne!(slot.state, SlotState::Busy);
    }
}
