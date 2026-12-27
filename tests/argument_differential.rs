#![allow(clippy::unwrap_used)]
use serde::Deserialize;
use ytdlp_http_wrapper::arguments::ArgumentSchema;

#[derive(Deserialize)]
struct Corpus {
    yt_dlp_version: String,
    schema: serde_json::Value,
    cases: Vec<Case>,
}
#[derive(Deserialize)]
struct Case {
    args: Vec<String>,
    valid: bool,
    options: Vec<String>,
}

#[test]
#[ignore = "real dependency gate: uv run --with yt-dlp[default]==2026.10.26 python scripts/parser-contract.py"]
fn installed_parser_agrees_with_rust_option_consumption() {
    let path = std::env::var_os("YTDLP_ARGUMENT_ORACLE").unwrap();
    let corpus: Corpus = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let schema = ArgumentSchema::from_json(corpus.schema).unwrap();
    assert!(corpus.cases.len() > 3000);
    for case in &corpus.cases {
        let result = schema.analyze(&case.args, &[]);
        assert_eq!(
            result.is_ok(),
            case.valid,
            "yt-dlp {} argv {:?}: {result:?}",
            corpus.yt_dlp_version,
            case.args
        );
        if let Ok(result) = result {
            assert_eq!(result.options, case.options, "argv {:?}", case.args);
            assert_eq!(
                result.update_requested,
                case.options
                    .iter()
                    .any(|name| matches!(name.as_str(), "-U" | "--update" | "--update-to"))
            );
        }
    }
    println!(
        "{} cases matched installed yt-dlp {}",
        corpus.cases.len(),
        corpus.yt_dlp_version
    );
}
