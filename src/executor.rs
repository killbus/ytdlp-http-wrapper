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

fn reject_denied_args(args: &[String], denied: &[String]) -> Result<(), String> {
    if denied.is_empty() {
        return Ok(());
    }
    for arg in args.iter().take_while(|arg| arg.as_str() != "--") {
        let key = arg.split('=').next().unwrap_or(arg);
        // `--downloader` is distinct-allowed even though `--downloader-args` is denied.
        let denied_prefix = |d: &String| d.starts_with("--") && d.starts_with(key);
        let exact = denied.iter().any(|d| d == key);
        let abbreviated = key.starts_with("--")
            && key.len() > 2
            && key != "--downloader"
            && denied.iter().any(denied_prefix);
        if exact || abbreviated {
            return Err(format!(
                "Argument '{key}' is not allowed by DENIED_ARGS policy"
            ));
        }
    }
    Ok(())
}

/// Detects standalone and `optparse`-abbreviated update requests before `--`.
fn update_requested(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            let key = arg.split('=').next().unwrap_or(arg);
            // Short-option clusters (e.g. `-Uv`) containing `U` count as updates.
            let short_cluster_u = arg
                .strip_prefix('-')
                .filter(|rest| !rest.starts_with('-'))
                .is_some_and(|rest| rest.contains('U'));
            key == "-U"
                || short_cluster_u
                || (key.starts_with("--")
                    && key.len() >= 4
                    && ("--update".starts_with(key) || "--update-to".starts_with(key)))
        })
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

    if let Err(message) = reject_denied_args(&payload.args, &state.denied_args) {
        let backend = state.backend.name();
        warn!(
            request_id,
            backend,
            log_type = "audit",
            result = "argument_rejected",
            "{message}"
        );
        return failure(StatusCode::UNPROCESSABLE_ENTITY, "ARG_REJECTED", message);
    }
    let duration = Duration::from_secs(payload.timeout_seconds.unwrap_or(30).clamp(1, 300));
    let work_deadline = payload
        .work_timeout_seconds
        .map(|seconds| request_started + Duration::from_secs(seconds.clamp(1, 60)));
    if update_requested(&payload.args) {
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
    // The tracked supervisor owns this lease through process/temp cleanup.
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
    let state = runtime_lease
        .as_ref()
        .map_or(state, |lease| lease.state.clone());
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

    #[test]
    fn exact_and_prefix_matches_are_rejected_before_sentinel() {
        let denied = default_denied_args();
        for args in [
            vec!["--exec".to_string()],
            vec!["--exe".to_string()],
            vec!["--exec-b".to_string(), "code".to_string()],
            vec!["--config-location=path".to_string()],
            vec!["--ppa".to_string()],
            vec!["--netrc-cmd".to_string()],
            vec!["--downloader-a".to_string()],
            vec!["https://example.org".to_string(), "--alias=x".to_string()],
        ] {
            assert!(
                reject_denied_args(&args, &denied).is_err(),
                "expected rejection for {args:?}"
            );
        }
        // Positional arguments after the `--` sentinel are never flags.
        assert!(reject_denied_args(&["--".to_string(), "--exec".to_string()], &denied).is_ok());
    }

    #[test]
    fn distinct_allowed_long_flags_survive_prefix_matching() {
        let denied = default_denied_args();
        assert!(
            reject_denied_args(&["--downloader".to_string(), "aria2c".to_string()], &denied)
                .is_ok()
        );
        assert!(reject_denied_args(&["--cookies".to_string(), "f".to_string()], &denied).is_ok());
        // An explicitly configured --downloader entry still blocks exactly.
        assert!(
            reject_denied_args(&["--downloader".to_string()], &["--downloader".to_string()])
                .is_err()
        );
    }

    #[test]
    fn update_requests_cover_clusters_and_optparse_prefixes() {
        for args in [
            vec!["-U".to_string()],
            vec!["-Uv".to_string()],
            vec!["-vU".to_string()],
            vec!["--update".to_string()],
            vec!["--upd".to_string()],
            vec!["--up".to_string()],
            vec!["--update-to=stable".to_string()],
            vec!["--update-to".to_string()],
        ] {
            assert!(update_requested(&args), "expected update request {args:?}");
        }
        for args in [
            vec!["--username".to_string(), "user".to_string()],
            vec!["--u".to_string()],
            vec!["--version".to_string()],
            vec!["--".to_string(), "-U".to_string()],
        ] {
            assert!(
                !update_requested(&args),
                "unexpected update request {args:?}"
            );
        }
    }
}

#[cfg(test)]
mod property_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use proptest::prelude::*;

    fn prop_config() -> ProptestConfig {
        ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn alpha_dash_char() -> impl Strategy<Value = char> {
        prop_oneof![
            6 => prop::char::range('a', 'z'),
            2 => prop::char::range('A', 'Z'),
            2 => prop::char::range('0', '9'),
            1 => Just('-'),
        ]
    }

    /// Arbitrary `--<alpha-dash>` long flag.
    fn any_long_flag() -> impl Strategy<Value = String> {
        prop::collection::vec(alpha_dash_char(), 1..=12)
            .prop_map(|chars| format!("--{}", chars.into_iter().collect::<String>()))
    }

    /// Benign argument strings that never match a denied entry nor an
    /// update request, so they keep either property focused on the token
    /// under test.
    fn benign_arg() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec![
            "input.mp4",
            "https://example.org",
            "-f",
            "best",
            "--verbose",
            "--no-playlist",
        ])
    }

    /// Denied policy: the production default or an arbitrary generated one.
    fn any_denied_policy() -> impl Strategy<Value = Vec<String>> {
        prop::option::of(prop::collection::vec(any_long_flag(), 1..=4))
            .prop_map(|policy| policy.unwrap_or_else(default_denied_args))
    }

    /// Short-option cluster (`-<alnum>...`) guaranteed to contain `U`.
    fn update_cluster() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                6 => prop::char::range('a', 'z'),
                3 => Just('U'),
                2 => prop::char::range('0', '9'),
            ],
            1..=6,
        )
        .prop_filter("cluster must contain 'U'", |chars| chars.contains(&'U'))
        .prop_map(|chars| format!("-{}", chars.into_iter().collect::<String>()))
    }

    /// Prefix of `--update` or `--update-to` of length >= 4.
    fn update_long_prefix() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("--update".to_string()),
            Just("--update-to".to_string())
        ]
        .prop_flat_map(|flag| (4usize..=flag.len()).prop_map(move |len| flag[..len].to_string()))
    }

    proptest! {
        #![proptest_config(prop_config())]

        /// Property R7.1: every non-empty `optparse` prefix of every denied
        /// entry (with optional `=val`) is rejected, wherever it appears
        /// before the `--` sentinel.
        #[test]
        fn denied_flags_and_optparse_prefixes_are_rejected_before_sentinel(
            denied in any_denied_policy(),
            with_value in prop::bool::ANY,
            benign in prop::collection::vec(benign_arg(), 0..=3),
            sentinel_tail in prop::bool::ANY,
        ) {
            for entry in &denied {
                for prefix_len in 3..=entry.len() {
                    let key = &entry[..prefix_len];
                    if key == "--downloader" && !denied.iter().any(|d| d == "--downloader") {
                        continue;
                    }
                    let flag = if with_value {
                        format!("{key}=value")
                    } else {
                        key.to_string()
                    };
                    let mut args: Vec<String> =
                        benign.iter().map(|arg| (*arg).to_string()).collect();
                    args.push(flag);
                    if sentinel_tail {
                        args.push("--".to_string());
                        args.push("output.mp4".to_string());
                    }
                    prop_assert!(
                        reject_denied_args(&args, &denied).is_err(),
                        "expected rejection of {args:?} under {denied:?}"
                    );
                }
            }
        }

        /// Property R7.2: denied flags (or their prefixes) strictly after
        /// `--` never trigger rejection.
        #[test]
        fn denied_flags_after_sentinel_are_allowed(
            denied in any_denied_policy(),
            with_value in prop::bool::ANY,
        ) {
            for entry in &denied {
                for prefix_len in 3..=entry.len() {
                    let key = &entry[..prefix_len];
                    let flag = if with_value {
                        format!("{key}=value")
                    } else {
                        key.to_string()
                    };
                    let args = vec!["input.mp4".to_string(), "--".to_string(), flag];
                    prop_assert!(
                        reject_denied_args(&args, &denied).is_ok(),
                        "expected {args:?} to pass under {denied:?}"
                    );
                }
            }
        }

        /// Property R7.3: `--downloader` is distinct-allowed, and arbitrary
        /// long flags that neither equal nor prefix a denied entry pass.
        #[test]
        fn distinct_and_unrelated_long_flags_are_allowed(
            flag in any_long_flag().prop_filter(
                "flag must not exactly or partially match a denied entry",
                |flag| {
                    default_denied_args()
                        .iter()
                        .all(|d| !d.starts_with(flag.as_str()))
                },
            ),
        ) {
            let denied = default_denied_args();
            prop_assert!(
                reject_denied_args(std::slice::from_ref(&flag), &denied).is_ok(),
                "unexpected rejection of {flag}"
            );
            let valued = format!("{flag}=aria2c");
            prop_assert!(reject_denied_args(&[valued], &denied).is_ok());
            prop_assert!(
                reject_denied_args(&["--downloader".to_string()], &denied).is_ok()
            );
            prop_assert!(
                reject_denied_args(&["--downloader=aria2c".to_string()], &denied).is_ok()
            );
        }

        /// Property R7.4 (positive): short clusters containing `U` and
        /// `--update`/`--update-to` prefixes of length >= 4 (optionally with
        /// `=val`) are detected before the `--` sentinel.
        #[test]
        fn update_requests_are_detected_before_sentinel(
            token in prop_oneof![update_cluster(), update_long_prefix()],
            with_value in prop::bool::ANY,
            benign in prop::collection::vec(benign_arg(), 0..=3),
        ) {
            let mut args: Vec<String> =
                benign.iter().map(|arg| (*arg).to_string()).collect();
            args.push(if with_value {
                format!("{token}=stable")
            } else {
                token
            });
            prop_assert!(update_requested(&args), "expected update request {args:?}");
        }

        /// Property R7.4 (negative): non-matching flags and any update token
        /// appearing only after `--` are not detected.
        #[test]
        fn non_update_tokens_are_not_detected(
            flag in any_long_flag().prop_filter(
                "flag must not be an update prefix",
                |flag| {
                    !("--update".starts_with(flag.as_str())
                        || "--update-to".starts_with(flag.as_str()))
                },
            ),
            benign in prop::collection::vec(benign_arg(), 0..=3),
        ) {
            let mut args: Vec<String> =
                benign.iter().map(|arg| (*arg).to_string()).collect();
            args.push(flag);
            prop_assert!(
                !update_requested(&args),
                "unexpected update request {args:?}"
            );
            for args in [
                vec!["--u".to_string()],
                vec!["--upx".to_string()],
                vec!["-v".to_string()],
                vec!["--format".to_string()],
            ] {
                prop_assert!(!update_requested(&args), "unexpected {args:?}");
            }
            prop_assert!(!update_requested(&["--".to_string(), "-U".to_string()]));
            prop_assert!(!update_requested(&[
                "--".to_string(),
                "--update".to_string()
            ]));
        }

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
