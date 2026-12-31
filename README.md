# ytdlp-http-wrapper

Lightweight HTTP wrapper that executes `yt-dlp` commands and returns JSON results.
Before serving, boot installs or validates one pinned runtime under `--libs-dir`.
The CLI backend remains the default; the resident backend is explicitly selected.

Resident caches belong to individual workers. `--rm-cache-dir` clears the current
worker's data caches and calls yt-dlp's disk cache removal before any download;
used alone it only removes caches. It does not broadcast to other workers.
`--no-cache-dir` bypasses player data and preprocessed-player caches; JS runtime
information, extractor structure and HTTP transport reuse remain independent.
Combining these two flags retains the upstream behavior of disabled disk caches.

## Quick Start

```bash
docker run -d -p 127.0.0.1:8080:8080 \
  -e HOST=0.0.0.0 -e MAX_CONCURRENT_PROCESSES=4 \
  --tmpfs /tmp:rw,exec,nosuid,nodev,size=512m,mode=1777 \
  --memory 1g --stop-timeout 15 \
  ghcr.io/killbus/ytdlp-http-wrapper

# download audio from YouTube
curl -s -X POST http://localhost:8080/run \
  -H "Content-Type: application/json" \
  -d '{"args": ["-f", "bestaudio", "https://www.youtube.com/watch?v=dQw4w9WgXcQ"]}'
```

## API

### `POST /run` | `GET /run`

| Field | Type | Required | Default |
|---|---|---|---|
| `args` | `string[]` | yes | — |
| `timeout_seconds` | `int` | no | `30` |
| `work_timeout_seconds` | `int` | no | unset |

`timeout_seconds` retains its 1–300 second execution budget (CLI admission
queue time is excluded). Optional `work_timeout_seconds` is clamped to 1–60
seconds and covers runtime-lease acquisition, admission and execution from
request start. The earlier execution or work deadline wins. Expiry before
admission starts no process or temporary directory; running work uses the
normal supervisor cleanup. CLI timeout and pre-admission work expiry return
HTTP 200 with `exit_code: -1`; running resident work retains its existing
infrastructure-error mapping.
Cleanup is separately timed and may add latency; a TCP disconnect alone does
not prove handler cancellation or process exit. This field is rejected for
runtime-update requests, whose existing update contract is unchanged.

Argument validation uses the selected runtime's yt-dlp option definitions,
including aliases, abbreviations, short clusters and attached values. A `--`
consumed as an option value does not end validation. Denied options return
HTTP 422 `ARG_REJECTED`; unknown, ambiguous or incomplete argument structure
returns HTTP 422 `ARG_PARSE` before execution resources are allocated.
Dynamic argument expansion (`--alias`, `--preset-alias` / `-t`, and explicit
configuration files) also returns `ARG_PARSE` when not already denied: expand
these into explicit arguments so their policy can be checked.

Response `200 OK`:
```json
{ "exit_code": 0, "stdout": "...", "stderr": "" }
```

`--update` and `-U`, used alone, update the service's managed yt-dlp runtime
to the latest stable version. Both the standalone binary and Python package
are updated; resident workers restart before success is returned. For example:

```bash
curl -s http://localhost:8080/run \
  -H 'Content-Type: application/json' \
  -d '{"args":["--update"],"timeout_seconds":300}'
```

The response reports the old/new version or that yt-dlp is already current.
Updates wait for running requests and pause new executions until complete.
Failures return a nonzero exit code; timeouts use `-1`. The old installation
is restored if installation or worker startup fails. An interrupted update is
also recovered at the next boot. The request budget includes waiting for active
requests; stopping processes and restoring the worker can add cleanup latency.
GET `/run?args=-U&timeout_seconds=300` has the same behavior.

Online selection persists in the runtime manifest across restarts with the same
deployment pin. Changing `RUNTIME_YTDLP_VERSION` explicitly selects that version.
For example, after updating from configured version A to B, restarting with A
keeps B; changing the configured version to C selects C at startup. The configured
pin is the initial version and selection anchor, so it can differ from the running
version after an explicit update.
Keep the libs volume to preserve the selection. Updates require the managed
runtime with official sources; `RUNTIME_PLAN`, `WORKER_PYTHON` and `WORKER_PATH`
overrides reject updates explicitly. Combined update/download arguments and
`--update-to` return HTTP 422. No automatic periodic updates are performed.

Timeouts return HTTP 200 with `exit_code: -1`. The 1–300 second execution
budget excludes queueing and includes output pipe completion. Termination can
add 3 seconds of Unix SIGTERM grace plus up to 2 seconds for forced process
cleanup; filesystem cleanup and response delivery take additional time. Windows
terminates the JobObject immediately. Each output stream retains its first
10 MiB and drains excess bytes without retaining them.

#### Metadata output and media availability

For metadata-only requests such as `--print '%()j' --skip-download`,
`exit_code: 0` means extraction completed successfully; it does not guarantee
that the returned media URLs are immediately readable. These requests bypass
yt-dlp's downloader, including its wait for media availability. The wrapper
returns the extraction result without adding an implicit readiness wait.

Depending on the runtime and extractor, formats may include
[`available_at`](https://github.com/yt-dlp/yt-dlp/blob/2026.12.12/yt_dlp/extractor/common.py#L259),
a Unix timestamp in **seconds**, potentially fractional. Retain this field
alongside URLs and headers for the formats actually selected (`requested_formats`,
or the single selected format). Before the first media request, including an
index/Range probe, wait until the maximum timestamp across the selected video
and audio formats. Reapply this rule when resolving fresh URLs.

Consumer pseudocode:

```text
timestamps = available_at values present on the selected formats
require every timestamp is a finite, nonnegative number
ready_at_seconds = max([0] + timestamps)
wait_ms = max(0, ceil(ready_at_seconds * 1000 - unix_now_ms()))
require wait_ms is finite and fits the consumer's remaining time budget
await cancellable_delay(wait_ms)
read the selected media URLs
```

Keep resolver and consumer clocks synchronized, preserve fractional seconds
until conversion, and use the consumer's deadline/cancellation policy for the
wait. If the required wait exceeds that budget, fail or defer the request; do
not shorten the wait and read early. Missing or past timestamps add no declared
wait, but do not promise successful access. Derive the delay from each result
rather than using a fixed sleep; cache changes are not required.

## Configuration

All options accept CLI flags (local dev) or environment variables (Docker). CLI flags take precedence.

| Flag | Short | Env | Default | Description |
|---|---|---|---|---|
| `--host` | — | `HOST` | `127.0.0.1` | Bind address |
| `--port` | `-p` | `PORT` | `8080` | Listen port |
| `--libs-dir` | `-l` | `LIBS_DIR` | `libs` | Private installation root containing `runtime/` and `staging/` |
| `--runtime-yt-dlp-version` | — | `RUNTIME_YTDLP_VERSION` | `2026.10.26` | Initial version for both binary and wheel; same pin preserves explicit online updates; never `latest` |
| `--runtime-python` | - | `RUNTIME_PYTHON` | unset | uv request; reuse validated interpreter on updates |
| `--runtime-uv` | - | `RUNTIME_UV` | `uv` | Deployment-provided executable |
| `--runtime-python-release` | - | `RUNTIME_PYTHON_RELEASE` | unset | Removed PBS input; boot rejects with migration guidance |
| `--runtime-plan` | - | `RUNTIME_PLAN` | unset | Schema-2 pinned binary/optional wheel source plan |
| `--backend` | — | `BACKEND` | `cli` | `cli` or `resident`; no automatic fallback |
| `--worker-python` | — | `WORKER_PYTHON` | installed runtime interpreter | Explicit interpreter override for resident only |
| `--worker-path` | — | `WORKER_PATH` | installed runtime worker copy | Explicit script override for resident only |
| `--worker-python-path` | — | `WORKER_PYTHONPATH` | unset | Extra package paths, separated by `;` on Windows or `:` on Unix; appended after runtime packages |
| `--worker-yt-dlp-version` | — | `WORKER_YTDLP_VERSION` | runtime yt-dlp version | Must equal the runtime pin if set; mismatch fails boot with `RUNTIME_VERSION_MISMATCH` |
| `--worker-pool-size` | — | `WORKER_POOL_SIZE` | `1` | Resident pool capacity; must be at least 1, including when CLI is selected |
| `--max-concurrent` | — | `MAX_CONCURRENT_PROCESSES` | CPU×2 | Max concurrent yt-dlp processes |
| `--temp-dir` | — | `YTDLP_TEMP_DIR` | OS temp directory | Existing parent for isolated request temporary files |
| `--denied-args` | — | `DENIED_ARGS` | *(built-in list)* | JSON blocklist; `[]` disables this blocklist, retaining structural argument validation |
| | | `RUST_LOG` | `info` | Tracing level (EnvFilter) |

```bash
# with CLI flags
cargo run -- --host 0.0.0.0 -p 3000 -l /tmp/libs

# with env vars (Docker style)
HOST=0.0.0.0 PORT=3000 cargo run
```

### One Installed Runtime

Both backends use the same completed installation, but consume distinct artifacts:

- CLI executes the official standalone yt-dlp binary from `runtime/bin/` per
  request. It does **not** launch `python -m yt_dlp`.
- Resident runs an isolated CPython subprocess from a uv-created virtual
  environment. The worker protocol, process containment and pool are unchanged.
  The embedded worker script is copied into each prepared runtime.

```text
LIBS_DIR/                         # private to one instance, location-bound
  runtime/                        # the only installed runtime
    manifest.json                 # schema 2: request plus observed identities
    artifacts/                    # verified binary, optional pinned plan wheel
    bin/yt-dlp.exe                # Windows; bin/yt-dlp on Unix
    python/Scripts/python.exe     # Windows; python/bin/python on Unix
    python/                       # relocatable venv and uv-installed packages
    worker/ytdlp_worker.py
  uv-python/                      # stable managed base interpreters; never moved
  uv-cache/                       # private uv cache, not the user's global cache
  staging/<unique-attempt>/       # preparation only, never selectable
```

Installation completes before backend startup/listener binding. Explicit resident
interpreter/script overrides still win but never bypass installation validation.
Installed venv package paths come first; `--worker-python-path` appends extra paths.
Worker version must equal the selected runtime version. Ordinary download
requests do not invoke uv. Explicit `/run --update` requests discover and install
the latest stable version; there is no background or periodic self-update.

### Python Ownership And Reuse

Deployment supplies uv (Docker pins official `ghcr.io/astral-sh/uv:0.11.29`);
Rust does not update it or enumerate Python releases. First install runs
`uv venv --no-project --relocatable --managed-python --python cpython`, letting
uv discover/download managed CPython. `--runtime-python` passes an explicit uv
request instead (version/specifier or external interpreter path). External
interpreters must remain available at their original location for the runtime's
lifetime. There is no compiled default Python minor series.

Next, `uv pip install --python <venv-python> --no-build --link-mode copy
"yt-dlp[default]==<explicit-version>"` resolves the package and upstream-recommended
default dependencies, including the local EJS solver, followed by `uv pip check`.
Upstream wheel metadata and uv select compatible dependency versions; the wrapper
does not pin EJS separately. Source-build backends remain disabled.
uv enforces Requires-Python, Requires-Dist and wheel compatibility against the
**already chosen interpreter**; it does not search all Python versions to satisfy
every dependency. Incompatibility rejects boot with uv's diagnostic: correct the
pin or `--runtime-python`, then restart. There is no automatic version fallback.
A read-only Python probe imports yt-dlp and loads the worker to check compatibility.
It also requires EJS distribution metadata, in-venv package/solver imports and
nonempty `lib()`/`core()` resources. The production probe does not execute Deno or
solve a YouTube challenge.

Updates prefer the previous validated base interpreter when the Python request
has not changed, rather than upgrading Python because yt-dlp changed. Base paths
are outside replaceable staging/runtime. `--relocatable` alone is **not** a portable
base-interpreter promise. Boot probes both staging and the published environment,
checks the venv prefix/import location and rejects bases in replaceable storage.
Do not move the whole private root while retaining its venv.

Identity records the dependency request, actual Python version/base path/executable
hash, distribution names/versions, binary pins and embedded worker hash. It is not
a universal package/interpreter lock. Valid reuse checks local artifacts and the
recorded environment without network metadata, uv resolution, or staging creation;
uv can even be absent. This does not rehash every Python library/package file or
lock transitive versions for a fresh rebuild. Missing/corrupt environments are
prepared again before use. There is no history store or old-version fallback.

The exact `yt-dlp[default]` requirement is part of runtime identity. Existing
schema-2 runtimes installed with the old bare-package recipe are replaced once at
boot, even with the same yt-dlp pin. Stop all users of the private libs directory
before restarting; preserve the volume, cookies mount, explicit pin and resident
backend setting. No manual volume deletion or hot swap is needed. The first repair
requires network access or a complete offline wheelhouse; candidate preparation
failure leaves the old runtime intact but does not admit requests. A repaired,
unchanged runtime reuses without uv or source/network access.

### Sources And Prerequisites

Native installations need uv 0.11.29 (the deployment pin; other versions require
validation) and system curl. `--runtime-uv` / `RUNTIME_UV` overrides the executable;
use an absolute path when not on PATH. Binary acquisition uses the official
`releases/download/<version>/` URLs for the platform binary and `SHA2-256SUMS`,
without calling the GitHub release API or requiring a GitHub token. Exactly one
valid checksum entry for the platform binary is required; missing/invalid/ambiguous
entries or mismatched downloaded bytes reject installation. Verified bytes are retained.
uv owns Python/package downloads and installation, not Rust PBS URL/digest tables.
Boot ignores ambient `UV_*` configuration and project/uv.toml files, uses private
uv directories, and leaves standard proxy/TLS handling to the tools. curl artifact
limits remain 512 MiB and 300 seconds; these are not claimed as uv limits. Only Rust
artifact download failures retry (three attempts, cleanup first). uv failures reject
boot directly. Neither the base-interpreter store nor global caches are deleted.

Schema-1 plans and `--runtime-python-release` / `RUNTIME_PYTHON_RELEASE` are
**rejected**, not ignored. Remove the PBS input; use a uv request or a provisioned
stable interpreter. Schema-1 installed manifests trigger preparation before
retirement. Historical Trellis design documents describe the superseded schema.

Schema-2 plans retain a hash-pinned platform binary and optional hash-pinned
pure-Python yt-dlp wheel. Replace example paths/hashes with actual trusted inputs:

```json
{
  "schema_version": 2,
  "yt_dlp": "2026.10.26",
  "offline": true,
  "wheelhouse": "/absolute/offline-wheelhouse",
  "artifacts": [
    {"name": "yt-dlp_linux", "url": "file:///absolute/yt-dlp_linux", "sha256": "<64 hex digits>"},
    {"name": "yt_dlp-2026.10.26-py3-none-any.whl", "url": "file:///absolute/yt_dlp-2026.10.26-py3-none-any.whl", "sha256": "<64 hex digits>"}
  ]
}
```

`offline` defaults false; `wheelhouse` is optional. Offline sets uv's
`--offline --no-index`: provision a stable interpreter with `--runtime-python`
and supply the complete default-extra dependency closure, including EJS wheels.
Missing wheels fail boot; there is no fallback to bare yt-dlp. uv checks the
explicit version against wheel metadata and resolves dependencies. Rust does not
parse PEP 440/508. URLs may
use https:// or file://; endpoint changes alone do not change artifact identity.
The wheelhouse is an input source, not a transitive hash lock.

The default yt-dlp pin is `2026.10.26`. Official GitHub release metadata and PyPI
wheel metadata were verified available on 2026-11-08; the former `2026.09.23` pin
returned 404 on both sources. Metadata availability is not successful live-boot
evidence: CI must still exercise the real entrypoint. The installer never
silently substitutes a release, and offline fixtures are not live evidence.

### Deployment And Recovery (A8/A9)

Use one **private canonical `LIBS_DIR` for one instance's entire serving lifetime**.
Deployment must serialize **stop -> await all old consumers and children -> start**,
including backend/installer children and any external runtime consumers. No other
wrapper or filesystem writer may share the root. `runtime/` and `staging/` must be
ordinary directories on one local filesystem, not separate mounts, symlinks or
reparse points. `runtime/` is reserved for the installer, even with a missing or
corrupt manifest. This is an operator-enforced precondition, not automatic locking,
leases, or shared-root multi-instance support. Give overlapping instances separate
private roots instead of rolling replacements in the same root.

For ordinary boot installation, preparation acquires the binary and lets uv prepare/validate the candidate, then syncs its manifest
(and candidate directory on Unix) before touching the old runtime.
**Preparation failure preserves old bytes but rejects boot.**
After verification, publication invalidates the old manifest, removes the old tree,
then renames the candidate into the now-absent `runtime/` path. On Unix the specified
directory syncs also run; Windows sharing/permission failures are surfaced, not
bypassed with copy-over. This boot replacement has no saved old tree.

Explicit online updates stop/await consumers inside the running service and
rename the previous runtime to `update-backup/` before publication. Once the
new backend starts, the backup is retired and removed. Before that commit point,
failure or a subsequent boot restores the backup. This is a temporary update
transaction, not a retained version history or a power-loss durability guarantee.

Deletion plus rename is **not atomic** and does not promise old-or-new crash or
power-loss durability. Failure or death after retirement starts may leave
`runtime/` absent or invalid; boot fails without starting a backend. A failed
post-rename sync/check may leave the candidate at `runtime/`, but returns no usable
paths. The next startup validates that location and reinstalls if necessary.
Correct the reported source, permission or filesystem issue and restart under the
same stop/await/start rule; do not expect service to resume using an old version.

Only this invocation's owned staging is cleaned, after its writers/children are
stopped and awaited; no complete manifest is required for partial-work cleanup.
Uncertain ownership/quiescence or failed cleanup is reported and work is preserved.
Another invocation's or a crashed boot's staging is never adopted or swept by age
or marker. Legacy flat `libs/yt-dlp(.exe)` files and old `versions/` stores are
neither used nor migrated/deleted automatically. While all consumers are stopped,
identify and manually move/remove only confirmed obsolete entries and inactive
staging, or choose a fresh private root. **Do not blanket-delete `libs/`.**

## Installation

### Docker (recommended)

```bash
docker run -d -p 127.0.0.1:8080:8080 \
  -e HOST=0.0.0.0 -e MAX_CONCURRENT_PROCESSES=4 \
  --tmpfs /tmp:rw,exec,nosuid,nodev,size=512m,mode=1777 \
  --memory 1g --stop-timeout 15 \
  ghcr.io/killbus/ytdlp-http-wrapper
```

For a local build with the same limits and a downloads volume:

```bash
docker compose up --build -d
```

See [process lifecycle operations](docs/process-lifecycle.md) for memory sizing,
shutdown, residue migration and Linux validation. These settings take effect
when the image/configuration is rebuilt and deployed.

### Binary

Download the archive for your platform from
[GitHub Releases](https://github.com/killbus/ytdlp-http-wrapper/releases).
Archives include the release tag and target triple so each platform has its own
download. For Linux x86_64:

```bash
curl -fsSL https://github.com/killbus/ytdlp-http-wrapper/releases/download/v1.2.0/ytdlp-http-wrapper-v1.2.0-x86_64-unknown-linux-gnu.tar.gz \
  | tar xz
./ytdlp-http-wrapper
```

Linux and macOS archives are `.tar.gz`; the Windows x86_64 archive is `.zip`.
Provide uv and the runtime tools described above when running the binary directly;
the Docker image includes these dependencies.

## Development

```bash
scripts/dev.sh          # run locally
python scripts/ci.py    # shared Windows/Linux fixture gates (or bash scripts/ci.sh)
python scripts/ci.py release  # locked host release build
```

See [validation scripts](scripts/README.md) for prerequisites, lightweight script
tests, separate networked Linux/container checks, and evidence boundaries.

## Build

```bash
cargo build --release
docker build -t ytdlp-http-wrapper .
```

See [SPECS.md](SPECS.md) for full technical specification.
