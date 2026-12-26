# Implementation Plan: Resident Worker YouTube Extraction Latency Optimization

Task: `.trellis/tasks/12-26-resident-youtube-extract-perf`
Yardsticks: `prd.md`, `design.md` (locked via `approval.md`), `.trellis/spec/wrapper/backend/process-lifecycle.md`, `.trellis/spec/wrapper/backend/dependency-sources.md`.

## Hard Rules

1. Modify ONLY `worker/ytdlp_worker.py` and `tests/test_ytdlp_worker.py`.
2. Do NOT touch any Rust file, `Cargo.toml`, `Cargo.lock`, `Dockerfile`, `scripts/`, `.github/`, or any frozen task/spec artifact.
3. Preserve LF line endings on all modified files; write JSON artifacts in UTF-8 without BOM.
4. Preserve 100% of existing tests and property tests in `tests/test_ytdlp_worker.py` without weakening any assertion.
5. Append a short stage summary to `review/implement-progress.md` after each stage.
6. Never run `git commit`, `git push`, `git merge`, or any destructive git command.

## Ordered Stages

### Stage 1: Core Cache Infrastructure & Worker Lifecycle (`design.md §4.1`, `§4.2`, `§4.7`)
- Implement thread-safe `_LruCache` (absolute/idle TTL, injectable clock, `on_evict` outside lock), `_ResidentCacheState`, `_ExecutionContext`, and module-level `_ACTIVE_EXECUTION` scoping in `worker/ytdlp_worker.py`.
- Wire `YtDlpRuntime.__init__` (`_cache_state` + `_install_yt_dlp_hooks(self._module)`), `YtDlpRuntime.execute` (`--rm-cache-dir`, `--no-cache-dir`, active context save/restore, failure eviction for touched `ytcfg` and `http_adapters`), `YtDlpRuntime.close()`, and `Worker.run()` `finally:` cleanup calling `runtime.close()`.
- Smoke check: `python -m unittest tests.test_ytdlp_worker -v` passes all 23 baseline tests.

### Stage 2: Idempotent `yt_dlp` Optimization Hooks (`design.md §4.3`, `§4.4`, `§4.5`, `§4.6`)
- Implement idempotent, feature-detected hooks in `worker/ytdlp_worker.py`:
  1. `EJSBaseJCP._real_bulk_solve` + `Cache.load`/`Cache.store` bounded in-memory `preprocessed_player` caching with 4 MiB UTF-8 entry cap, zero disk writes for `player:*`, and error/exception single-retry uncached fallback.
  2. `YoutubeIE._load_player_data_from_cache` / `_store_player_data_to_cache` bounded in-memory caching for `sts` and `sigfuncs` (copying mutable lists).
  3. `YoutubeBaseInfoExtractor`/`YoutubeIE._download_ytcfg` strict-allowlist, cookiejar-SHA-256 + transport/header/geo/youtube-arg keyed, 300s TTL, `deepcopy` cache.
  4. `RequestsRH._create_instance` transport-only `_PooledRequestsHTTPAdapter` reuse (55s idle TTL, max 8, skip on `client_cert`/`verbose`, per-request fresh `RequestsSession` & `cookiejar`).
  5. `JsRuntime` subclasses (`DenoJsRuntime`, `BunJsRuntime`, `NodeJsRuntime`, `QuickJsRuntime`) stat-validated `_info` probe cache.
  6. `YoutubeDL.add_default_info_extractors` lazy default-only extractor list cache (fresh `UnsupportedURLIE` per instance).
- Smoke check: `python -m unittest tests.test_ytdlp_worker -v`.

### Stage 3: Comprehensive Deterministic Unit Tests & Full Gate Verification (`design.md §7`, AC1–AC6)
- Add focused, deterministic, dependency-free unit tests to `tests/test_ytdlp_worker.py` covering AC1–AC5 completely:
  - `_LruCache` LRU eviction, absolute & idle TTL via injectable clock, `on_evict` callbacks.
  - AC1: `EJSBaseJCP` preprocessed player cache hit (no `_get_player`, no disk write), 4 MiB size cap, exception & error-response eviction + single uncached retry, `is_dev` bypass, `sts`/`sigfuncs` hit & copy isolation.
  - AC2: `ytcfg` hit + `deepcopy` isolation, cookie/proxy/source_address/header/extractor_args key isolation, `web_embedded` & unknown client exclusion, TTL expiry, non-zero-exit eviction.
  - AC3: `RequestsRH` adapter reuse with fresh session/cookiejar, `session.close()` no-op on pooled adapter, transport key isolation, `client_cert`/`verbose` bypass, LRU eviction + idle TTL + non-zero-exit + `Worker` shutdown calling `close_pool()`.
  - AC4: `JsRuntime._info` stat-validated cache hit, invalidation on file touch/resize and `PATH` change, `None` not cached; `add_default_info_extractors` fast path, order preservation, fresh `UnsupportedURLIE`, custom `allowed_extractors` fallback.
  - AC5: `--no-cache-dir` bypass, `--rm-cache-dir` clear, two `YtDlpRuntime` instances idempotently patching once with isolated state, outside-`execute()` pass-through, minimal fake `yt_dlp` graceful degradation.
- Run ALL 6 required verification gates and record outputs in `review/implement-progress.md` and `review/responses.json`:
  1. `cargo fmt --check`
  2. `cargo clippy --locked --all-targets -- -D warnings`
  3. `cargo test --locked`
  4. `cargo build --locked --release`
  5. `python -m unittest tests.test_ytdlp_worker -v`
  6. `python scripts/ci.py script-tests`

## Rollback Points

- Each stage is self-contained inside `worker/ytdlp_worker.py` and `tests/test_ytdlp_worker.py`.
- Reverting `worker/ytdlp_worker.py` + `tests/test_ytdlp_worker.py` to `BASE_COMMIT` restores the pre-task state with zero schema or Rust impact.
