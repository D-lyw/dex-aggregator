# dex-aggregator

Reusable local DEX route aggregator for liquidation systems.

`dex-aggregator` computes executable swap routes against locally synchronized AMM state. It is protocol-neutral at the API boundary and keeps a single responsibility:

> **The calling system owns liquidation semantics. This crate owns DEX route discovery, simulation, optimization, and `SwapRoute` construction.**

## Architecture at a glance

```mermaid
flowchart LR
    subgraph Upstream["Upstream - owned by the calling system"]
        PI["PoolIndex NDJSON<br/>static topology and metadata"]
        RPC["Ethereum RPC<br/>live AMM state"]
        REQ["RouteRequest + pricing<br/>input, output, amounts, incentive"]
    end

    subgraph Core["dex-aggregator"]
        AGG["DexAggregator<br/>state sync + orchestration"]
        TOPO["TopologyCache<br/>path discovery cache"]
        FIND["DirectPoolFinder<br/>1-hop / 2-hop / 3-hop"]
        EVAL["evaluate_paths<br/>probes + full simulation"]
        SPLIT["SplitOptimizer<br/>shared-marginal allocation"]
        SEARCH["calculate_optimal_route<br/>binary / ternary downgrade"]
        BUILD["SwapRouteBuilder<br/>protocol ids + extraData"]
    end

    subgraph Downstream["Downstream - owned by the calling system"]
        ROUTER["DexRouter / executor<br/>on-chain swap execution"]
    end

    PI --> AGG
    RPC --> AGG
    REQ --> AGG
    AGG --> TOPO
    TOPO --> FIND
    FIND --> EVAL
    EVAL --> SPLIT
    EVAL --> SEARCH
    SPLIT --> SEARCH
    SEARCH --> BUILD
    BUILD --> ROUTER
```

The crate produces two swap routes per liquidation request:

- `input_to_output`: the route that converts the supplied collateral asset into the required debt asset.
- `profit_to_native`: the route that converts the surplus output asset into the wrapped native token.

## What this crate does

- Loads an existing NDJSON `PoolIndex` and builds lookup indexes over pools, token pairs, and tokens.
- Builds AMM instances from `PoolIndex` entries and synchronizes their state through the `amms` crate (`StateSpaceManager`).
- Discovers direct, bridge, 3-hop, and ERC4626-expanded swap paths from the static pool topology.
- Evaluates candidate paths with probe simulations and full-amount simulations, with gas-aware ordering.
- Optimizes split allocations across multiple paths using shared-pool marginal pricing.
- Handles insufficient-output cases with a bounded binary downgrade search and low-margin cases with a ternary profit search.
- Encodes the result as a Solidity `DexRouter.SwapRoute`-compatible structure, including protocol-specific `extraData`.
- Provides a generic exact-in swap entry (`SwapCalculator::calculate_swap`) alongside the liquidation-oriented `RouteCalculator`.
- Emits structured per-request timing events on the `dex_aggregator::timing` target without changing routing results.

## What this crate does not do

- No Aave/Morpho user state, health-factor computation, or liquidation opportunity generation.
- No `PoolIndex` generation pipeline.
- No executor, transaction building, or broadcasting.
- No external price service or database.
- No guarantee that a generated route executes successfully on-chain; that is validated separately with the fork test harness.

See [`docs/contracts.md`](docs/contracts.md) for the exact upstream/downstream contract.

## Documentation

| Document | What it covers |
|---|---|
| [docs/design.md](docs/design.md) | Core architecture, state model, caches, request lifecycle, public API |
| [docs/route-pipeline.md](docs/route-pipeline.md) | Path discovery, evaluation, split optimization, liquidation orchestration, binary/ternary search |
| [docs/contracts.md](docs/contracts.md) | PoolIndex NDJSON schema, upstream responsibilities, `SwapRoute` / `DexRouter` contract, protocol ids and `extraData` |
| [docs/design-decisions.md](docs/design-decisions.md) | Design invariants, approximations, performance baseline, known limitations and future work |
| [docs/route-validation.md](docs/route-validation.md) | Offline baselines, live RPC route checks, route vector generation, fork execution |
| [benchmarks/README.md](benchmarks/README.md) | End-to-end timing benchmark runner, baselines, and comparison scripts |
| [benchmarks/comparison/README.md](benchmarks/comparison/README.md) | Local exact-in swap quotes vs external DEX aggregators comparison |

## Quick start

```rust
use alloy::primitives::U256;
use dex_aggregator::{
    DexAggregator, DexAggregatorConfig, RouteCalculationRequest, RouteCalculator,
    RoutePricingContext, RouteRequest,
};
use rust_decimal::Decimal;
use std::str::FromStr;

let aggregator = DexAggregator::from_config(provider, config)
    .await?
    .expect("aggregator enabled");

let result = aggregator
    .calculate_routes(RouteCalculationRequest {
        route: RouteRequest {
            input_asset,
            output_asset,
            input_amount,
            target_output_amount,
            recipient,
            incentive_factor: Decimal::from_str("1.05")?,
        },
        pricing: RoutePricingContext {
            gas_price_wei: U256::from(1_000_000_000u64),
            native_token_price_usd,
            input_token_price_usd,
            output_token_price_usd,
        },
    })
    .await?;

let input_to_output = result.routes.input_to_output;
let profit_to_native = result.routes.profit_to_native;
```

`from_config` is asynchronous and performs the initial AMM state sync, which can take several minutes depending on the RPC and pool count.

For batch callers, `batch_calculate_routes` shares one state snapshot and one pricing snapshot across requests.

### Generic swap entry

For a plain exact-in swap (no liquidation downgrade logic, no `profit_to_native` leg):

```rust
use dex_aggregator::{SwapCalculationRequest, SwapCalculator, SwapRequest};

let result = aggregator
    .calculate_swap(SwapCalculationRequest {
        swap: SwapRequest {
            input_asset,
            output_asset,
            input_amount,
            min_output_amount,        // written to SwapRoute.min_amount_out and validated
            recipient,
            deadline,                 // unix seconds, written to SwapRoute.deadline
            use_split: None,          // None = compare input USD value with config threshold
        },
        pricing,
    })
    .await?;

let route = result.route;              // single SwapRoute with minAmountOut / deadline set
let amount_out = result.amount_out;    // simulated output
let gas = result.estimated_gas;
```

`batch_calculate_swaps` shares one state snapshot and one pricing snapshot across swap requests.

## Configuration

`DexAggregatorConfig` fields:

| Field | Meaning |
|---|---|
| `chain_id` | Chain identifier for the loaded index/state |
| `enabled` | If false, `from_config` returns `None` |
| `pool_index_path` | NDJSON `PoolIndex` file path |
| `wrapped_native` | Wrapped native token (for example WETH) |
| `native_aliases` | Additional native-token aliases normalized to `wrapped_native` |
| `bridge_tokens` | Tokens used as intermediate hops for 2-hop and 3-hop discovery |
| `ignored_tokens` | Tokens that suppress noisy pair-level failure notifications |
| `split_max_splits` | Maximum active split paths |
| `split_routing_threshold_usd` | Value threshold that enables split optimization |
| `realtime_ws_endpoints` | Optional WebSocket endpoints for event-driven AMM sync |
| `sync_intervals` | Non-event / Curve / drift / Slipstream fee / maintenance sync intervals |

Pricing is passed per request (`RoutePricingContext`) or per batch (`RoutePricingSnapshot`), never fetched from a price service inside the crate.

## Output model

`RouteOptimizationResult` contains:

- `routes: AggregatedSwapRoutes`
  - `input_to_output`: `SwapRoute`
  - `profit_to_native`: `SwapRoute`
  - `estimated_gas`, `input_to_output_gas`, `profit_to_native_gas`
  - `estimated_output` (wrapped native), `estimated_output_usd`
  - `simulated_amount_out` (real output of `input_to_output`)
- `downgrade_info: OutputDowngradeInfo`
  - `is_downgraded`
  - `new_input_amount`
  - `new_target_output_amount`
  - `new_target_output_usd`

## Validation and benchmarks

```bash
just test                       # offline unit + baseline tests
just check                      # cargo check --all-targets

ETHEREUM_RPC_URL=... just verify-eth-routes
ETHEREUM_RPC_URL=... just generate-verification-routes
MAINNET_RPC_URL=... just forge-verify-routes
```

The verification binary supports:

- `--timing-report <path>`: write a per-case timing report (`timing_report.json` next to `--output` by default).
- `--warmup-cache`: warm the topology cache for all scenario pairs before the timed run (useful for measuring the steady-state hot-cache latency).

For managed benchmark runs (release build, metadata, baseline comparison):

```bash
MAINNET_RPC_URL=... just bench-routes warm   # or cold; measures liquidation + generic swap cases
```

Timing is emitted as structured events on the `dex_aggregator::timing` tracing target (`kind`, `ok`, `batch`, JSON `timing` field) for every route/swap call; it can be filtered independently in production. See [docs/route-validation.md](docs/route-validation.md) and [benchmarks/README.md](benchmarks/README.md).

## Multi-chain safety

`PoolIndex` owns an instance-level `AddressNormalizer`; there is no process-global address normalization state in runtime path discovery. `TopologyCache` is also instance-scoped so different chains or different indexes never share topology.

## License

MIT
