# Design: Resident Worker YouTube Extraction Latency Optimization

## §1 Overview & Decision Traceability

This design eliminates repeated per-request network downloads, JS AST preprocessing, TLS handshakes, subprocess version probes, and extractor table rebuilds inside the resident Python worker (`worker/ytdlp_worker.py`), targeting the measured bottlenecks documented in `research/youtube-extract-latency-profile.md`.

Every design decision traces to a `prd.md` requirement (`R1`–`R6`), a `.trellis/spec/` invariant, or an explicit `[ASSUMPTION]` listed in `§8`.

| Decision | Source |
|---|---|
| Confine production changes to `worker/ytdlp_worker.py` (embedded via `include_bytes!` in `src/runtime_installer.rs:25`) | `prd.md` R6; `dependency-sources.md` |
| Keep upstream one-shot Deno execution (no Deno pool) | `prd.md` R6; `dependency-sources.md` ("do not ... make Deno a pool") |
| Bounded in-memory LRU cache for `preprocessed_player`, `sts`, `sigfuncs` with error-eviction single retry | `prd.md` R1 |
| Strict cookie- & option-keyed bounded TTL LRU cache for allowlisted `ytcfg` clients with `deepcopy` and fail eviction | `prd.md` R2 |
| Transport-only `RequestsHTTPAdapter` pooling with per-request `RequestsSession` & `cookiejar`, idle TTL, and shutdown close | `prd.md` R3 |
| Stat-validated `JsRuntime._info` cache and default-only `add_default_info_extractors` cache | `prd.md` R4 |
| `--no-cache-dir` / `--rm-cache-dir` honor, idempotent install-once hooks, per-runtime state isolation, graceful degradation | `prd.md` R5 |
| Concrete cache capacities, TTL durations, max entry size, and lazy extractor warm-up | `[ASSUMPTION A1]`–`[ASSUMPTION A4]` (`§8`) |
| Module-level `_ACTIVE_EXECUTION` slot for per-request context scoping (`§4.2.2`) | `prd.md` R5; `[ASSUMPTION A5]` (`§8`) |

## §2 Module Boundaries & Dependency Direction

### §2.1 Files in Scope

Exactly two repository code/test files are modified by implementation:
1. **`worker/ytdlp_worker.py`** — Single primary responsibility: resident length-prefixed JSON worker protocol, per-request OS/fd/tempdir/stream isolation, and process-scoped resident `yt_dlp` execution & caching optimizations.
2. **`tests/test_ytdlp_worker.py`** — Single primary responsibility: unit and deterministic property tests for `worker/ytdlp_worker.py` protocol, isolation, capture bounds, and resident optimization/cache invariants.

Post-review spec sync (Phase 3.3, owner-controlled):
- `.trellis/spec/wrapper/backend/process-lifecycle.md` (`§8` resident worker invariants update). This sync is **additive-only**: it appends new resident-worker invariant entries and preserves 100% of the existing `§8` invariants verbatim, per `prd.md` R6's mandate that spec changes never weaken or remove existing guarantees.

### §2.2 Forbidden Modifications & Dependency Direction

- **Unmodified layers**: `src/**/*.rs`, `Cargo.toml`, `Cargo.lock`, `Dockerfile`, `worker/probe_environment.py`, `scripts/**`, `.github/workflows/**`, `tests/*.rs`.
- **Allowed dependencies of `worker/ytdlp_worker.py`**:
  - Python 3.10+ standard library only at import time (`collections`, `contextlib`, `copy`, `dataclasses`, `hashlib`, `importlib`, `io`, `json`, `os`, `platform`, `shutil`, `struct`, `sys`, `tempfile`, `threading`, `time`, `typing`).
  - Dynamic, optional `yt_dlp` imports strictly inside `YtDlpRuntime.__init__` / hook installer (guarded by `try/except Exception` so tests importing `ytdlp_worker` or providing a minimal fake `yt_dlp` module never fail).
- **Forbidden reverse dependencies**:
  - `worker/ytdlp_worker.py` must NOT depend on any Rust module, `tests/`, `scripts/`, external non-stdlib Python packages (other than the already-loaded `yt_dlp` and its own optional `requests`/`urllib3` submodules when present), or network calls of its own.
  - `src/runtime_installer.rs` continues its existing one-way compile-time embedding `include_bytes!("../worker/ytdlp_worker.py")`.
- **Cycle Policy**: Strictly acyclic (`tests/test_ytdlp_worker.py` -> `worker/ytdlp_worker.py` -> stdlib + optional runtime `yt_dlp`; `src/runtime_installer.rs` -> `worker/ytdlp_worker.py` bytes). Zero circular imports permitted.

## §3 Non-Goals

This task explicitly does **NOT**:
1. Cache video watch pages, initial data API responses, player API responses, extracted video metadata, or expiring signed stream URLs across requests.
2. Create a persistent Deno process, Deno daemon, or Deno worker pool (forbidden by `.trellis/spec/wrapper/backend/dependency-sources.md`).
3. Change `Dockerfile`, add alternative JS runtimes (`quickjs`/`bun`/`node`), or modify `scripts/runtime-ejs-smoke.py`.
4. Modify Rust code (`src/**`), wire protocol v1 (`PROTOCOL_VERSION = 1`), `manifest.json` schema (`MANIFEST_SCHEMA_VERSION = 2`), CLI flags, HTTP endpoints, or `/run --update` flow.
5. Inject or rewrite user-supplied `yt-dlp` CLI arguments (such as forcing `-4` or `player_client=tv_downgraded`).
6. Write `preprocessed_player` or `ytcfg` files to disk cache.
7. Relax or remove any existing test or property test in `tests/test_ytdlp_worker.py` or `tests/*.rs`.

## §4 Technical Architecture & Contracts

### §4.1 Bounded Thread-Safe LRU Cache (`_LruCache`)

Define an internal `_LruCache` class in `worker/ytdlp_worker.py`:
- Backed by `collections.OrderedDict[Any, tuple[float, Any]]` storing `(stored_or_last_access_monotonic, value)`.
- Parameters:
  - `max_entries: int` (`>= 1`)
  - `ttl_seconds: float | None = None`
  - `ttl_mode: str = "absolute"` (`"absolute"` expires `now - stored_at > ttl_seconds`; `"idle"` refreshes timestamp on every `get` hit so idle entries expire after `ttl_seconds` of inactivity)
  - `on_evict: Callable[[Any], None] | None = None`
  - `clock: Callable[[], float] = time.monotonic` (injectable for deterministic unit tests without sleeping)
- Thread-safety: every mutating/reading operation acquires a private `threading.Lock()`. Eviction callbacks `on_evict(value)` are invoked **outside** the lock (and wrapped in `contextlib.suppress(Exception)` so cleanup errors never mask caller errors or break eviction).
- Operations:
  - `get(key) -> tuple[bool, Any]`: checks existence and TTL; on expiry pops entry and invokes `on_evict(val)` returning `(False, None)`; on hit moves to end, updates timestamp if `ttl_mode == "idle"`, and returns `(True, val)`.
  - `put(key, value) -> None`: replaces existing key (calling `on_evict` on replaced object if `old is not value`), moves to end, evicts oldest entries while `len > max_entries` (calling `on_evict` on each).
  - `pop(key) -> bool`: removes key if present, calls `on_evict` if removed, returns whether an entry existed.
  - `clear() -> None`: drains all entries and calls `on_evict` on every drained value.

### §4.2 Per-Runtime Cache State, Execution Context & Idempotent Hooks

#### §4.2.1 `_ResidentCacheState` (owned per `YtDlpRuntime` instance)

Each `YtDlpRuntime` owns a private `_ResidentCacheState` holding 6 bounded caches (`[ASSUMPTION A1]`):
1. `preprocessed_players = _LruCache(max_entries=16, ttl_seconds=None)` — stores `str` (`len(s.encode("utf-8")) <= MAX_PREPROCESSED_PLAYER_BYTES`, where `MAX_PREPROCESSED_PLAYER_BYTES = 4 * 1024 * 1024`).
2. `player_data = _LruCache(max_entries=128, ttl_seconds=None)` — stores immutable `sts` (`int`) and `sigfuncs` (`list[int]`).
3. `ytcfg = _LruCache(max_entries=16, ttl_seconds=300.0, ttl_mode="absolute")` — stores deep-copied `dict` for allowlisted clients.
4. `http_adapters = _LruCache(max_entries=8, ttl_seconds=55.0, ttl_mode="idle", on_evict=_close_pooled_adapter)` — stores `_PooledRequestsHTTPAdapter` instances.
5. `js_runtime_info = _LruCache(max_entries=16, ttl_seconds=None)` — stores `(info, resolved_path, mtime_ns, size)`.
6. `default_extractors: tuple[tuple[str, type], ...] | None = None` — immutable tuple of `(ie_key, ie_cls)` pairs + `unsupported_ie_cls: type | None = None` + `loaded_count: int = 0` for `allowed_extractors == ['default']`.

Methods on `_ResidentCacheState`:
- `clear_data_caches()`: clears `preprocessed_players`, `player_data`, `ytcfg`, `js_runtime_info` (called on `--rm-cache-dir`).
- `close()`: calls `clear_data_caches()`, `http_adapters.clear()` (closing every pooled `urllib3.PoolManager`), and resets `default_extractors = None`.

#### §4.2.2 `_ExecutionContext` & Active-Execution Scoping

Define a per-request `_ExecutionContext` dataclass:
- `state: _ResidentCacheState`
- `cache_enabled: bool` (`options.get("cachedir") is not False`)
- `active_ejs_section: str | None = None`
- `active_ejs_scope: tuple[str, str] | None = None`
- `preprocessed_hit_urls: set[str]` (field default factory `set`)
- `bypass_preprocessed_urls: set[str]` (field default factory `set`)
- `touched_ytcfg_keys: set[Any]` (field default factory `set`)
- `touched_adapter_keys: set[Any]` (field default factory `set`)

A module-level `_ACTIVE_EXECUTION: _ExecutionContext | None = None` is set at the start of `YtDlpRuntime.execute()` (after parsing `options`) and **unconditionally restored** to its previous value in `finally:`.
- Why module-level instead of `threading.local()`? The resident worker protocol (`Worker.run()`) executes strictly one `run` request at a time per worker process, while `yt-dlp` itself may spawn internal download worker threads during a single request; a process-wide active slot + per-cache `threading.Lock()` makes the request context visible to `yt-dlp`'s internal threads while guaranteeing zero cross-request overlap and zero cross-`YtDlpRuntime` contamination in tests. This scoping decision implements the governing requirement `prd.md R5` ("zero cross-request leakage"; "Separate `YtDlpRuntime` instances in the same Python process must never share mutable cache state"); choosing a process-wide module-level slot (rather than `threading.local()`, which would be invisible to `yt-dlp`'s internal threads) over per-instance state (which hooks on shared upstream classes cannot reach) is `[ASSUMPTION A5]`.
- When `_ACTIVE_EXECUTION is None`, every installed hook delegates directly to the original upstream method with zero side effects.

#### §4.2.3 Idempotent Install-Once Hook Registration

`_install_yt_dlp_hooks(yt_dlp_module)` installs each hook independently inside its own `try ... except Exception: pass` block, checking:
1. Required class/module and attribute exist and are callable.
2. Sentinel attribute `_ytdlp_worker_patched` is NOT already set on the target method (preventing double-wrapping across multiple `YtDlpRuntime()` instances in the same process).
3. Sets `_ytdlp_worker_patched = True` on the installed wrapper.

If `yt_dlp_module` is a minimal test fake or a future `yt-dlp` version renames any private symbol, only that specific hook is skipped; all other hooks and stock `yt-dlp` execution continue unaffected.

### §4.3 Optimization 1: Public YouTube Player Artifact Cache (`R1`)

#### §4.3.1 Preprocessed EJS Player (`EJSBaseJCP._real_bulk_solve` + `Cache.load`/`Cache.store`)

Hook targets (checked dynamically):
- `yt_dlp.extractor.youtube.jsc._builtin.ejs.EJSBaseJCP._real_bulk_solve` (and presence of `_ENABLE_PREPROCESSED_PLAYER_CACHE` attribute on `EJSBaseJCP`)
- `yt_dlp.cache.Cache.load` and `yt_dlp.cache.Cache.store`

Execution contract:
1. In wrapped `EJSBaseJCP._real_bulk_solve(self, requests)`:
   - Let `ctx = _ACTIVE_EXECUTION`. If `ctx is None` or `not ctx.cache_enabled` or `getattr(self, "is_dev", False)` or not `requests` or not all `hasattr(getattr(r, "input", None), "player_url")` for `r` in `requests`: delegate directly via `yield from orig_real_bulk_solve(self, requests)`.
   - Group `requests` in insertion order by `request.input.player_url`.
   - For each `(player_url, group)`:
     - Compute `cache_section = str(getattr(self, "_CACHE_SECTION", "challenge-solver"))` and `ejs_scope = (str(getattr(self, "_SCRIPT_VERSION", "")), str(getattr(self, "_REPOSITORY", "")))`.
     - Save/restore `ctx.active_ejs_section`, `ctx.active_ejs_scope`, and instance-level `self.__dict__["_ENABLE_PREPROCESSED_PLAYER_CACHE"]` (restoring presence/absence in `finally:` so class attribute is never mutated).
     - Set `self._ENABLE_PREPROCESSED_PLAYER_CACHE = True`, `ctx.active_ejs_section = cache_section`, `ctx.active_ejs_scope = ejs_scope`, and clear `player_url` from `ctx.preprocessed_hit_urls` and `ctx.bypass_preprocessed_urls`.
     - Run `responses = list(orig_real_bulk_solve(self, group))` inside `try`:
       - If any `resp` in `responses` has `getattr(resp, "error", None) is not None` AND `player_url in ctx.preprocessed_hit_urls`:
         - Evict `(ejs_scope, f"player:{player_url}")` from `ctx.state.preprocessed_players`.
         - Retry ONCE with `player_url` added to `ctx.bypass_preprocessed_urls` (forcing upstream to download raw player, run full preprocess, and store fresh `preprocessed_player` on success), yielding retry responses.
       - Else: `yield from responses`.
     - `except Exception`:
       - If `player_url in ctx.preprocessed_hit_urls`:
         - Evict `(ejs_scope, f"player:{player_url}")` from `ctx.state.preprocessed_players`.
         - Retry ONCE with `player_url` added to `ctx.bypass_preprocessed_urls` and `yield from orig_real_bulk_solve(self, group)`.
       - Else: re-raise the original exception unchanged.
2. In wrapped `Cache.load(self, section, key, dtype="json", default=None, *, min_ver=None)`:
   - If `ctx is not None` and `ctx.cache_enabled` and `ctx.active_ejs_scope is not None` and `section == ctx.active_ejs_section` and `isinstance(key, str)` and `key.startswith("player:")`:
     - `player_url = key[len("player:"):]`
     - If `player_url in ctx.bypass_preprocessed_urls`: return `default` (no disk read).
     - `hit, value = ctx.state.preprocessed_players.get((ctx.active_ejs_scope, key))`
     - If `hit`: record `player_url` in `ctx.preprocessed_hit_urls` and return `value`.
     - Return `default` (NEVER fall through to disk for `player:*`).
   - Else: return `orig_load(self, section, key, dtype=dtype, default=default, min_ver=min_ver)`.
3. In wrapped `Cache.store(self, section, key, data, dtype="json")`:
   - If `ctx is not None` and `ctx.cache_enabled` and `ctx.active_ejs_scope is not None` and `section == ctx.active_ejs_section` and `isinstance(key, str)` and `key.startswith("player:")`:
     - If `isinstance(data, str)` and `data` and `len(data.encode("utf-8")) <= MAX_PREPROCESSED_PLAYER_BYTES`:
       - `ctx.state.preprocessed_players.put((ctx.active_ejs_scope, key), data)`
     - Return `None` (NEVER write large preprocessed players to disk).
   - Else: return `orig_store(self, section, key, data, dtype=dtype)`.

#### §4.3.2 YouTube Player `sts` and `sigfuncs` (`YoutubeIE._load_player_data_from_cache` / `_store_player_data_to_cache`)

Hook targets: `yt_dlp.extractor.youtube._video.YoutubeIE._load_player_data_from_cache` and `_store_player_data_to_cache`.
- Intercept ONLY when `ctx is not None` and `ctx.cache_enabled` and `name in ("sts", "sigfuncs")`.
- Key computation:
  - Resolve `player_key = self._player_js_cache_key(player_url)` if callable on `self`, else `str(player_url)`.
  - `key = (name, player_key, tuple("" if k is None else str(k) for k in cache_keys))`
- On `_load_player_data_from_cache`:
  - Check `ctx.state.player_data.get(key)`. On hit, copy mutable values (`list(val)` if `isinstance(val, list)` else `val`), populate `self._player_cache` if dict-like, and return the copied value.
  - On miss, delegate to `orig_load(...)`; if non-None result is returned (e.g. from disk cache for `sigfuncs`), store a copy in `ctx.state.player_data` and return it.
- On `_store_player_data_to_cache`:
  - Delegate to `orig_store(...)` (preserving upstream `self._player_cache` and disk cache behavior for `sigfuncs`).
  - If `data is not None`: store a copy (`list(data)` if `isinstance(data, list)` else `data`) in `ctx.state.player_data`.

### §4.4 Optimization 2: Strict-Isolation `YoutubeIE._download_ytcfg` Cache (`R2`)

Hook target: `yt_dlp.extractor.youtube._video.YoutubeIE._download_ytcfg` (inherited from `YoutubeBaseInfoExtractor._download_ytcfg`; patch on `YoutubeBaseInfoExtractor` or `YoutubeIE` where defined).

Allowlist (`[ASSUMPTION A2]`):
```python
_CACHEABLE_YTCFG_CLIENTS = frozenset(
    {"mweb", "web", "web_safari", "web_music", "web_creator", "tv", "tv_downgraded", "tv_simply"}
)
```
(`web_embedded` and any unknown/future client are NEVER cached.)

Isolation key `_build_ytcfg_cache_key(ie, client)`:
1. `client` (`str`)
2. `cookie_digest`: SHA-256 hex digest over sorted `(str(c.domain), str(c.path), str(c.name), str(c.value), bool(getattr(c, "secure", False)))` for every cookie in `downloader.cookiejar` (if `cookiejar` is missing or non-iterable, skip caching cleanly!).
3. `proxies_key`: `tuple(sorted((str(k), str(v)) for k, v in (getattr(downloader, "proxies", None) or {}).items()))`
4. `source_address`: `params.get("source_address")`
5. `verify`: `not bool(params.get("nocheckcertificate", False))`
6. `headers_key`: `tuple(sorted((str(k).lower(), str(v)) for k, v in (params.get("http_headers") or {}).items()))`
7. `geo_key`: `(params.get("geo_bypass"), params.get("geo_bypass_country"), params.get("geo_bypass_ip_block"))`
8. `youtube_args_key`: canonical recursive immutable normalization (`_freeze_cache_key_value`) of `(params.get("extractor_args") or {}).get("youtube")`.

Behavior:
- If `ctx is None` or `not ctx.cache_enabled` or `client not in _CACHEABLE_YTCFG_CLIENTS` or key construction fails: call `orig_download_ytcfg(self, client, video_id)`.
- On cache hit: record `key` in `ctx.touched_ytcfg_keys` and return `copy.deepcopy(cached)`.
- On cache miss: call `result = orig_download_ytcfg(self, client, video_id)`. If `isinstance(result, dict)` and `result`: store `copy.deepcopy(result)` in `ctx.state.ytcfg` and record `key` in `ctx.touched_ytcfg_keys`. Return `result`.
- **Self-healing eviction on request failure**: In `YtDlpRuntime.execute()`, if `exit_code != 0` or an exception occurred during `downloader.download(urls)`, evict every `key` in `ctx.touched_ytcfg_keys` from `self._cache_state.ytcfg`.

### §4.5 Optimization 3: Transport-Only `RequestsHTTPAdapter` Pool (`R3`)

Hook target: `yt_dlp.networking._requests.RequestsRH._create_instance` (only when `yt_dlp.networking._requests` imports cleanly and exposes `RequestsRH`, `RequestsHTTPAdapter`, `RequestsSession`, `requests`, `urllib3`).

Define `_PooledRequestsHTTPAdapter(RequestsHTTPAdapter)`:
- `def close(self) -> None: return None` (no-op so per-request `RequestsSession.close()` preserves live TCP/TLS sockets).
- `def close_pool(self) -> None: super().close()` (invoked on eviction, idle expiry, failure eviction, and `YtDlpRuntime.close()`).

Eligibility (`[ASSUMPTION A3]`):
- Bypass pooling (delegate to `orig_create_instance`) if:
  - `ctx is None`
  - `bool(getattr(self, "verbose", False))`
  - any truthy value in `getattr(self, "_client_cert", None) or {}`

Isolation key:
```python
effective_legacy_ssl = (
    legacy_ssl_support
    if legacy_ssl_support is not None
    else bool(getattr(self, "legacy_ssl_support", False))
)
proxies_key = tuple(
    sorted((str(k), str(v)) for k, v in (getattr(self, "proxies", None) or {}).items())
)
adapter_key = (
    bool(getattr(self, "verify", True)),
    bool(getattr(self, "prefer_system_certs", False)),
    bool(effective_legacy_ssl),
    getattr(self, "source_address", None),
    proxies_key,
)
```

Behavior:
- Lookup `adapter_key` in `ctx.state.http_adapters` (max 8 entries, `ttl_seconds=55.0`, `ttl_mode="idle"`, `on_evict=_close_pooled_adapter`).
- On miss: build `ssl_context = self._make_sslcontext(legacy_ssl_support=legacy_ssl_support)` and `adapter = _PooledRequestsHTTPAdapter(ssl_context=ssl_context, source_address=self.source_address, max_retries=urllib3.util.retry.Retry(False))`, store in `ctx.state.http_adapters`.
- Record `adapter_key` in `ctx.touched_adapter_keys`.
- Construct a **fresh per-request** `RequestsSession()` with `session.adapters.clear()`, `session.headers = requests.models.CaseInsensitiveDict()`, `session.mount("https://", adapter)`, `session.mount("http://", adapter)`, `session.cookies = cookiejar`, `session.trust_env = False`, and return `session`.
- **Self-healing eviction on failure**: If `YtDlpRuntime.execute()` finishes with `exit_code != 0` or an exception, pop every `adapter_key` in `ctx.touched_adapter_keys` from `self._cache_state.http_adapters` (invoking `close_pool()` on each).

### §4.6 Optimization 4: `JsRuntime._info` Probe Cache & Default Extractor Fast Path (`R4`)

#### §4.6.1 `JsRuntime._info` Cache

Hook targets: concrete subclasses in `yt_dlp.utils._jsruntime` (`DenoJsRuntime`, `BunJsRuntime`, `NodeJsRuntime`, `QuickJsRuntime`), wrapping `_info(self)` idempotently.
- Cache key: `(type(self).__qualname__, getattr(self, "_path", None), os.environ.get("PATH", ""))`.
- On hit `(cached_info, resolved_path, cached_mtime_ns, cached_size)`:
  - Run `st = os.stat(resolved_path)` (inside `try/except OSError`).
  - If `st` succeeds and `(st.st_mtime_ns, st.st_size) == (cached_mtime_ns, cached_size)`: return `cached_info`.
  - Otherwise evict key and re-probe.
- On miss: call `info = orig_info(self)`. If `info is not None` and `getattr(info, "path", None)`:
  - Resolve `resolved = info.path if os.path.isabs(info.path) else (shutil.which(info.path) or info.path)`.
  - If `os.stat(resolved)` succeeds: store `(info, resolved, st.st_mtime_ns, st.st_size)` in `ctx.state.js_runtime_info`.
  - Return `info`.
- Never cache `None` (so installing a runtime later is observed immediately).

#### §4.6.2 `YoutubeDL.add_default_info_extractors` Fast Path

Hook target: `yt_dlp.YoutubeDL.add_default_info_extractors` (`[ASSUMPTION A4]`: computed lazily on first default request, NOT during `YtDlpRuntime.__init__`, so worker startup stays well within `resident_worker.rs`'s 10s `STARTUP_TIMEOUT`).
- Fast path applies ONLY when `ctx is not None` and `self.params.get("allowed_extractors", ["default"]) == ["default"]` and `not self._ies` and `not self._ies_instances`.
- On first fast-path call (`ctx.state.default_extractors is None`):
  - Call `orig_add_default_info_extractors(self)`.
  - Snapshot ordered entries from `self._ies.items()`: separate class entries `(ie_key, ie)` where `isinstance(ie, type)` from instance entries `(ie_key, type(ie))` (specifically `UnsupportedURLIE` at key `'end'`). Only cache if at most one instance entry exists and its `type(ie)` is zero-arg constructible (`UnsupportedURLIE`).
- On subsequent fast-path calls:
  - Populate `self._ies` directly from the cached `(ie_key, ie_cls)` tuple in exact order, instantiate a fresh instance for each cached instance-entry class via `self.add_info_extractor(inst_cls())`, and emit `self.write_debug(f"Loaded {loaded_count} extractors")`.
- For any non-default `allowed_extractors` or pre-populated `self._ies`: delegate directly to `orig_add_default_info_extractors(self)`.

### §4.7 Cache-Control Options & Worker Shutdown Lifecycle (`R5`, `R6`)

In `YtDlpRuntime.execute(self, args)`:
1. Parse `parsed = self._module.parse_options(list(args))`, `options = dict(parsed.ydl_opts)`, `urls = list(parsed.urls)`.
2. If `options.get("rm_cachedir")`: call `self._cache_state.clear_data_caches()`.
3. Create `ctx = _ExecutionContext(state=self._cache_state, cache_enabled=(options.get("cachedir") is not False))`.
4. Bind `_ACTIVE_EXECUTION = ctx` inside `try ... finally` (always restoring previous `_ACTIVE_EXECUTION`).
5. Run `with self._module.YoutubeDL(options) as downloader: exit_code = int(downloader.download(urls) or 0)`.
6. Track `request_failed = (exit_code != 0)` (also set `True` on `SystemExit` with non-zero code or `Exception`).
7. In `finally:`:
   - If `request_failed`: evict every key in `ctx.touched_ytcfg_keys` from `self._cache_state.ytcfg` and every key in `ctx.touched_adapter_keys` from `self._cache_state.http_adapters`.
   - Restore `_ACTIVE_EXECUTION`.

In `YtDlpRuntime.close(self) -> None`:
- Calls `self._cache_state.close()`.

In `Worker.run(self) -> int`:
- Hold `runtime = None`; wrap the post-startup execution in `try ... finally:` and call `close_fn = getattr(runtime, "close", None)` / `if callable(close_fn): contextlib.suppress(Exception): close_fn()` so graceful `shutdown`, protocol errors, and EOF always release pooled HTTP sockets cleanly.

## §5 Invariants & Failure Modes

| Invariant | Guarantee | Failure Mode / Mitigation |
|---|---|---|
| Existing worker lifecycle (`process-lifecycle.md §8`) | `cwd`, `TMPDIR`/`TMP`/`TEMP`, `tempfile.tempdir`, fd 1/2 redirection, 10 MiB UTF-8-safe `_BoundedTextStream`, protocol framing untouched | Verified by all 23 existing tests (incl. 4x200 property tests) |
| Zero cross-request video data caching | Webpage, initial_data, player API JSON, and stream URLs are never cached | Only static CDN player artifacts, cookie-isolated `ytcfg`, transport sockets, binary stat, and extractor classes are cached |
| Zero cross-user cookie/auth leakage | `ytcfg` keyed by SHA-256 of full `cookiejar` + headers + proxies + source_address + geo + youtube args; `RequestsHTTPAdapter` carries zero cookies/headers (`RequestsSession` is fresh per request); `client_cert` bypasses pooling | Missing/unreadable cookiejar skips `ytcfg` cache; `deepcopy` prevents dict mutation aliasing |
| Bounded memory & FD usage | All caches bounded: `preprocessed_players <= 16` (`<= 4 MiB` each), `player_data <= 128`, `ytcfg <= 16` (300s TTL), `http_adapters <= 8` (55s idle TTL), `js_runtime_info <= 16` | Evicted/expired/shutdown adapters call `close_pool()` outside cache lock |
| Self-healing on stale cache or upstream change | Cached `preprocessed_player` error evicts & retries once uncached; non-zero request exit evicts touched `ytcfg` and HTTP adapters; missing upstream attributes skip hook cleanly | Never raises due to missing private `yt_dlp` internals |
| No Deno pool (`dependency-sources.md`) | Upstream `DenoJCP._run_deno` one-shot subprocess path untouched | Deno subprocess still exits immediately after each challenge solve and stays inside worker process group / JobObject |

## §6 Compatibility, Rollout & Rollback

- **Automatic rollout**: `src/runtime_installer.rs:25` embeds `worker/ytdlp_worker.py` via `include_bytes!` and hashes it into `manifest.json` (`worker_script_sha256`). Deploying the rebuilt image/binary automatically detects the new hash on boot and publishes the updated `ytdlp_worker.py` while preserving any persisted online-updated `yt-dlp` version (`online_update_from`).
- **Offline / minimal test compatibility**: All `yt_dlp` hooks are installed conditionally via `importlib.import_module` inside `try/except Exception`; `tests/test_ytdlp_worker.py`, `tests/worker_protocol_interop.rs`, and `tests/runtime_install.rs` work with zero `yt_dlp` installation.
- **Rollback**: Reverting `worker/ytdlp_worker.py` restores exact prior behavior with zero schema, data, or container migration.

## §7 Acceptance Criteria Coverage Matrix

| Requirement / AC | Design Section | Mechanical Verification |
|---|---|---|
| R1 / AC1 (player artifact cache + self-healing) | `§4.1`, `§4.2`, `§4.3` | New unit tests in `tests/test_ytdlp_worker.py`: fake `EJSBaseJCP` + `Cache` verifying hit skips `_get_player` and disk write, exception & error-response trigger evict + single uncached retry, 4 MiB cap enforced; fake `YoutubeIE` verifying `sts`/`sigfuncs` hit and list copy isolation |
| R2 / AC2 (`ytcfg` isolation, TTL, deepcopy, fail-evict) | `§4.1`, `§4.4`, `§4.7` | New unit tests in `tests/test_ytdlp_worker.py`: hit returns independent `deepcopy`, different cookies / modified cookie value / proxy / source_address / header / youtube extractor_arg miss, `web_embedded` & unknown client never cached, injected clock TTL expiry misses, non-zero `exit_code` evicts touched keys |
| R3 / AC3 (transport adapter pool & close lifecycle) | `§4.1`, `§4.5`, `§4.7` | New unit tests in `tests/test_ytdlp_worker.py`: fake `RequestsRH`/`RequestsHTTPAdapter`/`RequestsSession` verifying adapter reuse with fresh sessions/cookiejars, `session.close()` leaves pool open, key isolation (`verify`/`prefer_system_certs`/`legacy_ssl`/`source_address`/`proxies`), bypass on `client_cert`/`verbose`, LRU eviction + idle TTL expiry + non-zero exit + `Worker` shutdown all invoke `close_pool()` |
| R4 / AC4 (`JsRuntime._info` + default extractors) | `§4.6` | New unit tests in `tests/test_ytdlp_worker.py`: fake `DenoJsRuntime` with real temp file verifying cached hit on matching `os.stat`, invalidation on file touch/resize and `PATH` change, `None` not cached; fake `YoutubeDL.add_default_info_extractors` verifying fast-path hit, exact order, fresh `UnsupportedURLIE` per instance, and fallback on custom `allowed_extractors` |
| R5 / AC5 (`--no-cache-dir`/`--rm-cache-dir`, isolation, degradation) | `§4.2`, `§4.7` | New unit tests in `tests/test_ytdlp_worker.py`: `--no-cache-dir` bypass, `--rm-cache-dir` clear, two `YtDlpRuntime` instances idempotently patch once without sharing cache state, outside-`execute()` pass-through, plus existing `FdIsolationTests` minimal fake `yt_dlp` |
| R6 / AC6 (all gates green) | `§2`, `§5`, `§6` | Run all 6 gates in `implement.md` (`fmt`, `clippy`, `cargo test --locked`, `cargo build --locked --release`, `unittest tests.test_ytdlp_worker -v`, `scripts/ci.py script-tests`) |

## §8 Assumptions for Human Review

- **`[ASSUMPTION A1]` Cache bounds and TTL defaults**: `preprocessed_players` max 16 entries (`<= 4 MiB` UTF-8 per entry, no TTL because player URLs are content-addressed hashes); `player_data` (`sts`/`sigfuncs`) max 128 entries (no TTL); `ytcfg` max 16 entries with 300s absolute TTL; `http_adapters` max 8 entries with 55s idle TTL; `js_runtime_info` max 16 entries (stat-validated). Total worst-case memory overhead per worker is bounded and small (~2–4 MB typical, hard-capped below ~66 MB even under pathological 4 MiB players).
- **`[ASSUMPTION A2]` Allowlisted `ytcfg` clients**: Only `{"mweb", "web", "web_safari", "web_music", "web_creator", "tv", "tv_downgraded", "tv_simply"}` are eligible for `_download_ytcfg` caching. `web_embedded` (URL embeds `video_id`) and any future unknown client names are excluded by default (safe fail-closed allowlist).
- **`[ASSUMPTION A3]` HTTP adapter pooling exclusions**: Requests with any truthy `client_cert` setting (`client_certificate`, `client_certificate_key`, `client_certificate_password`) or `verbose=True` (`--print-traffic`) bypass adapter pooling to avoid retaining mTLS credentials/sessions or global debug state across requests.
- **`[ASSUMPTION A4]` Lazy default-extractor snapshot (no startup pre-warm)**: `add_default_info_extractors` builds its cached snapshot on the first default `YoutubeDL` call rather than eagerly importing `gen_extractor_classes()` inside `YtDlpRuntime.__init__`, keeping worker boot handshake fast and well within `resident_worker.rs`'s 10-second `STARTUP_TIMEOUT` across loaded Windows/Linux CI runners.
- **`[ASSUMPTION A5]` Module-level active-execution slot**: The per-request execution context is published through a single module-level `_ACTIVE_EXECUTION` slot set/restored around `YtDlpRuntime.execute()`, rather than `threading.local()` (invisible to `yt-dlp`'s internal download threads) or per-`YtDlpRuntime` state (unreachable from hooks installed once on shared upstream `yt_dlp` classes). Correctness rests on `prd.md R5` (zero cross-request leakage; separate `YtDlpRuntime` instances never share mutable cache state) plus the worker protocol's strictly-serial one-request-at-a-time execution. If a future protocol version allows concurrent requests per worker process, this scoping must be revisited.
