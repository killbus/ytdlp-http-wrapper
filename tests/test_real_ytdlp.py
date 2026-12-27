"""Offline contracts against the installed yt-dlp, separate from the fake suite.

Run with that runtime's Python. Missing dependencies or hooks are test failures.
YTDLP_WORKER_DIR selects the published worker when this file is streamed to Docker.
Network and JavaScript execution are replaced only at their external boundaries;
parsing, YoutubeDL/Cache, YoutubeIE and EJS request/response processing are real.
"""

import json
import os
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock


WORKER_DIR = (
    Path(os.environ["YTDLP_WORKER_DIR"])
    if "YTDLP_WORKER_DIR" in os.environ
    else Path(__file__).resolve().parents[1] / "worker"
)
sys.path.insert(0, str(WORKER_DIR))

import ytdlp_worker
import yt_dlp
from yt_dlp.cache import Cache
from yt_dlp.extractor.youtube._video import YoutubeIE
from yt_dlp.extractor.youtube.jsc._builtin.ejs import EJSBaseJCP
from yt_dlp.extractor.youtube.jsc.provider import (
    JsChallengeRequest, JsChallengeType, NChallengeInput,
)


PLAYER_A = "https://www.youtube.com/s/player/1111aaaa/player_ias.vflset/en_US/base.js"
PLAYER_B = "https://www.youtube.com/s/player/2222bbbb/player_ias.vflset/en_US/base.js"
URL = "https://example.invalid/video"


class BoundaryStubJCP(EJSBaseJCP):
    """Run upstream EJS logic with deterministic player and JS process results."""

    JS_RUNTIME_NAME = "contract-stub"

    def __init__(self, ie, attempts, behavior):
        super().__init__(ie, mock.Mock(), {})
        self.attempts = attempts
        self.behavior = behavior
        self.player_downloads = []

    def is_available(self):
        return True

    def _get_player(self, video_id, player_url):
        self.player_downloads.append(player_url)
        return "raw-player"

    @property
    def _lib_script(self):
        return types.SimpleNamespace(code="")

    @property
    def _core_script(self):
        return types.SimpleNamespace(code="")

    def _construct_stdin(self, player, preprocessed, requests):
        self.solve_input = (requests[0].input.player_url, preprocessed, requests)
        # Exercise the installed version's input shape, too.
        return super()._construct_stdin(player, preprocessed, requests)

    def _run_js_runtime(self, stdin):
        player_url, cached, requests = self.solve_input
        self.attempts.append((player_url, cached))
        return json.dumps(self.behavior(player_url, cached, requests))


def successful_solve(player_url, cached, requests):
    return {
        "type": "result",
        "preprocessed_player": "prepared-player",
        "responses": [
            {"type": "result", "data": {challenge: "solved" for challenge in request.input.challenges}}
            for request in requests
        ],
    }


def challenge(player_url, value="n-value"):
    return JsChallengeRequest(JsChallengeType.N, NChallengeInput(player_url, [value]), "video")


class RealYtDlpContracts(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="ytdlp-contract-cache-")
        self.addCleanup(temporary.cleanup)
        self.cache_dir = Path(temporary.name) / "cache"
        self.runtime = ytdlp_worker.YtDlpRuntime()
        self.addCleanup(self.runtime.close)
        self.args = ["--ignore-config", "--cache-dir", str(self.cache_dir)]
        no_network = mock.patch.object(
            yt_dlp.YoutubeDL, "urlopen", side_effect=AssertionError("unexpected network access"),
        )
        no_network.start()
        self.addCleanup(no_network.stop)

    def execute(self, *args, download=None):
        with mock.patch.object(yt_dlp.YoutubeDL, "download", autospec=True) as operation:
            operation.side_effect = download or AssertionError("unexpected download")
            result = self.runtime.execute([*self.args, *args])
        self.assertIsNone(ytdlp_worker._ACTIVE_EXECUTION)
        return result, operation

    def assert_success(self, result):
        self.assertEqual(result.exit_code, 0, result.stderr)

    def seed_caches(self):
        def seed(ydl, urls):
            ydl.cache.store("contract", "old", "old disk value")
            ie = YoutubeIE(ydl)
            ie._store_player_data_to_cache(20123, "sts", PLAYER_A)
            provider = BoundaryStubJCP(ie, [], successful_solve)
            self.assertEqual(len(list(provider._real_bulk_solve([challenge(PLAYER_A)]))), 1)
            return 0

        result, _ = self.execute(URL, download=seed)
        self.assert_success(result)
        self.assertTrue(list(self.cache_dir.rglob("*.json")))
        self.assertTrue(self.runtime._cache_state.player_data._entries)
        self.assertTrue(self.runtime._cache_state.preprocessed_players._entries)
        self.runtime._cache_state.js_runtime_info.put("old-probe", "old metadata")

    def test_real_parser_keeps_removal_on_cli_options(self):
        parsed = yt_dlp.parse_options([*self.args, "--rm-cache-dir"])
        self.assertTrue(parsed.options.rm_cachedir)
        self.assertNotIn("rm_cachedir", parsed.ydl_opts)
        self.assertEqual(parsed.urls, [])

    def test_standalone_removal_clears_disk_and_memory_then_next_request_misses(self):
        self.seed_caches()
        result, operation = self.execute("--rm-cache-dir")
        self.assert_success(result)
        operation.assert_not_called()
        self.assertFalse(self.cache_dir.exists())
        state = self.runtime._cache_state
        for cache in (state.player_data, state.preprocessed_players, state.js_runtime_info):
            self.assertFalse(cache._entries)
        self.assertIsNotNone(state.default_extractors)
        attempts = []

        def after_removal(ydl, urls):
            ie = YoutubeIE(ydl)
            self.assertIsNone(ie._load_player_data_from_cache("sts", PLAYER_A))
            provider = BoundaryStubJCP(ie, attempts, successful_solve)
            list(provider._real_bulk_solve([challenge(PLAYER_A)]))
            return 0

        result, _ = self.execute(URL, download=after_removal)
        self.assert_success(result)
        self.assertEqual(attempts, [(PLAYER_A, False)])

    def test_removal_with_url_happens_before_download_and_allows_refill(self):
        self.seed_caches()

        def refill(ydl, urls):
            self.assertEqual(urls, [URL])
            self.assertFalse(self.cache_dir.exists())
            self.assertFalse(self.runtime._cache_state.player_data._entries)
            self.assertFalse(self.runtime._cache_state.preprocessed_players._entries)
            self.assertEqual(self.runtime._cache_state.js_runtime_info.get("old-probe"), (False, None))
            self.assertIsNone(ydl.cache.load("contract", "old"))
            YoutubeIE(ydl)._store_player_data_to_cache(20234, "sts", PLAYER_A)
            ydl.cache.store("contract", "new", "new disk value")
            return 0

        result, operation = self.execute("--rm-cache-dir", URL, download=refill)
        self.assert_success(result)
        operation.assert_called_once()
        self.assertTrue(self.runtime._cache_state.player_data._entries)
        self.assertEqual([path.name for path in self.cache_dir.rglob("*.json")], ["new.json"])

    def test_no_cache_dir_bypasses_player_caches_but_keeps_structural_metadata(self):
        self.seed_caches()
        state = self.runtime._cache_state
        extractors = state.default_extractors
        player_entries = dict(state.player_data._entries)
        preprocessed_entries = dict(state.preprocessed_players._entries)
        disk = {path: path.read_bytes() for path in self.cache_dir.rglob("*.json")}
        attempts = []

        def without_cache(ydl, urls):
            self.assertFalse(ydl.cache.enabled)
            ie = YoutubeIE(ydl)
            self.assertIsNone(ie._load_player_data_from_cache("sts", PLAYER_A))
            ie._store_player_data_to_cache(99999, "sts", PLAYER_A)
            provider = BoundaryStubJCP(ie, attempts, successful_solve)
            list(provider._real_bulk_solve([challenge(PLAYER_A)]))
            ydl.cache.store("contract", "disabled", "must not persist")
            return 0

        for _ in range(2):
            result, _ = self.execute("--no-cache-dir", URL, download=without_cache)
            self.assert_success(result)
        self.assertEqual(attempts, [(PLAYER_A, False), (PLAYER_A, False)])
        self.assertEqual(dict(state.player_data._entries), player_entries)
        self.assertEqual(dict(state.preprocessed_players._entries), preprocessed_entries)
        self.assertEqual({path: path.read_bytes() for path in self.cache_dir.rglob("*.json")}, disk)
        # These caches describe interpreter/extractor structure, not media data.
        self.assertIs(state.default_extractors, extractors)
        self.assertEqual(state.js_runtime_info.get("old-probe"), (True, "old metadata"))

    def test_disabled_disk_cache_and_remove_follow_upstream_semantics(self):
        self.seed_caches()
        disk = {path: path.read_bytes() for path in self.cache_dir.rglob("*.json")}
        result, operation = self.execute("--no-cache-dir", "--rm-cache-dir")
        self.assert_success(result)
        operation.assert_not_called()
        # Cache.remove() deliberately leaves disk intact when cachedir=False.
        self.assertEqual({path: path.read_bytes() for path in self.cache_dir.rglob("*.json")}, disk)
        self.assertFalse(self.runtime._cache_state.player_data._entries)
        self.assertFalse(self.runtime._cache_state.preprocessed_players._entries)

    def test_disk_removal_failure_stops_download_and_reports_failure(self):
        self.seed_caches()
        with mock.patch.object(Cache, "remove", side_effect=PermissionError("locked cache")):
            result, operation = self.execute("--rm-cache-dir", URL)
        self.assertEqual(result.exit_code, 1)
        operation.assert_not_called()
        self.assertTrue(list(self.cache_dir.rglob("*.json")))

    def test_real_ejs_hooks_cache_and_retry_once_without_partial_duplicates(self):
        self.assertTrue(getattr(Cache.load, "_ytdlp_worker_patched", False))
        self.assertTrue(getattr(EJSBaseJCP._real_bulk_solve, "_ytdlp_worker_patched", False))
        self.assertTrue(getattr(YoutubeIE._load_player_data_from_cache, "_ytdlp_worker_patched", False))
        for first_failure in ("response", "exception"):
            for fallback_failure in (False, True):
                with self.subTest(first_failure=first_failure, fallback_failure=fallback_failure):
                    self.runtime._cache_state.clear_data_caches()
                    attempts = []
                    observed = []
                    providers = []
                    executions = []
                    warmed = False
                    requests = [challenge(PLAYER_A, "n-one"), challenge(PLAYER_A, "n-two")]

                    def solve(player_url, cached, group):
                        if warmed and cached:
                            if first_failure == "exception":
                                return {"type": "error", "error": "stale cached player"}
                            return {
                                "type": "result",
                                "responses": [
                                    {"type": "result", "data": {"n-one": "discard partial"}},
                                    {"type": "error", "error": "stale cached player"},
                                ],
                            }
                        if warmed and fallback_failure:
                            return {"type": "error", "error": "uncached failure"}
                        return successful_solve(player_url, cached, group)

                    def download(ydl, urls):
                        provider = BoundaryStubJCP(YoutubeIE(ydl), attempts, solve)
                        providers.append(provider)
                        executions.append(ytdlp_worker._ACTIVE_EXECUTION)
                        observed.extend(provider._real_bulk_solve(requests))
                        return 0

                    result, _ = self.execute(URL, download=download)
                    self.assert_success(result)
                    warmed = True
                    observed.clear()
                    attempts.clear()
                    result, _ = self.execute(URL, download=download)
                    self.assertEqual(result.exit_code, int(fallback_failure), result.stderr)
                    self.assertEqual(attempts, [(PLAYER_A, True), (PLAYER_A, False)])
                    self.assertEqual(providers[-1].player_downloads, [PLAYER_A])
                    for provider, execution in zip(providers, executions):
                        self.assertNotIn("_ENABLE_PREPROCESSED_PLAYER_CACHE", provider.__dict__)
                        self.assertIsNone(execution.active_ejs_scope)
                        self.assertIsNone(execution.active_ejs_section)
                    self.assertEqual(len(observed), 0 if fallback_failure else 2)
                    for response in observed:
                        self.assertIsNone(response.error)
                        self.assertEqual(set(response.response.output.results.values()), {"solved"})
                    # The optional player cache must never spill its entries to disk.
                    self.assertFalse(list(self.cache_dir.rglob("*.json")))

    def test_real_ejs_uncached_failures_are_not_retried_and_groups_are_independent(self):
        attempts = []
        observed = []
        mode = "cold-failure"

        def solve(player_url, cached, requests):
            if mode == "cold-failure" or (mode == "stale-a" and player_url == PLAYER_A and cached):
                return {"type": "error", "error": "injected failure"}
            return successful_solve(player_url, cached, requests)

        def download(ydl, urls):
            provider = BoundaryStubJCP(YoutubeIE(ydl), attempts, solve)
            observed.extend(provider._real_bulk_solve([challenge(PLAYER_A), challenge(PLAYER_B)]))
            return 0

        result, _ = self.execute(URL, download=download)
        self.assertEqual(result.exit_code, 1)
        self.assertEqual(attempts, [(PLAYER_A, False)])
        mode = "warm"
        result, _ = self.execute(URL, download=download)
        self.assert_success(result)
        mode = "stale-a"
        attempts.clear()
        observed.clear()
        result, _ = self.execute(URL, download=download)
        self.assert_success(result)
        self.assertEqual(attempts, [(PLAYER_A, True), (PLAYER_A, False), (PLAYER_B, True)])
        self.assertEqual([response.request.input.player_url for response in observed], [PLAYER_A, PLAYER_B])


if __name__ == "__main__":
    print(f"Real yt-dlp contract gate: {yt_dlp.version.__version__}; worker {ytdlp_worker.__file__}", flush=True)
    unittest.main(verbosity=2)
