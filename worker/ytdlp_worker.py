#!/usr/bin/env python3
"""Resident yt-dlp worker using a length-prefixed JSON protocol."""

from __future__ import annotations

import contextlib
import importlib
import io
import json
import os
import platform
import shutil
import struct
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from dataclasses import field
from collections import OrderedDict
from typing import Any, BinaryIO, Callable, Mapping, Sequence


PROTOCOL_VERSION = 1
MAX_FRAME_BYTES = 128 * 1024 * 1024
STARTUP_REQUEST_ID = "startup"
MESSAGE_TYPES = frozenset(
    {
        "hello",
        "ready",
        "run",
        "result",
        "error",
        "cancel",
        "shutdown",
        "ping",
        "pong",
    }
)


class ProtocolError(Exception):
    """Raised when the controller violates the worker protocol."""


class _LruCache:
    """Thread-safe bounded LRU cache with optional absolute or idle TTL."""

    def __init__(
        self,
        max_entries: int,
        *,
        ttl_seconds: float | None = None,
        ttl_mode: str = "absolute",
        on_evict: Callable[[Any], None] | None = None,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        if max_entries < 1:
            raise ValueError("max_entries must be at least one")
        if ttl_mode not in ("absolute", "idle"):
            raise ValueError("ttl_mode must be absolute or idle")
        if ttl_seconds is not None and ttl_seconds <= 0:
            raise ValueError("ttl_seconds must be positive when enabled")
        self._max_entries = max_entries
        self._ttl_seconds = ttl_seconds
        self._ttl_mode = ttl_mode
        self._on_evict = on_evict
        self._clock = clock
        self._entries: OrderedDict[Any, tuple[float, Any]] = OrderedDict()
        self._lock = threading.Lock()

    def _expired_locked(self, stored_at: float, now: float) -> bool:
        return self._ttl_seconds is not None and now - stored_at > self._ttl_seconds

    @staticmethod
    def _notify(on_evict: Callable[[Any], None] | None, value: Any) -> None:
        if on_evict is None:
            return
        with contextlib.suppress(Exception):
            on_evict(value)

    def get(self, key: Any) -> tuple[bool, Any]:
        evicted: Any = None
        with self._lock:
            entry = self._entries.get(key)
            now = self._clock()
            if entry is None:
                return False, None
            if self._expired_locked(entry[0], now):
                del self._entries[key]
                evicted = entry[1]
            else:
                self._entries.move_to_end(key)
                if self._ttl_mode == "idle":
                    self._entries[key] = (now, entry[1])
                return True, entry[1]
        self._notify(self._on_evict, evicted)
        return False, None

    def put(self, key: Any, value: Any) -> None:
        evicted: list[Any] = []
        with self._lock:
            old_entry = self._entries.pop(key, None)
            self._entries[key] = (self._clock(), value)
            while len(self._entries) > self._max_entries:
                _, (_, evicted_value) = self._entries.popitem(last=False)
                evicted.append(evicted_value)
            old_value = old_entry[1] if old_entry is not None else None
            if old_entry is not None and old_value is not value:
                evicted.insert(0, old_value)
        for evicted_value in evicted:
            self._notify(self._on_evict, evicted_value)

    def pop(self, key: Any) -> bool:
        with self._lock:
            entry = self._entries.pop(key, None)
        if entry is None:
            return False
        self._notify(self._on_evict, entry[1])
        return True

    def clear(self) -> None:
        with self._lock:
            values = [entry[1] for entry in self._entries.values()]
            self._entries.clear()
        for value in values:
            self._notify(self._on_evict, value)


MAX_PREPROCESSED_PLAYER_BYTES = 16 * 1024 * 1024
_ACTIVE_EXECUTION: "_ExecutionContext | None" = None


def _close_pooled_adapter(adapter: Any) -> None:
    with contextlib.suppress(Exception):
        adapter.close_pool()


class _ResidentCacheState:
    """Bounded caches owned by one YtDlpRuntime instance."""

    def __init__(self) -> None:
        self.preprocessed_players = _LruCache(max_entries=8)
        self.player_data = _LruCache(max_entries=128)
        self.http_adapters = _LruCache(
            max_entries=8,
            ttl_seconds=55.0,
            ttl_mode="idle",
            on_evict=_close_pooled_adapter,
        )
        self.js_runtime_info = _LruCache(max_entries=16)
        self.default_extractors: tuple[tuple[str, type], ...] | None = None
        self.unsupported_ie_cls: type | None = None
        self.loaded_count = 0

    def clear_data_caches(self) -> None:
        self.preprocessed_players.clear()
        self.player_data.clear()
        self.js_runtime_info.clear()

    def close(self) -> None:
        self.clear_data_caches()
        self.http_adapters.clear()
        self.default_extractors = None
        self.unsupported_ie_cls = None
        self.loaded_count = 0


@dataclass
class _ExecutionContext:
    state: _ResidentCacheState
    cache_enabled: bool
    active_ejs_section: str | None = None
    active_ejs_scope: tuple[str, str] | None = None
    preprocessed_hit_urls: set[str] = field(default_factory=set)
    bypass_preprocessed_urls: set[str] = field(default_factory=set)
    touched_adapter_keys: set[Any] = field(default_factory=set)


def _resolve_submodule(root_module: Any, *parts: str) -> Any:
    module: Any = root_module
    for part in parts:
        module = getattr(module, part, None)
        if module is None:
            break
    if module is not None:
        return module
    try:
        return importlib.import_module(f"{root_module.__name__}.{'.'.join(parts)}")
    except Exception:
        return None


def _copy_player_value(value: Any) -> Any:
    return list(value) if isinstance(value, list) else value


def _player_cache_tail_keys(cache_keys: tuple[Any, ...]) -> tuple[str, ...]:
    """Mirror upstream `*map(str_or_none, cache_keys)` for _player_cache ids."""
    return tuple("" if item is None else str(item) for item in cache_keys)


def _install_player_artifact_hooks(yt_dlp_module: Any) -> None:
    cache_module = _resolve_submodule(yt_dlp_module, "cache")
    cache_class = getattr(cache_module, "Cache", None)
    if callable(getattr(cache_class, "load", None)) and callable(getattr(cache_class, "store", None)):
        orig_load = cache_class.load
        orig_store = cache_class.store

        def load(self: Any, section: Any, key: Any, dtype: str = "json", default: Any = None, *, min_ver: Any = None) -> Any:
            execution = _ACTIVE_EXECUTION
            if (
                execution is not None
                and execution.cache_enabled
                and execution.active_ejs_scope is not None
                and section == execution.active_ejs_section
                and isinstance(key, str)
                and key.startswith("player:")
            ):
                player_url = key[len("player:") :]
                if player_url in execution.bypass_preprocessed_urls:
                    return default
                hit, value = execution.state.preprocessed_players.get((execution.active_ejs_scope, key))
                if hit:
                    execution.preprocessed_hit_urls.add(player_url)
                    return value
                return default
            return orig_load(self, section, key, dtype=dtype, default=default, min_ver=min_ver)

        def store(self: Any, section: Any, key: Any, data: Any, dtype: str = "json") -> None:
            execution = _ACTIVE_EXECUTION
            if (
                execution is not None
                and execution.cache_enabled
                and execution.active_ejs_scope is not None
                and section == execution.active_ejs_section
                and isinstance(key, str)
                and key.startswith("player:")
            ):
                if isinstance(data, str) and data and len(data.encode("utf-8")) <= MAX_PREPROCESSED_PLAYER_BYTES:
                    execution.state.preprocessed_players.put((execution.active_ejs_scope, key), data)
                return
            orig_store(self, section, key, data, dtype=dtype)

        if not getattr(load, "_ytdlp_worker_patched", False) and not getattr(orig_load, "_ytdlp_worker_patched", False):
            load._ytdlp_worker_patched = True
            cache_class.load = load
        if not getattr(store, "_ytdlp_worker_patched", False) and not getattr(orig_store, "_ytdlp_worker_patched", False):
            store._ytdlp_worker_patched = True
            cache_class.store = store

    ejs_module = _resolve_submodule(yt_dlp_module, "extractor", "youtube", "jsc", "_builtin", "ejs")
    ejs_class = getattr(ejs_module, "EJSBaseJCP", None)
    if ejs_class is not None and callable(getattr(ejs_class, "_real_bulk_solve", None)) and hasattr(ejs_class, "_ENABLE_PREPROCESSED_PLAYER_CACHE"):
        orig_bulk_solve = ejs_class._real_bulk_solve

        def real_bulk_solve(self: Any, requests: Any) -> Any:
            execution = _ACTIVE_EXECUTION
            if (
                execution is None
                or not execution.cache_enabled
                or getattr(self, "is_dev", False)
                or not requests
                or not all(hasattr(getattr(request, "input", None), "player_url") for request in requests)
            ):
                yield from orig_bulk_solve(self, requests)
                return

            grouped: OrderedDict[Any, list[Any]] = OrderedDict()
            for request in requests:
                grouped.setdefault(request.input.player_url, []).append(request)
            for player_url, group in grouped.items():
                cache_section = str(getattr(self, "_CACHE_SECTION", "challenge-solver"))
                ejs_scope = (str(getattr(self, "_SCRIPT_VERSION", "")), str(getattr(self, "_REPOSITORY", "")))
                previous_section = execution.active_ejs_section
                previous_scope = execution.active_ejs_scope
                had_instance_flag = "_ENABLE_PREPROCESSED_PLAYER_CACHE" in self.__dict__
                previous_instance_flag = self.__dict__.get("_ENABLE_PREPROCESSED_PLAYER_CACHE")
                self._ENABLE_PREPROCESSED_PLAYER_CACHE = True
                execution.active_ejs_section = cache_section
                execution.active_ejs_scope = ejs_scope
                execution.preprocessed_hit_urls.discard(player_url)
                execution.bypass_preprocessed_urls.discard(player_url)
                try:
                    try:
                        responses = list(orig_bulk_solve(self, group))
                    except Exception:
                        if player_url not in execution.preprocessed_hit_urls:
                            raise
                        retry = True
                    else:
                        retry = (
                            player_url in execution.preprocessed_hit_urls
                            and any(getattr(response, "error", None) is not None for response in responses)
                        )
                    # Keep the single fallback outside the initial attempt's
                    # handler: its failure must propagate, never trigger a third solve.
                    if retry:
                        execution.state.preprocessed_players.pop((ejs_scope, f"player:{player_url}"))
                        execution.bypass_preprocessed_urls.add(player_url)
                        yield from orig_bulk_solve(self, group)
                    else:
                        yield from responses
                finally:
                    execution.active_ejs_section = previous_section
                    execution.active_ejs_scope = previous_scope
                    if had_instance_flag:
                        self.__dict__["_ENABLE_PREPROCESSED_PLAYER_CACHE"] = previous_instance_flag
                    else:
                        self.__dict__.pop("_ENABLE_PREPROCESSED_PLAYER_CACHE", None)

        if not getattr(real_bulk_solve, "_ytdlp_worker_patched", False) and not getattr(orig_bulk_solve, "_ytdlp_worker_patched", False):
            real_bulk_solve._ytdlp_worker_patched = True
            ejs_class._real_bulk_solve = real_bulk_solve

    video_module = _resolve_submodule(yt_dlp_module, "extractor", "youtube", "_video")
    youtube_ie = getattr(video_module, "YoutubeIE", None)
    load_name = "_load_player_data_from_cache"
    store_name = "_store_player_data_to_cache"
    if youtube_ie is not None and callable(getattr(youtube_ie, load_name, None)) and callable(getattr(youtube_ie, store_name, None)):
        orig_player_load = getattr(youtube_ie, load_name)
        orig_player_store = getattr(youtube_ie, store_name)

        def load_player_data(self: Any, name: str, player_url: Any, *cache_keys: Any, use_disk_cache: bool = False) -> Any:
            execution = _ACTIVE_EXECUTION
            if execution is None or not execution.cache_enabled or name not in ("sts", "sigfuncs"):
                return orig_player_load(self, name, player_url, *cache_keys, use_disk_cache=use_disk_cache)
            player_key = str(player_url)
            player_key_method = getattr(self, "_player_js_cache_key", None)
            if callable(player_key_method):
                player_key = player_key_method(player_url)
            key = (name, player_key, tuple("" if item is None else str(item) for item in cache_keys))
            hit, value = execution.state.player_data.get(key)
            if hit:
                result = _copy_player_value(value)
            else:
                result = orig_player_load(self, name, player_url, *cache_keys, use_disk_cache=use_disk_cache)
                if result is not None:
                    execution.state.player_data.put(key, _copy_player_value(result))
            player_cache = getattr(self, "_player_cache", None)
            # Only populate a non-None value: upstream's _store_player_data_to_cache
            # skips its store when the id is already present, so pre-seeding None
            # on a miss would suppress a later real store.
            if result is not None and isinstance(player_cache, dict):
                # Mirror the upstream self._player_cache entry shape:
                # (f'youtube-{name}', player_key, *cache_keys) -> data.
                player_cache[(f"youtube-{name}", player_key) + _player_cache_tail_keys(tuple(cache_keys))] = result
            return result

        def store_player_data(self: Any, data: Any, name: str, player_url: Any, *cache_keys: Any, use_disk_cache: bool = False) -> Any:
            result = orig_player_store(self, data, name, player_url, *cache_keys, use_disk_cache=use_disk_cache)
            execution = _ACTIVE_EXECUTION
            if execution is None or not execution.cache_enabled or name not in ("sts", "sigfuncs") or data is None:
                return result
            player_key = str(player_url)
            player_key_method = getattr(self, "_player_js_cache_key", None)
            if callable(player_key_method):
                player_key = player_key_method(player_url)
            key = (name, player_key, tuple("" if item is None else str(item) for item in cache_keys))
            execution.state.player_data.put(key, _copy_player_value(data))
            return result

        if not getattr(load_player_data, "_ytdlp_worker_patched", False) and not getattr(orig_player_load, "_ytdlp_worker_patched", False):
            load_player_data._ytdlp_worker_patched = True
            setattr(youtube_ie, load_name, load_player_data)
        if not getattr(store_player_data, "_ytdlp_worker_patched", False) and not getattr(orig_player_store, "_ytdlp_worker_patched", False):
            store_player_data._ytdlp_worker_patched = True
            setattr(youtube_ie, store_name, store_player_data)


def _install_http_pool_hook(yt_dlp_module: Any) -> None:
    requests_module = _resolve_submodule(yt_dlp_module, "networking", "_requests")
    requests_rh = getattr(requests_module, "RequestsRH", None)
    adapter_class = getattr(requests_module, "RequestsHTTPAdapter", None)
    session_class = getattr(requests_module, "RequestsSession", None)
    requests_dependency = getattr(requests_module, "requests", None)
    urllib3 = getattr(requests_module, "urllib3", None)
    if any(item is None for item in (requests_rh, adapter_class, session_class, requests_dependency, urllib3)) or not callable(getattr(requests_rh, "_create_instance", None)):
        return
    case_insensitive_dict = getattr(requests_dependency.models, "CaseInsensitiveDict", None)
    retry = getattr(getattr(urllib3, "util", None), "retry", None)
    if case_insensitive_dict is None or not callable(getattr(retry, "Retry", None)):
        return
    orig_create_instance = requests_rh._create_instance

    class _PooledRequestsHTTPAdapter(adapter_class):
        def close(self) -> None:
            return None

        def close_pool(self) -> None:
            super().close()

    def create_instance(self: Any, cookiejar: Any, legacy_ssl_support: Any = None) -> Any:
        execution = _ACTIVE_EXECUTION
        client_cert = getattr(self, "_client_cert", None) or {}
        if (
            execution is None
            or bool(getattr(self, "verbose", False))
            or any(bool(value) for value in client_cert.values())
        ):
            return orig_create_instance(self, cookiejar, legacy_ssl_support)
        effective_legacy_ssl = legacy_ssl_support if legacy_ssl_support is not None else bool(getattr(self, "legacy_ssl_support", False))
        adapter_key = (
            bool(getattr(self, "verify", True)),
            bool(getattr(self, "prefer_system_certs", False)),
            bool(effective_legacy_ssl),
            getattr(self, "source_address", None),
            tuple(sorted((str(key), str(value)) for key, value in (getattr(self, "proxies", None) or {}).items())),
        )
        hit, adapter = execution.state.http_adapters.get(adapter_key)
        if not hit:
            ssl_context = self._make_sslcontext(legacy_ssl_support=legacy_ssl_support)
            adapter = _PooledRequestsHTTPAdapter(
                ssl_context=ssl_context,
                source_address=getattr(self, "source_address", None),
                max_retries=retry.Retry(False),
            )
            execution.state.http_adapters.put(adapter_key, adapter)
        execution.touched_adapter_keys.add(adapter_key)
        session = session_class()
        session.adapters.clear()
        session.headers = case_insensitive_dict()
        session.mount("https://", adapter)
        session.mount("http://", adapter)
        session.cookies = cookiejar
        session.trust_env = False
        return session

    if not getattr(create_instance, "_ytdlp_worker_patched", False) and not getattr(orig_create_instance, "_ytdlp_worker_patched", False):
        create_instance._ytdlp_worker_patched = True
        requests_rh._create_instance = create_instance


def _install_js_runtime_hooks(yt_dlp_module: Any) -> None:
    jsruntime_module = _resolve_submodule(yt_dlp_module, "utils", "_jsruntime")
    if jsruntime_module is None:
        return
    for class_name in ("DenoJsRuntime", "BunJsRuntime", "NodeJsRuntime", "QuickJsRuntime"):
        runtime_class = getattr(jsruntime_module, class_name, None)
        if runtime_class is None or not callable(getattr(runtime_class, "_info", None)):
            continue
        orig_info = runtime_class._info

        # Bind per-iteration (closure over loop variables would make every
        # installed wrapper delegate to the last class's original _info).
        def info(self: Any, *, _orig_info: Any = orig_info, _runtime_class: Any = runtime_class) -> Any:
            execution = _ACTIVE_EXECUTION
            if execution is None:
                return _orig_info(self)
            key = (
                type(self).__qualname__,
                getattr(self, "_path", None),
                os.environ.get("PATH", ""),
            )
            hit, cached = execution.state.js_runtime_info.get(key)
            if hit:
                cached_info, resolved_path, cached_mtime_ns, cached_size = cached
                try:
                    stat_result = os.stat(resolved_path)
                except OSError:
                    stat_result = None
                if (
                    stat_result is not None
                    and (stat_result.st_mtime_ns, stat_result.st_size)
                    == (cached_mtime_ns, cached_size)
                ):
                    return cached_info
                execution.state.js_runtime_info.pop(key)
            result = _orig_info(self)
            path = getattr(result, "path", None)
            if result is not None and path:
                try:
                    resolved = path if os.path.isabs(path) else (shutil.which(path) or path)
                    stat_result = os.stat(resolved)
                    execution.state.js_runtime_info.put(
                        key, (result, resolved, stat_result.st_mtime_ns, stat_result.st_size)
                    )
                except OSError:
                    pass
            return result

        if not getattr(info, "_ytdlp_worker_patched", False) and not getattr(orig_info, "_ytdlp_worker_patched", False):
            info._ytdlp_worker_patched = True
            runtime_class._info = info


def _install_extractor_fast_path_hook(yt_dlp_module: Any) -> None:
    youtube_dl_class = getattr(yt_dlp_module, "YoutubeDL", None)
    if youtube_dl_class is None or not callable(getattr(youtube_dl_class, "add_default_info_extractors", None)):
        return
    orig_add_default = youtube_dl_class.add_default_info_extractors

    def _zero_arg_constructible(cls: Any) -> bool:
        try:
            instance = cls()
        except Exception:
            return False
        # Discard the probe instance; only constructibility matters here. The
        # caller instantiates a fresh one when repopulating later.
        with contextlib.suppress(Exception):
            close_fn = getattr(instance, "close", None)
            if callable(close_fn):
                close_fn()
        return True

    def add_default_info_extractors(self: Any) -> None:
        execution = _ACTIVE_EXECUTION
        params = getattr(self, "params", None)
        ies = getattr(self, "_ies", None)
        ies_instances = getattr(self, "_ies_instances", None)
        if (
            execution is None
            or not isinstance(ies, Mapping)
            or not isinstance(ies_instances, Mapping)
            or not isinstance(params, Mapping)
            or params.get("allowed_extractors", ["default"]) != ["default"]
            or ies
            or ies_instances
        ):
            orig_add_default(self)
            return
        if execution.state.default_extractors is None:
            orig_add_default(self)
            class_entries: list[tuple[str, type]] = []
            instance_classes: list[type] = []
            for ie_key, ie in ies.items():
                if isinstance(ie, type):
                    class_entries.append((ie_key, ie))
                else:
                    instance_classes.append(type(ie))
            if len(instance_classes) <= 1 and (
                not instance_classes or _zero_arg_constructible(instance_classes[0])
            ):
                execution.state.default_extractors = tuple(class_entries)
                execution.state.unsupported_ie_cls = instance_classes[0] if instance_classes else None
                execution.state.loaded_count = len(ies)
            return

        ies.clear()
        for ie_key, ie_cls in execution.state.default_extractors:
            ies[ie_key] = ie_cls
        unsupported_ie_cls = execution.state.unsupported_ie_cls
        if unsupported_ie_cls is not None:
            self.add_info_extractor(unsupported_ie_cls())
        write_debug = getattr(self, "write_debug", None)
        if callable(write_debug):
            write_debug(f"Loaded {execution.state.loaded_count} extractors")

    if not getattr(add_default_info_extractors, "_ytdlp_worker_patched", False) and not getattr(orig_add_default, "_ytdlp_worker_patched", False):
        add_default_info_extractors._ytdlp_worker_patched = True
        youtube_dl_class.add_default_info_extractors = add_default_info_extractors


def _install_yt_dlp_hooks(yt_dlp_module: Any) -> None:
    installers = (
        _install_player_artifact_hooks,
        _install_http_pool_hook,
        _install_js_runtime_hooks,
        _install_extractor_fast_path_hook,
    )
    for installer in installers:
        try:
            installer(yt_dlp_module)
        except Exception:
            pass


def _read_exact(stream: BinaryIO, size: int) -> bytes | None:
    chunks: list[bytes] = []
    remaining = size
    while remaining:
        chunk = stream.read(remaining)
        if not chunk:
            if not chunks:
                return None
            raise ProtocolError("truncated frame")
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def read_frame(stream: BinaryIO) -> dict[str, Any] | None:
    prefix = _read_exact(stream, 4)
    if prefix is None:
        return None

    length = struct.unpack(">I", prefix)[0]
    if length == 0:
        raise ProtocolError("frame payload must not be empty")
    if length > MAX_FRAME_BYTES:
        raise ProtocolError("frame exceeds configured limit")

    encoded = _read_exact(stream, length)
    if encoded is None:
        raise ProtocolError("truncated frame payload")

    try:
        frame = json.loads(encoded.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ProtocolError("invalid frame JSON") from error

    if not isinstance(frame, dict):
        raise ProtocolError("frame must be a JSON object")
    if set(frame) != {
        "protocol_version",
        "message_type",
        "request_id",
        "payload",
    }:
        raise ProtocolError("frame fields do not match protocol")
    if frame["protocol_version"] != PROTOCOL_VERSION:
        raise ProtocolError("protocol version mismatch")
    if frame["message_type"] not in MESSAGE_TYPES:
        raise ProtocolError("unknown message_type")
    if not isinstance(frame["request_id"], str) or not frame["request_id"]:
        raise ProtocolError("request_id must be a non-empty string")
    if not isinstance(frame["payload"], dict):
        raise ProtocolError("payload must be a JSON object")
    return frame


def write_frame(
    stream: BinaryIO,
    message_type: str,
    request_id: str,
    payload: Mapping[str, Any],
) -> None:
    if message_type not in MESSAGE_TYPES:
        raise ProtocolError("unknown message_type")
    if not request_id:
        raise ProtocolError("request_id must be non-empty")
    if not isinstance(payload, Mapping):
        raise ProtocolError("payload must be a mapping")

    encoded = json.dumps(
        {
            "protocol_version": PROTOCOL_VERSION,
            "message_type": message_type,
            "request_id": request_id,
            "payload": payload,
        },
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode("utf-8")
    if len(encoded) > MAX_FRAME_BYTES:
        raise ProtocolError("frame exceeds configured limit")

    stream.write(struct.pack(">I", len(encoded)))
    stream.write(encoded)
    stream.flush()


@dataclass(frozen=True)
class ExecutionResult:
    exit_code: int
    stdout: str
    stderr: str


# Bound on the captured stdout/stderr per request (design.md section 4.5):
# once the budget is reached, further writes are accepted but their content
# is discarded beyond the retained UTF-8-safe prefix, mirroring the CLI
# supervisor's `Drain` prefix-retention contract. The Rust-side
# MAX_RESULT_STREAM_BYTES check remains in place as defense-in-depth.
MAX_CAPTURE_BYTES = 10 * 1024 * 1024


class _BoundedTextStream:
    """Text sink that never raises and never exceeds its byte budget.

    Accepts every `write` (yt-dlp must never observe a broken pipe), retains
    the first `limit_bytes` UTF-8 bytes cut on a character boundary, and
    discards the excess once saturated.
    """

    encoding = "utf-8"

    def __init__(self, limit_bytes: int = MAX_CAPTURE_BYTES) -> None:
        self._limit = limit_bytes
        self._chunks: list[str] = []
        self._retained = 0
        self._saturated = False

    def write(self, s: str) -> int:
        if not isinstance(s, str):
            s = str(s)
        if not self._saturated:
            encoded = s.encode("utf-8")
            remaining = self._limit - self._retained
            if len(encoded) <= remaining:
                self._chunks.append(s)
                self._retained += len(encoded)
            else:
                # Retain only the prefix that fits the budget and trim a
                # partial multibyte sequence off the cut so the retained
                # text stays valid UTF-8 (UTF-8-safe prefix).
                keep = encoded[:remaining]
                while keep:
                    try:
                        boundary = keep.decode("utf-8")
                        break
                    except UnicodeDecodeError:
                        keep = keep[:-1]
                else:
                    boundary = ""
                self._chunks.append(boundary)
                self._retained += len(keep)
                self._saturated = True
        return len(s)

    def flush(self) -> None:
        return None

    def isatty(self) -> bool:
        return False

    def getvalue(self) -> str:
        return "".join(self._chunks)


def argument_schema() -> dict[str, Any]:
    """Export the installed parser's grammar once during runtime preparation."""
    from yt_dlp.options import create_parser

    parser = create_parser()
    definitions: dict[int, dict[str, Any]] = {}
    # Use the effective lookup tables, including aliases and conflict resolution.
    for name, option in sorted({**parser._short_opt, **parser._long_opt}.items()):
        entry = definitions.setdefault(id(option), {
            "names": [],
            "nargs": option.nargs if option.takes_value() else 0,
            "update": False,
            "dynamic": False,
        })
        entry["names"].append(name)
        entry["update"] |= name in ("-U", "--update", "--update-to")
        # These options can load or inject new argv/options. A static scan
        # cannot establish their policy; reject them even with an empty deny list.
        entry["dynamic"] |= name in (
            "--alias", "--preset-alias", "-t", "--config-locations", "--config-location",
        )
    return {
        "version": 1,
        "allow_interspersed_args": parser.allow_interspersed_args,
        "options": list(definitions.values()),
    }


class YtDlpRuntime:
    """Small adapter around yt-dlp to keep worker tests dependency-free."""

    def __init__(self) -> None:
        import yt_dlp

        self._module = yt_dlp
        self._cache_state = _ResidentCacheState()
        _install_yt_dlp_hooks(self._module)

    @property
    def version(self) -> str:
        version_module = getattr(self._module, "version", None)
        return str(getattr(version_module, "__version__", "unknown"))

    def execute(self, args: Sequence[str]) -> ExecutionResult:
        stdout = _BoundedTextStream()
        stderr = _BoundedTextStream()
        exit_code = 0
        request_failed = False
        global _ACTIVE_EXECUTION
        previous_execution = _ACTIVE_EXECUTION
        execution: _ExecutionContext | None = None

        # yt-dlp may write through Python stdout/stderr. Keep those streams away
        # from the binary protocol channel for the entire request.
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            try:
                parsed = self._module.parse_options(list(args))
                options = dict(parsed.ydl_opts)
                urls = list(parsed.urls)
                remove_cache = parsed.options.rm_cachedir
                if remove_cache:
                    self._cache_state.clear_data_caches()
                execution = _ExecutionContext(
                    state=self._cache_state,
                    cache_enabled=(options.get("cachedir") is not False),
                )
                _ACTIVE_EXECUTION = execution
                with self._module.YoutubeDL(options) as downloader:
                    if remove_cache:
                        downloader.cache.remove()
                    # Like the CLI, removal alone is a complete operation.
                    if remove_cache and not urls:
                        exit_code = int(getattr(downloader, "_download_retcode", 0))
                    else:
                        exit_code = int(downloader.download(urls) or 0)
                request_failed = exit_code != 0
            except SystemExit as error:
                exit_code = int(error.code) if isinstance(error.code, int) else 1
                request_failed = exit_code != 0
            except Exception:
                exit_code = 1
                request_failed = True
                stderr.write("yt-dlp request failed\n")
            finally:
                _ACTIVE_EXECUTION = previous_execution
                if request_failed and execution is not None:
                    for key in tuple(execution.touched_adapter_keys):
                        self._cache_state.http_adapters.pop(key)

        return ExecutionResult(
            exit_code=exit_code,
            stdout=stdout.getvalue(),
            stderr=stderr.getvalue(),
        )

    def close(self) -> None:
        self._cache_state.close()


class Worker:
    def __init__(
        self,
        input_stream: BinaryIO,
        output_stream: BinaryIO,
        diagnostic_stream: io.TextIOBase,
        runtime_factory: Callable[[], Any] = YtDlpRuntime,
        *,
        generation_id: str,
        worker_id: str,
    ) -> None:
        self._input = input_stream
        self._output = output_stream
        self._diagnostics = diagnostic_stream
        self._runtime_factory = runtime_factory
        self._generation_id = generation_id
        self._worker_id = worker_id

    def run(self) -> int:
        runtime = None
        try:
            runtime = self._runtime_factory()
            write_frame(
                self._output,
                "hello",
                STARTUP_REQUEST_ID,
                {
                    "protocol_version": PROTOCOL_VERSION,
                    "yt_dlp_version": runtime.version,
                    "python_version": platform.python_version(),
                    "generation_id": self._generation_id,
                    "worker_id": self._worker_id,
                },
            )

            ready = read_frame(self._input)
            if (
                ready is None
                or ready["message_type"] != "ready"
                or ready["request_id"] != STARTUP_REQUEST_ID
                or ready["payload"] != {}
            ):
                raise ProtocolError("expected matching ready frame")

            while True:
                frame = read_frame(self._input)
                if frame is None:
                    raise ProtocolError("controller closed the protocol stream")

                message_type = frame["message_type"]
                request_id = frame["request_id"]
                if message_type == "run":
                    self._handle_run(runtime, request_id, frame["payload"])
                elif message_type == "ping":
                    self._require_empty_payload(frame["payload"], "ping")
                    write_frame(self._output, "pong", request_id, {})
                elif message_type == "shutdown":
                    self._require_empty_payload(frame["payload"], "shutdown")
                    write_frame(self._output, "result", request_id, {"shutdown": True})
                    return 0
                else:
                    raise ProtocolError("message is invalid while worker is idle")
        except ProtocolError:
            self._diagnostics.write("worker protocol failure\n")
            self._diagnostics.flush()
            return 2
        except Exception:
            self._diagnostics.write("worker startup failure\n")
            self._diagnostics.flush()
            return 3
        finally:
            close_fn = getattr(runtime, "close", None)
            if callable(close_fn):
                with contextlib.suppress(Exception):
                    close_fn()

    @staticmethod
    def _require_empty_payload(payload: Any, message_type: str) -> None:
        if payload != {}:
            raise ProtocolError(f"{message_type} payload must be empty")

    def _handle_run(
        self, runtime: Any, request_id: str, payload: Any
    ) -> None:
        if not isinstance(payload, dict):
            raise ProtocolError("run payload must be a JSON object")
        if "args" not in payload or set(payload) not in (
            {"args"},
            {"args", "request_temp"},
        ):
            raise ProtocolError("run payload fields do not match protocol")
        args = payload["args"]
        if not isinstance(args, list) or not all(
            isinstance(argument, str) for argument in args
        ):
            raise ProtocolError("run args must be a string array")
        request_temp = payload.get("request_temp")
        if request_temp is not None and (
            not isinstance(request_temp, str) or not request_temp
        ):
            raise ProtocolError("request_temp must be a non-empty path")

        # Per-request temp-directory ownership: the controller (Rust) creates the
        # owned temp directory and removes it after this request, mirroring the
        # CLI supervisor. The worker must not download into the controller's own
        # cwd, so it borrows the owned directory by switching into it and pointing
        # the process temp variables at it, then restores its working directory
        # and environment. Removal is owned by the controller, not the worker.
        previous_cwd = None
        previous_env = {}
        previous_tempdir = None
        if request_temp is not None:
            previous_cwd = os.getcwd()
            previous_env = {key: os.environ.get(key) for key in ("TMPDIR", "TMP", "TEMP")}
            previous_tempdir = tempfile.tempdir
            try:
                os.chdir(request_temp)
            except OSError:
                write_frame(
                    self._output,
                    "error",
                    request_id,
                    {
                        "code": "WORKER_REQUEST_TEMP_FAILURE",
                        "message": "request temporary directory is unavailable",
                    },
                )
                return
            for key in ("TMPDIR", "TMP", "TEMP"):
                os.environ[key] = request_temp
            # Point the tempfile module's resolved directory at the owned
            # request directory as well: downloads and yt-dlp helpers that
            # call tempfile.gettempdir() must land inside the controller's
            # owned directory, never the worker's process-wide temp.
            tempfile.tempdir = request_temp

        restored = False

        def _restore() -> None:
            # Idempotent guard: the except and finally paths below can both
            # reach this, but the restoration must execute exactly once.
            nonlocal restored
            if previous_cwd is None or restored:
                return
            restored = True
            for key, value in previous_env.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value
            os.chdir(previous_cwd)
            tempfile.tempdir = previous_tempdir

        try:
            result = runtime.execute(tuple(args))
        except Exception:
            _restore()
            write_frame(
                self._output,
                "error",
                request_id,
                {
                    "code": "EXECUTION_FAILURE",
                    "message": "yt-dlp request execution failed",
                },
            )
            return
        finally:
            _restore()

        write_frame(
            self._output,
            "result",
            request_id,
            {
                "exit_code": result.exit_code,
                "stdout": result.stdout,
                "stderr": result.stderr,
            },
        )


def main() -> int:
    generation_id = os.environ.get("YTDLP_GENERATION_ID", "")
    worker_id = os.environ.get("YTDLP_WORKER_ID", "")
    if not generation_id or not worker_id:
        sys.stderr.write("worker identity is not configured\n")
        return 3

    # Isolate the protocol and diagnostic channels from OS fd 1/2 (design.md
    # section 4.5): the protocol frames travel over a duplicate of the
    # original fd 1 and diagnostics over a duplicate of the original fd 2,
    # while fd 1/2 themselves are redirected to os.devnull. Python-level
    # sys.stdout/sys.stderr stay captured per-request by redirect_stdout/
    # redirect_stderr inside YtDlpRuntime.execute, and any C-level or child
    # process writes to the inherited fd 1/2 can never corrupt the binary
    # framing or spuriously surface as diagnostics.
    sys.stdout.flush()
    sys.stderr.flush()
    proto_out_fd = os.dup(1)
    diag_fd = os.dup(2)
    devnull_fd = os.open(os.devnull, os.O_WRONLY)
    os.dup2(devnull_fd, 1)
    os.dup2(devnull_fd, 2)
    os.close(devnull_fd)
    proto_out = os.fdopen(proto_out_fd, "wb")
    diag_out = os.fdopen(diag_fd, "w", encoding="utf-8", errors="replace")

    return Worker(
        sys.stdin.buffer,
        proto_out,
        diag_out,
        generation_id=generation_id,
        worker_id=worker_id,
    ).run()


if __name__ == "__main__":
    raise SystemExit(main())
