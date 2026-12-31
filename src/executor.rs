use axum::{http::StatusCode, response::IntoResponse, Json};
use serde::Serialize;
use std::sync::atomic::AtomicU64;
use std::sync::{atomic::Ordering, Arc};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::backend::{reside, ResidentBudget};
use crate::models::{ErrorResponse, RunRequest, RunResponse};
use crate::routes::AppState;
use crate::supervisor::{supervise, ExecutionBudget};

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

const DEFAULT_DENIED_ARGS: &str = "--exec --exec-before-download --alias --config-locations \
                                   --config-location --load-info-json --plugin-dirs \
                                   --ffmpeg-location --downloader-args --postprocessor-args \
                                   --ppa --netrc-cmd";

pub fn default_denied_args() -> Vec<String> {
    DEFAULT_DENIED_ARGS.split(' ').map(String::from).collect()
}

/// Parses the `DENIED_ARGS` JSON array of strings; malformed input fails boot fast.
pub fn parse_denied_args(raw: &str) -> Result<Vec<String>, String> {
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|error| format!("Invalid DENIED_ARGS JSON array of strings: {error}"))
}

/// Policy resolution for direct `AppState::new` callers bypassing boot validation.
pub fn denied_args_from_env_or_default() -> Vec<String> {
    match std::env::var("DENIED_ARGS") {
        Ok(raw) => parse_denied_args(&raw).unwrap_or_else(|_| default_denied_args()),
        Err(_) => default_denied_args(),
    }
}

/// Untagged `/run` response body serialized straight to the wire (no JSON DOM).
#[derive(Serialize)]
#[serde(untagged)]
enum ExecuteBody {
    Run(RunResponse),
    Error(ErrorResponse),
}

type ExecuteResponse = (StatusCode, Json<ExecuteBody>);

async fn work_expired(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod work_budget_tests {
    use super::*;
    use crate::online_update::UpdateConfig;
    use crate::runtime_installer::{RuntimeConfig, RuntimePaths};

    #[tokio::test]
    async fn work_budget_expires_while_waiting_for_runtime_lease() {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let config = RuntimeConfig {
            libs_dir: temp.path().join("uncreated"),
            plan_path: None,
            yt_dlp_version: "fixture".into(),
            python_release_tag: None,
            python_request: None,
            uv_path: "unused".into(),
            worker_yt_dlp_version: None,
        };
        let paths = RuntimePaths {
            binary_path: "unused".into(),
            python_path: "unused".into(),
            worker_path: "unused".into(),
            python_path_entries: vec![],
            runtime_id: "fixture".into(),
            argument_schema: Default::default(),
        };
        let state = Arc::new(
            AppState::new(paths.binary_path.clone(), 1, Some(temp.path().into())).with_updates(
                UpdateConfig {
                    runtime: config,
                    pool_size: 1,
                    extra_python_paths: vec![],
                    unsupported_reason: None,
                },
                paths,
                "fixture".into(),
            ),
        );
        let updater = state
            .updater
            .as_ref()
            .unwrap_or_else(|| panic!("missing updater"));
        let lease = updater.active.clone().write_owned().await;
        let response = tokio::time::timeout(
            Duration::from_secs(3),
            execute(
                RunRequest {
                    args: vec!["--version".into()],
                    timeout_seconds: Some(300),
                    work_timeout_seconds: Some(1),
                },
                state.clone(),
            ),
        )
        .await
        .unwrap_or_else(|error| panic!("{error}"))
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap_or_else(|error| panic!("{error}"));
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(body["exit_code"], -1);
        assert_eq!(state.semaphore.available_permits(), 1);
        assert_eq!(
            std::fs::read_dir(temp.path())
                .unwrap_or_else(|error| panic!("{error}"))
                .count(),
            0
        );
        drop(lease);
    }
}

fn work_timed_out() -> ExecuteResponse {
    (
        StatusCode::OK,
        Json(ExecuteBody::Run(RunResponse {
            exit_code: -1,
            stdout: String::new(),
            stderr: String::new(),
        })),
    )
}

pub async fn execute(payload: RunRequest, state: Arc<AppState>) -> impl IntoResponse {
    let next_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let request_id = format!("request-{next_id}");
    let request_started = Instant::now();
    let work_deadline = payload
        .work_timeout_seconds
        .map(|seconds| request_started + Duration::from_secs(seconds.clamp(1, 60)));

    // Select and pin a runtime before interpreting argv. The same read lease
    // travels into the ordinary request's tracked supervisor.
    let runtime_lease = if let Some(updater) = &state.updater {
        Some(tokio::select! {
            biased;
            _ = work_expired(work_deadline) => return work_timed_out(),
            lease = updater.active.clone().read_owned() => lease,
            _ = state.shutdown.cancelled() => return failure(StatusCode::SERVICE_UNAVAILABLE, "SHUTTING_DOWN", "Service is shutting down".into()),
        })
    } else {
        None
    };
    let execution_state = runtime_lease
        .as_ref()
        .map_or_else(|| state.clone(), |lease| lease.state.clone());
    let analysis = match execution_state
        .argument_schema
        .analyze(&payload.args, &execution_state.denied_args)
    {
        Ok(analysis) => analysis,
        Err(error) => {
            warn!(
                request_id,
                backend = execution_state.backend.name(),
                log_type = "audit",
                result = "argument_rejected",
                code = error.code,
                "{}",
                error.message
            );
            let status = if error.code == "ARGUMENT_SCHEMA_UNAVAILABLE" {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            return failure(status, error.code, error.message);
        }
    };
    let duration = Duration::from_secs(payload.timeout_seconds.unwrap_or(30).clamp(1, 300));
    if analysis.update_requested {
        if work_deadline.is_some() {
            return failure(StatusCode::UNPROCESSABLE_ENTITY, "WORK_BUDGET_UNSUPPORTED", "work_timeout_seconds is only supported for ordinary execution, not runtime updates".into());
        }
        if payload.args.len() != 1 || !matches!(payload.args[0].as_str(), "--update" | "-U") {
            return failure(StatusCode::UNPROCESSABLE_ENTITY, "UPDATE_ARGUMENTS", "Use --update or -U alone; combined update/download requests and --update-to are not supported".into());
        }
        if state.updater.is_none() {
            return failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "UPDATE_UNAVAILABLE",
                "Service runtime updates are not configured".into(),
            );
        }
        // The update coordinator takes a write lease; never attempt an upgrade
        // while holding the read lease used for argument validation.
        drop(runtime_lease);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let update_state = state.clone();
        state.tasks.spawn(async move {
            if let Some(updater) = &update_state.updater {
                updater.run(update_state.clone(), duration, sender).await;
            }
        });
        return match receiver.await {
            Ok(Ok(response)) => (StatusCode::OK, Json(ExecuteBody::Run(response))),
            Ok(Err(error)) => failure(StatusCode::INTERNAL_SERVER_ERROR, error.code, error.message),
            Err(error) => failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UPDATE_FAILURE",
                error.to_string(),
            ),
        };
    }
    let state = execution_state;
    let queue_started = Instant::now();
    let permit = match tokio::select! {
        biased;
        _ = work_expired(work_deadline) => return work_timed_out(),
        permit = state.semaphore.clone().acquire_owned() => permit,
    } {
        Ok(permit) => permit,
        Err(_) => {
            let backend = state.backend.name();
            info!(
                request_id,
                backend,
                queue_ms = queue_started.elapsed().as_millis() as u64,
                response_ready_ms = request_started.elapsed().as_millis() as u64,
                result = "shutting_down",
                "Request rejected before dispatch"
            );
            return failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "SHUTTING_DOWN",
                "Service is shutting down".into(),
            );
        }
    };
    let queue_ms = queue_started.elapsed().as_millis() as u64;
    if work_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
        return work_timed_out();
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    // Absolute deadline anchored at request start: queue time counts against it
    // (reside hands the worker only the remaining duration).
    let deadline = work_deadline.map_or(request_started + duration, |work| {
        work.min(request_started + duration)
    });
    match state.backend.clone() {
        crate::backend::Backend::Cli => {
            let (s, id) = (state.clone(), request_id.clone());
            state.tasks.spawn(async move {
                supervise(
                    id,
                    payload.args,
                    ExecutionBudget {
                        duration,
                        work_deadline,
                    },
                    queue_ms,
                    s,
                    permit,
                    sender,
                )
                .await;
                drop(runtime_lease);
            });
        }
        crate::backend::Backend::Resident(_) => {
            let (s, id) = (state.clone(), request_id.clone());
            state.tasks.spawn(async move {
                reside(
                    id,
                    payload.args,
                    ResidentBudget {
                        deadline,
                        work_deadline,
                    },
                    queue_ms,
                    s,
                    permit,
                    sender,
                )
                .await;
                drop(runtime_lease);
            });
        }
    }
    let response = match receiver.await {
        Ok(Ok(response)) => (StatusCode::OK, Json(ExecuteBody::Run(response))),
        Ok(Err(e)) => {
            // SHUTTING_DOWN and pool saturation both map to 503.
            let status = if matches!(e.code.as_str(), "SHUTTING_DOWN" | "WORKER_POOL_SATURATED") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            failure(status, e.code, e.message)
        }
        Err(e) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SUPERVISOR_FAILURE",
            e.to_string(),
        ),
    };
    info!(
        request_id, backend = %state.backend.name(), queue_ms,
        response_ready_ms = request_started.elapsed().as_millis() as u64,
        status = response.0.as_u16(), "Request response ready"
    );
    response
}

fn failure(status: StatusCode, code: impl Into<String>, error: String) -> ExecuteResponse {
    (
        status,
        Json(ExecuteBody::Error(ErrorResponse {
            error,
            code: code.into(),
        })),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn default_blocklist_covers_dangerous_aliases() {
        let denied = default_denied_args();
        for flag in [
            "--exec",
            "--config-location",
            "--config-locations",
            "--ppa",
            "--netrc-cmd",
            "--downloader-args",
        ] {
            assert!(denied.iter().any(|d| d == flag), "missing {flag}");
        }
    }

    #[test]
    fn parse_denied_args_accepts_arrays_and_rejects_malformed_json() {
        assert_eq!(
            parse_denied_args(r#"["--version"]"#).unwrap(),
            vec!["--version".to_string()]
        );
        assert_eq!(parse_denied_args("[]").unwrap(), Vec::<String>::new());
        assert!(parse_denied_args("not-json")
            .unwrap_err()
            .contains("DENIED_ARGS"));
        assert!(parse_denied_args(r#"["--a", 3]"#).is_err());
    }
}

#[cfg(test)]
mod property_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use proptest::prelude::*;
    proptest! {
        #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
        /// Property R7.5 (round-trip): arbitrary string arrays survive the
        /// `serde_json` -> `parse_denied_args` round trip.
        #[test]
        fn parse_denied_args_round_trips_arbitrary_arrays(
            entries in prop::collection::vec(any::<String>(), 0..=8),
        ) {
            let raw = serde_json::to_string(&entries).unwrap();
            prop_assert_eq!(parse_denied_args(&raw).unwrap(), entries);
        }

        /// Property R7.5 (fail-closed): non-array JSON values are rejected.
        #[test]
        fn parse_denied_args_rejects_non_array_json(
            raw in prop_oneof![
                3 => any::<String>()
                    .prop_map(|value| serde_json::to_string(&value).unwrap()),
                1 => any::<bool>().prop_map(|value| value.to_string()),
                2 => any::<u64>().prop_map(|value| value.to_string()),
                1 => Just("null".to_string()),
                2 => (any::<String>(), any::<u64>()).prop_map(|(key, value)| {
                    let mut object = String::from("{");
                    object.push_str(&serde_json::to_string(&key).unwrap());
                    object.push(':');
                    object.push_str(&value.to_string());
                    object.push('}');
                    object
                }),
                2 => prop::bool::ANY.prop_map(|numbers_first| {
                    if numbers_first {
                        "[1, 2]".to_string()
                    } else {
                        r#"["a", null]"#.to_string()
                    }
                }),
            ],
        ) {
            prop_assert!(
                parse_denied_args(&raw).is_err(),
                "expected rejection of {raw}"
            );
        }

        /// Property R7.5 (fail-closed): every truncation of a serialized
        /// array is rejected.
        #[test]
        fn parse_denied_args_rejects_truncated_json(
            entries in prop::collection::vec(any::<String>(), 1..=8),
            cut in 0usize..64,
        ) {
            let raw = serde_json::to_string(&entries).unwrap();
            let mut cut = cut % raw.len();
            while !raw.is_char_boundary(cut) {
                cut -= 1;
            }
            prop_assert!(
                parse_denied_args(&raw[..cut]).is_err(),
                "expected rejection of truncated {raw:?} at {cut}"
            );
        }
    }
}
