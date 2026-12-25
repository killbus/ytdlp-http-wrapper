use axum::{http::StatusCode, response::IntoResponse, Json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::models::{ErrorResponse, RunRequest};
use crate::routes::AppState;

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

fn next_request_id() -> String {
    format!(
        "request-{}",
        NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
    )
}

pub fn default_denied_args() -> Vec<String> {
    vec![
        "--exec",
        "--exec-before-download",
        "--alias",
        "--config-locations",
        "--config-location",
        "--load-info-json",
        "--plugin-dirs",
        "--ffmpeg-location",
        "--downloader-args",
        "--postprocessor-args",
        "--ppa",
        "--netrc-cmd",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Parses the `DENIED_ARGS` JSON array of strings; malformed input is an
/// error so boot can fail fast instead of silently falling back.
pub fn parse_denied_args(raw: &str) -> Result<Vec<String>, String> {
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|error| format!("Invalid DENIED_ARGS JSON array of strings: {error}"))
}

/// Backward-compatible policy resolution for direct `AppState::new` callers
/// that bypass boot validation in `main.rs` (design.md section 4.1, A2).
pub fn denied_args_from_env_or_default() -> Vec<String> {
    match std::env::var("DENIED_ARGS") {
        Ok(raw) => parse_denied_args(&raw).unwrap_or_else(|_| default_denied_args()),
        Err(_) => default_denied_args(),
    }
}

/// `--downloader` is a distinct allowed yt-dlp option even though
/// `--downloader-args` is denied; exact denied entries still match first.
fn is_distinct_allowed_long_flag(key: &str) -> bool {
    key == "--downloader"
}

fn reject_denied_args(args: &[String], denied: &[String]) -> Result<(), String> {
    if denied.is_empty() {
        return Ok(());
    }
    for arg in args.iter().take_while(|arg| arg.as_str() != "--") {
        let key = arg.split('=').next().unwrap_or(arg);
        let exact = denied.iter().any(|d| d == key);
        let abbreviated = key.starts_with("--")
            && key.len() > 2
            && !is_distinct_allowed_long_flag(key)
            && denied
                .iter()
                .any(|d| d.starts_with("--") && d.starts_with(key));
        if exact || abbreviated {
            return Err(format!(
                "Argument '{}' is not allowed by DENIED_ARGS policy",
                key
            ));
        }
    }
    Ok(())
}

/// A short-option cluster (e.g. `-Uv`, `-vU`) containing the `U` update flag.
fn short_cluster_contains_u(arg: &str) -> bool {
    arg.strip_prefix('-')
        .filter(|rest| !rest.starts_with('-'))
        .is_some_and(|rest| rest.contains('U'))
}

/// Detects standalone and Python `optparse`-style abbreviated update
/// requests (short clusters containing `U`, `--up`..`--update-to` prefixes)
/// before the `--` end-of-options sentinel (design.md section 4.2).
fn update_requested(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            let key = arg.split('=').next().unwrap_or(arg);
            key == "-U"
                || short_cluster_contains_u(arg)
                || (key.starts_with("--")
                    && key.len() >= 4
                    && ("--update".starts_with(key) || "--update-to".starts_with(key)))
        })
}

pub async fn execute(payload: RunRequest, state: Arc<AppState>) -> impl IntoResponse {
    let request_id = next_request_id();
    let request_started = Instant::now();

    if let Err(message) = reject_denied_args(&payload.args, &state.denied_args) {
        warn!(
            request_id,
            backend = %state.backend.name(),
            log_type = "audit",
            result = "argument_rejected",
            "{}",
            message
        );
        return failure(StatusCode::UNPROCESSABLE_ENTITY, "ARG_REJECTED", message);
    }
    let duration = Duration::from_secs(payload.timeout_seconds.unwrap_or(30).clamp(1, 300));
    if update_requested(&payload.args) {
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
            Ok(Ok(response)) => (StatusCode::OK, Json(serde_json::json!(response))),
            Ok(Err(error)) => failure(StatusCode::INTERNAL_SERVER_ERROR, error.code, error.message),
            Err(error) => failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UPDATE_FAILURE",
                error.to_string(),
            ),
        };
    }
    // The tracked supervisor owns this lease through process/temp cleanup, even
    // if the HTTP handler disappears. An update cannot replace in-use files.
    let runtime_lease = if let Some(updater) = &state.updater {
        Some(tokio::select! {
            lease = updater.active.clone().read_owned() => lease,
            _ = state.shutdown.cancelled() => return failure(StatusCode::SERVICE_UNAVAILABLE, "SHUTTING_DOWN", "Service is shutting down".into()),
        })
    } else {
        None
    };
    let state = runtime_lease
        .as_ref()
        .map(|lease| lease.state.clone())
        .unwrap_or(state);
    let queue_started = Instant::now();
    let permit = match state.semaphore.clone().acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => {
            info!(
                request_id,
                backend = %state.backend.name(),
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
    let (sender, receiver) = tokio::sync::oneshot::channel();
    match state.backend.clone() {
        // The CLI backend stays the default; selection happens before dispatch.
        crate::backend::Backend::Cli => {
            let run_state = state.clone();
            let run_request_id = request_id.clone();
            state.tasks.spawn(async move {
                crate::supervisor::supervise(
                    run_request_id,
                    payload.args,
                    duration,
                    queue_ms,
                    run_state,
                    permit,
                    sender,
                )
                .await;
                drop(runtime_lease);
            });
        }
        crate::backend::Backend::Resident(_) => {
            // Anchor the absolute deadline at request start (design.md section
            // 5) so semaphore queue time and the pool's slot wait both count
            // against it; the pool then hands the worker only the remaining
            // duration.
            let deadline = request_started + duration;
            let run_state = state.clone();
            let run_request_id = request_id.clone();
            state.tasks.spawn(async move {
                crate::backend::reside(
                    run_request_id,
                    payload.args,
                    deadline,
                    queue_ms,
                    run_state,
                    permit,
                    sender,
                )
                .await;
                drop(runtime_lease);
            });
        }
    }
    let response = match receiver.await {
        Ok(Ok(response)) => (StatusCode::OK, Json(serde_json::json!(response))),
        Ok(Err(e)) => failure(
            // SHUTTING_DOWN and pool saturation are both "cannot serve this
            // request right now" rejections, so both map to 503 (design.md
            // section 5: WORKER_POOL_SATURATED gets the same treatment).
            if e.code == "SHUTTING_DOWN" || e.code == "WORKER_POOL_SATURATED" {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            },
            e.code,
            e.message,
        ),
        Err(e) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SUPERVISOR_FAILURE",
            e.to_string(),
        ),
    };
    info!(
        request_id,
        backend = %state.backend.name(),
        queue_ms,
        response_ready_ms = request_started.elapsed().as_millis() as u64,
        status = response.0.as_u16(),
        "Request response ready"
    );
    response
}

fn failure(
    status: StatusCode,
    code: impl Into<String>,
    error: String,
) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(serde_json::json!(ErrorResponse {
            error,
            code: code.into()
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
