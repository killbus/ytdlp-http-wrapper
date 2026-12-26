# PRD: Resident Worker YouTube Extraction Latency Optimization

## Background & Problem

In production (`BACKEND=resident`, `WORKER_POOL_SIZE=2`, `yt-dlp stable@2026.12.12`, `deno 2.9.10`, `yt_dlp_ejs 0.9.0`), repeated `/run` requests extracting YouTube metadata and stream URLs take **8.95s–29.69s** per call, even though a single bare YouTube API RTT from the host takes **~1.1s** and the Rust HTTP wrapper + resident IPC overhead is negligible.

Root cause (see `research/youtube-extract-latency-profile.md`): `worker/ytdlp_worker.py` creates and destroys a fresh `yt_dlp.YoutubeDL(options)` per request. As a result, every single resident request repeats avoidable work:
1. Re-downloads ~2 MB YouTube player JS files (`e03ac44d-tcl`, `e03ac44d-tv`) for both `sts` extraction and JS challenge solving (`EJSBaseJCP._ENABLE_PREPROCESSED_PLAYER_CACHE = False`).
2. Re-runs full 2 MB Meriyah AST parsing + Astring codegen in Deno on every challenge solve because `preprocessed_player` is discarded.
3. Re-downloads static-URL YouTube client configs (`tv_downgraded` / `tv` / `web` `ytcfg`) on every request.
4. Destroys and recreates TCP/TLS Keep-Alive connection pools (`RequestsHTTPAdapter` / `urllib3.PoolManager`) and `SSLContext` on every request.
5. Re-spawns `deno --version` (`JsRuntime._info`) and re-evaluates the 1,700+ default extractor ordering (`add_default_info_extractors`) on every request.

## Requirements

- **R1 — Public YouTube player artifact caching**: Within a resident worker process, cache immutable content-addressed YouTube player artifacts (`preprocessed_player`, `sts`, and `sigfuncs`) in bounded in-memory LRU caches (no unbounded disk writes), with automatic eviction and single-retry fallback to the uncached upstream path if a cached `preprocessed_player` causes a JS challenge solve error.
- **R2 — Strict-isolation YouTube client config (`ytcfg`) caching**: Within a resident worker process, cache non-video-ID-dependent YouTube client configs (`ytcfg`) in a bounded, short-TTL in-memory LRU cache strictly isolated by the full request cookiejar content digest, transport/proxy/header/geo/extractor options, returning deep-copied dicts and automatically evicting entries touched by any failing request (`exit_code != 0` or exception). Video-ID-dependent clients (such as `web_embedded`) must never be cached.
- **R3 — Transport-only HTTP/TLS Keep-Alive pooling**: Reuse transport-level HTTP/TLS connection pools (`RequestsHTTPAdapter` + `SSLContext`) across requests inside a resident worker while keeping per-request `RequestsSession`, `cookiejar`, and request headers completely fresh and isolated. Pool keys must isolate TLS verification, CA source, legacy SSL, source address, and proxies; requests using client certificates (`client_cert`) or traffic-debug verbosity must bypass pooling; idle pools must expire on a bounded TTL; failing requests must evict used pools; worker shutdown must close all pooled connections cleanly.
- **R4 — Local initialization overhead elimination**: Within a resident worker process, cache `JsRuntime._info` binary probe results (validated by binary `os.stat` `(mtime_ns, size)` and `PATH` so in-place runtime upgrades invalidate automatically) and cache the immutable default extractor list for `add_default_info_extractors` when `allowed_extractors == ['default']` (while keeping per-request `UnsupportedURLIE` instance isolation).
- **R5 — Cache control, version resilience, and zero cross-request leakage**:
  - Respect `--no-cache-dir` (`cachedir is False`, bypass data caches for that request) and `--rm-cache-dir` (`rm_cachedir` truthy, clear worker caches).
  - Never cache video-specific metadata, watch webpages, player API responses, or signed media URLs across requests.
  - All `yt_dlp` hooks must feature-detect upstream symbols and degrade cleanly to stock `yt_dlp` behavior if a future `yt-dlp` online update changes internal signatures or if tests supply a minimal fake `yt_dlp` module.
  - Separate `YtDlpRuntime` instances in the same Python process must never double-wrap hooks or share mutable cache state.
- **R6 — Full preservation of existing contracts and specs**:
  - Preserve 100% of existing `worker/ytdlp_worker.py` invariants (`.trellis/spec/wrapper/backend/process-lifecycle.md §8`): per-request `cwd`/`TMPDIR`/`TMP`/`TEMP`/`tempfile.tempdir` save & idempotent restore, OS fd 1/2 isolation to `os.devnull`, 10 MiB UTF-8-safe `_BoundedTextStream` capture, sanitized error framing, and length-prefixed JSON protocol v1.
  - Preserve `.trellis/spec/wrapper/backend/dependency-sources.md` ("do not ... make Deno a pool"): no persistent Deno daemon or Deno process pool.
  - Keep all changes confined to the Python resident worker (`worker/ytdlp_worker.py`) and its test suite (`tests/test_ytdlp_worker.py`) plus Trellis spec/task docs; zero changes to Rust production code, `Cargo.toml`, `Dockerfile`, or CI workflows.

## Acceptance Criteria

- **AC1 (Player artifact cache hit + self-healing fallback)**: Deterministic unit tests in `tests/test_ytdlp_worker.py` prove that:
  1. Repeated EJS solves for the same `player_url` hit the in-memory `preprocessed_player` cache without calling `_get_player` a second time and without writing `player:*` files to disk cache.
  2. A simulated Deno/EJS failure (exception or per-request error response) on a cached `preprocessed_player` evicts the stale entry and retries once via the uncached path to succeed.
  3. Repeated `_extract_signature_timestamp` (`sts`) and `sigfuncs` lookups hit the bounded in-memory cache without re-downloading `player.js`, and returned `sigfuncs` lists are isolated copies.
- **AC2 (`ytcfg` strict cookie/option isolation, TTL, deep-copy, and failure eviction)**: Deterministic unit tests prove that:
  1. Identical cookiejar + options + allowlisted client (`tv_downgraded`, `tv`, etc.) hits the `ytcfg` cache on the second request and returns an independent deep copy (mutating the returned dict does not affect the next request).
  2. Different cookies, modified cookie contents, different proxy/source_address/headers/extractor_args, or non-allowlisted clients (`web_embedded`, unknown clients) never share cached `ytcfg`.
  3. Expired TTL entries miss and refetch; a request exiting with non-zero `exit_code` evicts `ytcfg` entries touched during that request.
- **AC3 (Transport-only HTTP adapter pooling & isolation)**: Deterministic unit tests prove that:
  1. Sequential requests with matching transport keys reuse the same pooled `RequestsHTTPAdapter` while receiving distinct per-request `RequestsSession` and `cookiejar` objects, and `session.close()` does not close the pooled adapter.
  2. Different `(verify, prefer_system_certs, legacy_ssl, source_address, proxies)` keys never share adapters; requests with `client_cert` or `verbose=True` bypass pooling.
  3. LRU eviction, idle TTL expiry, non-zero-exit eviction, and `Worker` shutdown (`runtime.close()`) each invoke underlying `close_pool()` on pooled adapters.
- **AC4 (`JsRuntime._info` probe cache & default extractor fast path)**: Deterministic unit tests prove that:
  1. `JsRuntime._info` avoids re-probing on repeated calls when binary `(mtime_ns, size)` and `PATH` are unchanged, and invalidates immediately when binary metadata or `PATH` changes.
  2. `add_default_info_extractors` skips rebuilding `orderedSet_from_options` on subsequent default calls while preserving exact extractor order and fresh `UnsupportedURLIE` per instance, and falls back to upstream logic for non-default `allowed_extractors`.
- **AC5 (Cache-control flags, runtime isolation, and graceful degradation)**: Deterministic unit tests prove that:
  1. `--no-cache-dir` bypasses reading/writing worker data caches; `--rm-cache-dir` clears worker caches.
  2. Two `YtDlpRuntime` instances in the same process install hooks idempotently (no double-wrapping) and keep completely separate cache state; outside `execute()` hooks are pure pass-throughs.
  3. Minimal/stub `yt_dlp` modules missing internal submodules/attributes (including existing `FdIsolationTests`) continue to run cleanly with zero errors.
- **AC6 (All repository gates green)**: All 6 verification gates pass with zero skipped or weakened tests:
  1. `cargo fmt --check`
  2. `cargo clippy --locked --all-targets -- -D warnings`
  3. `cargo test --locked`
  4. `cargo build --locked --release`
  5. `python -m unittest tests.test_ytdlp_worker -v`
  6. `python scripts/ci.py script-tests`
