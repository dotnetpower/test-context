# Pytest Efficacy Benchmark: TCTX Off versus On (`aks-store-demo`)

## Result and Scope

Across **8 independent daemon sessions** (320 paired observations) targeting the Python FastAPI service (`src/ai-service`) of [`aks-store-demo`](https://github.com/dotnetpower/aks-store-demo):

Measured with the current `v0.1.5` hardened release build. Exact source-tree and binary hashes are
recorded in [results.json](../benchmarks/results/aks-store-demo/results.json).

- **Warm suite re-execution (`warm_suite`)**: **1,125.77 ms without TCTX** vs **1.18 ms with TCTX** (**957.44× speedup**, 95% CI **613.12–1,362.80×**; median **1,019.51 ms → 0.81 ms**).
- **Post-edit speculative background run (`bg_speculative`)**: When a router (`src/ai-service/routers/description_generator.py`) is edited and the background worker verifies affected tests and Ruff rules while the developer or AI coding agent is reasoning, the subsequent `test_run` call takes **1.19 ms** (median **0.86 ms**) vs **1,168.57 ms** for direct `pytest` (**980.98× speedup**, 95% CI **812.85–1,171.15×**).
- **Reverted edit Merkle cache hit (`merkle_revert`)**: Reverting a source edit back to a previously verified state hits the content-addressed SHA-256 Merkle `dep_hash` history in **4.27 ms** (median **1.04 ms**) vs **1,141.21 ms** (**267.21× speedup**, 95% CI **141.37–627.02×**).
- **Immediate 0ms-delay leaf edit (`leaf_delta`)**: Calling `test_run` immediately (0 ms delay) after editing an isolated leaf helper skips 3 cached test files and runs only the 1 affected test file via the **Warm Pytest Fork Zygote (`os.fork()` with content-addressed per-UID script bootstrap, safe preloads, explicit plugin manifest, reusable `select.poll()` bounded output pipes, process-group cancellation, full runtime `sys.addaudithook` dynamic dependency capture, and source-stability verification)** in **135.45 ms** (median **108.38 ms**) vs **1,156.31 ms** (**8.54× speedup**, 95% CI **6.88–9.89×**).
- **Impact analysis + Ruff pre-check (`affected_graph`)**: Querying affected tests and cached Ruff diagnostics via the in-memory Rust AST reverse dependency graph takes **0.86 ms** (median **0.65 ms**) vs **1,096.90 ms** for `pytest --collect-only` (**1,274.04× speedup**, 95% CI **1,054.57–1,506.24×**).
- **Fixed mixed suite (`all`, 320 pairs)**: **1,137.75 ms off → 28.59 ms on** (**39.80× mean speedup**, 95% CI **32.22–45.46×**, and **1,132.71× median speedup** from **1,013.69 ms to 0.89 ms**).

![Test execution and query latency and paired-session speedup](../benchmarks/results/aks-store-demo/latency-speedup.png)

| Task | Pairs | TCTX off mean | TCTX on mean | Off median | On median | Speedup [95% CI] |
|---|---:|---:|---:|---:|---:|---:|
| Warm suite (`warm_suite`) | 64 | 1125.77 ms | 1.18 ms | 1019.51 ms | 0.81 ms | 957.44× [613.12, 1362.80] |
| Post-edit bg pre-run (`bg_speculative`) | 64 | 1168.57 ms | 1.19 ms | 1008.76 ms | 0.86 ms | 980.98× [812.85, 1171.15] |
| Reverted edit (`merkle_revert`) | 64 | 1141.21 ms | 4.27 ms | 1023.49 ms | 1.04 ms | 267.21× [141.37, 627.02] |
| Immediate leaf delta (`leaf_delta`) | 64 | 1156.31 ms | 135.45 ms | 1020.21 ms | 108.38 ms | 8.54× [6.88, 9.89] |
| Impact query (`affected_graph`) | 64 | 1096.90 ms | 0.86 ms | 986.97 ms | 0.65 ms | 1274.04× [1054.57, 1506.24] |
| Fixed mixed suite (`all`) | 320 | 1137.75 ms | 28.59 ms | 1013.69 ms | 0.89 ms | 39.80× [32.22, 45.46] |

## Cold Start Behavior

![Cold initial suite run](../benchmarks/results/aks-store-demo/cold-start.png)

On a cold cache (first run in a brand-new daemon session with no cached `dep_hash` entries), TCTX performs Python/pytest/plugin environment fingerprinting, builds the AST graph, preloads the Warm Pytest Zygote parent, captures initial runtime data dependencies, and executes all 4 test files. In this run, the full safety setup averaged **1,144.48 ms** (median **1,112.99 ms**) vs **1,034.04 ms** (median **1,025.77 ms**) for direct `pytest` (+110 ms one-time startup overhead, amortized on the very next call). Cold-start results remain environment-sensitive; the sustained claim is the content-addressed reuse demonstrated by the paired warm and edit scenarios.

## Cache-Disabled Execution Review

A separate local before/after probe compared build `d53b4a6` with the optimized runner.
Background execution was disabled and every request used `no_cache=true`; assertions checked
the number of executed files and passing tests. A two-file fixture imported Pydantic and HTTPX
without making network requests. Each of three private daemon sessions performed six
broad/repeated-broad/narrow cycles. The first cycle was excluded, leaving 15 observations per row.

| Executed selection | Previous median | Optimized median | Reduction |
|---|---:|---:|---:|
| Broad selection after a narrow selection | 266.59 ms | 56.64 ms | 78.8% |
| Repeated broad selection | 64.41 ms | 54.74 ms | 15.0% |
| Narrow selection after a broad selection | 229.60 ms | 55.07 ms | 76.0% |

The previous build created 36 parent processes across 54 requests. The optimized runner used
three parents, one per session. A parent is reused only when its interpreter, root, Python path,
plugin manifest and lifetime remain compatible and it already contains every requested preload.
New preloads or changed configuration still require a new parent. Test modules and fixtures run
in fresh forked children, not in the reusable parent.

A separate 1,200-case parametrized fixture exposed a result-pipe stall: the old reader stopped
after the first chunk and waited for the child, while the child was blocked writing the rest.
With a deliberately short three-second pytest limit and the ten-second response grace, two cold
runs took a median **13.89 s** and fell back to subprocess execution. The optimized reader
drained the complete bounded result and finished in **0.63 s**, with all 1,200 cases passing and
no fallback. These timings describe this reproduction, not a universal suite speedup.

Zygote runs now use structured reports whether or not dynamic dependency capture is needed,
avoiding the internal JUnit write/read/parse path. User-requested JUnit output and subprocess
fallback remain available. Payload limits, cancellation, timeouts, skip counts, fixture errors,
source-stability checks and the 200-run/idle parent recycling rules remain enforced. The
environment fingerprint was advanced to invalidate results produced by the old reporter.

## Reproduce

```bash
cargo build --locked --release
uv venv --python 3.12 .venv-benchmark
uv pip install --python .venv-benchmark/bin/python -r benchmarks/requirements.txt
.venv-benchmark/bin/python benchmarks/benchmark.py \
  --root ../aks-store-demo \
  --tctx target/release/tctx \
  --pytest .venv-benchmark/bin/pytest \
  --output /tmp/tctx-benchmark-run \
  --sessions 8 --rounds 8 --seed 20261023
```
