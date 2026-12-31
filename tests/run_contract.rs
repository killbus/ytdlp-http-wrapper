#![allow(clippy::unwrap_used)]

#[path = "fixtures/arguments.rs"]
mod arguments;
use arguments::state as test_state;

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;
use ytdlp_http_wrapper::routes;

fn app() -> axum::Router {
    routes::app(Arc::new(test_state(
        PathBuf::from("non-existent-yt-dlp"),
        1,
        None,
    )))
}

#[tokio::test]
async fn work_budget_is_rejected_for_updates_without_admitting_a_process() {
    for alias in ["--update", "-U"] {
        let state = Arc::new(test_state(PathBuf::from("non-existent-yt-dlp"), 1, None));
        let response = routes::app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/run")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"args":[alias],"work_timeout_seconds":60}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body(response).await["code"], "WORK_BUDGET_UNSUPPORTED");
        assert_eq!(state.semaphore.available_permits(), 1);
    }
}

async fn body(response: axum::response::Response) -> Value {
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn get_and_post_keep_the_public_request_contract() {
    let get = app()
        .oneshot(
            Request::builder()
                .uri("/run?args=--version&timeout_seconds=45")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body(get).await["code"], "SPAWN_FAILURE");

    let post = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/run")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "args": ["--version"],
                        "timeout_seconds": 45
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body(post).await["code"], "SPAWN_FAILURE");
}

#[tokio::test]
async fn denied_arguments_are_rejected_before_admission() {
    let state = Arc::new(test_state(PathBuf::from("non-existent-yt-dlp"), 1, None));
    let response = routes::app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/run")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"args":["--exec","echo unsafe"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let payload = body(response).await;
    assert_eq!(payload["code"], "ARG_REJECTED");
    assert!(payload["error"]
        .as_str()
        .is_some_and(|message| message.contains("--exec")));
    assert_eq!(state.semaphore.available_permits(), 1);
}

#[tokio::test]
async fn malformed_requests_keep_framework_level_bad_request_responses() {
    let missing_args = app()
        .oneshot(
            Request::builder()
                .uri("/run?timeout_seconds=30")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_args.status(), StatusCode::BAD_REQUEST);

    let malformed_json = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/run")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"args":"not-an-array"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(malformed_json.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn update_aliases_never_fall_through_to_a_download_backend() {
    for alias in ["--update", "-U"] {
        let response = app()
            .oneshot(
                Request::builder()
                    .uri(format!("/run?args={alias}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body(response).await["code"], "UPDATE_UNAVAILABLE");
    }
    for args in [
        vec!["--update", "https://example.org/video"],
        vec!["-U", "--version"],
        vec!["--update-to", "nightly"],
        vec!["--update-to=stable"],
    ] {
        let response = app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/run")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"args": args}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body(response).await["code"], "UPDATE_ARGUMENTS");
    }
}

#[tokio::test]
async fn configured_denied_args_policy_is_enforced_from_state() {
    let state = Arc::new(
        test_state(PathBuf::from("non-existent-yt-dlp"), 1, None)
            .with_denied_args(vec!["--version".to_string()]),
    );
    let response = routes::app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/run")
                .header("content-type", "application/json")
                .body(Body::from(json!({"args": ["--version"]}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let payload = body(response).await;
    assert_eq!(payload["code"], "ARG_REJECTED");
    assert!(payload["error"]
        .as_str()
        .is_some_and(|message| message.contains("--version")));
    assert_eq!(state.semaphore.available_permits(), 1);

    // An empty blocklist allows everything through to the backend.
    let permissive = Arc::new(
        test_state(PathBuf::from("non-existent-yt-dlp"), 1, None).with_denied_args(Vec::new()),
    );
    let response = routes::app(permissive)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/run")
                .header("content-type", "application/json")
                .body(Body::from(json!({"args": ["--exec", "x"]}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body(response).await["code"], "SPAWN_FAILURE");
}

#[tokio::test]
async fn default_policy_blocks_new_aliases_and_optparse_prefixes() {
    for args in [
        vec!["--exe"],
        vec!["--exec-b", "code"],
        vec!["--config-location", "path"],
        vec!["--ppa", "ppa"],
        vec!["--netrc-cmd", "cmd"],
        vec!["--downloader-a", "x"],
    ] {
        let response = app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/run")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"args": args}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body(response).await["code"], "ARG_REJECTED");
    }
    // Distinct valid flags stay allowed and reach the backend spawn path.
    for args in [vec!["--downloader", "aria2c"], vec!["--cookies", "f"]] {
        let response = app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/run")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"args": args}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body(response).await["code"], "SPAWN_FAILURE");
    }
}

#[tokio::test]
async fn abbreviated_update_requests_are_rejected_before_dispatch() {
    for args in [
        vec!["-Uv"],
        vec!["-vU"],
        vec!["--upd"],
        vec!["--up"],
        vec!["--update-to=stable"],
        vec!["--update", "https://example.org/video"],
    ] {
        let response = app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/run")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"args": args}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body(response).await["code"], "UPDATE_ARGUMENTS");
    }
    // Unrelated --u* flags are not update requests.
    let response = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/run")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"args": ["--username", "user"]}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body(response).await["code"], "SPAWN_FAILURE");
}

#[tokio::test]
async fn structural_errors_and_denials_precede_resource_admission() {
    for (args, code) in [
        (vec!["-o", "--", "--exec", "command"], "ARG_REJECTED"),
        (vec!["--unknown"], "ARG_PARSE"),
        (vec!["--u"], "ARG_PARSE"),
        (vec!["-o"], "ARG_PARSE"),
        (vec!["--netrc=value"], "ARG_PARSE"),
    ] {
        let parent = tempfile::tempdir().unwrap();
        let state = Arc::new(test_state(
            "non-existent".into(),
            1,
            Some(parent.path().into()),
        ));
        let response = routes::app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/run")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"args": args}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body(response).await["code"], code);
        assert_eq!(state.semaphore.available_permits(), 1);
        assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn legal_values_and_exact_netrc_reach_admission() {
    for args in [
        vec!["-oURL.%(ext)s"],
        vec!["-uUser", "--password", "dummy"],
        vec!["--netrc"],
        vec!["--", "--exec", "command"],
    ] {
        let state = Arc::new(test_state("non-existent".into(), 1, None));
        state.begin_shutdown();
        let response = routes::app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/run")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"args": args}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body(response).await["code"], "SHUTTING_DOWN");
    }
}

#[tokio::test]
async fn missing_runtime_grammar_fails_closed() {
    let state = Arc::new(routes::AppState::new("non-existent".into(), 1, None));
    let response = routes::app(state.clone())
        .oneshot(
            Request::builder()
                .uri("/run?args=--version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body(response).await["code"], "ARGUMENT_SCHEMA_UNAVAILABLE");
    assert_eq!(state.semaphore.available_permits(), 1);
}
