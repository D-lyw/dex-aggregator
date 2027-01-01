# Route Validation

This page describes the four validation layers used to check route correctness and executability. They answer different questions and are complementary.

| Layer | Command | Question answered |
|---|---|---|
| 1. Offline baseline tests | `cargo test --all-targets` | Does the fixture parse, do special-protocol pools map correctly, does the route-vector JSON shape match the contract ABI? |
| 2. Live route selection | `just verify-eth-routes` | Can the crate sync live AMM state and produce the expected routes for key scenarios? |
| 3. Route vector generation | `just generate-verification-routes` | What routes and timing does the engine produce at the current snapshot, and are they encodable as fork vectors? |
| 4. Mainnet fork execution | `just forge-verify-routes` | Can the generated `SwapRoute` calldata be executed by the deployed `DexRouter` against forked state at the recorded block? |

## 1. Offline baseline tests

Commands:

```bash
cargo test --all-targets
```

What it covers:

- Parsing `test-data/pool_index_1.json`.
- Presence and protocol mapping of special pools (SKY, Curve, RocketPool, PropAMM venues).
- Path finder unit tests (token index ordering, SKY wrapper, RocketPool).
- Route-vector baseline shape expected by the on-chain `DexRouter` ABI.
- `TopologyCache` LRU / key-separation unit tests.
- Split optimizer marginal-utility unit test.

What it does not prove: live AMM state or on-chain execution.

## 2. Live route selection check

Command:

```bash
just verify-eth-routes
```

RPC configuration is read from `contracts/.env` (`MAINNET_RPC_URL`). Alternatively pass `--rpc-url` directly to the binary:

```bash
cargo run --release --bin verify_ethereum_routes -- \
  --pool-index-path test-data/pool_index_1.json \
  --rpc-url "$MAINNET_RPC_URL"
```

What it proves:

- The crate can load the configured pool index and synchronize live AMM state.
- Key scenarios select expected routes (for example SKY converters, Curve ETHx/WETH, RocketPool, and route-existence checks).
- The neutral request fields map as intended:

```text
input_asset          = asset sold by the route
output_asset         = asset required by the execution
input_amount         = available input asset amount
target_output_amount = required output asset amount
incentive_factor     = incentive multiplier, e.g. 1.05
```

## 3. Route vector generation and timing

Command:

```bash
just generate-verification-routes
```

Outputs `test-data/verification_routes.json`. To avoid overwriting the committed baseline and to collect timing data:

```bash
RUST_LOG=info cargo run --release --bin generate_verification_routes -- \
  --pool-index-path test-data/pool_index_1.json \
  --output /tmp/verification_routes_timing.json \
  --timing-report /tmp/timing_report.json \
  --rpc-url "$MAINNET_RPC_URL" 2>&1 | tee /tmp/route_timing.log
```

Useful options:

| Option | Meaning |
|---|---|
| `--output <path>` | Route vector output path |
| `--timing-report <path>` | Timing report path; default is `timing_report.json` next to `--output` |
| `--warmup-cache` | Before the timed loop, run `discover_paths` (2-hop and 3-hop) for every scenario pair; models a steady-state process with a hot topology cache |
| `--swap-smoke` | Run generic `SwapCalculator` smoke checks: route generation, `minAmountOut` / `deadline` fields, insufficient-output error, same-asset swap, batch entry, and Step-1 equivalence with the liquidation entry |
| `--swap-bench` | Also run all scenarios through `calculate_swap` and append their timings to the timing report with `kind=swap` (used by `benchmarks/scripts/run_timing.sh`) |
| `--swap-quotes <path>` | Write local exact-in swap quotes (amounts, gas, route steps) for external aggregator comparison; requires `--swap-bench` |

Vector fields:

- `snapshotBlock`
- `name`, `tokenIn`, `tokenOut`, `amountIn`
- `expectedAmountOut`, `expectedGas`
- `route.steps[]` (`protocolId`, `pool`, `tokenIn`, `tokenOut`, `amountIn`, `extraData`)

Timing output:

- One structured `route_timing` event per `calculate_routes` / `calculate_swap` call on tracing target `dex_aggregator::timing`; the event carries `kind`, `ok`, `batch`, and a JSON `timing` snapshot. The verification script captures these events with a tracing layer (no `*_with_timing` API is required).
- Per-case `case_timing` lines and a final timing summary in the script log.
- `timing_report.json`: one entry per case with `kind` (`liquidation` / `swap`), `duration_ms`, `input_usd`, `is_large`, `downgraded`, `split_count`, `success`, and a `timing` snapshot containing phase nanoseconds and counters (`simulate_calls`, `evaluate_calls`, `evaluate_candidates`, `split_calls`, `split_rounds`, `binary_rounds`, `ternary_rounds`, `topology_cache_hits`, `topology_cache_misses`, ...).

Typical per-phase fields in `timing`:

| Field | Meaning |
|---|---|
| `total_nanos` | Whole `calculate_routes` call |
| `snapshot_nanos` | Local AMM state snapshot build |
| `initial_full_nanos` | Initial `Full` liquidation route computation |
| `binary_nanos` / `ternary_nanos` | Downgrade search phases |
| `discover_nanos` / `evaluate_nanos` / `split_nanos` | Inclusive cumulative phase time (may overlap with binary/ternary) |
| `topology_cache_hits` / `topology_cache_misses` | Instance topology cache hits / misses |

The scenario runner uses snapshot-time token prices for USD valuation; if prices are stale, cases can fail merely because the target output is unreachable. Update the price table in `src/bin/generate_verification_routes.rs` when reusing it for a new block.

For repeatable benchmark runs with metadata, saved baselines, and report comparison, use the scripts under `benchmarks/` (`just bench-routes warm` or `cold`, `summarize_timing.py`, `compare_timing.py`). The benchmark runner passes `--swap-bench` and `--swap-quotes`, so reports contain 52 liquidation cases plus 52 generic swap cases (`kind=liquidation|swap`) and a `swap_quotes.json` for external aggregator comparison. See [`benchmarks/README.md`](../benchmarks/README.md) and [`benchmarks/comparison/README.md`](../benchmarks/comparison/README.md).

## 4. Mainnet fork `DexRouter` execution

Command:

```bash
just forge-verify-routes
```

Optional overrides:

```bash
DEX_ROUTER_ADDRESS=0x... ROUTES_JSON_PATH=... just forge-verify-routes
```

Local configuration file: `contracts/.env` (see `contracts/.env.example`):

```text
MAINNET_RPC_URL=https://...
DEX_ROUTER_ADDRESS=0x...
ROUTES_JSON_PATH=../test-data/verification_routes.json
FORK_LATEST=false
```

Use `FORK_LATEST=false` with a historical-state capable RPC for strict replay at `snapshotBlock`. `FORK_LATEST=true` is a smoke-test fallback only: it proves calldata can execute against current live state, not exact block replay.

For slower RPCs, run vectors in batches:

```text
ROUTE_START=0
ROUTE_LIMIT=5
```

Omit `ROUTE_LIMIT` to run all vectors.

Default router in the test harness:

```text
0x926839622688B6d21DE3cEe05F0bBBD200B894bB
```

What it proves:

- Rust-generated `SwapRoute` vectors match the deployed `DexRouter` ABI.
- Each route executes against real forked pool state at `snapshotBlock`.
- Executed routes produce positive output.

What it does not include:

- Compiling or deploying a local `DexRouter` implementation.
- Protocol-specific liquidation contracts or profitability checks.
- Guarantee that a route is optimal; see approximations in [`design-decisions.md`](design-decisions.md).
