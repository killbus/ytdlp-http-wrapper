use std::path::PathBuf;
use ytdlp_http_wrapper::{arguments::ArgumentSchema, routes::AppState};

// A parser export from yt-dlp 2026.07.04, only for deterministic fixture tests.
// Production always obtains its grammar from the installed runtime probe.
#[allow(clippy::expect_used)]
pub fn state(binary: PathBuf, limit: usize, temp: Option<PathBuf>) -> AppState {
    let mut schema: serde_json::Value =
        serde_json::from_str(include_str!("argument_schema.json")).expect("fixture schema JSON");
    let options = schema["options"].as_array_mut().expect("fixture options");
    // Native process-lifecycle fixtures execute the Rust test harness.
    for (name, nargs) in [("--exact", 1), ("--ignored", 0), ("--nocapture", 0)] {
        options.push(
            serde_json::json!({"names": [name], "nargs": nargs, "update": false, "dynamic": false}),
        );
    }
    AppState::new(binary, limit, temp)
        .with_argument_schema(ArgumentSchema::from_json(schema).expect("fixture argument grammar"))
}
