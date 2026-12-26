# Implement Progress

## Stage 1

Implemented the resident runtime foundation in `worker/ytdlp_worker.py`:
bounded preprocessed-player, player-data, ytcfg, pooled HTTP adapter, JS
runtime, and default-extractor caches with execution-scoped touch tracking.
Added the length-prefixed worker protocol and lifecycle handling required by
the locked design.

Stage validation: `python -m unittest tests.test_ytdlp_worker -v` passed
(`23` tests).

## Stage 2

Installed yt-dlp integration hooks and corrected five implementation defects:
forwarded `self` to the original player-data store; moved unsupported-extractor
and loaded-count metadata into `_ResidentCacheState` and reset both on close;
added `_resolve_submodule` for lazy real yt-dlp modules and synthetic test
modules; used dataclass-generated execution URL/touch sets; guarded
`write_debug` use; and discarded replay-only player-URL state in the
`_real_bulk_solve` finally path.

Stage validation: `python -m unittest tests.test_ytdlp_worker -v` passed
(`23` tests).


## Stage 3

Completed final Stage 1-2 hook polish (`_resolve_submodule` applied consistently across `cache`, `extractor.youtube.jsc._builtin.ejs`, `extractor.youtube._video`, `networking._requests`, and `utils._jsruntime`; fixed `execution.state.unsupported_ie_cls` / `loaded_count` persistence on `_ResidentCacheState`; removed redundant self-assignment in `_install_http_pool_hook`).
Added 12 deterministic, dependency-free unit tests in `tests/test_ytdlp_worker.py` (`LruCacheTests`, `PlayerArtifactCacheTests`, `YtcfgCacheTests`, `HttpAdapterPoolTests`, `InitOptimizationTests`, `CacheControlAndIsolationTests`) covering AC1-AC5 alongside all 23 existing baseline/property tests (35 total).

All 6 verification gates passed after Stage 3:
1. `cargo fmt --check`: PASS
2. `cargo clippy --locked --all-targets -- -D warnings`: PASS
3. `cargo test --locked`: PASS (all lib + integration + property suites, 0 failed)
4. `cargo build --locked --release`: PASS
5. `python -m unittest tests.test_ytdlp_worker -v`: PASS (35/35 tests)
6. `python scripts/ci.py script-tests`: PASS (37/37 tests)
