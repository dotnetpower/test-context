# Changelog

## 0.1.9

- Harden Rust and polyglot `-k` execution: support cycle-safe same-crate `include!()` fragment folding with `Cargo.toml`-anchored resolution and dual-base `standalone_rs_mods`, preserve pre-prune `.rs` coverage targets, extend isolated `subk:` subfile caching across Python/Rust/Frontend, and attribute Cargo compile duration into `saved_ms` while preserving `--nocapture` raw stdout (32 KiB cap).
- Dramatically expand polyglot cacheability: pin committed non-secret `.github/` compile-time embeds, separate non-importing frontend `fe_dynamic_io` from dynamic imports while keeping `new Worker`/`new SharedWorker`/`serviceWorker.register(import.meta)` fail-closed, support 1-arg `new URL(import.meta.url)` and static `createRequire` anchors, scope Vite `configureServer`/`configurePreviewServer` dev hooks and spread analysis safely, and memoize per-`dep_id` untrackable refreshes.
- Upgrade cache storage and Cargo resource governance: add `TCTXBIN2` binary snapshots, non-blocking idle snapshot/WAL auto-compaction (`tctx-idle-compact`) with load-time oversized-WAL triggers, superseded-history snippet pruning (preserving branch-revert `node_results`), bounded Cargo lanes and target-cache GC (`TCTX_HOME/cargo-targets`), and monorepo ESLint preflight config/cooldown hardening.
- Prevent queued cache-miss requests from hitting false `TEST_RESOURCE_BUSY` errors while another foreground run still owns the resource, coalesce matching Rust flights with Cargo-argument-aware keys, exclude blocked waiters from active worker-budget accounting, keep `#[cfg(test)]` helpers out of test discovery, and make transient runtime probe failures deterministic.
- Add `tctx usage --diagnose` and `<5ms` instant-hit telemetry for cross-workspace cacheability and latency forensics.

## 0.1.8

- Add isolated `subk:` subfile caching (`src/runner/subfile_cache.rs`) for Rust `-k` test runs with whole-file `latest_by_file` isolation in `RootCache`, live watermark and `dep_hash` revalidation, explicit `Skipped` non-cacheability enforcement, and crate-level batch match guards.
- Support `TCTX_PAUSE_RUST_BACKGROUND=idle_only` to defer speculative Rust background compilation and clippy to low-pressure idle windows without permanently disabling background warming.
- Prioritize `compiler-message` diagnostics and `stderr` over `compiler-artifact` JSON output on Cargo compilation failures, and emit `has_k_filter` / `cache_miss_reason` attribution fields in `metrics.jsonl`.
- Exempt self-referential `node_modules/node_modules` symlinks from `dir_has_external_linked_node_modules` so monorepo frontend suites stay cacheable while external and broken symlinks remain fail-closed uncacheable.

## 0.1.7

- Enforce selective Cargo workspace builds across large multi-crate monorepos: parse and cache `[workspace]` `members`, `default-members`, prefix/glob `exclude`, nested independent workspaces, `build.rs`, `[[example]]`, and `[[bench]]` targets with quote-aware TOML array handling, and honor `default-members` on targetless `test_run` and clean-git `check_ruff` invocations (while keeping `targets: ["."]` full-workspace).
- Replace crate-wide `cargo clippy --all-targets` with target-scoped pre-flight clippy (`--lib --profile test`, `--bin <name>`, `--test <name>`, `--example <name>`, `--bench <name>`), single-pass NDJSON parsing, immediate cancellation abort, and 1-crate/step background clippy throttling.
- Eliminate false-positive unified Cargo workspace rebuilds on uniform `workspace = true` dependencies via inline-table key parsing and `[features] default` activation checks, and extract per-package failures from workspace `--lib` batch precompilation without redundant recompilation.
- Scope `snapshot_rust_crate_fingerprint` and post-uncovered reconciliation strictly to the target crate and its transitive Rust dependencies, WAL-cache uncovered & unified testless Cargo checks with fail-closed/watermark guards, reuse cached `cargo metadata`, isolate nested independent workspaces from outer `Cargo.toml`/`Cargo.lock` hashes, and isolate excluded crates onto per-crate `cargo_build:<crate_dir>` locks.

## 0.1.6

- Overhaul Rust execution and caching: batch `#[path]` crates and `src/lib.rs` into single `--lib` runs via pre-indexed `CrateModTreeCache`, raise the 256-module cap, chunk `>64KB` `--exact` argv lists, reuse precompiled test binaries for cached per-target `--list` and parallel direct execution (including pure codegen `build.rs` crates), and preserve actionable `error[E...]` diagnostics.
- Restore Rust cacheability across large workspaces: make `rust_dynamic_io` opt-in (`rust_strict_dynamic_io`), support `OUT_DIR` codegen includes, covered `build.rs` `rerun-if-changed` directives, parent/crate-scoped `include_str!`/`include_bytes!` resolution, `CACHEDIR.TAG` build-pool auto-exclusion, `-k` node cache serving, canonical Cargo feature-flag variant cache keys, and `cacheable`/`untrackable_reasons` diagnostics in `test_graph`.
- Add host-relative CPU and memory budgeting (`CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`, `RAYON_NUM_THREADS`, indexer workers, daemon RSS, and `install.sh` systemd `CPUQuota`/`MemoryHigh`/`MemoryMax`) with cgroup-aware host core detection, memory-only root eviction, and `TCTX_PAUSE_RUST_BACKGROUND` (covering background Clippy).
- Wire MCP `notifications/cancelled` (and client disconnect EOF) to daemon `test_cancel` and emit periodic `notifications/progress` heartbeats during long builds.

## 0.1.5

- Complete multi-round hardening across the Rust backend, polyglot AST dependency graph, Warm Pytest Zygote, CLI drop-in runners, and VS Code native extension, and decompose monolithic Rust/TypeScript source files (`ast_graph`, `runner`, `zygote`, `cli`, `daemon`, `cache`, `workspace`, `rootResolver`, `nativeTools`) into cohesive SRP submodules (extracting `zygote_worker.py` via `include_str!`).
- Focus polyglot support on **Python, Rust, Frontend (TS/JS/Vue/Svelte/CSS), C/C++, and C#** (plus Protobuf/GraphQL): add C# `namespace` / `using` / `global using` / `using static` / alias resolution, live incremental namespace updates, `.sln`/`.csproj`/`Directory.Build.props` isolation, and C/C++ `include/`/`inc/`/`src/` & nonstandard `.inc` header discovery with `CMakeLists.txt` scoping.
- Fix real-world FastAPI/Zygote regressions (multiline `os.environ.get`/`os.getenv` parsing, scoped `.env` handling, benign stdlib/wheel audit probes, immutable wheel stamp deduplication, and hot-path env probe throttling) and refresh the 8-session, 320-pair `aks-store-demo` benchmark suite.
- Upgrade the VS Code status bar with a `cctx`-style rich `MarkdownString` hover tooltip (KPI summary table, per-ecosystem AST/test breakdown, Background Worker & Warm Pytest Zygote telemetry, Native tool metrics, clickable quick-action links, and automatic non-blocking daemon status polling).

## 0.1.4

- Allow safe Rust unit tests (`src/**/*.rs` without deny markers) to run speculatively in the background worker even under `background_safe_only`, while keeping foreground `cargo test` builds uncapped and scoping `CARGO_BUILD_JOBS=4` / `RUST_TEST_THREADS=4` to background worker subprocesses.
- Isolate pure Rust, Frontend, and Go `dep_hash` calculations from Python virtual-environment/plugin fingerprints (`non_python_environment_hash`) and non-Maturin `pyproject.toml` edits, while tracking `Cargo.lock` changes and post-build lockfile updates without false `SOURCE_CHANGED_DURING_TEST` discards.
- Batch multi-crate Cargo workspace `--lib` test precompilation in a single `cargo test --no-run` pass, map `src/main.rs` directly to its `[[bin]]` executable instead of rebuilding `--bins` twice, attribute precompile duration into `saved_ms`, and fix two-token Cargo flags (`-p`, `--bin`, `--features`, `-j`, `-- --skip`) in the `tctx-cargo-test` drop-in parser.
- Migrate legacy `pytest_timeout_secs: 180` workspace policies to `300`, fall back to `HEAD` commit files when `targets` is omitted on clean >64-test repositories, add configurable daemon root retention (`TCTX_IDLE_TIMEOUT_SECS`, `TCTX_LARGE_ROOT_IDLE_TIMEOUT_SECS`, `TCTX_MAX_RESIDENT_ROOTS`), and split integration tests into parallel binaries.

## 0.1.3

- Add persisted `bincode` AST + edge snapshots (`.v4.ast.bin`), multi-core directory scanning, `O(1)` scoped config hashing, and persisted Python runtime metadata caching for up to 6–25× faster cold workspace loads.
- Support root `.gitignore` DFA filtering (including negation and directory-only rules) and restrict non-test Rust string `data_refs` to static fixtures/compile-time includes so mutable runtime state files never cause false invalidations.
- Split Rust `api_semantic_sha256` from inline `#[cfg(test)]` blocks so editing unit tests inside a module preserves downstream importer caches, and isolate monorepo sub-crate `Cargo.toml` invalidation and target expansion.
- Preserve verified test results in `test_run` when unrelated files are edited concurrently, execute precompiled Cargo test binaries concurrently in parallel, wire `cargo-nextest` support, and separate Cargo compilation timeouts from execution timeouts.
- Add structured daemon/MCP operational logging and bounded `metrics.jsonl` telemetry, automatic zombie `.worktrees/` and legacy/orphan cache GC, and `test_status(load=true)` `loaded_roots` consistency.
- Add a dedicated read-only fast IPC lane in `DaemonClient` to eliminate Head-of-Line blocking during long `test_run` calls, debounce workspace-folder probes, and recognize short-flag WSL MCP configurations.

## 0.1.2

- Release watches and graph entries for deleted or moved-out directory subtrees, recover watch capacity, and rewatch recreated paths.
- Preserve nested watches across directory renames and clean up missing watches during overflow recovery, safety reconciliation, and sync.
- Surface watch registration/removal failures and watched-directory counts in workspace status.
- Normalize native and MCP argument aliases, Markdown links, line suffixes, file URIs, and WSL paths for reliable workspace and test-target resolution.
- Improve Node.js discovery for daemon environments and enable MCP fallback and subagent tool configuration during installation.
- Refresh the 8-session, 320-pair Python benchmark using the release binary and assert the exact fixture-aware affected-test set.

## 0.1.1

- Resolved multi-byte UTF-8 escape char-boundary panics across Python, Rust, and Frontend semantic normalizers and tokenizers.
- Added poison auto-recovery and `catch_unwind` isolation across `DaemonHub`, `ManagedRoot`, and background workers, plus per-root load gates and lock-free linter/git execution.
- Accelerated AST graph build and reverse-dependency queries via parallel multi-core indexing, compact `u32` forward/reverse adjacency lists, parent-pointer BFS, and `O(1)` cross-language bridge indexing.
- Optimized Rust incremental builds and test execution (`--no-run` multi-target precompilation, `--lib` module harness filtering, and non-barrel `lib.rs` decoupling).
- Enhanced VS Code Copilot compatibility with workspace-root path normalization, WSL/multi-root automatic root inference, singleflight workspace registry caching, and inline response bounding.

## 0.1.0

- First Marketplace release of **Test Context by dotnetpower** (`dotnetpower.test-context-native`) for VS Code and GitHub Copilot.
- Added 7 native Language Model Tools (`#tctxNativeRun`, `#tctxNativeAffected`, `#tctxNativeGraph`, `#tctxNativeStatus`, `#tctxNativeSync`, `#tctxNativeInvalidate`, `#tctxNativeWorkspaces`).
- Dual-language Python (`pytest`) and Rust (`cargo test`) AST dependency graph, PyO3/Maturin cross-language native module tracking, and static environment variable / data file hashing.
- Speculative background Ruff pre-flight diagnostics (`ruff_diagnostics`) and automatic remediation via `ruff_fix: true`.
- Persistent framed-JSON Unix socket IPC (`TCTXJ1`) with the shared Rust `tctx daemon` and WSL native bridge for Windows Agents.
- Packaged walkthrough media, benchmark chart (`resources/benchmark.png`), and Marketplace metadata.
