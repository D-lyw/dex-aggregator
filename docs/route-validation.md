# Route Validation

This page describes the four validation layers used to check route correctness and executability. They answer different questions and are complementary.

| Layer | Command | Question answered |
|---|---|---|
| 1. Offline baseline tests | `cargo test --all-targets` | Does the fixture parse, do special-protocol pools map correctly, does the route-vector JSON shape match the contract ABI? |
| 2. Live route selection | `just verify-eth-routes` | Can the crate sync live AMM state and produce the expected routes for key scenarios? |
| 3. Route vector generation | `just generate-verification-routes` | What routes and timing does the engine produce at the current snapshot, and are they encodable as fork vectors? |
| 4. Mainnet fork execution | `just fork-verify-routes` | Can the generated `SwapRoute` calldata be executed by the deployed `DexRouter` against forked state at the recorded block? |

## 1. Offline baseline tests

Commands:

```bash
cargo test --all-targets
```

What it covers:

- Parsing `tests/fixtures/pool_index_1.json`.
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

RPC configuration is read from `MAINNET_RPC_URL` (environment or repo-root `.env`). Alternatively pass `--rpc-url` directly to the binary:

```bash
cargo run --release --bin verify_ethereum_routes -- \
  --pool-index-path tests/fixtures/pool_index_1.json \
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

Outputs `tests/fixtures/verification_routes.json`. To avoid overwriting the committed baseline and to collect timing data:

```bash
RUST_LOG=info cargo run --release --bin generate_verification_routes -- \
  --pool-index-path tests/fixtures/pool_index_1.json \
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
| `--startup-wait-secs <secs>` | Wait after aggregator initialization before routing/timing (default 10s). `DexAggregator::from_config` spawns the quoter realtime subscription in the background; PropAMM venues quote from the Titan pAMM stream, which needs time to connect, apply a snapshot and advance the processed head, otherwise those pools are rejected as `stale quote` |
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

The fork harness is the Rust integration test `tests/fork_route_execution.rs`.
It executes `router.swap(route)` through the real ABI against historical mainnet
state at the route file's `snapshotBlock` (or `titanTargetBlock`, see below) and
asserts the swap succeeds with positive output. Only the minimal ABI (`SwapStep`
/ `SwapRoute` / `swap()`), a deployed router address and an archive RPC are
needed; no router implementation lives in this repository.

Two execution back-ends:

- `direct` (default): a single `eth_call` against the archive node with a
  `stateDiff` override that funds the router with the input token. The balance
  storage key is discovered from `balanceOf` probing (mapping slot scan, then
  `eth_createAccessList` for namespaced/nested layouts) and the stored word is
  scaled for share-based tokens. No local node, no state writes; one or two
  RPC requests per route, whole suite in tens of seconds even on a flaky
  endpoint.
- `anvil` (`FORK_MODE=anvil`): forks mainnet through `anvil`, funds the router
  with `anvil_setStorageAt`, runs `eth_call` and then a real fork transaction
  (snapshot-reverted per route, reports receipt status and gas). Much slower
  because anvil lazy-loads every storage slot and contract one request at a
  time through the upstream RPC.

### PropAMM vectors and Titan `stateOverride`

PropAMM pools quote from Titan's pending-block prestate (stateOverride applied
on oracle contracts and venue lanes), not from committed block state. A plain
replay at `snapshotBlock` therefore sees an un-updated oracle and reverts (for
Metric pools: `PriceProviderFailed(FeedStalled())`). The PropAMM generator
(`src/bin/generate_propamm_verification_routes.rs`, `just propamm-routes`) does
what the Aave project's generator did and exports the override with the routes:

| Field | Meaning |
|---|---|
| `titanTargetBlock` | Pending block the quotes target (`processed_head + 1`) |
| `titanTargetTimestamp` | `1606824023 + 12 * slot` for that pending block |
| `titanStateDiff` | `[{account, slot, value}]` from Titan `titan_getPammVenues` |
| `titanStateDiffCount` | Number of entries |

The harness reads those fields automatically: it executes on the state block
`snapshotBlock` (= quoter `processed_head`, state after N) and uses the
`eth_call` `blockOverrides` argument to move the block context to the pending
block (`number = titanTargetBlock`, `time = titanTargetTimestamp`), mirroring
the Aave Foundry replay (`vm.roll(target) + vm.warp(targetTimestamp)`). It also
merges `titanStateDiff` entries into the same `eth_call` stateOverride used for
router funding. In `anvil` mode it applies the diffs via `anvil_setStorageAt`
and advances the fork to the target timestamp. The generator re-applies the same
snapshot to the local quoter state and clears Metric oracle readings / Tempest
lanes not backed by that snapshot, so local quotes and replay share one
consistent target block.

The generator requires a WebSocket RPC (`--rpc-url wss://...` or
`ETHEREUM_RPC_URL=wss://...`): it waits for quoter `processed_head` to converge to
the chain head (`newHeads` tracking) and then quotes the pending block
`processed_head + 1`. On HTTP-only endpoints `processed_head` never advances and
the generator aborts instead of producing vectors with a stale local state.

Requirements:

- An archive-capable RPC in `MAINNET_RPC_URL` (or `ETHEREUM_RPC_URL`) that
  supports the `eth_call` state-override argument for `direct` mode.
- `anvil` on `PATH` (or `ANVIL_BIN=/path/to/anvil`; `~/.foundry/bin/anvil` is
  discovered automatically) for `FORK_MODE=anvil`.

Command:

```bash
just fork-verify-routes
# equivalent to:
cargo test --test fork_route_execution -- --nocapture
```

When no RPC env var is set the test prints a skip message and passes, so
`cargo test --all-targets` stays offline.

Environment overrides:

| Variable | Meaning |
|---|---|
| `FORK_MODE` | `direct` (default) or `anvil` |
| `DEX_ROUTER_ADDRESS` | Deployed `DexRouter` address; default is the latest mainnet deployment `0x7c11dcf8f72e81d6a0ee44c33800641820c125f0` |
| `ROUTES_JSON_PATH` | Route vector file (default `tests/fixtures/verification_routes.json`) |
| `FORK_LATEST=true` | Execute against latest state instead of `snapshotBlock` (smoke fallback only) |
| `ROUTE_START` / `ROUTE_LIMIT` | Execute only a slice of vectors (useful on slow RPCs) |
| `ROUTE_TOLERANCE_BPS` | Optional assertion on `abs(executed - expected) / expected` in bps (default: log only) |
| `FORK_WORKERS` | Concurrent token probes / routes in `direct` mode (default 4) |
| `ANVIL_BIN` | Explicit `anvil` executable path |

Note: the committed `tests/fixtures/verification_routes.json` was generated at an
older block (`25557863`) where the router address was
`0x926839622688B6d21DE3cEe05F0bBBD200B894bB`. Regenerate vectors for the current
block (so the latest router exists there) or pass `DEX_ROUTER_ADDRESS` for the
historical baseline. If no code exists at the router address on the fork block,
the test fails with an explanatory message.

What it proves:

- Rust-generated `SwapRoute` vectors match the deployed `DexRouter` ABI.
- Each route executes against real mainnet pool state at `snapshotBlock`
  (or `titanTargetBlock` with the exported Titan `stateDiff` for PropAMM
  vectors), using `eth_call` with a funded-router state override in `direct`
  mode and `eth_call` plus a real fork transaction in `anvil` mode.
- Executed routes produce positive output; in `anvil` mode the recipient
  balance delta is also checked.

What it does not include:

- Compiling or deploying a local `DexRouter` implementation.
- Protocol-specific liquidation contracts or profitability checks.
- Guarantee that a route is optimal; see approximations in [`design-decisions.md`](design-decisions.md).
