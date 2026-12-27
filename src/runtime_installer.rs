//! Immutable yt-dlp runtime installation.
//!
//! This module is a leaf owned by boot. It resolves and pins a yt-dlp binary,
//! and delegates Python/environment preparation to uv in owned staging.
//! Managed base interpreters have a stable private location outside `runtime/`.
//! Consumers must stop before replacement. Online updates retain a temporary
//! backup until activation; boot recovers an interrupted uncommitted update.
//!
//! Rust owns binary integrity, publication and execution; uv owns Python and
//! package resolution. No Python release discovery policy lives here.

use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};

const WORKER_SCRIPT: &[u8] = include_bytes!("../worker/ytdlp_worker.py");
const WORKER_SCRIPT_NAME: &str = "ytdlp_worker.py";
const MANIFEST_NAME: &str = "manifest.json";
const ARTIFACTS_DIR: &str = "artifacts";
const DEFAULT_MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const DOWNLOAD_ATTEMPTS: u32 = 3;
const MANIFEST_SCHEMA_VERSION: i64 = 2;
const ENVIRONMENT_PROBE: &str = include_str!("../worker/probe_environment.py");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RuntimeErrorCode {
    ConfigInvalid,
    VersionMismatch,
    CurlMissing,
    UvMissing,
    EnvironmentFailure,
    DownloadFailure,
    ResolveFailure,
    IntegrityFailure,
    ExtractFailure,
    #[cfg(unix)]
    PermissionFailure,
    PublishFailure,
    StagingFailure,
}

impl RuntimeErrorCode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ConfigInvalid => "RUNTIME_CONFIG_INVALID",
            Self::VersionMismatch => "RUNTIME_VERSION_MISMATCH",
            Self::CurlMissing => "RUNTIME_CURL_MISSING",
            Self::UvMissing => "RUNTIME_UV_MISSING",
            Self::EnvironmentFailure => "RUNTIME_ENVIRONMENT_FAILURE",
            Self::DownloadFailure => "RUNTIME_DOWNLOAD_FAILURE",
            Self::ResolveFailure => "RUNTIME_RESOLVE_FAILURE",
            Self::IntegrityFailure => "RUNTIME_INTEGRITY_FAILURE",
            Self::ExtractFailure => "RUNTIME_EXTRACT_FAILURE",
            #[cfg(unix)]
            Self::PermissionFailure => "RUNTIME_PERMISSION_FAILURE",
            Self::PublishFailure => "RUNTIME_PUBLISH_FAILURE",
            Self::StagingFailure => "RUNTIME_STAGING_FAILURE",
        }
    }

    fn err(self, message: impl fmt::Display) -> RuntimeInstallError {
        RuntimeInstallError::new(self, message)
    }
}

pub struct RuntimeInstallError {
    code: RuntimeErrorCode,
    message: String,
    cleanup_safe: bool,
    http_status: Option<u16>,
}

impl RuntimeInstallError {
    fn new(code: RuntimeErrorCode, message: impl fmt::Display) -> Self {
        Self {
            code,
            message: message.to_string(),
            cleanup_safe: true,
            http_status: None,
        }
    }

    pub const fn code(&self) -> &'static str {
        self.code.as_str()
    }
}

impl fmt::Display for RuntimeInstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl fmt::Debug for RuntimeInstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Result-returning main uses Debug; keep boot error codes grep-able there too.
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for RuntimeInstallError {}

type Result<T> = std::result::Result<T, RuntimeInstallError>;

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub libs_dir: PathBuf,
    pub plan_path: Option<PathBuf>,
    pub yt_dlp_version: String,
    pub python_release_tag: Option<String>,
    pub python_request: Option<String>,
    pub uv_path: PathBuf,
    pub worker_yt_dlp_version: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RuntimePaths {
    pub binary_path: PathBuf,
    pub python_path: PathBuf,
    pub worker_path: PathBuf,
    pub python_path_entries: Vec<PathBuf>,
    pub runtime_id: String,
    pub argument_schema: crate::arguments::ArgumentSchema,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ArtifactKind {
    Binary,
    Wheel,
}

impl ArtifactKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Wheel => "wheel",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SourceChannel {
    GithubRelease,
    #[serde(rename = "pypi")]
    PyPI,
}

impl SourceChannel {
    const fn as_str(self) -> &'static str {
        match self {
            Self::GithubRelease => "github-release",
            Self::PyPI => "pypi",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResolvedArtifact {
    name: String,
    kind: ArtifactKind,
    source: SourceChannel,
    resolved_tag: String,
    url: String,
    sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RuntimePlan {
    yt_dlp_version: String,
    python_request: Option<String>,
    artifacts: Vec<ResolvedArtifact>,
    offline: bool,
    wheelhouse: Option<PathBuf>,
    environment: JsonValue,
    #[serde(skip, default = "default_uv_path")]
    uv_path: PathBuf,
}

fn default_uv_path() -> PathBuf {
    PathBuf::from("uv")
}

impl RuntimePlan {
    fn artifact(&self, kind: ArtifactKind) -> Result<&ResolvedArtifact> {
        self.artifacts
            .iter()
            .find(|artifact| artifact.kind == kind)
            .ok_or_else(|| {
                RuntimeErrorCode::ResolveFailure
                    .err(format!("resolved runtime is missing {:?}", kind))
            })
    }
}

pub async fn ensure_runtime(config: RuntimeConfig) -> Result<RuntimePaths> {
    let task = tokio::task::spawn_blocking(move || install_with_retry(config));
    match task.await {
        Ok(result) => result,
        Err(error) => Err(RuntimeErrorCode::StagingFailure
            .err(format!("runtime installation task failed: {error}"))),
    }
}

fn install_with_retry(config: RuntimeConfig) -> Result<RuntimePaths> {
    let mut last_error = None;
    for attempt in 1..=DOWNLOAD_ATTEMPTS {
        match install_once(&config, WORKER_SCRIPT) {
            Ok(paths) => return Ok(paths),
            Err(mut error) => {
                error.message = format!("attempt={attempt}: {}", error.message);
                if error.code != RuntimeErrorCode::DownloadFailure || attempt == DOWNLOAD_ATTEMPTS {
                    return Err(error);
                }
                tracing::warn!(
                    attempt,
                    error = %error,
                    "runtime install attempt failed with a download error"
                );
                last_error = Some(error);
                sleep(Duration::from_secs(2u64.pow(attempt)));
            }
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => Err(RuntimeErrorCode::DownloadFailure
            .err("runtime installation failed without a captured error")),
    }
}

fn install_once(config: &RuntimeConfig, worker_script: &[u8]) -> Result<RuntimePaths> {
    install_candidate(config, worker_script, None)
}

fn install_candidate(
    config: &RuntimeConfig,
    worker_script: &[u8],
    online_from: Option<&str>,
) -> Result<RuntimePaths> {
    validate_config(config)?;
    let root = install_root(&config.libs_dir)?;
    let destination = root.join("runtime");
    let original = inspect_directory(&destination, &root)?;
    inspect_directory(&root.join("staging"), &root)?;
    let worker_hash = sha256_hex(worker_script);
    let previous = read_manifest(&destination).ok();
    let recorded = previous.as_ref().and_then(|value| {
        (value["schema_version"] == MANIFEST_SCHEMA_VERSION)
            .then(|| serde_json::from_value::<RuntimePlan>(value["plan"].clone()).ok())
            .flatten()
    });
    // Live reuse needs no metadata request. Explicit source plans still check pins.
    let mut plan = if config.plan_path.is_some() {
        resolve_plan(config)?
    } else if let Some(recorded) = recorded.as_ref().filter(|plan| {
        plan.yt_dlp_version == config.yt_dlp_version && plan.python_request == config.python_request
    }) {
        recorded.clone()
    } else {
        resolve_plan(config)?
    };
    plan.uv_path = config.uv_path.clone();
    let mut preferred_python = None;
    if let Some(recorded) = recorded.as_ref() {
        if recorded.python_request == plan.python_request {
            preferred_python = preferred_base_python(&root, recorded);
        }
        if request_identity(&plan) == request_identity(recorded) {
            plan.environment = recorded.environment.clone();
            let runtime_id = derive_runtime_id(&plan, &worker_hash)?;
            match validate_runtime(&root, &destination, &plan, &runtime_id, &worker_hash, None) {
                Ok(paths) => {
                    tracing::info!(runtime_id = %runtime_id, "runtime_reused");
                    return Ok(paths);
                }
                Err(error) if error.code == RuntimeErrorCode::IntegrityFailure => {
                    tracing::info!(reason = %error, "runtime_reinstall_required");
                }
                Err(error) => return Err(error),
            }
        }
    }
    tracing::info!("runtime_reinstall_required");
    let mut staging = OwnedStaging::create(&root)?;
    let result = (|| {
        prepare_staging(&staging.path, &plan, worker_script)?;
        prepare_environment(&root, &staging.path, &plan, preferred_python.as_deref())?;
        plan.environment = probe_environment(&root, &staging.path, &plan.yt_dlp_version)?;
        let runtime_id = derive_runtime_id(&plan, &worker_hash)?;
        let persisted_from = previous.as_ref().and_then(|manifest| {
            (manifest["plan"]["yt_dlp_version"].as_str() == Some(&config.yt_dlp_version))
                .then(|| manifest["online_update_from"].as_str())
                .flatten()
        });
        write_manifest(
            &staging.path,
            &plan,
            &runtime_id,
            &worker_hash,
            online_from.or(persisted_from),
        )?;
        sync_directory(&staging.path, "candidate-sync", "old-or-absent")?;
        validate_runtime(
            &root,
            &staging.path,
            &plan,
            &runtime_id,
            &worker_hash,
            Some(&plan.environment),
        )?;
        if online_from.is_some() {
            // Only the HTTP update coordinator may enter this path, after all
            // consumers have stopped. Keep the old tree until worker startup.
            let backup = root.join("update-backup");
            if inspect_directory(&backup, &root)?.is_some() {
                return Err(publish_error("backup", "old", "unfinished update exists"));
            }
            if inspect_directory(&destination, &root)?.as_ref() != original.as_ref() {
                return Err(publish_error("backup", "unknown", "runtime changed"));
            }
            fs::rename(&destination, &backup).map_err(|e| publish_error("backup", "old", e))?;
            sync_directory(&root, "backup-sync", "backup")?;
        }
        publish(
            &mut staging,
            &destination,
            if online_from.is_some() {
                None
            } else {
                original.as_ref()
            },
            &plan,
            &runtime_id,
            &worker_hash,
        )
    })();
    match result {
        Ok(paths) => Ok(paths),
        Err(error) => {
            if !error.cleanup_safe {
                return Err(
                    staging.cleanup_error(&error, "writer quiescence is unknown; preserved")
                );
            }
            if let Err(cleanup) = staging.cleanup() {
                return Err(staging.cleanup_error(&error, &cleanup));
            }
            Err(error)
        }
    }
}

/// Result emitted by the supervised installer subprocess, before activation.
#[derive(Serialize, Deserialize)]
pub struct OnlineUpdate {
    pub previous_version: String,
    pub version: String,
    pub paths: RuntimePaths,
}

/// A completed online update follows the same deployment pin across restarts.
/// Changing the configured pin explicitly starts a new selection instead.
pub fn persisted_config(mut config: RuntimeConfig) -> RuntimeConfig {
    if config.plan_path.is_none() {
        if let Ok(manifest) = read_manifest(&config.libs_dir.join("runtime")) {
            if manifest["online_update_from"].as_str() == Some(&config.yt_dlp_version) {
                if let Some(version) = manifest["plan"]["yt_dlp_version"].as_str() {
                    if config.worker_yt_dlp_version.as_deref() == Some(&config.yt_dlp_version) {
                        config.worker_yt_dlp_version = Some(version.to_owned());
                    }
                    config.yt_dlp_version = version.to_owned();
                }
            }
        }
    }
    config
}

pub(crate) fn stable_version(value: &str) -> Result<(u32, u32, u32)> {
    let parts: Vec<_> = value.split('.').map(str::parse::<u32>).collect();
    match parts.as_slice() {
        [Ok(year), Ok(month), Ok(day)]
            if *year >= 2000 && (1..=12).contains(month) && (1..=31).contains(day) =>
        {
            Ok((*year, *month, *day))
        }
        _ => Err(RuntimeErrorCode::ResolveFailure.err("invalid stable yt-dlp version")),
    }
}

/// Fetches the latest stable yt-dlp version triple from PyPI.
fn fetch_latest_pypi_version() -> Result<(u32, u32, u32)> {
    let metadata = curl_to_memory("https://pypi.org/pypi/yt-dlp/json", 4 * 1024 * 1024)?;
    let metadata = parse_json(&metadata, "PyPI yt-dlp metadata")?;
    stable_version(required_string(&metadata["info"], "version")?)
}

/// Runs only in the installer subprocess; no active worker may use runtime/.
pub async fn prepare_online_update(config: RuntimeConfig) -> Result<OnlineUpdate> {
    tokio::task::spawn_blocking(move || {
        validate_config(&config)?;
        if config.plan_path.is_some() {
            return Err(RuntimeErrorCode::ConfigInvalid
                .err("online updates require official sources; remove RUNTIME_PLAN first"));
        }
        let root = install_root(&config.libs_dir)?;
        let previous = read_manifest(&root.join("runtime"))?;
        let previous_version = required_string(&previous["plan"], "yt_dlp_version")?.to_owned();
        let latest = fetch_latest_pypi_version()?;
        let current = stable_version(&previous_version)?;
        let version = if latest > current {
            format!("{:04}.{:02}.{:02}", latest.0, latest.1, latest.2)
        } else {
            previous_version.clone()
        };
        let mut target = config.clone();
        target.yt_dlp_version = version.clone();
        if target.worker_yt_dlp_version.is_some() {
            target.worker_yt_dlp_version = Some(version.clone());
        }
        let paths = install_candidate(&target, WORKER_SCRIPT, Some(&config.yt_dlp_version))?;
        Ok(OnlineUpdate {
            previous_version,
            version,
            paths,
        })
    })
    .await
    .map_err(|e| RuntimeErrorCode::StagingFailure.err(e))?
}

/// Offline-comparable summary of the installed runtime against PyPI's latest
/// stable yt-dlp release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineUpdateCheck {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
}

fn check_online_update_blocking(config: &RuntimeConfig) -> Result<OnlineUpdateCheck> {
    validate_config(config)?;
    if config.plan_path.is_some() {
        return Err(RuntimeErrorCode::ConfigInvalid
            .err("online update checks require official sources; remove RUNTIME_PLAN first"));
    }
    let root = install_root(&config.libs_dir)?;
    let manifest = read_manifest(&root.join("runtime"))?;
    let current_version = required_string(&manifest["plan"], "yt_dlp_version")?.to_owned();
    let latest = fetch_latest_pypi_version()?;
    let update_available = latest > stable_version(&current_version)?;
    Ok(OnlineUpdateCheck {
        current_version,
        latest_version: format!("{:04}.{:02}.{:02}", latest.0, latest.1, latest.2),
        update_available,
    })
}

/// Reports whether a newer stable yt-dlp release exists on PyPI without
/// touching the installed runtime.
pub async fn check_online_update(config: RuntimeConfig) -> Result<OnlineUpdateCheck> {
    tokio::task::spawn_blocking(move || check_online_update_blocking(&config))
        .await
        .map_err(|e| RuntimeErrorCode::StagingFailure.err(e))?
}

/// Roll back an unacknowledged update, including one interrupted by service death.
/// The private root remains exclusive to one wrapper instance.
pub fn recover_online_update(libs_dir: &Path) -> Result<()> {
    let root = install_root(libs_dir)?;
    let backup = root.join("update-backup");
    if inspect_directory(&backup, &root)?.is_none() {
        return Ok(());
    }
    // Never remove a candidate unless a complete previous manifest exists.
    read_manifest(&backup)?;
    let destination = root.join("runtime");
    if inspect_directory(&destination, &root)?.is_some() {
        remove_tree_entry(&destination, &root)
            .map_err(|e| publish_error("rollback-remove", "backup", e))?;
    }
    fs::rename(&backup, &destination)
        .map_err(|e| publish_error("rollback-restore", "backup", e))?;
    sync_directory(&root, "rollback-sync", "old")
}

pub fn finish_online_update(libs_dir: &Path) -> Result<()> {
    let root = install_root(libs_dir)?;
    let backup = root.join("update-backup");
    if inspect_directory(&backup, &root)?.is_some() {
        // Rename is the commit point. A crash during deletion must not turn a
        // partially deleted old tree into a rollback source on the next boot.
        // A leftover tree from a previous update's failed cleanup (or a same-PID
        // rerun) must not wedge the commit: allocate a collision-free unique
        // sibling instead of a static per-PID name (design.md section 4.6).
        let retired = unique_retired_path(&root);
        fs::rename(&backup, &retired)
            .map_err(|e| publish_error("update-commit", "candidate", e))?;
        if let Err(error) = sync_directory(&root, "update-commit-sync", "candidate") {
            fs::rename(&retired, &backup)
                .map_err(|e| publish_error("update-commit-restore", "unknown", e))?;
            return Err(error);
        }
        if let Err(error) = remove_tree_entry(&retired, &root) {
            tracing::warn!(path = %retired.display(), %error, "updated runtime active; retired runtime cleanup failed");
            // The next online update picks a fresh unique name and succeeds
            // cleanly; the leftover tree is not a rollback source.
        }
    }
    Ok(())
}

/// Allocates a collision-free `update-retired-{pid}-{seq}` sibling inside
/// `root`: an atomic process-local counter plus the PID, looping while the
/// candidate exists (bounded so a pathological directory cannot spin
/// forever) (design.md section 4.6).
fn unique_retired_path(root: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..1024 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = root.join(format!("update-retired-{pid}-{seq}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    root.join(format!("update-retired-{pid}-overflow"))
}

fn validate_config(config: &RuntimeConfig) -> Result<()> {
    if config.yt_dlp_version.trim().is_empty() {
        return Err(RuntimeErrorCode::ConfigInvalid.err("runtime yt-dlp version must not be empty"));
    }
    if config.python_release_tag.is_some() {
        return Err(RuntimeErrorCode::ConfigInvalid.err("--runtime-python-release / RUNTIME_PYTHON_RELEASE is no longer supported; remove it and use --runtime-python (a uv Python request), not a PBS release tag"));
    }
    if config
        .python_request
        .as_ref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(RuntimeErrorCode::ConfigInvalid.err("runtime Python request must not be empty"));
    }
    if let Some(worker_version) = config.worker_yt_dlp_version.as_deref() {
        if worker_version != config.yt_dlp_version {
            return Err(RuntimeErrorCode::VersionMismatch.err(format!(
                "worker yt-dlp version {} does not match runtime version {}",
                worker_version, config.yt_dlp_version
            )));
        }
    }
    Ok(())
}

fn resolve_plan(config: &RuntimeConfig) -> Result<RuntimePlan> {
    match config.plan_path.as_deref() {
        Some(path) => resolve_plan_file(path, config),
        None => resolve_live_plan(config),
    }
}

fn resolve_plan_file(path: &Path, config: &RuntimeConfig) -> Result<RuntimePlan> {
    let value: JsonValue = serde_json::from_slice(&fs::read(path).map_err(|error| {
        RuntimeErrorCode::ConfigInvalid.err(format!("read plan {}: {error}", path.display()))
    })?)
    .map_err(|error| RuntimeErrorCode::ConfigInvalid.err(error))?;
    if value["schema_version"] != MANIFEST_SCHEMA_VERSION || value.get("python").is_some() {
        return Err(RuntimeErrorCode::ConfigInvalid.err("runtime plan must use schema_version 2 without legacy python/PBS fields; retain the binary pin, optionally pin a wheel, and use --runtime-python plus uv-managed Python (or an externally provisioned interpreter)"));
    }
    if required_string(&value, "yt_dlp")? != config.yt_dlp_version {
        return Err(RuntimeErrorCode::ConfigInvalid
            .err("runtime plan yt_dlp does not match configured version"));
    }
    let entries = value["artifacts"]
        .as_array()
        .ok_or_else(|| RuntimeErrorCode::ConfigInvalid.err("plan requires artifacts array"))?;
    let mut artifacts = Vec::new();
    for entry in entries {
        let name = required_string(entry, "name")?;
        let kind = if Some(name) == binary_asset_name() {
            ArtifactKind::Binary
        } else if name == format!("yt_dlp-{}-py3-none-any.whl", config.yt_dlp_version) {
            ArtifactKind::Wheel
        } else {
            return Err(RuntimeErrorCode::ConfigInvalid.err(format!(
                "unsupported plan artifact {name}; PBS archives are no longer accepted"
            )));
        };
        let url = required_string(entry, "url")?;
        let sha256 = required_string(entry, "sha256")?;
        if !is_sha256_hex(sha256) || !(url.starts_with("https://") || url.starts_with("file://")) {
            return Err(RuntimeErrorCode::ConfigInvalid
                .err("artifact requires SHA-256 and https:// or file:// URL"));
        }
        if artifacts
            .iter()
            .any(|artifact: &ResolvedArtifact| artifact.kind == kind)
        {
            return Err(RuntimeErrorCode::ConfigInvalid.err("duplicate plan artifact kind"));
        }
        artifacts.push(ResolvedArtifact {
            name: name.into(),
            kind,
            source: if kind == ArtifactKind::Binary {
                SourceChannel::GithubRelease
            } else {
                SourceChannel::PyPI
            },
            resolved_tag: config.yt_dlp_version.clone(),
            url: url.into(),
            sha256: sha256.to_ascii_lowercase(),
        });
    }
    artifacts.sort_by_key(|artifact| {
        if artifact.kind == ArtifactKind::Binary {
            0
        } else {
            1
        }
    });
    let mut plan = new_plan(config, artifacts);
    plan.artifact(ArtifactKind::Binary)?;
    plan.offline = value
        .get("offline")
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| RuntimeErrorCode::ConfigInvalid.err("offline must be boolean"))
        })
        .transpose()?
        .unwrap_or(false);
    plan.wheelhouse = value
        .get("wheelhouse")
        .map(|_| required_string(&value, "wheelhouse").map(PathBuf::from))
        .transpose()?;
    if let Some(wheelhouse) = &plan.wheelhouse {
        if !wheelhouse.is_absolute() {
            return Err(RuntimeErrorCode::ConfigInvalid
                .err("wheelhouse must be an absolute directory path"));
        }
    }
    Ok(plan)
}

fn new_plan(config: &RuntimeConfig, artifacts: Vec<ResolvedArtifact>) -> RuntimePlan {
    RuntimePlan {
        yt_dlp_version: config.yt_dlp_version.clone(),
        python_request: config.python_request.clone(),
        artifacts,
        offline: false,
        wheelhouse: None,
        environment: JsonValue::Null,
        uv_path: config.uv_path.clone(),
    }
}

fn resolve_live_plan(config: &RuntimeConfig) -> Result<RuntimePlan> {
    let binary_name = binary_asset_name()
        .ok_or_else(|| RuntimeErrorCode::ConfigInvalid.err("unsupported yt-dlp binary platform"))?;
    // The version and platform asset are already known; avoid the anonymous API quota.
    let release_url = format!(
        "https://github.com/yt-dlp/yt-dlp/releases/download/{}",
        config.yt_dlp_version
    );
    let sums = curl_to_memory(&format!("{release_url}/SHA2-256SUMS"), 8 * 1024 * 1024).map_err(
        |mut error| {
            if error.code == RuntimeErrorCode::DownloadFailure && error.http_status == Some(404) {
                error.code = RuntimeErrorCode::ResolveFailure;
                error.message = format!("SHA2-256SUMS is missing: {}", error.message);
            }
            error
        },
    )?;
    let binary = ResolvedArtifact {
        name: binary_name.to_owned(),
        kind: ArtifactKind::Binary,
        source: SourceChannel::GithubRelease,
        resolved_tag: config.yt_dlp_version.clone(),
        url: format!("{release_url}/{binary_name}"),
        sha256: parse_sums_sha256(&sums, binary_name)?,
    };
    Ok(new_plan(config, vec![binary]))
}

fn parse_sums_sha256(body: &[u8], asset_name: &str) -> Result<String> {
    let text = std::str::from_utf8(body).map_err(|error| {
        RuntimeErrorCode::ResolveFailure.err(format!("SHA2-256SUMS is not UTF-8: {error}"))
    })?;
    let mut digest = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        if name.strip_prefix('*').unwrap_or(name) != asset_name {
            continue;
        }
        if !is_sha256_hex(hash) || parts.next().is_some() || digest.is_some() {
            return Err(RuntimeErrorCode::ResolveFailure.err(format!(
                "SHA2-256SUMS has an invalid or ambiguous entry for {asset_name}"
            )));
        }
        digest = Some(hash.to_ascii_lowercase());
    }
    digest.ok_or_else(|| {
        RuntimeErrorCode::ResolveFailure
            .err(format!("SHA2-256SUMS has no usable entry for {asset_name}"))
    })
}

fn request_identity(plan: &RuntimePlan) -> JsonValue {
    json!({
        "yt_dlp": plan.yt_dlp_version,
        "python_request": plan.python_request,
        "offline": plan.offline,
        "wheelhouse": plan.wheelhouse,
        "artifacts": plan.artifacts.iter().map(artifact_identity_json).collect::<Vec<_>>(),
    })
}

fn derive_runtime_id(plan: &RuntimePlan, worker_hash: &str) -> Result<String> {
    let identity = json!({
        "schema_version": MANIFEST_SCHEMA_VERSION,
        "request": request_identity(plan),
        "python_requirement": python_requirement(&plan.yt_dlp_version),
        "environment": plan.environment,
        "worker_script_sha256": worker_hash,
    });
    let bytes = serde_json::to_vec(&identity)
        .map_err(|error| RuntimeErrorCode::ConfigInvalid.err(error))?;
    Ok(format!(
        "yt-dlp-{}-uv-{}",
        plan.yt_dlp_version,
        &sha256_hex(&bytes)[..16]
    ))
}

fn python_requirement(version: &str) -> String {
    format!("yt-dlp[default]=={version}")
}

fn artifact_identity_json(artifact: &ResolvedArtifact) -> JsonValue {
    json!({
        "name": artifact.name,
        "kind": artifact.kind.as_str(),
        "source": artifact.source.as_str(),
        "resolved_tag": artifact.resolved_tag,
        "sha256": artifact.sha256,
    })
}

fn validate_runtime(
    root: &Path,
    directory: &Path,
    plan: &RuntimePlan,
    runtime_id: &str,
    worker_hash: &str,
    pre_probed: Option<&JsonValue>,
) -> Result<RuntimePaths> {
    let manifest = read_manifest(directory)?;
    verify_manifest(&manifest, plan, runtime_id, worker_hash)?;
    for artifact in &plan.artifacts {
        let path = directory.join(ARTIFACTS_DIR).join(&artifact.name);
        verify_file(&path, &artifact.sha256)?;
    }
    let worker_path = directory.join("worker").join(WORKER_SCRIPT_NAME);
    verify_file(&worker_path, worker_hash)?;
    let binary_name = installed_binary_name();
    verify_file(
        &directory.join("bin").join(binary_name),
        &plan.artifact(ArtifactKind::Binary)?.sha256,
    )?;
    let mut paths = runtime_paths(directory, runtime_id, binary_name);
    verify_required_paths(directory, &paths)?;
    let observed = match pre_probed {
        Some(observed) => observed.clone(),
        None => probe_environment(root, directory, &plan.yt_dlp_version).map_err(|mut error| {
            if error.cleanup_safe {
                error.code = RuntimeErrorCode::IntegrityFailure;
            }
            error
        })?,
    };
    if observed != plan.environment {
        return Err(RuntimeErrorCode::IntegrityFailure
            .err("installed interpreter/distribution identity changed"));
    }
    paths.argument_schema =
        crate::arguments::ArgumentSchema::from_json(observed["argument_schema"].clone())
            .map_err(|error| RuntimeErrorCode::IntegrityFailure.err(error))?;
    paths.python_path_entries = observed["site_packages"]
        .as_array()
        .ok_or_else(|| RuntimeErrorCode::IntegrityFailure.err("probe omitted venv package paths"))?
        .iter()
        .map(|entry| {
            let relative = entry.as_str().ok_or_else(|| {
                RuntimeErrorCode::IntegrityFailure.err("invalid venv package path")
            })?;
            let path = directory.join(relative);
            if !path.starts_with(directory.join("python")) || !path.is_dir() {
                return Err(RuntimeErrorCode::IntegrityFailure
                    .err("venv package path escapes installation"));
            }
            Ok(path)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(paths)
}

fn verify_required_paths(directory: &Path, paths: &RuntimePaths) -> Result<()> {
    for path in [
        &paths.binary_path,
        &paths.worker_path,
        &directory.join("python/pyvenv.cfg"),
    ] {
        let resolved = fs::canonicalize(path)
            .map_err(|error| RuntimeErrorCode::IntegrityFailure.err(error))?;
        if !resolved.starts_with(directory) || !resolved.is_file() {
            return Err(RuntimeErrorCode::IntegrityFailure
                .err("required runtime file missing or escapes installation"));
        }
    }
    // The venv interpreter may link to a stable uv base outside runtime/.
    if !paths.python_path.is_file() {
        return Err(RuntimeErrorCode::IntegrityFailure.err("venv interpreter is missing"));
    }
    Ok(())
}

fn read_manifest(directory: &Path) -> Result<JsonValue> {
    let path = directory.join(MANIFEST_NAME);
    let text = fs::read_to_string(&path).map_err(|error| {
        RuntimeErrorCode::IntegrityFailure.err(format!(
            "failed to read runtime manifest {}: {error}",
            path.display()
        ))
    })?;
    serde_json::from_str(&text).map_err(|error| {
        RuntimeErrorCode::IntegrityFailure.err(format!(
            "invalid runtime manifest {}: {error}",
            path.display()
        ))
    })
}

fn verify_manifest(
    manifest: &JsonValue,
    plan: &RuntimePlan,
    runtime_id: &str,
    worker_hash: &str,
) -> Result<()> {
    if manifest.get("schema_version").and_then(JsonValue::as_i64) != Some(MANIFEST_SCHEMA_VERSION) {
        return Err(
            RuntimeErrorCode::IntegrityFailure.err("runtime manifest schema_version is not 2")
        );
    }
    if manifest.get("runtime_id").and_then(JsonValue::as_str) != Some(runtime_id) {
        return Err(RuntimeErrorCode::IntegrityFailure
            .err("runtime manifest runtime_id does not match the requested identity"));
    }
    let expected_platform = json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    });
    if manifest.get("platform") != Some(&expected_platform) {
        return Err(RuntimeErrorCode::IntegrityFailure
            .err("runtime manifest platform does not match this host"));
    }
    let recorded: RuntimePlan = serde_json::from_value(manifest["plan"].clone())
        .map_err(|error| RuntimeErrorCode::IntegrityFailure.err(error))?;
    if request_identity(&recorded) != request_identity(plan)
        || recorded.environment != plan.environment
    {
        return Err(RuntimeErrorCode::IntegrityFailure
            .err("runtime manifest plan does not match requested runtime"));
    }
    if manifest
        .get("worker_script_sha256")
        .and_then(JsonValue::as_str)
        != Some(worker_hash)
    {
        return Err(RuntimeErrorCode::IntegrityFailure
            .err("runtime manifest worker script hash does not match this build"));
    }
    let artifacts = manifest
        .get("artifacts")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| {
            RuntimeErrorCode::IntegrityFailure.err("runtime manifest has no artifacts array")
        })?;
    if artifacts.len() != plan.artifacts.len() {
        return Err(RuntimeErrorCode::IntegrityFailure
            .err("runtime manifest artifact count does not match the requested runtime"));
    }
    for artifact in &plan.artifacts {
        let entry = artifacts
            .iter()
            .find(|entry| {
                entry.get("name").and_then(JsonValue::as_str) == Some(artifact.name.as_str())
            })
            .ok_or_else(|| {
                RuntimeErrorCode::IntegrityFailure.err(format!(
                    "runtime manifest has no artifact {}",
                    artifact.name
                ))
            })?;
        let expected = artifact_identity_json(artifact);
        if !artifact_entry_matches(entry, &expected) {
            return Err(RuntimeErrorCode::IntegrityFailure.err(format!(
                "runtime manifest artifact {} does not match",
                artifact.name
            )));
        }
    }
    Ok(())
}

fn artifact_entry_matches(entry: &JsonValue, expected: &JsonValue) -> bool {
    ["name", "kind", "source", "resolved_tag", "sha256"]
        .iter()
        .all(|key| entry.get(key) == expected.get(key))
}

fn runtime_paths(directory: &Path, runtime_id: &str, binary_name: &str) -> RuntimePaths {
    let python_path = if cfg!(windows) {
        directory.join("python").join("Scripts").join("python.exe")
    } else {
        directory.join("python").join("bin").join("python")
    };
    RuntimePaths {
        binary_path: directory.join("bin").join(binary_name),
        python_path,
        worker_path: directory.join("worker").join(WORKER_SCRIPT_NAME),
        python_path_entries: Vec::new(),
        runtime_id: runtime_id.to_owned(),
        argument_schema: crate::arguments::ArgumentSchema::default(),
    }
}

#[derive(Debug, PartialEq)]
struct DirectoryIdentity {
    created: Option<std::time::SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

#[derive(Debug, PartialEq)]
struct DirectoryState {
    identity: DirectoryIdentity,
    modified: Option<std::time::SystemTime>,
}

fn directory_state(metadata: &fs::Metadata) -> DirectoryState {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    DirectoryState {
        identity: DirectoryIdentity {
            created: metadata.created().ok(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        },
        modified: metadata.modified().ok(),
    }
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn same_filesystem(metadata: &fs::Metadata, parent: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(metadata.dev() == fs::metadata(parent)?.dev())
    }
    #[cfg(not(unix))]
    {
        // Windows volume mount points are rejected as reparse points.
        let _ = (metadata, parent);
        Ok(true)
    }
}

fn publish_error(phase: &str, state: &str, detail: impl fmt::Display) -> RuntimeInstallError {
    RuntimeErrorCode::PublishFailure.err(format!("phase={phase} runtime_state={state}: {detail}"))
}

fn install_root(path: &Path) -> Result<PathBuf> {
    fs::create_dir_all(path).map_err(|error| publish_error("root", "unknown", error))?;
    let root = fs::canonicalize(path).map_err(|error| publish_error("root", "unknown", error))?;
    let metadata =
        fs::symlink_metadata(&root).map_err(|error| publish_error("root", "unknown", error))?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err(publish_error(
            "root",
            "unknown",
            "libs-dir is not an ordinary directory",
        ));
    }
    Ok(root)
}

fn inspect_directory(path: &Path, parent: &Path) -> Result<Option<DirectoryState>> {
    if path.parent() != Some(parent) {
        return Err(publish_error(
            "layout",
            "unknown",
            "directory escapes its expected parent",
        ));
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(publish_error("layout", "unknown", error)),
    };
    if !metadata.is_dir()
        || is_link(&metadata)
        || !same_filesystem(&metadata, parent)
            .map_err(|error| publish_error("layout", "unknown", error))?
        || fs::canonicalize(path).map_err(|error| publish_error("layout", "unknown", error))?
            != path
    {
        return Err(publish_error(
            "layout",
            "unknown",
            format!("unsafe directory {}", path.display()),
        ));
    }
    Ok(Some(directory_state(&metadata)))
}

// This guard is an invocation-local creation record, not a cross-boot marker.
// No Drop deletion: panic/uncertain child liveness must preserve the work.
struct OwnedStaging {
    root: PathBuf,
    root_identity: DirectoryIdentity,
    parent_identity: DirectoryIdentity,
    path: PathBuf,
    identity: DirectoryIdentity,
    published: bool,
}

impl OwnedStaging {
    fn create(root: &Path) -> Result<Self> {
        let parent = root.join("staging");
        let result = (|| {
            if inspect_directory(&parent, root)?.is_none() {
                fs::create_dir(&parent)
                    .map_err(|error| publish_error("staging-create", "old-or-absent", error))?;
            }
            let parent_state = inspect_directory(&parent, root)?.ok_or_else(|| {
                publish_error("staging-create", "unknown", "staging root disappeared")
            })?;
            let root_identity = directory_state(
                &fs::symlink_metadata(root)
                    .map_err(|error| publish_error("staging-create", "unknown", error))?,
            )
            .identity;
            let path = tempfile::Builder::new()
                .prefix("runtime-")
                .tempdir_in(&parent)
                .map_err(|error| publish_error("staging-create", "old-or-absent", error))?
                .keep();
            let identity = inspect_directory(&path, &parent)?
                .ok_or_else(|| {
                    publish_error(
                        "staging-create",
                        "unknown",
                        format!("created staging disappeared: {}", path.display()),
                    )
                })?
                .identity;
            Ok(Self {
                root: root.to_owned(),
                root_identity,
                parent_identity: parent_state.identity,
                path,
                identity,
                published: false,
            })
        })();
        result.map_err(|error: RuntimeInstallError| RuntimeErrorCode::StagingFailure.err(error))
    }

    fn recheck(&self) -> Result<()> {
        let metadata = fs::symlink_metadata(&self.root)
            .map_err(|error| publish_error("ownership", "unknown", error))?;
        if is_link(&metadata) || directory_state(&metadata).identity != self.root_identity {
            return Err(publish_error("ownership", "unknown", "libs root changed"));
        }
        let parent = self.root.join("staging");
        if inspect_directory(&parent, &self.root)?
            .map(|state| state.identity)
            .as_ref()
            != Some(&self.parent_identity)
            || inspect_directory(&self.path, &parent)?
                .map(|state| state.identity)
                .as_ref()
                != Some(&self.identity)
        {
            return Err(publish_error(
                "ownership",
                "unknown",
                "staging ownership/containment changed",
            ));
        }
        Ok(())
    }

    fn cleanup(&self) -> Result<()> {
        if self.published {
            return Ok(());
        }
        self.recheck()?;
        #[cfg(test)]
        tests::io_fault("cleanup").map_err(|error| RuntimeErrorCode::StagingFailure.err(error))?;
        remove_tree_entry(&self.path, &self.root.join("staging"))
            .map_err(|error| RuntimeErrorCode::StagingFailure.err(error))
    }

    fn cleanup_error(
        &self,
        primary: &RuntimeInstallError,
        detail: impl fmt::Display,
    ) -> RuntimeInstallError {
        let error = RuntimeErrorCode::StagingFailure.err(format!(
            "phase=cleanup path={} primary=[{primary}]: {detail}",
            self.path.display()
        ));
        tracing::error!(error = %error, "runtime staging cleanup failed");
        error
    }
}

fn remove_tree_entry(path: &Path, parent: &Path) -> std::io::Result<()> {
    if path.parent() != Some(parent) {
        return Err(std::io::Error::other("removal escapes expected parent"));
    }
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x10 != 0 {
                return fs::remove_dir(path);
            }
        }
        return fs::remove_file(path);
    }
    if metadata.is_dir() {
        if !same_filesystem(&metadata, parent)? || fs::canonicalize(path)? != path {
            return Err(std::io::Error::other("unsafe directory during removal"));
        }
        for entry in fs::read_dir(path)? {
            remove_tree_entry(&entry?.path(), path)?;
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

fn create_staging_subdir(staging: &Path, name: &str) -> Result<PathBuf> {
    let dir = staging.join(name);
    fs::create_dir_all(&dir).map_err(|error| {
        RuntimeErrorCode::StagingFailure.err(format!(
            "failed to create {name} staging directory: {error}"
        ))
    })?;
    Ok(dir)
}

fn prepare_staging(staging: &Path, plan: &RuntimePlan, worker_script: &[u8]) -> Result<()> {
    let artifacts_dir = create_staging_subdir(staging, ARTIFACTS_DIR)?;
    for artifact in &plan.artifacts {
        let destination = artifacts_dir.join(&artifact.name);
        fetch_to_file(artifact, &destination)?;
        verify_file(&destination, &artifact.sha256)?;
    }

    let binary = plan.artifact(ArtifactKind::Binary)?;
    let bin_dir = create_staging_subdir(staging, "bin")?;
    let binary_path = bin_dir.join(installed_binary_name());
    copy_and_verify(
        &artifacts_dir.join(&binary.name),
        &binary_path,
        &binary.sha256,
    )?;

    let worker_dir = create_staging_subdir(staging, "worker")?;
    let worker_path = worker_dir.join(WORKER_SCRIPT_NAME);
    fs::write(&worker_path, worker_script).map_err(|error| {
        RuntimeErrorCode::StagingFailure.err(format!("failed to copy worker script: {error}"))
    })?;
    verify_file(&worker_path, &sha256_hex(worker_script))?;

    set_executable(&binary_path)?;
    Ok(())
}

fn uv_command(root: &Path, plan: &RuntimePlan) -> Command {
    let mut command = Command::new(&plan.uv_path);
    // Ambient uv flags must not weaken dependency resolution or redirect writes.
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("UV_")
        {
            command.env_remove(key);
        }
    }
    command
        .args(["--no-config", "--no-progress", "--color", "never"])
        .env_remove("VIRTUAL_ENV")
        .env_remove("CONDA_PREFIX")
        .env_remove("PYTHONPATH")
        .env_remove("PYTHONHOME")
        .env("UV_PYTHON_INSTALL_DIR", root.join("uv-python"))
        .env("UV_CACHE_DIR", root.join("uv-cache"))
        .current_dir(root);
    if plan.offline {
        command.arg("--offline");
    }
    command
}

fn run_uv(command: Command) -> Result<()> {
    let output = command_output(
        command,
        RuntimeErrorCode::UvMissing,
        RuntimeErrorCode::EnvironmentFailure,
    )?;
    if !output.status.success() {
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        let diagnostic: String = diagnostic.chars().take(8192).collect();
        return Err(RuntimeErrorCode::EnvironmentFailure.err(format!("uv failed with exit status {:?}: {diagnostic}; check the explicit yt-dlp pin, offline inputs and --runtime-python compatibility. uv does not search alternative Python versions to satisfy package requirements; no automatic fallback was attempted", output.status.code())));
    }
    Ok(())
}

fn prepare_environment(
    root: &Path,
    staging: &Path,
    plan: &RuntimePlan,
    preferred: Option<&Path>,
) -> Result<()> {
    for name in ["uv-python", "uv-cache"] {
        let path = root.join(name);
        if inspect_directory(&path, root)?.is_none() {
            fs::create_dir(&path).map_err(|error| RuntimeErrorCode::StagingFailure.err(error))?;
        }
        inspect_directory(&path, root)?;
    }
    let mut venv = uv_command(root, plan);
    venv.args(["venv", "--no-project", "--relocatable"]);
    if let Some(preferred) = preferred {
        venv.arg("--python")
            .arg(preferred)
            .arg("--no-python-downloads");
    } else if let Some(request) = &plan.python_request {
        venv.arg("--python").arg(request);
    } else {
        // uv owns the default interpreter policy. This is not a dependency solver.
        venv.arg("--managed-python").args(["--python", "cpython"]);
    }
    venv.arg(staging.join("python"));
    run_uv(venv)?;
    let python = runtime_paths(staging, "", installed_binary_name()).python_path;
    let mut install = uv_command(root, plan);
    install
        .args(["pip", "install", "--python"])
        .arg(&python)
        .args(["--no-python-downloads", "--no-build", "--link-mode", "copy"])
        .arg(python_requirement(&plan.yt_dlp_version));
    if let Some(wheel) = plan
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == ArtifactKind::Wheel)
    {
        install.arg(staging.join(ARTIFACTS_DIR).join(&wheel.name));
    }
    if plan.offline {
        install.arg("--no-index");
    }
    if let Some(wheelhouse) = &plan.wheelhouse {
        install.arg("--find-links").arg(wheelhouse);
    }
    run_uv(install)?;
    let mut check = uv_command(root, plan);
    check.args(["pip", "check", "--python"]).arg(python);
    run_uv(check)
}

/// Pure-Rust mirror of `worker/probe_environment.py:30-35`: the recorded base
/// interpreter and prefix must exist and canonicalize strictly outside the
/// replaceable `runtime/` and `staging/` trees. Zero Python subprocess spawn.
fn preferred_base_python(root: &Path, recorded: &RuntimePlan) -> Option<PathBuf> {
    let base_executable = recorded.environment["base_executable"].as_str()?;
    let base_prefix = recorded.environment["base_prefix"].as_str()?;
    let executable = PathBuf::from(base_executable);
    if !executable.is_file() {
        return None;
    }
    let forbidden = [root.join("runtime"), root.join("staging")];
    let executable_path = fs::canonicalize(&executable).ok()?;
    let prefix_path = fs::canonicalize(base_prefix).ok()?;
    if forbidden
        .iter()
        .any(|tree| executable_path.starts_with(tree) || prefix_path.starts_with(tree))
    {
        return None;
    }
    Some(executable)
}

fn probe_environment(root: &Path, directory: &Path, version: &str) -> Result<JsonValue> {
    let python = runtime_paths(directory, "", installed_binary_name()).python_path;
    let mut command = Command::new(python);
    command
        .args(["-I", "-B", "-c", ENVIRONMENT_PROBE])
        .arg(directory)
        .arg(version)
        .arg(root);
    let output = command_output(
        command,
        RuntimeErrorCode::EnvironmentFailure,
        RuntimeErrorCode::EnvironmentFailure,
    )?;
    if !output.status.success() {
        return Err(RuntimeErrorCode::EnvironmentFailure.err(format!(
            "Python environment probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let value = parse_json(&output.stdout, "Python environment probe")?;
    for key in [
        "implementation",
        "python_version",
        "base_executable",
        "base_prefix",
        "interpreter_sha256",
        "yt_dlp_module_version",
        "yt_dlp_distribution_version",
    ] {
        required_string(&value, key)?;
    }
    if !value["packages"].is_array() {
        return Err(
            RuntimeErrorCode::EnvironmentFailure.err("probe omitted installed distributions")
        );
    }
    Ok(value)
}

fn fetch_to_file(artifact: &ResolvedArtifact, destination: &Path) -> Result<()> {
    let source = source_path(&artifact.url)?;
    match source {
        Source::Local(path) => {
            fs::copy(&path, destination).map_err(|error| {
                RuntimeErrorCode::DownloadFailure.err(format!(
                    "failed to copy artifact {}: {error}",
                    artifact.name
                ))
            })?;
        }
        Source::Url(url) => {
            curl_to_file(&url, destination).map_err(|mut error| {
                error.message = format!("artifact={}: {}", artifact.name, error.message);
                error
            })?;
        }
    }
    let metadata = fs::metadata(destination).map_err(|error| {
        RuntimeErrorCode::DownloadFailure.err(format!(
            "failed to stat artifact {}: {error}",
            artifact.name
        ))
    })?;
    if metadata.len() > DEFAULT_MAX_ARTIFACT_BYTES {
        return Err(RuntimeErrorCode::DownloadFailure
            .err(format!("artifact {} exceeds the size limit", artifact.name)));
    }
    Ok(())
}

enum Source {
    Local(PathBuf),
    Url(String),
}

fn source_path(url: &str) -> Result<Source> {
    if let Some(rest) = url.strip_prefix("file://") {
        let rest = if cfg!(windows) {
            rest.strip_prefix('/').unwrap_or(rest)
        } else {
            rest
        };
        return Ok(Source::Local(PathBuf::from(rest)));
    }
    Ok(Source::Url(url.to_owned()))
}

fn curl_to_file(url: &str, destination: &Path) -> Result<()> {
    let program = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut command = Command::new(program);
    command
        .args([
            "-fsSL",
            "--retry",
            "0",
            "--max-time",
            &DEFAULT_DOWNLOAD_TIMEOUT.as_secs().to_string(),
            "--max-filesize",
            &DEFAULT_MAX_ARTIFACT_BYTES.to_string(),
            "-o",
        ])
        .arg(destination)
        .arg(url);
    run_command(
        command,
        RuntimeErrorCode::CurlMissing,
        RuntimeErrorCode::DownloadFailure,
    )?;
    Ok(())
}

fn curl_to_memory(url: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let program = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut command = Command::new(program);
    command
        .args([
            "-fsSL",
            "--retry",
            "0",
            "--max-time",
            &DEFAULT_DOWNLOAD_TIMEOUT.as_secs().to_string(),
            "--max-filesize",
            &max_bytes.to_string(),
            "--write-out",
            "\n%{http_code}",
        ])
        .arg(url);
    let basename = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .split_once("://")
        .and_then(|(_, host_path)| host_path.split_once('/'))
        .map(|(_, path)| path.rsplit('/').next().unwrap_or("metadata"))
        .unwrap_or("metadata");
    let mut output = command_output(
        command,
        RuntimeErrorCode::CurlMissing,
        RuntimeErrorCode::DownloadFailure,
    )
    .map_err(|mut error| {
        error.message = format!("source={basename}: {}", error.message);
        error
    })?;
    // curl appends the final response status even with --fail. Only SUMS 404
    // is resolution exhaustion; other HTTP/transport errors remain retryable.
    let http_status = output
        .stdout
        .iter()
        .rposition(|byte| *byte == b'\n')
        .and_then(|index| {
            let status = std::str::from_utf8(&output.stdout[index + 1..])
                .ok()?
                .parse()
                .ok()?;
            output.stdout.truncate(index);
            Some(status)
        });
    if !output.status.success() {
        let mut error = command_failure(program, output.status, RuntimeErrorCode::DownloadFailure);
        error.http_status = http_status;
        error.message = format!(
            "source={basename}: {} http_status={http_status:?}",
            error.message
        );
        return Err(error);
    }
    if output.stdout.len() as u64 > max_bytes {
        return Err(RuntimeErrorCode::DownloadFailure.err(format!(
            "source={basename}: metadata exceeds size limit {max_bytes}"
        )));
    }
    Ok(output.stdout)
}

fn run_command(
    command: Command,
    missing_code: RuntimeErrorCode,
    failure_code: RuntimeErrorCode,
) -> Result<std::process::Output> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command_output(command, missing_code, failure_code)?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(command_failure(&program, output.status, failure_code))
    }
}

fn command_failure(
    program: &str,
    status: std::process::ExitStatus,
    code: RuntimeErrorCode,
) -> RuntimeInstallError {
    code.err(format!(
        "tool={} failed with exit status {:?}",
        program.trim_end_matches(".exe"),
        status.code()
    ))
}

fn command_output(
    mut command: Command,
    missing_code: RuntimeErrorCode,
    failure_code: RuntimeErrorCode,
) -> Result<std::process::Output> {
    let program = command.get_program().to_string_lossy().into_owned();
    #[cfg(test)]
    if let Some(output) = tests::command_reply(&mut command) {
        return Ok(output);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| {
            let code = if error.kind() == std::io::ErrorKind::NotFound {
                missing_code
            } else {
                failure_code
            };
            code.err(format!(
                "tool={} failed to spawn: {error}",
                program.trim_end_matches(".exe")
            ))
        })?;
    // All successful collections await the child and its output reader. If
    // collection fails, liveness is uncertain: preserve staging, never retry.
    let output = child.wait_with_output();
    #[cfg(test)]
    let output = output.and_then(|output| tests::io_fault("child-wait").map(|()| output));
    let output = output.map_err(|error| {
        let mut error = RuntimeErrorCode::StagingFailure.err(format!(
            "failed to await {program}; quiescence unknown: {error}"
        ));
        error.cleanup_safe = false;
        error
    })?;
    Ok(output)
}

fn parse_json(bytes: &[u8], source: &'static str) -> Result<JsonValue> {
    serde_json::from_slice(bytes).map_err(|error| {
        RuntimeErrorCode::ResolveFailure
            .err(format!("invalid JSON response from {source}: {error}"))
    })
}

fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)
            .map_err(|error| {
                RuntimeErrorCode::PermissionFailure.err(format!(
                    "failed to read permissions for {}: {error}",
                    path.display()
                ))
            })?
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).map_err(|error| {
            RuntimeErrorCode::PermissionFailure.err(format!(
                "failed to set permissions for {}: {error}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn publish(
    staging: &mut OwnedStaging,
    destination: &Path,
    original: Option<&DirectoryState>,
    plan: &RuntimePlan,
    runtime_id: &str,
    worker_hash: &str,
) -> Result<RuntimePaths> {
    staging.recheck()?;
    if inspect_directory(destination, &staging.root)?.as_ref() != original {
        return Err(publish_error(
            "pre-retirement",
            "unknown",
            "runtime changed during preparation",
        ));
    }
    if original.is_some() {
        match fs::remove_file(destination.join(MANIFEST_NAME)) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(publish_error("invalidate-manifest", "old", error)),
        }
        sync_directory(destination, "invalidate-sync", "invalid")?;
        #[cfg(test)]
        tests::io_fault("remove-retired")
            .map_err(|error| publish_error("remove-retired", "invalid", error))?;
        remove_tree_entry(destination, &staging.root)
            .map_err(|error| publish_error("remove-retired", "invalid", error))?;
    }
    if inspect_directory(destination, &staging.root)?.is_some() {
        return Err(publish_error(
            "rename",
            "unknown",
            "runtime target is no longer absent",
        ));
    }
    #[cfg(test)]
    tests::io_fault("rename").map_err(|error| publish_error("rename", "absent", error))?;
    fs::rename(&staging.path, destination)
        .map_err(|error| publish_error("rename", "unknown", error))?;
    // The candidate is now the installation, even if sync or validation fails.
    staging.published = true;
    sync_directory(&staging.root, "root-sync", "candidate")?;
    #[cfg(test)]
    tests::after_rename(destination);
    validate_runtime(
        &staging.root,
        destination,
        plan,
        runtime_id,
        worker_hash,
        None,
    )
    .map_err(|mut error| {
        error.message = format!(
            "phase=post-publication runtime_state=candidate: {}",
            error.message
        );
        error
    })
}

fn write_manifest(
    staging: &Path,
    plan: &RuntimePlan,
    runtime_id: &str,
    worker_hash: &str,
    online_update_from: Option<&str>,
) -> Result<()> {
    let artifacts = plan
        .artifacts
        .iter()
        .map(|artifact| -> Result<JsonValue> {
            let size = fs::metadata(staging.join(ARTIFACTS_DIR).join(&artifact.name))
                .map(|metadata| metadata.len())
                .map_err(|error| publish_error("candidate-manifest", "old-or-absent", error))?;
            Ok(json!({
                "name": artifact.name,
                "kind": artifact.kind.as_str(),
                "source": artifact.source.as_str(),
                "resolved_tag": artifact.resolved_tag,
                "url": artifact.url,
                "sha256": artifact.sha256,
                "size_bytes": size,
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut manifest = json!({
        "schema_version": MANIFEST_SCHEMA_VERSION,
        "runtime_id": runtime_id,
        "platform": { "os": std::env::consts::OS, "arch": std::env::consts::ARCH },
        "plan": plan,
        "worker_script_sha256": worker_hash,
        "artifacts": artifacts,
    });
    if let Some(version) = online_update_from {
        manifest["online_update_from"] = json!(version);
    }
    let bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| publish_error("candidate-manifest", "old-or-absent", error))?;
    let path = staging.join(MANIFEST_NAME);
    let mut file = File::create(&path)
        .map_err(|error| publish_error("candidate-manifest", "old-or-absent", error))?;
    file.write_all(&bytes)
        .and_then(|()| {
            #[cfg(test)]
            tests::io_fault("candidate-manifest-sync")?;
            file.sync_all()
        })
        .map_err(|error| publish_error("candidate-manifest-sync", "old-or-absent", error))?;
    Ok(())
}

fn sync_directory(path: &Path, phase: &str, state: &str) -> Result<()> {
    #[cfg(unix)]
    {
        #[cfg(test)]
        tests::io_fault(phase).map_err(|error| publish_error(phase, state, error))?;
        File::open(path)
            .and_then(|file| file.sync_all())
            .map_err(|error| publish_error(phase, state, error))?;
    }
    #[cfg(not(unix))]
    let _ = (path, phase, state);
    Ok(())
}

fn required_string<'a>(value: &'a JsonValue, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            RuntimeErrorCode::ConfigInvalid
                .err(format!("missing or empty JSON string field: {key}"))
        })
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value.bytes().all(|byte| {
            byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte) || (b'A'..=b'F').contains(&byte)
        })
}

fn binary_asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86") => Some("yt-dlp_x86.exe"),
        ("windows", "x86_64") => Some("yt-dlp.exe"),
        ("linux", "arm") => Some("yt-dlp_linux_armv7l"),
        ("linux", "aarch64") => Some("yt-dlp_linux_aarch64"),
        ("linux", "x86_64") => Some("yt-dlp_linux"),
        ("macos", "aarch64") | ("macos", "x86_64") => Some("yt-dlp_macos"),
        _ => None,
    }
}

fn installed_binary_name() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct HashWriter(Sha256);

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn digest_hex(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn verify_file(path: &Path, expected: &str) -> Result<()> {
    let mut file = File::open(path).map_err(|error| {
        RuntimeErrorCode::IntegrityFailure.err(format!(
            "failed to read artifact {}: {error}",
            path.display()
        ))
    })?;
    let mut hasher = HashWriter(Sha256::new());
    std::io::copy(&mut file, &mut hasher).map_err(|error| {
        RuntimeErrorCode::IntegrityFailure.err(format!(
            "failed to read artifact {}: {error}",
            path.display()
        ))
    })?;
    if digest_hex(hasher.0) != expected.to_ascii_lowercase() {
        return Err(RuntimeErrorCode::IntegrityFailure
            .err(format!("artifact SHA256 mismatch: {}", path.display())));
    }
    Ok(())
}

/// Streams `source` into `destination` in one pass, hashing the written bytes
/// with a fixed 64 KiB buffer, then verifies the digest (no full-file heap
/// buffer and no redundant second read of the binary).
fn copy_and_verify(source: &Path, destination: &Path, expected: &str) -> Result<()> {
    let install_err = |error| {
        RuntimeErrorCode::ExtractFailure.err(format!("failed to install yt-dlp binary: {error}"))
    };
    let mut reader = File::open(source).map_err(install_err)?;
    let mut writer = File::create(destination).map_err(install_err)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer).map_err(install_err)?;
        if read == 0 {
            break;
        }
        writer.write_all(&buffer[..read]).map_err(install_err)?;
        hasher.update(&buffer[..read]);
    }
    writer.sync_all().map_err(install_err)?;
    if digest_hex(hasher) != expected.to_ascii_lowercase() {
        return Err(RuntimeErrorCode::ExtractFailure.err(format!(
            "artifact SHA256 mismatch: {}",
            destination.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    mod managed {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/managed_runtime.rs"
        ));
    }

    #[derive(Default)]
    struct Injections {
        commands: Option<VecDeque<Reply>>,
        calls: Vec<Vec<String>>,
        faults: Vec<&'static str>,
        corrupt_published: bool,
    }

    pub(super) enum Reply {
        Output { body: Vec<u8>, exit: i32 },
        Execute,
        Missing,
        Writer,
        OversizeArtifact,
        PartialDownloadFailure,
    }

    thread_local! {
        static INJECTIONS: RefCell<Injections> = RefCell::new(Injections::default());
    }

    pub(super) struct ResetInjections;

    impl Drop for ResetInjections {
        fn drop(&mut self) {
            INJECTIONS.with(|state| *state.borrow_mut() = Injections::default());
        }
    }

    pub(super) fn inject(
        commands: Option<Vec<Reply>>,
        faults: Vec<&'static str>,
    ) -> ResetInjections {
        INJECTIONS.with(|state| {
            *state.borrow_mut() = Injections {
                commands: commands.map(Into::into),
                faults,
                ..Injections::default()
            };
        });
        ResetInjections
    }

    pub(super) fn io_fault(phase: &str) -> std::io::Result<()> {
        INJECTIONS.with(|state| {
            let mut state = state.borrow_mut();
            if let Some(index) = state.faults.iter().position(|fault| *fault == phase) {
                state.faults.remove(index);
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("injected {phase}"),
                ))
            } else {
                Ok(())
            }
        })
    }

    pub(super) fn after_rename(destination: &Path) {
        INJECTIONS.with(|state| {
            if state.borrow().corrupt_published {
                fs::write(
                    destination.join("worker").join(WORKER_SCRIPT_NAME),
                    b"post-rename damage",
                )
                .unwrap();
            }
        });
    }

    pub(super) fn command_reply(command: &mut Command) -> Option<std::process::Output> {
        INJECTIONS.with(|state| {
            let mut state = state.borrow_mut();
            let replies = state.commands.as_mut()?;
            let reply = replies
                .pop_front()
                .expect("unexpected command: no live network in unit tests");
            state.calls.push(
                command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect(),
            );
            match reply {
                Reply::Execute => None,
                Reply::PartialDownloadFailure => {
                    let args: Vec<_> = command.get_args().collect();
                    let destination =
                        Path::new(args[args.iter().position(|arg| *arg == "-o").unwrap() + 1]);
                    let staging_parent = destination
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap();
                    assert_eq!(
                        fs::read_dir(staging_parent).unwrap().count(),
                        1,
                        "previous attempt must be reclaimed before retry"
                    );
                    for call in &state.calls[..state.calls.len() - 1] {
                        let previous = &call[call.iter().position(|arg| arg == "-o").unwrap() + 1];
                        assert!(
                            !Path::new(previous).exists(),
                            "previous partial download survived cleanup"
                        );
                    }
                    fs::write(destination, b"partial transfer").unwrap();
                    #[cfg(unix)]
                    use std::os::unix::process::ExitStatusExt;
                    #[cfg(windows)]
                    use std::os::windows::process::ExitStatusExt;
                    #[cfg(windows)]
                    let status = std::process::ExitStatus::from_raw(28);
                    #[cfg(unix)]
                    let status = std::process::ExitStatus::from_raw(28 << 8);
                    Some(std::process::Output {
                        status,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                }
                Reply::OversizeArtifact => {
                    let args: Vec<_> = command.get_args().collect();
                    let destination = args[args.iter().position(|arg| *arg == "-o").unwrap() + 1];
                    File::create(destination)
                        .unwrap()
                        .set_len(DEFAULT_MAX_ARTIFACT_BYTES + 1)
                        .unwrap();
                    #[cfg(unix)]
                    use std::os::unix::process::ExitStatusExt;
                    #[cfg(windows)]
                    use std::os::windows::process::ExitStatusExt;
                    Some(std::process::Output {
                        status: std::process::ExitStatus::from_raw(0),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                }
                Reply::Output { body, exit } => {
                    #[cfg(unix)]
                    use std::os::unix::process::ExitStatusExt;
                    #[cfg(windows)]
                    use std::os::windows::process::ExitStatusExt;
                    #[cfg(windows)]
                    let status = std::process::ExitStatus::from_raw(exit as u32);
                    #[cfg(unix)]
                    let status = std::process::ExitStatus::from_raw(exit << 8);
                    Some(std::process::Output {
                        status,
                        stdout: body,
                        stderr: Vec::new(),
                    })
                }
                Reply::Missing => {
                    *command = Command::new(
                        std::env::current_exe()
                            .unwrap()
                            .parent()
                            .unwrap()
                            .join("missing-runtime-fixture-tool"),
                    );
                    None
                }
                Reply::Writer => {
                    let args: Vec<_> = command.get_args().map(|arg| arg.to_owned()).collect();
                    let destination = Path::new(args.last().unwrap()).parent().unwrap();
                    *command = Command::new(std::env::current_exe().unwrap());
                    command
                        .args([
                            "--exact",
                            "runtime_installer::tests::writer_fixture",
                            "--nocapture",
                        ])
                        .env("RUNTIME_INSTALLER_CHILD_FIXTURE", destination);
                    None
                }
            }
        })
    }

    pub(super) fn response(body: impl AsRef<[u8]>, status: u16, exit: i32) -> Reply {
        let mut body = body.as_ref().to_vec();
        body.extend_from_slice(format!("\n{status:03}").as_bytes());
        Reply::Output { body, exit }
    }

    fn assert_consumed() {
        INJECTIONS.with(|state| assert!(state.borrow().commands.as_ref().unwrap().is_empty()));
    }

    struct Fixture {
        directory: tempfile::TempDir,
        config: RuntimeConfig,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let source = directory.path().join("source");
            fs::create_dir(&source).unwrap();
            let binary = binary_asset_name().unwrap();
            let wheel = "yt_dlp-2026.09.23-py3-none-any.whl";
            fs::write(source.join(binary), b"binary").unwrap();
            managed::wheel(&source.join(wheel), "2026.09.23", ">=3.10", "");
            managed::ejs_wheel(&source.join(managed::EJS_WHEEL));
            let artifacts: Vec<_> = [binary, wheel].iter().map(|name| {
                let path = source.join(name);
                json!({"name": name, "url": managed::file_url(&path), "sha256": managed::hash(&path)})
            }).collect();
            let path = directory.path().join("plan.json");
            fs::write(&path, json!({"schema_version": 2, "offline": true, "wheelhouse": source, "yt_dlp": "2026.09.23", "artifacts": artifacts}).to_string()).unwrap();
            let config = RuntimeConfig {
                libs_dir: directory.path().join("libs"),
                plan_path: Some(path),
                yt_dlp_version: "2026.09.23".into(),
                python_release_tag: None,
                python_request: Some(managed::host_python()),
                uv_path: "uv".into(),
                worker_yt_dlp_version: None,
            };
            Self { directory, config }
        }

        fn root(&self) -> PathBuf {
            fs::canonicalize(&self.config.libs_dir).unwrap()
        }

        fn install(&self, worker: &[u8]) -> RuntimePaths {
            install_once(&self.config, worker).unwrap()
        }

        fn no_staging(&self) {
            assert_eq!(
                fs::read_dir(self.root().join("staging")).unwrap().count(),
                0
            );
        }

        fn replace_binary(&self) {
            let path = self
                .directory
                .path()
                .join("source")
                .join(binary_asset_name().unwrap());
            fs::write(&path, b"replacement binary").unwrap();
            let plan_path = self.config.plan_path.as_ref().unwrap();
            let mut plan: JsonValue =
                serde_json::from_slice(&fs::read(plan_path).unwrap()).unwrap();
            plan["artifacts"][0]["sha256"] = json!(sha256_hex(&fs::read(path).unwrap()));
            fs::write(plan_path, plan.to_string()).unwrap();
        }
    }

    #[test]
    fn online_update_restores_old_runtime_until_committed() {
        let fixture = Fixture::new();
        let old = fixture.install(WORKER_SCRIPT);
        let original = snapshot(&fixture.root().join("runtime"));
        fixture.replace_binary();
        let candidate =
            install_candidate(&fixture.config, WORKER_SCRIPT, Some("2026.09.01")).unwrap();
        assert_ne!(old.runtime_id, candidate.runtime_id);
        assert!(fixture.root().join("update-backup").is_dir());
        recover_online_update(&fixture.config.libs_dir).unwrap();
        assert_eq!(original, snapshot(&fixture.root().join("runtime")));
        assert!(!fixture.root().join("update-backup").exists());
        let candidate =
            install_candidate(&fixture.config, WORKER_SCRIPT, Some("2026.09.01")).unwrap();
        finish_online_update(&fixture.config.libs_dir).unwrap();
        recover_online_update(&fixture.config.libs_dir).unwrap();
        assert_eq!(
            read_manifest(&fixture.root().join("runtime")).unwrap()["runtime_id"],
            candidate.runtime_id
        );
        assert!(!fixture.root().join("update-backup").exists());
        fixture.no_staging();
    }

    #[test]
    fn online_update_commit_uses_unique_retired_paths_and_survives_leftovers() {
        // AC7a (design.md section 8): a leftover retired tree from a previous
        // update's failed cleanup (or a same-PID rerun) must not wedge the
        // commit, and two commits must allocate distinct retired names.
        let fixture = Fixture::new();
        fixture.install(WORKER_SCRIPT);

        // Simulate a leftover from an earlier failed cleanup: a pre-existing
        // `update-retired-{pid}` directory that the old static naming would
        // have collided with and errored on.
        let leftover = fixture
            .root()
            .join(format!("update-retired-{}", std::process::id()));
        fs::create_dir_all(&leftover).unwrap();
        fs::write(leftover.join("sentinel"), b"leftover").unwrap();

        fixture.replace_binary();
        install_candidate(&fixture.config, WORKER_SCRIPT, Some("2026.09.01")).unwrap();
        // The pre-existing retired tree must not fail the commit.
        finish_online_update(&fixture.config.libs_dir).unwrap();
        assert!(!fixture.root().join("update-backup").exists());
        assert!(
            leftover.join("sentinel").exists(),
            "the unrelated leftover tree must not be deleted"
        );

        // A second commit in the same process must pick a fresh unique name
        // and succeed cleanly (previously impossible after a failed cleanup).
        fixture.replace_binary();
        install_candidate(&fixture.config, WORKER_SCRIPT, Some("2026.09.01")).unwrap();
        finish_online_update(&fixture.config.libs_dir).unwrap();
        assert!(!fixture.root().join("update-backup").exists());
        assert_eq!(
            read_manifest(&fixture.root().join("runtime")).unwrap()["plan"]["yt_dlp_version"],
            "2026.09.23"
        );
        fixture.no_staging();
    }

    #[test]
    fn online_update_failure_after_backup_can_be_recovered() {
        let fixture = Fixture::new();
        fixture.install(WORKER_SCRIPT);
        let original = snapshot(&fixture.root().join("runtime"));
        fixture.replace_binary();
        let _reset = inject(None, vec!["rename"]);
        assert!(install_candidate(&fixture.config, WORKER_SCRIPT, Some("2026.09.01")).is_err());
        assert!(!fixture.root().join("runtime").exists());
        recover_online_update(&fixture.config.libs_dir).unwrap();
        assert_eq!(original, snapshot(&fixture.root().join("runtime")));
    }

    #[test]
    fn online_update_selection_survives_restart_and_worker_recipe_changes() {
        let fixture = Fixture::new();
        fixture.install(WORKER_SCRIPT);
        fixture.replace_binary();
        install_candidate(&fixture.config, WORKER_SCRIPT, Some("2026.09.01")).unwrap();
        finish_online_update(&fixture.config.libs_dir).unwrap();
        let mut boot = fixture.config.clone();
        boot.plan_path = None;
        boot.yt_dlp_version = "2026.09.01".into();
        boot.worker_yt_dlp_version = Some(boot.yt_dlp_version.clone());
        let resolved = persisted_config(boot.clone());
        assert_eq!(resolved.yt_dlp_version, "2026.09.23");
        assert_eq!(
            resolved.worker_yt_dlp_version.as_deref(),
            Some("2026.09.23")
        );
        fixture.install(&[WORKER_SCRIPT, b"\n# changed embedded worker\n"].concat());
        assert_eq!(persisted_config(boot.clone()).yt_dlp_version, "2026.09.23");
        boot.yt_dlp_version = "2026.09.02".into();
        assert_eq!(persisted_config(boot).yt_dlp_version, "2026.09.02");
    }

    #[test]
    fn online_update_versions_compare_numerically_and_normalize_pypi_dates() {
        assert_eq!(stable_version("2026.9.3").unwrap(), (2026, 9, 3));
        assert!(stable_version("2026.10.01").unwrap() > stable_version("2026.9.30").unwrap());
        for invalid in [
            "latest",
            "2026.10.1.dev0",
            "2026.13.1",
            "2026.0.1",
            "2026.10.0",
            "../2026.10.1",
        ] {
            assert!(stable_version(invalid).is_err());
        }
    }

    #[test]
    fn warm_boot_reuse_probes_the_destination_once() {
        let fixture = Fixture::new();
        let first = fixture.install(WORKER_SCRIPT);
        let installed = fixture.root().join("runtime");
        // Warm reuse spawns exactly one environment probe (post-manifest
        // verification at the installed destination) and zero uv commands.
        let reset = inject(Some(vec![Reply::Execute]), vec![]);
        let reused = fixture.install(WORKER_SCRIPT);
        INJECTIONS.with(|state| {
            let state = state.borrow();
            let probes: Vec<_> = state
                .calls
                .iter()
                .filter(|args| args.get(3).is_some_and(|arg| arg == ENVIRONMENT_PROBE))
                .collect();
            assert_eq!(probes.len(), 1);
            assert_eq!(Path::new(&probes[0][4]), installed);
            assert_eq!(state.calls.len(), 1);
        });
        assert_consumed();
        drop(reset);
        assert_eq!(reused, first);
        fixture.no_staging();
    }

    #[test]
    fn check_online_update_compares_pypi_latest_against_installed_pin() {
        let fixture = Fixture::new();
        fixture.install(WORKER_SCRIPT);
        let mut config = fixture.config.clone();
        config.plan_path = None;
        for (pypi, expected) in [("2026.01.01", false), ("2027.12.31", true)] {
            let body = json!({"info": {"version": pypi}}).to_string();
            let _reset = inject(Some(vec![response(body, 200, 0)]), vec![]);
            let check = check_online_update_blocking(&config).unwrap();
            assert_consumed();
            drop(_reset);
            assert_eq!(check.current_version, "2026.09.23");
            assert_eq!(check.latest_version, pypi);
            assert_eq!(check.update_available, expected, "pypi={pypi}");
        }
    }

    #[derive(Debug, PartialEq)]
    struct SnapshotEntry(
        PathBuf,
        bool,
        Vec<u8>,
        fs::Permissions,
        std::time::SystemTime,
    );

    fn snapshot(root: &Path) -> Vec<SnapshotEntry> {
        fn visit(root: &Path, path: &Path, result: &mut Vec<SnapshotEntry>) {
            let metadata = fs::symlink_metadata(path).unwrap();
            result.push(SnapshotEntry(
                path.strip_prefix(root).unwrap().to_owned(),
                metadata.is_dir(),
                if is_link(&metadata) {
                    fs::read_link(path)
                        .unwrap()
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec()
                } else if metadata.is_dir() {
                    Vec::new()
                } else {
                    fs::read(path).unwrap()
                },
                metadata.permissions(),
                metadata.modified().unwrap(),
            ));
            if metadata.is_dir() {
                for entry in fs::read_dir(path).unwrap() {
                    visit(root, &entry.unwrap().path(), result);
                }
            }
        }
        let mut result = Vec::new();
        visit(root, root, &mut result);
        result.sort_by(|a, b| a.0.cmp(&b.0));
        result
    }

    #[test]
    fn legacy_recipe_same_pin_repairs_with_or_without_existing_ejs_then_reuses_offline() {
        for bare in [false, true] {
            let fixture = Fixture::new();
            let first = fixture.install(WORKER_SCRIPT);
            let installed = fixture.root().join("runtime");
            let mut plan: RuntimePlan =
                serde_json::from_value(read_manifest(&installed).unwrap()["plan"].clone()).unwrap();
            if bare {
                // Model the old bare installation without changing its yt-dlp pin.
                let site = first
                    .python_path_entries
                    .iter()
                    .find(|site| site.join("yt_dlp_ejs").is_dir())
                    .unwrap();
                fs::remove_dir_all(site.join("yt_dlp_ejs")).unwrap();
                fs::remove_dir_all(
                    site.join(format!("yt_dlp_ejs-{}.dist-info", managed::EJS_VERSION)),
                )
                .unwrap();
                plan.environment["packages"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|package| package["name"] != "yt-dlp-ejs");
            }
            let hash = sha256_hex(WORKER_SCRIPT);
            // This is the baseline identity formula, intentionally without the
            // installation requirement. Keep the EJS-present case independent
            // of probe failure so migration cannot pass for the wrong reason.
            let legacy_identity = json!({
                "schema_version": MANIFEST_SCHEMA_VERSION,
                "request": request_identity(&plan),
                "environment": plan.environment,
                "worker_script_sha256": hash,
            });
            let legacy_id = format!(
                "yt-dlp-{}-uv-{}",
                plan.yt_dlp_version,
                &sha256_hex(&serde_json::to_vec(&legacy_identity).unwrap())[..16]
            );
            assert_ne!(legacy_id, first.runtime_id);
            write_manifest(&installed, &plan, &legacy_id, &hash, None).unwrap();
            fs::write(installed.join("old-only"), b"old").unwrap();
            let before = snapshot(&installed);
            let mut unavailable = fixture.config.clone();
            unavailable.uv_path = fixture.directory.path().join("missing-uv");
            let error = install_with_retry(unavailable.clone()).unwrap_err();
            assert_eq!(error.code, RuntimeErrorCode::UvMissing);
            assert_eq!(before, snapshot(&installed));
            fixture.no_staging();

            let repaired = fixture.install(WORKER_SCRIPT);
            assert_eq!(repaired, first);
            assert!(!installed.join("old-only").exists());
            let manifest = read_manifest(&installed).unwrap();
            assert_eq!(manifest["plan"]["yt_dlp_version"], plan.yt_dlp_version);
            assert!(manifest["plan"]["environment"]["packages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|package| package["name"] == "yt-dlp-ejs"
                    && package["version"] == managed::EJS_VERSION));
            assert_eq!(fs::read_dir(fixture.root()).unwrap().count(), 4);
            fixture.no_staging();

            let before = snapshot(&fixture.root());
            fs::rename(
                fixture.directory.path().join("source"),
                fixture.directory.path().join("unavailable-source"),
            )
            .unwrap();
            assert_eq!(install_with_retry(unavailable).unwrap(), repaired);
            assert_eq!(before, snapshot(&fixture.root()));
        }
    }

    #[test]
    fn embedded_worker_identity_replaces_same_path_and_disarms_guard() {
        let mut fixture = Fixture::new();
        fixture.config.libs_dir = fixture.directory.path().join("staging");
        let first = fixture.install(WORKER_SCRIPT);
        let installed = fixture.root().join("runtime");
        fs::write(installed.join("old-only"), b"old").unwrap();
        let changed_worker = [WORKER_SCRIPT, b"\n# different embedded build\n"].concat();
        let worker = changed_worker.as_slice();
        // Record the existing offline update's real uv/probe commands, without
        // replacing their output or provisioning a managed interpreter.
        // The warm path fails manifest verification (worker hash changed) before
        // probing, so the only probes are staging and post-publication installed.
        let reset = inject(Some((0..5).map(|_| Reply::Execute).collect()), vec![]);
        let second = fixture.install(worker);
        INJECTIONS.with(|state| {
            let state = state.borrow();
            let probes: Vec<_> = state
                .calls
                .iter()
                .filter(|args| args.get(3).is_some_and(|arg| arg == ENVIRONMENT_PROBE))
                .collect();
            assert_eq!(probes.len(), 2);
            for args in &probes {
                assert_eq!(args.len(), 7);
                assert_eq!(&args[..3], ["-I", "-B", "-c"]);
                assert_eq!(args[5], fixture.config.yt_dlp_version);
                assert_eq!(Path::new(&args[6]), fixture.root());
            }
            assert_eq!(
                Path::new(&probes[0][4]).parent().unwrap(),
                fixture.root().join("staging")
            );
            assert_eq!(Path::new(&probes[1][4]), installed);
        });
        assert_consumed();
        drop(reset);
        assert_ne!(first.runtime_id, second.runtime_id);
        assert_eq!(first.binary_path, second.binary_path);
        assert_eq!(first.python_path, second.python_path);
        assert_eq!(first.worker_path, second.worker_path);
        assert_eq!(first.python_path_entries, second.python_path_entries);
        let plan: RuntimePlan =
            serde_json::from_value(read_manifest(&installed).unwrap()["plan"].clone()).unwrap();
        assert_eq!(
            validate_runtime(
                &fixture.root(),
                &installed,
                &plan,
                &second.runtime_id,
                &sha256_hex(worker),
                None,
            )
            .unwrap(),
            second
        );
        assert_eq!(fs::read(&second.worker_path).unwrap(), worker);
        assert!(!installed.join("old-only").exists());
        assert_eq!(fs::read_dir(fixture.root()).unwrap().count(), 4);
        fixture.no_staging();
        let before = snapshot(&fixture.root());
        fs::rename(
            fixture.directory.path().join("source"),
            fixture.directory.path().join("offline"),
        )
        .unwrap();
        assert_eq!(fixture.install(worker), second);
        assert_eq!(before, snapshot(&fixture.root()));
    }

    #[test]
    fn publication_faults_preserve_or_retire_at_the_declared_boundary() {
        let mut phases = vec!["candidate-manifest-sync", "remove-retired", "rename"];
        if cfg!(unix) {
            phases.extend(["candidate-sync", "invalidate-sync", "root-sync"]);
        }
        for phase in phases {
            let fixture = Fixture::new();
            fixture.install(WORKER_SCRIPT);
            let installed = fixture.root().join("runtime");
            fs::write(installed.join("old-only"), b"old").unwrap();
            let before = snapshot(&installed);
            fixture.replace_binary();
            let _reset = inject(None, vec![phase]);
            let error = install_with_retry(fixture.config.clone()).unwrap_err();
            assert_eq!(
                error.code,
                RuntimeErrorCode::PublishFailure,
                "{phase}: {error}"
            );
            assert!(error.message.contains(&format!("phase={phase}")));
            assert!(error.message.contains("runtime_state="));
            assert!(error.message.contains("attempt=1"));
            match phase {
                "candidate-manifest-sync" | "candidate-sync" => {
                    assert_eq!(before, snapshot(&installed))
                }
                "remove-retired" | "invalidate-sync" => {
                    assert!(!installed.join(MANIFEST_NAME).exists());
                    assert!(installed.join("old-only").exists());
                }
                "rename" => assert!(!installed.exists()),
                "root-sync" => {
                    let plan: RuntimePlan =
                        serde_json::from_value(read_manifest(&installed).unwrap()["plan"].clone())
                            .unwrap();
                    let hash = sha256_hex(WORKER_SCRIPT);
                    validate_runtime(
                        &fixture.root(),
                        &installed,
                        &plan,
                        &derive_runtime_id(&plan, &hash).unwrap(),
                        &hash,
                        None,
                    )
                    .unwrap();
                    assert!(!installed.join("old-only").exists());
                }
                _ => unreachable!(),
            }
            fixture.no_staging();
            fixture.install(WORKER_SCRIPT);
            fixture.no_staging();
        }
    }

    #[test]
    fn post_publication_validation_preserves_candidate_and_never_returns_paths() {
        let fixture = Fixture::new();
        fixture.install(WORKER_SCRIPT);
        fixture.replace_binary();
        let _reset = inject(None, vec![]);
        INJECTIONS.with(|state| state.borrow_mut().corrupt_published = true);
        let error = install_with_retry(fixture.config.clone()).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::IntegrityFailure);
        assert!(error
            .message
            .contains("phase=post-publication runtime_state=candidate"));
        assert!(error.message.contains("attempt=1"));
        assert!(fixture.root().join("runtime/manifest.json").is_file());
        fixture.no_staging();
        INJECTIONS.with(|state| state.borrow_mut().corrupt_published = false);
        fixture.install(WORKER_SCRIPT);
    }

    #[test]
    fn successful_rename_disarms_cleanup_even_when_called_explicitly() {
        let fixture = Fixture::new();
        let root = install_root(&fixture.config.libs_dir).unwrap();
        let mut plan = resolve_plan(&fixture.config).unwrap();
        let hash = sha256_hex(WORKER_SCRIPT);
        let mut staging = OwnedStaging::create(&root).unwrap();
        prepare_staging(&staging.path, &plan, WORKER_SCRIPT).unwrap();
        prepare_environment(&root, &staging.path, &plan, None).unwrap();
        plan.environment = probe_environment(&root, &staging.path, &plan.yt_dlp_version).unwrap();
        let id = derive_runtime_id(&plan, &hash).unwrap();
        write_manifest(&staging.path, &plan, &id, &hash, None).unwrap();
        sync_directory(&staging.path, "candidate-sync", "absent").unwrap();
        let installed = root.join("runtime");
        let paths = publish(&mut staging, &installed, None, &plan, &id, &hash).unwrap();
        assert!(staging.published);
        let before = snapshot(&installed);
        staging.cleanup().unwrap();
        drop(staging);
        assert_eq!(before, snapshot(&installed));
        assert_eq!(
            validate_runtime(&root, &installed, &plan, &id, &hash, None).unwrap(),
            paths
        );
        fixture.no_staging();
    }

    #[test]
    fn observed_runtime_interference_is_not_overwritten() {
        let fixture = Fixture::new();
        let root = install_root(&fixture.config.libs_dir).unwrap();
        let mut staging = OwnedStaging::create(&root).unwrap();
        let mut plan = resolve_plan(&fixture.config).unwrap();
        let hash = sha256_hex(WORKER_SCRIPT);
        prepare_staging(&staging.path, &plan, WORKER_SCRIPT).unwrap();
        prepare_environment(&root, &staging.path, &plan, None).unwrap();
        plan.environment = probe_environment(&root, &staging.path, &plan.yt_dlp_version).unwrap();
        let id = derive_runtime_id(&plan, &hash).unwrap();
        write_manifest(&staging.path, &plan, &id, &hash, None).unwrap();
        let destination = root.join("runtime");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("foreign"), b"not ours").unwrap();
        let before = snapshot(&destination);
        let error = publish(&mut staging, &destination, None, &plan, &id, &hash).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::PublishFailure);
        assert!(error
            .message
            .contains("phase=pre-retirement runtime_state=unknown"));
        assert_eq!(before, snapshot(&destination));
        staging.cleanup().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_unix_denial_stops_invalidation_and_preserves_owned_cleanup_failure() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        fixture.install(WORKER_SCRIPT);
        let installed = fixture.root().join("runtime");
        fixture.replace_binary();
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o555)).unwrap();
        // Privileged test runners can bypass chmod; they cannot supply denial evidence.
        if File::create(installed.join("privilege-probe")).is_ok() {
            fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!(
                "native Unix denial assertions unavailable: runner bypasses directory permissions"
            );
            return;
        }
        let before = snapshot(&installed);
        let result = install_with_retry(fixture.config.clone());
        let after = snapshot(&installed);
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::PublishFailure);
        assert!(error.message.contains("phase=invalidate-manifest"));
        assert_eq!(before, after);
        fixture.no_staging();
        let staging = OwnedStaging::create(&fixture.root()).unwrap();
        fs::write(staging.path.join("partial"), b"owned partial").unwrap();
        fs::set_permissions(&staging.path, fs::Permissions::from_mode(0o555)).unwrap();
        let result = staging.cleanup();
        fs::set_permissions(&staging.path, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result.unwrap_err().code, RuntimeErrorCode::StagingFailure);
        staging.cleanup().unwrap();
    }

    #[test]
    fn cleanup_failure_retains_primary_and_prevents_download_retry() {
        let fixture = Fixture::new();
        fixture.install(WORKER_SCRIPT);
        fixture.replace_binary();
        fs::remove_file(
            fixture
                .directory
                .path()
                .join("source")
                .join(binary_asset_name().unwrap()),
        )
        .unwrap();
        let before = snapshot(&fixture.root().join("runtime"));
        let _reset = inject(None, vec!["cleanup"]);
        let error = install_with_retry(fixture.config.clone()).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::StagingFailure);
        assert!(error.message.contains("attempt=1"));
        assert!(error.message.contains("primary=[RUNTIME_DOWNLOAD_FAILURE"));
        assert!(error.message.contains("phase=cleanup path="));
        assert_eq!(before, snapshot(&fixture.root().join("runtime")));
        let paths: Vec<_> = fs::read_dir(fixture.root().join("staging"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(paths.len(), 1);
        assert!(!paths[0].join(MANIFEST_NAME).exists());
    }

    #[test]
    fn uncertain_child_quiescence_preserves_owned_work_without_retry() {
        let fixture = Fixture::new();
        let _reset = inject(None, vec!["child-wait"]);
        let error = install_with_retry(fixture.config.clone()).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::StagingFailure);
        assert!(error.message.contains("attempt=1"));
        assert!(error.message.contains("primary=[RUNTIME_STAGING_FAILURE"));
        assert!(error.message.contains("quiescence is unknown; preserved"));
        assert!(!fixture.root().join("runtime").exists());
        assert_eq!(
            fs::read_dir(fixture.root().join("staging"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn writer_fixture() {
        let Some(path) = std::env::var_os("RUNTIME_INSTALLER_CHILD_FIXTURE") else {
            return;
        };
        let path = PathBuf::from(path);
        fs::write(path.join("writer-started"), b"started").unwrap();
        sleep(Duration::from_millis(50));
        fs::write(path.join("writer-finished"), b"finished").unwrap();
        std::process::exit(7);
    }

    #[test]
    fn failed_local_writer_is_awaited_before_manifest_free_cleanup() {
        let fixture = Fixture::new();
        let root = install_root(&fixture.config.libs_dir).unwrap();
        let staging = OwnedStaging::create(&root).unwrap();
        let plan = resolve_plan(&fixture.config).unwrap();
        let _reset = inject(Some(vec![Reply::Writer]), vec![]);
        let error = prepare_environment(&root, &staging.path, &plan, None).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::EnvironmentFailure);
        assert!(error.message.contains("exit status Some(7)"));
        assert!(error.cleanup_safe);
        assert_eq!(
            fs::read(staging.path.join("writer-finished")).unwrap(),
            b"finished"
        );
        assert!(!staging.path.join(MANIFEST_NAME).exists());
        staging.cleanup().unwrap();
        assert!(!staging.path.exists());
        assert_consumed();
    }

    #[cfg(windows)]
    #[test]
    fn native_locked_staging_reports_cleanup_error_then_allows_owned_cleanup() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let root = install_root(fixture.path()).unwrap();
        let staging = OwnedStaging::create(&root).unwrap();
        let path = staging.path.join("partial");
        fs::write(&path, b"partial").unwrap();
        let handle = File::options()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let error = staging.cleanup().unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::StagingFailure);
        assert!(path.exists());
        drop(handle);
        staging.cleanup().unwrap();
        assert!(!staging.path.exists());
    }

    fn unusable_digests() -> Vec<Option<JsonValue>> {
        vec![
            None,
            Some(JsonValue::Null),
            Some(json!(7)),
            Some(json!("")),
            Some(json!("a".repeat(63))),
            Some(json!("z".repeat(64))),
        ]
    }

    #[test]
    fn live_resolution_fetches_only_pinned_release_checksums_without_api() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.plan_path = None;
        let name = binary_asset_name().unwrap();
        for version in ["2026.09.23", "2026.10.26"] {
            config.yt_dlp_version = version.into();
            for marker in [" ", "*"] {
                let sums = format!(
                    "{}  other-platform\n{} {marker}{name}\n",
                    "b".repeat(64),
                    "A".repeat(64)
                );
                let _reset = inject(Some(vec![response(sums, 200, 0)]), vec![]);
                let plan = resolve_plan(&config).unwrap();
                assert_eq!(plan.yt_dlp_version, version);
                assert_eq!(plan.artifacts.len(), 1);
                let binary = &plan.artifacts[0];
                assert_eq!(binary.kind, ArtifactKind::Binary);
                assert_eq!(binary.source, SourceChannel::GithubRelease);
                assert_eq!(binary.name, name);
                assert_eq!(binary.resolved_tag, version);
                assert_eq!(binary.sha256, "a".repeat(64));
                let release_url =
                    format!("https://github.com/yt-dlp/yt-dlp/releases/download/{version}");
                assert_eq!(binary.url, format!("{release_url}/{name}"));
                INJECTIONS.with(|state| {
                    let state = state.borrow();
                    assert_eq!(state.calls.len(), 1);
                    assert_eq!(
                        state.calls[0],
                        [
                            "-fsSL",
                            "--retry",
                            "0",
                            "--max-time",
                            "300",
                            "--max-filesize",
                            "8388608",
                            "--write-out",
                            "\n%{http_code}",
                            &format!("{release_url}/SHA2-256SUMS"),
                        ]
                    );
                });
                assert_consumed();
            }
        }
    }

    #[test]
    fn release_checksums_fail_closed_before_staging_or_binary_download() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.plan_path = None;
        let name = binary_asset_name().unwrap();
        let valid = format!("{}  {name}\n", "a".repeat(64));
        for body in [
            vec![0xff],
            Vec::new(),
            format!("not-a-hash  {name}\n").into_bytes(),
            format!("{}  {name}\n", "a".repeat(63)).into_bytes(),
            format!("{}  {name}\n", "z".repeat(64)).into_bytes(),
            format!("{}  wrong-name\n", "b".repeat(64)).into_bytes(),
            format!("{}  {name} extra\n", "a".repeat(64)).into_bytes(),
            format!("{valid}{valid}").into_bytes(),
            format!("{valid}{} *{name}\n", "b".repeat(64)).into_bytes(),
            format!("{valid}invalid  {name}\n").into_bytes(),
        ] {
            let _reset = inject(Some(vec![response(body, 200, 0)]), vec![]);
            let error = install_with_retry(config.clone()).unwrap_err();
            assert_eq!(error.code, RuntimeErrorCode::ResolveFailure);
            assert!(error.message.contains("SHA2-256SUMS"));
            assert!(error.message.contains("attempt=1"));
            assert!(!fixture.root().join("staging").exists());
            assert!(!fixture.root().join("runtime").exists());
            assert_consumed();
        }
    }

    #[test]
    fn release_checksum_http_and_transport_error_mapping_is_preserved() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.plan_path = None;
        for (status, exit, code) in [
            (404, 22, RuntimeErrorCode::ResolveFailure),
            (403, 22, RuntimeErrorCode::DownloadFailure),
            (500, 22, RuntimeErrorCode::DownloadFailure),
            (0, 28, RuntimeErrorCode::DownloadFailure),
            (0, 6, RuntimeErrorCode::DownloadFailure),
        ] {
            let _reset = inject(Some(vec![response([], status, exit)]), vec![]);
            let error = resolve_plan(&config).unwrap_err();
            assert_eq!(error.code, code);
            assert_eq!(error.http_status, Some(status));
            assert!(error.message.contains("source=SHA2-256SUMS"));
            assert!(error.message.contains(&format!("exit status Some({exit})")));
            assert_consumed();
        }
    }

    #[test]
    fn synthetic_uv_commands_delegate_resolution_and_keep_stable_base_paths() {
        let fixture = Fixture::new();
        let root = install_root(&fixture.config.libs_dir).unwrap();
        for mode in ["default", "explicit", "recorded"] {
            let mut plan = resolve_plan(&fixture.config).unwrap();
            plan.python_request = (mode == "explicit").then(|| "cpython>=3.12".into());
            let preferred = root.join("uv-python/recorded/python");
            let staging = OwnedStaging::create(&root).unwrap();
            let _reset = inject(
                Some(
                    (0..3)
                        .map(|_| Reply::Output {
                            body: vec![],
                            exit: 0,
                        })
                        .collect(),
                ),
                vec![],
            );
            prepare_environment(
                &root,
                &staging.path,
                &plan,
                (mode == "recorded").then_some(preferred.as_path()),
            )
            .unwrap();
            INJECTIONS.with(|state| {
                let state = state.borrow();
                let venv = &state.calls[0];
                for flag in ["--no-config", "--no-project", "--relocatable", "--offline"] {
                    assert!(venv.iter().any(|arg| arg == flag));
                }
                let python = &venv[venv.iter().position(|arg| arg == "--python").unwrap() + 1];
                match mode {
                    "default" => {
                        assert_eq!(python, "cpython");
                        assert!(venv.iter().any(|arg| arg == "--managed-python"));
                    }
                    "explicit" => assert_eq!(python, "cpython>=3.12"),
                    _ => {
                        assert_eq!(Path::new(python), preferred);
                        assert!(venv.iter().any(|arg| arg == "--no-python-downloads"));
                    }
                }
                let install = &state.calls[1];
                assert!(install
                    .iter()
                    .any(|arg| arg == "yt-dlp[default]==2026.09.23"));
                for flag in [
                    "--no-build",
                    "--link-mode",
                    "copy",
                    "--no-index",
                    "--no-python-downloads",
                ] {
                    assert!(install.iter().any(|arg| arg == flag));
                }
                assert!(!install
                    .iter()
                    .any(|arg| arg == "--no-deps" || arg == "--system"));
                assert!(state.calls[2].iter().any(|arg| arg == "check"));
            });
            let command = uv_command(&root, &plan);
            let env: Vec<_> = command.get_envs().collect();
            assert!(env
                .iter()
                .any(|(key, value)| *key == "UV_PYTHON_INSTALL_DIR"
                    && *value == Some(root.join("uv-python").as_os_str())));
            assert_consumed();
            staging.cleanup().unwrap();
        }
    }

    #[test]
    fn plan_digest_and_configuration_errors_do_not_retry_or_create_staging() {
        let fixture = Fixture::new();
        let path = fixture.config.plan_path.as_ref().unwrap();
        let base: JsonValue = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let _reset = inject(Some(vec![]), vec![]);
        for index in 0..2 {
            for digest in unusable_digests() {
                let mut plan = base.clone();
                if let Some(digest) = digest {
                    plan["artifacts"][index]["sha256"] = digest;
                } else {
                    plan["artifacts"][index]
                        .as_object_mut()
                        .unwrap()
                        .remove("sha256");
                }
                fs::write(path, plan.to_string()).unwrap();
                let error = install_with_retry(fixture.config.clone()).unwrap_err();
                assert_eq!(error.code, RuntimeErrorCode::ConfigInvalid);
                assert!(error.message.contains("attempt=1"));
                assert!(!fixture.root().join("staging").exists());
            }
        }
        for body in ["invalid JSON", "{}", "null"] {
            fs::write(path, body).unwrap();
            assert_eq!(
                install_with_retry(fixture.config.clone()).unwrap_err().code,
                RuntimeErrorCode::ConfigInvalid
            );
        }
        fs::write(path, base.to_string()).unwrap();
        for field in [
            "/schema_version",
            "/yt_dlp",
            "/artifacts",
            "/artifacts/0/name",
            "/artifacts/1/name",
            "/artifacts/0/url",
        ] {
            for value in [JsonValue::Null, json!(""), json!(42), json!("wrong")] {
                let mut plan = base.clone();
                *plan.pointer_mut(field).unwrap() = value;
                fs::write(path, plan.to_string()).unwrap();
                assert_eq!(
                    install_with_retry(fixture.config.clone()).unwrap_err().code,
                    RuntimeErrorCode::ConfigInvalid,
                    "{field}"
                );
                assert!(!fixture.root().join("staging").exists());
            }
        }
        for index in 0..2 {
            let mut plan = base.clone();
            let name = plan["artifacts"][index]["name"].as_str().unwrap();
            plan["artifacts"][index]["name"] = json!(if index == 0 {
                "yt-dlp_macos".to_string()
            } else {
                name.replace("2026", "2025")
            });
            // The fixture host may itself be macOS; choose another platform then.
            if index == 0 && binary_asset_name() == Some("yt-dlp_macos") {
                plan["artifacts"][0]["name"] = json!("yt-dlp.exe");
            }
            fs::write(path, plan.to_string()).unwrap();
            assert_eq!(
                resolve_plan(&fixture.config).unwrap_err().code,
                RuntimeErrorCode::ConfigInvalid
            );
        }
        fs::write(path, base.to_string()).unwrap();
        for (version, release, worker, expected) in [
            ("", None, None, RuntimeErrorCode::ConfigInvalid),
            (
                "2026.09.23",
                Some("latest"),
                None,
                RuntimeErrorCode::ConfigInvalid,
            ),
            (
                "2026.09.23",
                None,
                Some("different"),
                RuntimeErrorCode::VersionMismatch,
            ),
        ] {
            let mut config = fixture.config.clone();
            config.yt_dlp_version = version.into();
            config.python_release_tag = release.map(str::to_owned);
            config.worker_yt_dlp_version = worker.map(str::to_owned);
            assert_eq!(install_with_retry(config).unwrap_err().code, expected);
        }
        assert_consumed();
    }

    #[test]
    fn partial_download_is_cleaned_before_each_bounded_retry() {
        let fixture = Fixture::new();
        let path = fixture.config.plan_path.as_ref().unwrap();
        let mut plan: JsonValue = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        plan["artifacts"][0]["url"] = json!("https://fixtures.invalid/binary");
        fs::write(path, plan.to_string()).unwrap();
        let _reset = inject(
            Some((0..3).map(|_| Reply::PartialDownloadFailure).collect()),
            vec![],
        );
        let error = install_with_retry(fixture.config.clone()).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::DownloadFailure);
        assert!(error.message.contains("attempt=3"));
        assert!(error.message.contains("artifact="));
        fixture.no_staging();
        assert!(!fixture.root().join("runtime").exists());
        assert_consumed();
    }

    #[test]
    fn initial_manifest_sync_failure_never_exposes_partial_runtime() {
        let fixture = Fixture::new();
        let _reset = inject(None, vec!["candidate-manifest-sync"]);
        let error = install_with_retry(fixture.config.clone()).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::PublishFailure);
        assert!(error.message.contains("phase=candidate-manifest-sync"));
        assert!(!fixture.root().join("runtime").exists());
        fixture.no_staging();
        fixture.install(WORKER_SCRIPT);
    }

    #[cfg(unix)]
    #[test]
    fn unix_executable_permission_failure_is_not_retryable() {
        let fixture = tempfile::tempdir().unwrap();
        assert_eq!(
            set_executable(&fixture.path().join("missing"))
                .unwrap_err()
                .code,
            RuntimeErrorCode::PermissionFailure
        );
    }

    #[test]
    fn missing_tools_and_failing_uv_use_distinct_error_codes() {
        let fixture = Fixture::new();
        let _reset = inject(Some(vec![Reply::Missing]), vec![]);
        let error = curl_to_memory("https://fixtures.invalid/metadata", 16).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::CurlMissing);
        assert!(error.message.contains("tool=curl"));
        assert_consumed();
        let _reset = inject(Some(vec![Reply::Missing]), vec![]);
        let error = install_with_retry(fixture.config.clone()).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::UvMissing);
        assert!(error.message.contains("tool=uv"));
        assert!(error.message.contains("attempt=1"));
        fixture.no_staging();
        assert_consumed();
        let _reset = inject(
            Some(vec![Reply::Output {
                body: Vec::new(),
                exit: 2,
            }]),
            vec![],
        );
        let error = install_with_retry(fixture.config.clone()).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::EnvironmentFailure);
        assert!(error.message.contains("uv failed with exit status Some(2)"));
        assert!(error.message.contains("attempt=1"));
        fixture.no_staging();
        assert_consumed();
    }

    #[test]
    fn download_status_limits_and_sensitive_urls_use_real_transfer_logic() {
        for exit in [22, 28, 63, 6] {
            let _reset = inject(Some(vec![response([], 0, exit)]), vec![]);
            let error = curl_to_memory("https://user:secret@fixtures.invalid/?token=hidden", 16)
                .unwrap_err();
            assert_eq!(error.code, RuntimeErrorCode::DownloadFailure);
            assert!(error.message.contains(&format!("Some({exit})")));
            for secret in ["secret", "hidden", "user:"] {
                assert!(!error.message.contains(secret));
            }
        }
        let _reset = inject(Some(vec![response(b"oversize", 200, 0)]), vec![]);
        assert_eq!(
            curl_to_memory("https://fixtures.invalid/metadata", 2)
                .unwrap_err()
                .code,
            RuntimeErrorCode::DownloadFailure
        );
        drop(_reset);
        let fixture = Fixture::new();
        let mut artifact = resolve_plan(&fixture.config).unwrap().artifacts.remove(0);
        artifact.url = "https://fixtures.invalid/binary".into();
        let _reset = inject(Some(vec![Reply::OversizeArtifact]), vec![]);
        let error =
            fetch_to_file(&artifact, &fixture.directory.path().join("oversize")).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::DownloadFailure);
        assert!(error.message.contains("exceeds the size limit"));
        assert_consumed();
    }

    #[test]
    fn only_download_failures_retry_and_checksums_404_exhaustion_stops() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.plan_path = None;
        let _reset = inject(Some((0..3).map(|_| response([], 0, 28)).collect()), vec![]);
        let error = install_with_retry(config.clone()).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::DownloadFailure);
        assert!(error.message.contains("attempt=3"));
        assert_consumed();
        assert!(!fixture.root().join("runtime").exists());
        assert!(!fixture.root().join("staging").exists());
        let _reset = inject(Some(vec![response([], 404, 22)]), vec![]);
        let error = install_with_retry(config).unwrap_err();
        assert_eq!(error.code, RuntimeErrorCode::ResolveFailure);
        assert!(error.message.contains("attempt=1"));
        assert_consumed();
    }

    #[test]
    fn owned_partial_staging_cleanup_needs_no_manifest() {
        let fixture = tempfile::tempdir().unwrap();
        let root = install_root(fixture.path()).unwrap();
        let staging = OwnedStaging::create(&root).unwrap();
        fs::write(staging.path.join("partial"), b"partial download").unwrap();
        assert!(!staging.path.join(MANIFEST_NAME).exists());
        staging.cleanup().unwrap();
        assert!(!staging.path.exists());
    }

    #[test]
    fn uncertain_work_is_preserved_on_guard_drop() {
        let fixture = tempfile::tempdir().unwrap();
        let root = install_root(fixture.path()).unwrap();
        let staging = OwnedStaging::create(&root).unwrap();
        let path = staging.path.clone();
        fs::write(path.join("partial"), b"uncertain writer").unwrap();
        drop(staging);
        assert_eq!(fs::read(path.join("partial")).unwrap(), b"uncertain writer");
    }

    #[test]
    fn changed_staging_parent_is_not_cleanup_authority() {
        let fixture = tempfile::tempdir().unwrap();
        let root = install_root(fixture.path()).unwrap();
        let staging = OwnedStaging::create(&root).unwrap();
        let original_parent = root.join("staging");
        let moved_parent = root.join("interference");
        // Both rename targets are direct children of this isolated fixture.
        assert_eq!(original_parent.parent(), Some(root.as_path()));
        assert_eq!(moved_parent.parent(), Some(root.as_path()));
        fs::rename(&original_parent, &moved_parent).unwrap();
        fs::create_dir(&original_parent).unwrap();
        fs::write(original_parent.join("foreign"), b"leave alone").unwrap();
        assert!(staging.cleanup().is_err());
        assert!(original_parent.join("foreign").exists());
        assert!(moved_parent
            .join(staging.path.file_name().unwrap())
            .exists());
    }

    #[cfg(unix)]
    #[test]
    fn staging_cleanup_unlinks_without_following_links() {
        let fixture = tempfile::tempdir().unwrap();
        let root = install_root(fixture.path()).unwrap();
        let staging = OwnedStaging::create(&root).unwrap();
        let outside = root.join("foreign");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"foreign bytes").unwrap();
        std::os::unix::fs::symlink(&outside, staging.path.join("link")).unwrap();
        staging.cleanup().unwrap();
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"foreign bytes");
    }
}

#[cfg(test)]
mod property_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::fs;
    use std::path::PathBuf;

    use proptest::prelude::*;
    use serde_json::json;

    use super::tests::{inject, response};
    use super::{
        binary_asset_name, curl_to_memory, derive_runtime_id, parse_sums_sha256, persisted_config,
        resolve_plan_file, stable_version, validate_config, ArtifactKind, ResolvedArtifact,
        RuntimeConfig, RuntimeErrorCode, RuntimePlan, SourceChannel, MANIFEST_SCHEMA_VERSION,
    };

    fn base_config() -> RuntimeConfig {
        RuntimeConfig {
            libs_dir: PathBuf::from("libs"),
            plan_path: None,
            yt_dlp_version: "2025.12.01".into(),
            python_release_tag: None,
            python_request: Some("3.12".into()),
            uv_path: PathBuf::from("uv"),
            worker_yt_dlp_version: Some("2025.12.01".into()),
        }
    }

    fn version_strategy() -> impl Strategy<Value = String> {
        (2000u32..=2099, 1u32..=12, 1u32..=31)
            .prop_map(|(year, month, day)| format!("{year}.{month:02}.{day:02}"))
    }

    fn base_plan() -> RuntimePlan {
        RuntimePlan {
            yt_dlp_version: "2025.12.01".into(),
            python_request: Some("3.12".into()),
            artifacts: vec![ResolvedArtifact {
                name: "yt-dlp".into(),
                kind: ArtifactKind::Wheel,
                source: SourceChannel::PyPI,
                resolved_tag: "2025.12.01".into(),
                url: "https://example.test/yt-dlp.whl".into(),
                sha256: "a".repeat(64),
            }],
            offline: false,
            wheelhouse: None,
            environment: json!({"platform": "linux"}),
            uv_path: PathBuf::from("uv"),
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn validate_config_enforces_field_and_version_invariants(
            version in version_strategy(),
            padding in prop::string::string_regex("\\s{1,3}").unwrap(),
        ) {
            let mut config = base_config();
            config.yt_dlp_version = version.clone();
            config.worker_yt_dlp_version = Some(version.clone());
            prop_assert!(validate_config(&config).is_ok());

            config.worker_yt_dlp_version = None;
            prop_assert!(validate_config(&config).is_ok());

            let mut blank_version = base_config();
            blank_version.yt_dlp_version = padding.clone();
            blank_version.worker_yt_dlp_version = None;
            prop_assert_eq!(
                validate_config(&blank_version).unwrap_err().code(),
                RuntimeErrorCode::ConfigInvalid.as_str()
            );

            let mut release_tag = base_config();
            release_tag.yt_dlp_version = version.clone();
            release_tag.python_release_tag = Some("cpython-3.12.0".into());
            release_tag.worker_yt_dlp_version = None;
            prop_assert_eq!(
                validate_config(&release_tag).unwrap_err().code(),
                RuntimeErrorCode::ConfigInvalid.as_str()
            );

            let mut blank_python = base_config();
            blank_python.yt_dlp_version = version.clone();
            blank_python.python_request = Some(padding);
            blank_python.worker_yt_dlp_version = None;
            prop_assert_eq!(
                validate_config(&blank_python).unwrap_err().code(),
                RuntimeErrorCode::ConfigInvalid.as_str()
            );

            let mut mismatch = base_config();
            mismatch.worker_yt_dlp_version = Some(format!("0.{version}"));
            mismatch.yt_dlp_version = version;
            prop_assert_eq!(
                validate_config(&mismatch).unwrap_err().code(),
                RuntimeErrorCode::VersionMismatch.as_str()
            );
        }
    }

    fn invalid_version_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            1 => (0u32..=1999, 1u32..=12, 1u32..=31)
                .prop_map(|(year, month, day)| format!("{year}.{month:02}.{day:02}")),
            1 => (2000u32..=2099, prop_oneof![Just(0u32), Just(13u32)], 1u32..=31)
                .prop_map(|(year, month, day)| format!("{year}.{month:02}.{day:02}")),
            1 => (2000u32..=2099, 1u32..=12, prop_oneof![Just(0u32), Just(32u32)])
                .prop_map(|(year, month, day)| format!("{year}.{month:02}.{day:02}")),
            1 => (2000u32..=2099, 1u32..=12).prop_map(|(year, month)| format!("{year}.{month:02}")),
            1 => (2000u32..=2099, 1u32..=12, 1u32..=31)
                .prop_map(|(year, month, day)| format!("{year}.{month:02}.{day:02}.{year}")),
            1 => (2000u32..=2099, 1u32..=12, 1u32..=31)
                .prop_map(|(year, month, day)| format!("{year}.{month:02}.{day:02}x")),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn stable_version_parses_and_orders_chronologically(
            first in (2000u32..=2099, 1u32..=12, 1u32..=31),
            second in (2000u32..=2099, 1u32..=12, 1u32..=31),
            pad_first in prop::bool::ANY,
            pad_second in prop::bool::ANY,
            invalid in invalid_version_strategy(),
        ) {
            let format_version = |(year, month, day): (u32, u32, u32), padded| {
                if padded {
                    format!("{year}.{month:02}.{day:02}")
                } else {
                    format!("{year}.{month}.{day}")
                }
            };
            let first_text = format_version(first, pad_first);
            let second_text = format_version(second, pad_second);
            prop_assert_eq!(stable_version(&first_text).unwrap(), first);
            prop_assert_eq!(stable_version(&second_text).unwrap(), second);
            prop_assert_eq!(
                stable_version(&first_text).unwrap() <= stable_version(&second_text).unwrap(),
                first <= second
            );
            prop_assert_eq!(
                stable_version(&format_version(first, pad_first)).unwrap(),
                stable_version(&format_version(first, !pad_first)).unwrap()
            );
            prop_assert!(stable_version(&invalid).is_err());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn persisted_config_adopts_online_update_iff_pin_matches(
            config_version in version_strategy(),
            plan_version in prop::option::of(version_strategy()),
            online_from in prop::option::of(version_strategy()),
            worker_version in prop::option::of(version_strategy()),
            has_plan_path in prop::bool::ANY,
            write_manifest in prop::bool::ANY,
        ) {
            let fixture = tempfile::tempdir().unwrap();
            let libs_dir = fixture.path().to_path_buf();
            if write_manifest {
                let runtime_dir = libs_dir.join("runtime");
                fs::create_dir_all(&runtime_dir).unwrap();
                let manifest = json!({
                    "schema_version": 2,
                    "plan": {"yt_dlp_version": plan_version},
                    "online_update_from": online_from,
                });
                fs::write(runtime_dir.join("manifest.json"), manifest.to_string()).unwrap();
            }

            let mut config = base_config();
            config.libs_dir = libs_dir;
            config.plan_path = has_plan_path.then(|| fixture.path().join("plan.json"));
            config.yt_dlp_version = config_version.clone();
            config.worker_yt_dlp_version = worker_version.clone();
            let before = config.clone();

            let after = persisted_config(config);
            let pin_matches = write_manifest
                && !has_plan_path
                && online_from.as_deref() == Some(config_version.as_str());

            prop_assert_eq!(after.libs_dir, before.libs_dir);
            prop_assert_eq!(after.plan_path, before.plan_path);
            if pin_matches {
                if let Some(adopted) = &plan_version {
                    prop_assert_eq!(&after.yt_dlp_version, adopted);
                    if worker_version.as_deref() == Some(config_version.as_str()) {
                        prop_assert_eq!(after.worker_yt_dlp_version, Some(adopted.clone()));
                    } else {
                        prop_assert_eq!(after.worker_yt_dlp_version, worker_version);
                    }
                } else {
                    prop_assert_eq!(after.yt_dlp_version, config_version);
                    prop_assert_eq!(after.worker_yt_dlp_version, worker_version);
                }
            } else {
                prop_assert_eq!(after.yt_dlp_version, config_version);
                prop_assert_eq!(after.worker_yt_dlp_version, worker_version);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn derive_runtime_id_is_deterministic_and_field_sensitive(
            version in version_strategy(),
            python_request in prop::option::of("[a-z]{1,8}"),
            offline in prop::bool::ANY,
            worker_hash in "[0-9a-f]{64}",
        ) {
            let mut plan = base_plan();
            plan.yt_dlp_version = version.clone();
            plan.python_request = python_request.clone();
            plan.offline = offline;

            let id = derive_runtime_id(&plan, &worker_hash).unwrap();
            prop_assert_eq!(derive_runtime_id(&plan, &worker_hash).unwrap(), id.clone());
            let id_prefix = format!("yt-dlp-{}-uv-", version);
            prop_assert!(id.starts_with(&id_prefix));

            let mut mutated = plan.clone();
            mutated.yt_dlp_version = format!("{version}-x");
            prop_assert_ne!(derive_runtime_id(&mutated, &worker_hash).unwrap(), id.clone());

            let mut mutated = plan.clone();
            mutated.python_request = python_request
                .map(|request| format!("{request}x"))
                .or_else(|| Some("3.13".into()));
            prop_assert_ne!(derive_runtime_id(&mutated, &worker_hash).unwrap(), id.clone());

            let mut mutated = plan.clone();
            mutated.offline = !plan.offline;
            prop_assert_ne!(derive_runtime_id(&mutated, &worker_hash).unwrap(), id.clone());

            let mut mutated = plan.clone();
            mutated.wheelhouse = Some(PathBuf::from("wheelhouse"));
            prop_assert_ne!(derive_runtime_id(&mutated, &worker_hash).unwrap(), id.clone());

            let mut mutated = plan.clone();
            mutated.artifacts[0].sha256 = "b".repeat(64);
            prop_assert_ne!(derive_runtime_id(&mutated, &worker_hash).unwrap(), id.clone());

            let mut mutated = plan.clone();
            mutated.artifacts[0].name = "yt-dlp-other".into();
            prop_assert_ne!(derive_runtime_id(&mutated, &worker_hash).unwrap(), id.clone());

            let mut mutated = plan.clone();
            mutated.environment["variant"] = json!(offline);
            prop_assert_ne!(derive_runtime_id(&mutated, &worker_hash).unwrap(), id.clone());

            let other_hash = format!("{worker_hash}0");
            prop_assert_ne!(derive_runtime_id(&plan, &other_hash).unwrap(), id.clone());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn resolve_plan_file_enforces_schema2_contract(
            version in version_strategy(),
            sha in "[0-9a-fA-F]{64}",
            scheme in prop_oneof![Just("https://"), Just("file://")],
            binary_only in prop::bool::ANY,
            wheel_first in prop::bool::ANY,
            offline in prop::option::of(prop::bool::ANY),
            with_wheelhouse in prop::bool::ANY,
        ) {
            let fixture = tempfile::tempdir().unwrap(); let path = fixture.path().join("plan.json");
            let mut config = base_config(); config.yt_dlp_version = version.clone();
            let binary_name = binary_asset_name().unwrap();
            let binary = json!({"name": binary_name, "url": format!("{scheme}downloads/{binary_name}"), "sha256": &sha});
            let wheel_name = format!("yt_dlp-{version}-py3-none-any.whl");
            let wheel = json!({"name": wheel_name, "url": format!("https://pypi.org/{wheel_name}"), "sha256": &sha});
            let artifacts = if binary_only { vec![binary.clone()] }
                else if wheel_first { vec![wheel.clone(), binary.clone()] }
                else { vec![binary.clone(), wheel.clone()] };
            let mut valid = json!({"schema_version": MANIFEST_SCHEMA_VERSION, "yt_dlp": version.clone(), "artifacts": artifacts});
            if let Some(flag) = offline { valid["offline"] = json!(flag); }
            if with_wheelhouse { valid["wheelhouse"] = json!(fixture.path().join("wh").display().to_string()); }
            fs::write(&path, valid.to_string()).unwrap();
            let plan = resolve_plan_file(&path, &config).unwrap();
            prop_assert_eq!(plan.artifacts[0].kind, ArtifactKind::Binary);
            let expected_sha = sha.to_ascii_lowercase();
            prop_assert_eq!(
                plan.artifact(ArtifactKind::Binary).unwrap().sha256.as_str(),
                expected_sha.as_str()
            );
            prop_assert_eq!(plan.offline, offline.unwrap_or(false));
            prop_assert_eq!(plan.wheelhouse.is_some(), with_wheelhouse);
            if with_wheelhouse {
                prop_assert!(plan.wheelhouse.as_ref().unwrap().is_absolute());
            }
            let mut violations = Vec::new();
            let mut v = valid.clone(); v["schema_version"] = json!(MANIFEST_SCHEMA_VERSION + 1); violations.push(v);
            let mut v = valid.clone(); v["python"] = json!("3.12"); violations.push(v);
            let mut v = valid.clone(); v["yt_dlp"] = json!(format!("{version}-bad")); violations.push(v);
            let mut v = valid.clone(); v["artifacts"][0]["sha256"] = json!("0".repeat(63)); violations.push(v);
            let mut v = valid.clone(); v["artifacts"][0]["url"] = json!("http://downloads/binary"); violations.push(v);
            let mut v = valid.clone(); v["artifacts"][0]["url"] = json!("downloads/binary"); violations.push(v);
            let mut v = valid.clone(); v["artifacts"].as_array_mut().unwrap().push(binary.clone()); violations.push(v);
            let mut v = valid.clone(); v["artifacts"][0]["name"] = json!("yt-dlp_unsupported.bin"); violations.push(v);
            let mut v = valid.clone(); v["offline"] = json!("yes"); violations.push(v);
            let mut v = valid.clone(); v["wheelhouse"] = json!("relative/wh"); violations.push(v);
            let mut v = valid.clone(); v["artifacts"] = json!([wheel.clone()]); fs::write(&path, v.to_string()).unwrap();
            prop_assert_eq!(resolve_plan_file(&path, &config).unwrap_err().code(), RuntimeErrorCode::ResolveFailure.as_str());
            for violation in &violations {
                fs::write(&path, violation.to_string()).unwrap();
                prop_assert_eq!(resolve_plan_file(&path, &config).unwrap_err().code(), RuntimeErrorCode::ConfigInvalid.as_str());
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 128,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn parse_sums_sha256_accepts_iff_single_valid_matching_entry(
            asset in "[a-z]{1,12}",
            digest in "[0-9a-fA-F]{64}",
            separator in prop_oneof![Just(" "), Just("  "), Just("\t")],
            star_prefix in prop::bool::ANY,
            star_distractor in prop::bool::ANY,
            distractor_count in 0usize..4,
            blank_line in prop::bool::ANY,
        ) {
            let other_digest = "f".repeat(64);
            let distractor_asset = format!("{asset}x");
            let mut lines = Vec::new();
            for _ in 0..distractor_count {
                let name = if star_distractor { format!("*{distractor_asset}") } else { distractor_asset.clone() };
                lines.push(format!("{other_digest}{separator}{name}"));
            }
            if blank_line { lines.push(String::new()); }
            let star = if star_prefix { "*" } else { "" };
            lines.push(format!("{digest}{separator}{star}{asset}"));
            let body = lines.join("\n");
            prop_assert_eq!(parse_sums_sha256(body.as_bytes(), &asset).unwrap(), digest.to_ascii_lowercase());
            let mut duplicate = lines.clone();
            duplicate.push(format!("{digest}{separator}{asset}"));
            prop_assert!(parse_sums_sha256(duplicate.join("\n").as_bytes(), &asset).is_err());
            let mut conflicting = lines.clone();
            conflicting.push(format!("{}{separator}{asset}", "e".repeat(64)));
            prop_assert!(parse_sums_sha256(conflicting.join("\n").as_bytes(), &asset).is_err());
            let mut extra_field = lines.clone();
            extra_field.push(format!("{digest}{separator}{asset}{separator}extra"));
            prop_assert!(parse_sums_sha256(extra_field.join("\n").as_bytes(), &asset).is_err());
            let mut bad_hash = lines.clone();
            bad_hash.push(format!("{}{separator}{asset}", "g".repeat(64)));
            prop_assert!(parse_sums_sha256(bad_hash.join("\n").as_bytes(), &asset).is_err());
            let missing = format!("{asset}yy");
            prop_assert!(parse_sums_sha256(body.as_bytes(), &missing).is_err());
            prop_assert!(parse_sums_sha256(&[0xff, b'\n'], &asset).is_err());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn curl_to_memory_redacts_credentials_query_and_fragment(
            user in "usr_[a-zA-Z0-9]{12}",
            pass in "pwd_[a-zA-Z0-9]{12}",
            query_secret in "qry_[a-zA-Z0-9]{12}",
            frag_secret in "frg_[a-zA-Z0-9]{12}",
            exit in 1i32..=99,
            oversize in prop::bool::ANY,
            with_path in prop::bool::ANY,
        ) {
            let url = if with_path {
                format!("https://{user}:{pass}@fixtures.invalid/dir/SHA2-256SUMS?tok={query_secret}#{frag_secret}")
            } else {
                format!("https://{user}:{pass}@fixtures.invalid?tok={query_secret}#{frag_secret}")
            };
            let _reset = if oversize {
                inject(Some(vec![response(b"oversize", 200, 0)]), vec![])
            } else {
                inject(Some(vec![response([], 0, exit)]), vec![])
            };
            let error = curl_to_memory(&url, 4).unwrap_err();
            drop(_reset);
            prop_assert_eq!(error.code, RuntimeErrorCode::DownloadFailure);
            for secret in [&user, &pass, &query_secret, &frag_secret] {
                prop_assert!(!error.message.contains(secret.as_str()));
            }
        }
    }
}
