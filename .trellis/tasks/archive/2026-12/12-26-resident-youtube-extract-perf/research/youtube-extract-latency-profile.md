# YouTube Extraction Latency Profile (Resident Worker)

Date: 2026-12-26
Production target: `http://ytdlp.docker.pve:8080/run` (`ghcr.io/killbus/ytdlp-http-wrapper:latest`, `BACKEND=resident`, `WORKER_POOL_SIZE=2`, `yt-dlp stable@2026.12.12`, `Python 3.14.6`, `deno 2.9.10`, `yt_dlp_ejs 0.9.0`, `requests 2.34.2`, `urllib3 2.8.1`).

## 1. Live Production Measurements (`Z4tHPyZBC8g`, `/data/yt.txt`)

Production request:
```json
{
  "args": [
    "--quiet", "--no-warnings", "--no-playlist", "--skip-download",
    "--cookies", "/data/yt.txt",
    "-f", "bv*[height>=1080][vcodec~='^(avc|hev1|hvc1|h26[45])']+ba",
    "-S", "res:1080",
    "--print", "%(.{id,title,duration,format_id,url,ext,protocol,vcodec,acodec,width,height,fps,http_headers,requested_formats})j",
    "https://www.youtube.com/watch?v=Z4tHPyZBC8g"
  ]
}
```

Measured wall-clock times against live production container:
- Default baseline (cold): **23.17s–29.69s** (`exit=0`, `299+251`, 2 `deno` invocations, downloaded both `e03ac44d-tcl` and `e03ac44d-tv`)
- Default baseline (warm 2nd request): **8.95s** (`exit=0`, `299+251`, still 2 `deno` invocations + still re-downloaded `tv downgraded client config`, `e03ac44d-tcl`, and `e03ac44d-tv`)
- `-4` + `player_client=tv_downgraded`: **7.21s** (`exit=0`, `299+251`, 1 `deno` invocation)
- `-4` + `player_client=tv_downgraded;player_skip=webpage`: **7.03s–11.06s** (`exit=0`, `299+251`, 1 `deno` invocation)
- `-4` + `player_client=tv_downgraded;player_skip=webpage,initial_data`: **6.16s** (`exit=0`, `299+251`, loses `title`)
- Bare unauthenticated `ios`/`android_vr` (`player_skip=webpage,configs,initial_data`, 1 API call, 0 `deno`): **1.12s–1.46s** (proves 1 bare RTT from PVE to YouTube is ~1.1s and Rust wrapper + resident worker IPC overhead is negligible)

Observed verbose trace on `yt-dlp stable@2026.12.12`:
1. `Request Handlers: urllib, requests, websockets` (active handler is `RequestsRH`)
2. `JS runtimes: deno-2.9.10` (`deno --version` probed per request)
3. `Loaded 1748 extractors` (`add_default_info_extractors` rebuilt per request)
4. `[youtube] Z4tHPyZBC8g: Downloading webpage` (fresh DNS/TCP/TLS every request)
5. `[youtube] Z4tHPyZBC8g: Downloading tv downgraded client config` (`GET https://www.youtube.com/tv`)
6. `[youtube] Z4tHPyZBC8g: Downloading player e03ac44d-tcl` (~2 MB JS downloaded for `sts` + EJS #1)
7. `[youtube] Z4tHPyZBC8g: Downloading tv downgraded player API JSON` (`POST youtubei/v1/player`)
8. `[youtube] [jsc:deno] Running deno: deno run --ext=js --no-code-cache ... -` (parses 2 MB `e03ac44d-tcl` via Meriyah AST)
9. `[youtube] Z4tHPyZBC8g: Downloading player e03ac44d-tv` (~2 MB JS downloaded for EJS #2)
10. `[youtube] [jsc:deno] Running deno: deno run --ext=js --no-code-cache ... -` (parses 2 MB `e03ac44d-tv` via Meriyah AST)

## 2. Source Code Inspection Findings (`yt-dlp` 2026.7.4 / `yt_dlp_ejs` 0.8.0 + verified against 2026.12.12 trace)

1. **`worker/ytdlp_worker.py:218`**:
   Creates and tears down a brand-new `YoutubeDL(options)` per request, discarding all in-memory extractor caches, request handler connection pools, SSL contexts, and runtime probes.
2. **`yt_dlp/extractor/youtube/jsc/_builtin/ejs.py:106-107, 153-176`**:
   - `_ENABLE_PREPROCESSED_PLAYER_CACHE = False` (comment: `# currently disabled as files are large and we do not support rotation`).
   - When `False`, every request downloads raw 2 MB `base.js` via `self._get_player()`, pipes raw 2 MB player JS into Deno with `output_preprocessed: True`, runs full Meriyah AST parse + Astring codegen, receives `preprocessed_player` in stdout, and discards it.
   - When `True`, `EJSBaseJCP._real_bulk_solve` checks `self.ie.cache.load(self._CACHE_SECTION, f'player:{player_url}')` before downloading raw `player.js`, passes `{'type': 'preprocessed', 'preprocessed_player': player, ...}` (which in `yt_dlp_ejs` `core.min.js` directly executes `Function("_result", preprocessed_player)(n)` with zero AST parsing), and stores `preprocessed_player` via `self.ie.cache.store(...)`.
3. **`yt_dlp/extractor/youtube/_video.py:2201-2255`**:
   - `_extract_signature_timestamp` checks `_load_player_data_from_cache('sts', player_url)` (in-memory only; `# TODO: Pass use_disk_cache=True when preprocessed player JS cache is solved`). Missing `sts` forces downloading 2 MB `e03ac44d-tcl` before even calling the player API.
   - `sigfuncs` uses `_load_player_data_from_cache('sigfuncs', player_url, spec_id, use_disk_cache=True)`.
4. **`yt_dlp/extractor/youtube/_base.py:956-995` and `_video.py:3055`**:
   - `_download_ytcfg(client, video_id)` fetches client config from a static per-client URL (e.g. `https://www.youtube.com/tv` for `tv`/`tv_downgraded`), except `web_embedded` whose URL includes `{video_id}`.
   - Response `ytcfg` includes auth/session fields (`SESSION_INDEX`, `DATASYNC_ID`, `VISITOR_DATA`, `STS`, `PLAYER_JS_URL`, `INNERTUBE_CONTEXT`), so any caching MUST be strictly isolated by cookiejar contents + network/proxy/header/extractor parameters and bounded by a short TTL.
5. **`yt_dlp/networking/_requests.py:294-307` and `YoutubeDL.py:1064-1068`**:
   - `RequestsRH._create_instance(cookiejar, legacy_ssl_support=None)` creates a fresh `SSLContext` + `RequestsHTTPAdapter` (`urllib3.PoolManager`) + `RequestsSession`, and `YoutubeDL.close()` calls `session.close()`, closing every adapter's `PoolManager` and all keep-alive TCP/TLS sockets.
   - `RequestsHTTPAdapter` holds transport sockets only (`poolmanager` and `proxy_manager`); `cookiejar` and `headers` live on `RequestsSession`, not on `RequestsHTTPAdapter`.
6. **`yt_dlp/utils/_jsruntime.py:80-153`**:
   - Every `YoutubeDL()` spawns `deno --version` to populate `JsRuntimeInfo` (`695.6 ms` measured locally on Windows; ~30–100 ms on Linux).
7. **`yt_dlp/YoutubeDL.py:929-946` (`cProfile` measured locally)**:
   - First `YoutubeDL()` init imports `lazy_extractors` (~2.26s on Windows).
   - Every subsequent `YoutubeDL()` init spends **~101 ms** in `add_default_info_extractors` -> `orderedSet_from_options` rebuilding the identical 1744-entry default extractor class table.

## 3. Spec Constraints Checked

- `.trellis/spec/wrapper/backend/dependency-sources.md`: explicitly forbids making Deno a pool ("do not ... make Deno a pool"). All optimizations keep upstream one-shot Deno invocation intact and reduce its work via preprocessed player caching.
- `.trellis/spec/wrapper/backend/process-lifecycle.md §8`: requires preserving per-request `cwd`/`TMPDIR`/`TMP`/`TEMP`/`tempfile.tempdir` save & idempotent restore, OS fd 1/2 isolation to `os.devnull`, and 10 MiB UTF-8-safe `_BoundedTextStream` capture.
- `src/runtime_installer.rs:25`: embeds `worker/ytdlp_worker.py` via `include_bytes!("../worker/ytdlp_worker.py")` and records `worker_script_sha256` in `manifest.json`, so changes confined to `worker/ytdlp_worker.py` automatically trigger safe worker script update on container restart without changing Rust code or manifest schema.
