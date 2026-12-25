#![allow(clippy::unwrap_used, clippy::expect_used)]

//! R1 property tests (design.md §4.1): GET query extraction of `RunRequest`
//! must match POST JSON deserialization across arbitrary `args` and
//! `timeout_seconds`, and malformed queries must fail closed with 400.

use axum::{
    extract::FromRequestParts,
    http::{Request, StatusCode},
    response::IntoResponse,
};
use axum_extra::extract::Query;
use proptest::prelude::*;
use serde_json::json;
use ytdlp_http_wrapper::models::RunRequest;

fn prop_config() -> ProptestConfig {
    ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

const ARG_TOKENS: &[&str] = &[
    "=", "&", "%", "+", "#", "?", " ", "\"", "'", "--", "/", ":", "\t", "a", "Z", "0", "é", "中",
    "🙂",
];

fn any_arg_string() -> impl Strategy<Value = String> {
    prop_oneof![
        6 => prop::collection::vec(prop::sample::select(ARG_TOKENS), 1..=12)
            .prop_map(|tokens| tokens.concat()),
        1 => Just(String::new()),
        1 => "[a-zA-Z0-9._~/-]{1,16}",
    ]
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn build_query(args: &[String], timeout_seconds: Option<u64>) -> String {
    let mut query = String::from("/run?");
    let pairs: Vec<String> = args
        .iter()
        .map(|arg| format!("args={}", percent_encode(arg)))
        .collect();
    query.push_str(&pairs.join("&"));
    if let Some(timeout) = timeout_seconds {
        query.push_str(&format!("&timeout_seconds={timeout}"));
    }
    query
}

async fn extract_query(query: &str) -> Result<RunRequest, StatusCode> {
    let (mut parts, ()) = Request::builder().uri(query).body(()).unwrap().into_parts();
    match Query::<RunRequest>::from_request_parts(&mut parts, &()).await {
        Ok(Query(request)) => Ok(request),
        Err(error) => Err(error.into_response().status()),
    }
}

proptest! {
    #![proptest_config(prop_config())]
    #[test]
    fn get_query_matches_post_json(
        args in prop::collection::vec(any_arg_string(), 1..=12),
        timeout_seconds in prop::option::of(any::<u64>()),
    ) {
        let query = build_query(&args, timeout_seconds);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let get_req = extract_query(&query).await.unwrap();
            let post_req: RunRequest = serde_json::from_value(json!({
                "args": args,
                "timeout_seconds": timeout_seconds,
            }))
            .unwrap();
            prop_assert_eq!(get_req.args, post_req.args);
            prop_assert_eq!(get_req.timeout_seconds, post_req.timeout_seconds);
            Ok(())
        })?;
    }

    #[test]
    fn missing_args_or_invalid_timeout_is_bad_request(
        case in prop_oneof![
            1 => prop::option::of(any::<u64>()).prop_map(|timeout| match timeout {
                Some(value) => format!("/run?timeout_seconds={value}"),
                None => "/run".to_string(),
            }),
            2 => (any_arg_string(), any_arg_string()).prop_filter_map(
                "timeout string must be non-empty and not parse as u64",
                |(arg, timeout)| {
                    if !timeout.is_empty() && timeout.parse::<u64>().is_err() {
                        Some(format!(
                            "/run?args={}&timeout_seconds={}",
                            percent_encode(&arg),
                            percent_encode(&timeout)
                        ))
                    } else {
                        None
                    }
                },
            ),
        ],
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let extracted = extract_query(&case).await;
            prop_assert!(extracted.is_err(), "invalid query was accepted: {case}");
            if let Err(status) = extracted {
                prop_assert_eq!(status, StatusCode::BAD_REQUEST);
            }
            Ok(())
        })?;
    }
}
