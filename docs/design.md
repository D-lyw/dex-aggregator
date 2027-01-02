# Design Overview

This document describes the internal architecture of `dex-aggregator`: its boundaries, state model, module layout, caching layers, and request lifecycle. Algorithm details live in [`route-pipeline.md`](route-pipeline.md).

## 1. Goals and responsibility boundary

`dex-aggregator` is the routing layer of a liquidation or swap system:

```text
Caller (liquidation / swap)      dex-aggregator                    Caller (executor)
──────────────────────────      ─────────────────────────────     ────────────────────────────
watch positions / quote pair    discover paths                    execute swap / repay debt
build request + pricing     →   evaluate + optimize             → return SwapRoute(s)
supply PoolIndex + RPC          build DexRouter-compatible route  validate on-chain execution
```

It exposes two entries over one shared routing core (`discover → evaluate → split → tolerance`):

| Entry | Trait | Request → Result | Liquidation-specific phases |
|---|---|---|---|
| Liquidation | `RouteCalculator` | `RouteCalculationRequest` → `RouteOptimizationResult` (`input_to_output` + `profit_to_native`, optional downgrade info) | binary downgrade search, ternary profit search, `profit_to_native` leg |
| Generic exact-in swap | `SwapCalculator` | `SwapCalculationRequest` → `SwapResult` (single `SwapRoute`, `amount_out`, `estimated_gas`) | none |

The crate deliberately owns only DEX routing:

| Owned by the caller / upstream | Owned by `dex-aggregator` |
|---|---|
| Pool discovery and `PoolIndex` generation | Loading and indexing `PoolIndex` |
| Liquidation / swap semantics (health factor, bonus, seized assets, repaid shares, swap sizing and slippage policy) | Mapping a neutral `RouteRequest` / `SwapRequest` to swap paths, amounts and steps |
| Price feeds and gas oracle values (passed per request) | Converting USD/gas inputs into gas-adjusted path scores |
| Pool state synchronization infrastructure (`quoter` crate) | AMM instance construction, `StateSpaceManager` lifecycle, periodic sync configuration |
| Executor contract, calldata submission, MEV strategy | `SwapRoute` / `SwapStep` encoding, protocol ids, `extraData` |
| Ensuring `PoolIndex` freshness and correctness | Ensuring topology discovery uses only active pools in the pruned index |

## 2. System context

```mermaid
flowchart TB
    subgraph Caller["Caller / application"]
        MON["Position monitor / swap caller<br/>builds RouteRequest or SwapRequest"]
        PRICE["Pricing context<br/>gas price + token USD"]
        EXEC["Executor / DexRouter"]
    end

    subgraph Crate["dex-aggregator"]
        CFG["DexAggregatorConfig"]
        PI["PoolIndex<br/>static graph + metadata"]
        AMM["StateSpaceManager<br/>live AMM state via quoter"]
        ROUTE["Route calculation<br/>discover -> evaluate -> split -> search"]
        SWAP["Swap calculation<br/>discover -> evaluate -> split"]
        OUT["AggregatedSwapRoutes<br/>SwapRoute x2"]
        SOUT["SwapResult<br/>SwapRoute x1"]
    end

    NF[".env or RPC"]
    NDJSON["PoolIndex NDJSON<br/>upstream-generated"]

    NDJSON --> PI
    CFG --> PI
    CFG --> AMM
    RPC["RPC provider"] --> AMM
    NF -. "used by validation scripts" .-> AMM
    MON --> ROUTE
    MON --> SWAP
    PRICE --> ROUTE
    PRICE --> SWAP
    PI --> ROUTE
    PI --> SWAP
    AMM --> ROUTE
    AMM --> SWAP
    ROUTE --> OUT
    SWAP --> SOUT
    OUT --> EXEC
    SOUT --> EXEC
```

## 3. Module map

| Module | Responsibility |
|---|---|
| `config.rs` | `DexAggregatorConfig`, `AmmSyncIntervals`; split threshold and sync intervals |
| `pool_index.rs` | NDJSON parsing, `PoolInfo` / `TokenInfo`, pair/token indexes, address normalization, index pruning, deterministic pool ordering |
| `types.rs` | `Protocol`, `TokenPair`, `AddressNormalizer`, `RouteError`, gas models, `CurvePoolType` / `BalancerPoolType` and protocol-specific config structs |
| `path_finder.rs` | `DirectPoolFinder`: 1-hop, bridge (2-hop), 3-hop and ERC4626-expanded leg enumeration; swap hop construction |
| `topology_cache.rs` | Instance-scoped bounded LRU cache for `discover_paths` results |
| `aggregator.rs` | `DexAggregator` runtime: startup, state snapshots, path discovery, path evaluation, split orchestration, liquidation two-step routing, binary/ternary downgrade search, public liquidation API |
| `swap.rs` | Generic exact-in swap entry point (`SwapCalculator` implementation): snapshot for the swap pair, single `Full` route calculation, optional split, `min_output_amount` validation; reuses the same core as liquidation Step 1 |
| `split_optimizer.rs` | `SplitOptimizer`: shared-marginal greedy allocation with shared-pool accounting |
| `swap_route_builder.rs` | Converts `SplitResult` into Solidity-compatible `SwapRoute` / `SwapStep` with protocol-specific `extraData` (`build` for liquidation, `build_with_min_out` for generic swap) |
| `interface.rs` | Public request/response types (`RouteRequest`, `SwapRequest`, `SwapResult`, `SwapRoute`, ...) and both entry traits: `RouteCalculator` and `SwapCalculator` |
| `pricing.rs` | Request-time pricing context and batch pricing snapshot |
| `notifier.rs` | Optional operational notifier trait (`NoopDexAggregatorNotifier` by default) |
| `timing.rs` | Read-only timing counters and snapshots for profiling |
| `amm_builder.rs` | Builds `quoter` AMM instances from `PoolInfo` entries for each supported protocol |
| `bin/verify_ethereum_routes.rs` | Live route-selection checks against an RPC |
| `bin/generate_verification_routes.rs` | Scenario runner that emits fork-executable route vectors and timing reports (liquidation scenarios, plus optional `--swap-bench` / `--swap-quotes`) |
| `bin/generate_propamm_verification_routes.rs` | PropAMM-only vector generator: waits for `processed_head == chain_head`, snapshots the Titan pending block (`titanTargetBlock` / `titanTargetTimestamp` / `titanStateDiff`), and emits executable PropAMM routes |
| `tests/fork_route_execution.rs` | Rust replay harness: executes `SwapRoute` vectors through `DexRouter.swap` ABI (`direct` eth_call + stateDiff, or `anvil` fork), injecting Titan state overrides and block context |

## 4. State model

There are two fundamentally different kinds of state, and they must not be mixed:

| Layer | Source | Mutability | Used by |
|---|---|---|---|
| **Static topology** (`PoolIndex`) | NDJSON file | Immutable after `from_config` prunes it to active pools | `discover_paths`, ERC4626 expansion, bridge token lookup, pair sorting |
| **Dynamic AMM state** (`StateSpace`) | RPC / `quoter` syncing | Changed continuously by `StateSpaceManager` | `simulate_swap` during path evaluation, split optimization, and simulation |
| **Request-scoped state** | `RouteRequest` / `SwapRequest`, pricing, per-request path cache | Lives for one calculation | One `calculate_routes` or `calculate_swap` call |
| **Instance-scoped caches** | Discovered path lists, token decimals | Shared across requests on one `DexAggregator` | Topology reuse |

### Startup sequence (`from_config`)

```mermaid
sequenceDiagram
    participant C as Caller
    participant A as DexAggregator
    participant P as PoolIndex
    participant S as StateSpaceManager

    C->>A: from_config(provider, config)
    A->>P: load_from_ndjson(path, normalizer)
    P-->>A: full PoolIndex
    A->>S: build AMMs + sync state
    S-->>A: initialized StateSpaceManager
    A->>P: filtered_by_addresses(active pools)
    P-->>A: pruned PoolIndex
    A->>A: new(pruned index, state manager, config)
    A->>S: spawn state subscription task
    A-->>C: Some(DexAggregator)
```

The pruned `PoolIndex` is the topology used at runtime. Pools that failed to initialize / sync are removed before the aggregator starts, so path discovery cannot select pools without AMM state.

### Per-request state snapshot

`calculate_routes` and `batch_calculate_routes` build a **consistent local snapshot** of the AMM state before running route logic:

1. Take a read lock on `StateSpaceManager::state`.
2. For each requested pair `(input, output)` and `(output, wrapped_native)`, discover paths with 3-hop enabled and collect every pool address that appears in those paths.
3. Clone only those AMM states into a local `StateSpace` and copy `canonical_head` / `chain_id`.
4. If any referenced pool is missing from the current state, fall back to cloning the entire state.

`calculate_swap` and `batch_calculate_swaps` use the same snapshot helper with only the pairs they actually need:

- `calculate_swap`: a single pair `(input_asset, output_asset)`; same-asset requests skip the snapshot entirely.
- `batch_calculate_swaps`: the union of all non-same-asset `(input_asset, output_asset)` pairs across the batch, shared by every item.

This gives one request one coherent AMM state while avoiding a full clone of every pool. Snapshots are **never reused across requests**; only topology is cached.

## 5. Request lifecycle

```mermaid
flowchart TD
    REQ["calculate_routes(request)"] --> SNAP["Read lock + build consistency snapshot<br/>for input/output and output/wrapped native"]
    SNAP --> INIT["Initial Full computation<br/>compute_liquidation_route_internal(Full)"]
    INIT -->|Ok| PROFIT{"Profit margin satisfies<br/>liquidation incentive threshold?"}
    INIT -->|Err InsufficientOutput| BIN["Scenario 1:<br/>8-round binary downgrade search<br/>FeasibilityOnly probes"]
    BIN -->|feasible scale found| FINALFULL["Final Full computation at scale<br/>is_downgraded = true"]
    BIN -->|no feasible scale| FAIL["Return original error"]
    PROFIT -->|yes| BUILD
    PROFIT -->|no| TER["Scenario 2:<br/>ternary profit search<br/>FastFeasibility estimates"]
    FINALFULL --> TER
    TER --> BUILD["Build SwapRoute pair<br/>input_to_output + profit_to_native"]
    BUILD --> RES["RouteOptimizationResult<br/>+ OutputDowngradeInfo"]
```

Detailed steps of each stage are in [`route-pipeline.md`](route-pipeline.md).

### Generic swap lifecycle

```mermaid
flowchart TD
    REQ["calculate_swap(SwapCalculationRequest)"] --> SAME{"input_asset ==<br/>output_asset?"}
    SAME -->|yes| MIN{"input_amount >=<br/>min_output_amount?"}
    MIN -->|no| ERR["RouteError::InsufficientOutput"]
    MIN -->|yes| EMPTY["Empty-step SwapRoute<br/>amount_out = input_amount, gas 0"]
    SAME -->|no| SNAP["Read lock + build snapshot<br/>for (input_asset, output_asset)"]
    SNAP --> FULL["compute_route_for_swap<br/>single Full calculation<br/>discover -> evaluate -> split -> tolerance"]
    FULL -->|no usable path| ERRN["anyhow error<br/>No valid path found"]
    FULL --> CHECK{"amount_out >=<br/>min_output_amount?"}
    CHECK -->|no| ERR
    CHECK -->|yes| BUILD["build_with_min_out<br/>recipient / deadline / min_output_amount"]
    BUILD --> RES["SwapResult<br/>route + amount_out + estimated_gas"]
```

Key differences from the liquidation lifecycle:

- **Single pass**: only the `Full` compute mode runs; there is no binary downgrade search, ternary profit search, or `profit_to_native` step.
- **Input is never rescaled**: if the simulated output is below `min_output_amount`, the call returns `RouteError::InsufficientOutput` with `max_output`, `expected`, `token_in`, `token_out`, and `amount_in`.
- **Split control**: `use_split: Some(bool)` forces the decision; `None` compares the input USD value against `split_routing_threshold_usd`.
- **Same-asset short-circuit**: returns an empty `SwapRoute` with `amount_out = input_amount` and `estimated_gas = 0`, skipping both the snapshot and route calculation (the `min_output_amount` check still applies).
- **Batch**: `batch_calculate_swaps` shares one state snapshot (union of all non-same-asset pairs) and one `RoutePricingSnapshot`, evaluates items in parallel on Rayon, and returns one `Result<SwapResult>` per swap in request order.

## 6. Caching layers

| Cache | Scope | Key | Value | Capacity / invalidation |
|---|---|---|---|---|
| `TopologyCache` | One `DexAggregator` instance | `(normalized token_in, normalized token_out, include_3hop)` | `Arc<[SwapPath]>` | 256 entries, LRU; valid for instance lifetime because `PoolIndex` is immutable after startup |
| `PerRequestRouteCache` | One `calculate_routes` / batch item (generic swap is single-pass and does not use it) | `(token_in, token_out, with_three_hop)` | `Arc<[SwapPath]>` | Per request; used across binary / ternary rounds |
| Ternary `eval_cache` | One ternary search | target output amount | estimated profit | Per search |
| Token decimals | One instance | token address | `u8` | Computed once from initialized AMMs |
| State snapshot | One request / batch | — | cloned `StateSpace` | Fresh each request; never cached |

Why topology can be cached: `discover_paths` reads only `PoolIndex` (normalizer, pair/token indexes), the instance-level `bridge_tokens`, and the ERC4626 maps derived from `PoolIndex`. It never reads AMM state, prices, or amounts. `PoolIndex` has no runtime reload path today; if one is added, the topology cache must be invalidated (for example with an index epoch).

## 7. Concurrency and determinism

- State reads/writes go through `tokio::sync::RwLock` inside `StateSpaceManager`; route calculation holds only a short read lock to clone the snapshot.
- Candidate evaluation and split-candidate marginal evaluation use Rayon (`par_iter`); counters in `RouteTimingStats` are relaxed atomics and do not affect results. `batch_calculate_swaps` also distributes swaps over Rayon while sharing one immutable snapshot.
- `TopologyCache` and `PerRequestRouteCache` use `std::sync::Mutex`; locks are held only for map access, not while computing paths.
- Discovery order is deterministic for a fixed `PoolIndex` instance: bridge tokens are iterated in config order, pair pools are sorted by protocol priority, USD liquidity, then pool address, and path de-duplication preserves first-seen order. The address tie-breaker keeps ordering deterministic independent of `HashMap` iteration; see [`design-decisions.md`](design-decisions.md).

## 8. Public API

| API | Purpose |
|---|---|
| `DexAggregator::from_config(provider, config)` | Load index, sync AMM state, build aggregator (no-op notifier) |
| `DexAggregator::from_config_with_notifier(...)` | Same with a custom `DexAggregatorNotifier` |
| `RouteCalculator::calculate_routes` | Single request, returns `RouteOptimizationResult` |
| `RouteCalculator::batch_calculate_routes` | Parallel batch requests sharing one state snapshot and one pricing snapshot |
| `RouteCalculator::replay_cached_routes` | Simulate an existing `AggregatedSwapRoutes` against fresh AMM state |
| `SwapCalculator::calculate_swap` | Generic exact-in swap: one `SwapRoute`, caller-supplied `min_output_amount` and `deadline`, no liquidation downgrade/profit phases |
| `SwapCalculator::batch_calculate_swaps` | Parallel batch of generic swaps sharing one state snapshot and one pricing snapshot |
| `DexAggregator::compute_route` / `compute_liquidation_route` | Synchronous lower-level route entry points for callers with their own snapshot |
| `DexAggregator::discover_paths` / `evaluate_paths` / `simulate_path_internal` | Inspection / testing helpers |
| `DexAggregator::pool_index()` / `path_finder()` | Read-only handles to loaded index and finder |
| `DexAggregator::token_decimals` | Token decimals extracted from initialized AMMs |

## 9. Observability

Route calculation can be instrumented without changing results:

- `RouteTimingStats` accumulates counters and nanosecond durations for discovery, evaluation, split optimization, binary/ternary search, simulation counts, and mode counts.
- Every `calculate_routes` / `batch_calculate_routes` / `calculate_swap` / `batch_calculate_swaps` call emits one structured `route_timing` event on the `dex_aggregator::timing` target. The event carries `kind` (`liquidation` / `swap`), `ok`, `batch`, and a JSON `timing` field (`RouteTimingSnapshot`). There is no separate `*_with_timing` public API.
- The verification script attaches a tracing layer to capture those events and writes per-case snapshots into `timing_report.json`; see [`route-validation.md`](route-validation.md) and [`benchmarks/README.md`](../benchmarks/README.md).

Production deployments that do not want the per-request timing line can disable the target via logging configuration (for example `dex_aggregator::timing=off`).
