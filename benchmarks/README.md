# Route timing benchmarks

This directory manages end-to-end routing latency measurements for the bundled
`generate_verification_routes` scenario suite on Ethereum mainnet state:
52 liquidation cases (`kind=liquidation`) and, via `--swap-bench` (always passed
by `run_timing.sh`), the same 52 scenarios through the generic swap entry
(`calculate_swap`, `kind=swap`).

The benchmark is intentionally separate from Cargo's `benches/` microbenchmark
harness: route timing needs live AMM state synchronized through an RPC provider,
which takes minutes and produces block-dependent state. The benchmark therefore
consists of a runner script, result metadata, recorded baselines, and reporting
scripts.

## Layout

```text
benchmarks/
├── README.md
├── scripts/
│   ├── run_timing.sh        # build release, run the 52-case suite, save report + meta
│   ├── summarize_timing.py  # categories, phases, counters, slowest cases
│   └── compare_timing.py    # compare two timing_report.json files
├── baselines/
│   ├── timing_report_20270101_warm.json  # current baseline: 52 liquidation + 52 swap (block 26755085)
│   ├── meta_20270101_warm.json           # metadata for the current baseline
│   └── timing_report_v3_warm.json        # historical liquidation-only baseline (block 26750213)
├── comparison/              # local SwapCalculator vs external aggregator comparison
│   ├── README.md
│   ├── scripts/compare_external.py
│   └── results/             # local comparison reports (ignored; .gitkeep only)
└── results/                 # local run outputs (not committed; .gitkeep only)
```

## Running

```bash
# Warm topology cache (steady-state process; primary comparison mode)
MAINNET_RPC_URL=... benchmarks/scripts/run_timing.sh warm
# or, with repo-root .env providing MAINNET_RPC_URL:
just bench-routes warm

# Cold topology cache (startup / first-request cost)
just bench-routes cold
```

Optional environment variables:

| Variable | Meaning |
|---|---|
| `BENCH_NAME` | Output directory name under `benchmarks/results/` (default: UTC timestamp + mode) |
| `BENCH_SKIP_BUILD=1` | Reuse existing `target/release/generate_verification_routes` |
| `RUST_LOG` | Console log filter (default: `info`); timing capture is unaffected by log filtering |

Each run creates `benchmarks/results/<name>/` containing:

- `timing_report.json` — per-case `duration_ms` and timing snapshot; each case carries `kind` (`liquidation` or `swap`; older reports omit it and are read as `liquidation`)
- `verification_routes.json` — generated route vectors for that snapshot
- `swap_quotes.json` — local generic-swap exact-in quotes for external comparison
- `meta.json` — git commit, dirty flag, snapshot block, warm/cold mode, rustc version, timestamp
- `run.log` — console log (RPC URL is redacted if it appears in output)

The RPC URL is never written to metadata or committed. Note that AMM state sync
takes several minutes; the reported `duration_ms` values measure the route
calculation stage only (after startup sync, the startup warm-up wait
`--startup-wait-secs` (default 10s, allowing the quoter realtime subscription /
Titan pAMM stream to apply a snapshot) and optional topology warmup).

## Reporting

```bash
python3 benchmarks/scripts/summarize_timing.py benchmarks/results/<name>/timing_report.json
python3 benchmarks/scripts/compare_timing.py \
  benchmarks/baselines/timing_report_v3_warm.json \
  benchmarks/results/<name>/timing_report.json
```

`summarize_timing.py` reports separate sections for `liquidation` and `swap`
cases. `compare_timing.py` prints total and phase deltas, per-kind totals,
counter deltas, and the largest per-case regressions/improvements (matched by
`(kind, name)`). If `snapshotBlock` differs between
reports, the script notes that cross-block deltas are indicative only (pool
state and price conditions changed).

## Metrics

- `duration_ms`: wall-clock route calculation time measured by the runner for
  one case.
- `timing.total_nanos`: internal timing snapshot total for the request.
- `snapshot_nanos`: local AMM state snapshot construction.
- `initial_full_nanos`, `binary_nanos`, `ternary_nanos`: liquidation
  orchestration phases.
- `discover_nanos`, `evaluate_nanos`, `split_nanos`: inclusive cumulative
  phase time (may overlap with binary/ternary and each other; do not sum these
  to compare against `total_nanos`).
- Counters: `simulate_calls`, `evaluate_candidates`, `split_*`, `binary_*`,
  `ternary_*`, `topology_cache_hits/misses`.

Timing data reaches the runner through the library's structured
`dex_aggregator::timing` tracing event: `generate_verification_routes` attaches
a tracing layer that captures the event's JSON `timing` field per case. There
is no separate `*_with_timing` public API; in production the target can be
filtered with `RUST_LOG=dex_aggregator::timing=off`.

## Baselines

`baselines/timing_report_20270101_warm.json` (meta in
`baselines/meta_20270101_warm.json`) contains both suites at snapshot block
26755085, warm topology cache, release build:

| Kind | Cases | Success | Sum | Avg | p50 / p95 / max | Split time |
|---|---:|---:|---:|---:|---:|---:|
| `liquidation` | 52 | 50 | 562 ms | 10.8 ms | 4 / 34 / 124 ms | 103.1 ms |
| `swap` | 52 | 52 | 82 ms | 1.6 ms | 1 / 4 / 13 ms | 49.7 ms |
| combined | 104 | 102 | 644 ms | 6.2 ms | 2 / 24 / 124 ms | 152.8 ms |

Notable swap findings: all 52 generic swaps succeed; 38 are above the 200k USD
split threshold and split cost (49.7 ms) is ~60% of swap time; the slowest swap
is `Extreme Mega wstETH -> WETH (100k)` at 13 ms (11.2 ms split). Generic swap
has no binary/ternary phases. The report was recorded from the working tree on
top of commit `b13be34` (the `--swap-bench`/timing changes), so its `meta.json`
has `dirty=true`.

`baselines/timing_report_v3_warm.json` is the earlier liquidation-only baseline
(snapshot block 26750213, 52 cases, 50 success / 2 failure, total 389 ms,
snapshot 14.6 ms, 181 topology hits / 0 misses). It predates the generic swap
bench, so comparing a new report against it lists the 52 swap cases as
"only in new"; cross-block deltas are also state-dependent. See
[`docs/design-decisions.md`](../docs/design-decisions.md) for the full
before/after analysis. After an intentional performance change, add a new
baseline file with a descriptive name (include mode and block) rather than
overwriting the old one.
