# Upstream and Downstream Contracts

`dex-aggregator` sits between an upstream `PoolIndex` producer / RPC and a downstream on-chain executor (`DexRouter`). This document defines both contracts precisely so that consumers know what is guaranteed and what remains their responsibility.

## 1. Boundary summary

```mermaid
flowchart LR
    UP["Upstream<br/>PoolIndex NDJSON<br/>RPC state"] -->|"schema + active pools"| CORE["dex-aggregator"]
    CORE -->|"AggregatedSwapRoutes<br/>SwapRoute x2 (liquidation)"| DOWN["Downstream<br/>DexRouter / executor"]
    CORE -->|"SwapResult<br/>SwapRoute x1 (generic swap)"| DOWN
    DOWN -.->|"execution result / failures"| CALLER["Caller"]
    CALLER -->|"RouteRequest / SwapRequest + pricing"| CORE
```

| Contract | Owner | Defined here |
|---|---|---|
| PoolIndex NDJSON schema and semantics | Upstream producer | §2 |
| Runtime guarantees of `dex-aggregator` | This crate | §3 |
| `SwapRoute` / `SwapStep` layout, protocol ids, `extraData` | This crate + `DexRouter` ABI | §4 |
| Generic exact-in swap request/result/error contract | This crate | §5 |
| Caller responsibilities (not provided by this crate) | Caller | §6 |

## 2. Upstream contract: `PoolIndex` NDJSON

`DexAggregatorConfig::pool_index_path` points to a UTF-8 NDJSON file: one JSON object per non-empty line.

### 2.1 Common fields

| Field | Required | Meaning |
|---|---|---|
| `pool_type` | yes | `standard`, `curve`, or `balancer` |
| `address` | yes | Pool address, or 32-byte pool id / raw pool key encoded as hex (see §2.2) |
| `dex_type` | for `standard` | Protocol selector parsed into `Protocol` (see §2.3). Unknown values fall back to `UniswapV2` with a warning |
| `token0`, `token1` | for `standard` | Pool token addresses, in pool index order |
| `tokens` | for `curve` / `balancer` | Array of `{ "address": "0x...", "index": n, "decimals": optional }` |
| `fee_tier` | optional | Fee value; used for protocol-specific `extraData` and gas/param defaults (for example V3/V4/pancake; `V2Style` uses 1/100000 units such as 250 = 0.25%) |
| `tick_spacing` | optional | V3/V4 tick spacing (V4 default 60) |
| `hooks` | optional | V4 hooks address; zero address is ignored |
| `curve_pool_type` | optional | Curve pool type selector for `extraData` |
| `balancer_pool_type` | optional | Balancer pool type metadata |
| `protocol_version` | optional | Balancer version; default 2, `>= 3` maps to `BalancerV3` |
| `vault_address` | optional | Balancer vault / protocol metadata |
| `pool_id` | optional | Balancer V2 pool id (32 bytes hex) or other protocol pool id |
| `total_liquidity_usd` | optional | Used for pool sorting within a token pair; missing is treated as `0.0` |
| `factory`, `factory_address` | optional | Factory / zap / auxiliary address (Curve type 5 uses `factory_address` as zap) |
| `pool_subtype` | optional | Protocol-specific subtype marker (for example SKY `LitePsmWrapper`, Ekubo config fallback) |
| `config` | optional | JSON string with protocol-specific configuration for PropAMM / Fermi / Stelaxis / Tempest / Kipseli / Goliath / BopAmm / Jolt / TaurusFi pools, or Ekubo config |
| `created_at_block`, `amp`, `d`, `fee`, `fee_gamma`, `mid_fee`, `out_fee`, `gamma`, `n_coins`, `swap_fee`, `virtual_price`, `admin_fee` | optional | Extra metadata emitted by index generators; ignored by this crate unless parsed for a specific protocol |

Example (`tests/fixtures/pool_index_1.json`):

```json
{"address":"0xfaa318479b7755b2dbfdd34dc306cb28b420ad12","created_at_block":12376138,"dex_type":"uniswap_v3","factory":"0x1F98431c8aD98523631AE4a59f267346ea31F984","fee_tier":500,"hooks":"0x0000000000000000000000000000000000000000","pool_type":"standard","token0":"0x1f9840a85d5af5bf1d1762f925bdaddc4201f984","token1":"0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2","total_liquidity_usd":231055.1552817514}
```

### 2.2 Address / pool-id parsing

`address` accepts several encodings:

- 42-character hex with `0x`: parsed as a normal 20-byte `Address`.
- 66-character hex (32 bytes): first 20 bytes become the address, all 32 bytes become the `pool_id` (used by Ekubo / UniswapV4 style identifiers).
- Other hex lengths (for example Ekubo raw key): `keccak256(bytes)` is computed; the first 20 bytes become the address and the full hash becomes the `pool_id`.

### 2.3 Supported `dex_type` values

| `dex_type` | `Protocol` |
|---|---|
| `uniswap_v2` | `UniswapV2` |
| `pancake_v2`, `ring_v2`, `potatoswap_v2`, `lfg_swap_v2`, `dfsfun_v2` | `V2Style` |
| `uniswap_v3`, `lista_v3`, `potatoswap_v3`, `dfsfun_v3` | `UniswapV3` |
| `uniswap_v4` | `UniswapV4` |
| `sushiswap_v2` | `SushiswapV2` |
| `sushiswap_v3` | `SushiswapV3` |
| `pancake_v3` | `PancakeV3` |
| `ekubo` | `Ekubo` |
| `fluid_dex` | `FluidDex` |
| `erc4626` | `ERC4626` |
| `aerodrome_v2` | `AerodromeV2` |
| `aerodrome_slipstream` | `AerodromeSlipstream` |
| `metadex_basic` / `MetadexBasic` | `MetadexBasic` |
| `metadex_slipstream_v3` / `MetadexSlipstreamV3` | `MetadexSlipstreamV3` |
| `fermi_prop` / `FermiProp` | `FermiProp` |
| `stelaxis_prop` / `StelaxisProp` | `StelaxisProp` |
| `tempest_prop` / `TempestProp` | `TempestProp` |
| `kipseli_prop` / `KipseliProp` | `KipseliProp` |
| `goliath_prop` / `GoliathProp` | `GoliathProp` |
| `bop_amm_prop`, `bopamm_prop`, `BopAmmProp` | `BopAmmProp` |
| `jolt_prop` / `JoltProp` | `JoltProp` |
| `taurusfi_prop` / `TaurusFiProp` | `TaurusFiProp` |
| `metric_prop` / `MetricProp` | `MetricProp` |
| `sky` | `Sky` |
| `rocketpool` | `RocketPool` |
| `v2_style` | `V2Style` |

Each protocol is built into an AMM instance by `amm_builder.rs`; the protocol type determines `pool_id` extraction, token metadata, state sync behaviour, and `SwapStep.protocol_id` / `extraData` encoding.

### 2.4 Normalization and index lifecycle

- `AddressNormalizer` is instance-scoped and built from `wrapped_native` plus `native_aliases`. It maps native ETH aliases (zero address, `0xEeee...`, configured aliases) to `wrapped_native` for topology and lookup purposes.
- `PoolIndex` builds undirected pair buckets (`TokenPair` sorts the two addresses), a token→pools bucket, and an `all_pools` map.
- Pools within a pair are sorted by `Protocol::protocol_priority()` and then `total_liquidity_usd` descending. This ordering defines which pools survive the per-leg caps during path discovery.
- At startup, `from_config` prunes the index with `filtered_by_addresses(active_state_keys)` so that discovery only sees pools whose AMM state was successfully initialized. The pruned index is immutable for the lifetime of the aggregator.
- `PoolIndex` has no runtime reload path. If an upstream system wants to change the pool universe, it must reconstruct the aggregator.

### 2.5 Upstream responsibilities

The caller must ensure:

1. Every line is valid JSON matching the field types above; malformed lines fail loading.
2. `dex_type` / `pool_type` / protocol-specific fields match the actual on-chain pool implementation and the `DexRouter` version deployed at execution time.
3. `token0` / `token1` index order (and `tokens[].index`) matches the on-chain pool ordering; `SwapHop.zero_for_one` and Curve/Balancer `extraData` depend on it.
4. `PoolIndex` covers all pools that should be eligible; the crate will not discover pools absent from the index.
5. The RPC used for `StateSpaceManager` sync reflects the chain and state the routes will be executed against.
6. `bridge_tokens` includes the intended intermediate tokens; restricting or expanding this list changes topology and route quality.

## 3. Crate guarantees

For a given `DexAggregatorConfig`, `PoolIndex`, AMM snapshot, and request (`RouteRequest` or `SwapRequest`):

- Path discovery is deterministic (same pool ordering and de-duplication order).
- All path simulations, split calculations, and downgrade searches use the local AMM snapshot; no external price or RPC calls occur inside `calculate_routes` or `calculate_swap`.
- `result.routes.input_to_output.simulated_amount_out` equals the `input_to_output` Step 1 output recorded by the final `Full` calculation.
- If `downgrade_info.is_downgraded == true`, `downgrade_info.new_input_amount` / `new_target_output_amount` are the scaled request amounts used to build the returned routes.
- On `Err(InsufficientOutput)`, the error carries `max_output`, `expected`, `token_in`, `token_out`, and `amount_in` for diagnostics and optional caller-side fallback.
- Generic swap guarantees: on `Ok(SwapResult)`, `amount_out >= min_output_amount`, `route.min_amount_out == min_output_amount`, `route.recipient == recipient`, and `route.deadline == deadline`; the input is never rescaled (no downgrade). For a same-asset swap, `route.steps` is empty, `amount_out == input_amount`, and `estimated_gas == 0`.
- Route results are heuristics (see `design-decisions.md`), not proven global optima.

## 4. `SwapRoute` / `DexRouter` ABI

### 4.1 Solidity interface

Minimal interface (also mirrored by the fork harness in `tests/fork_route_execution.rs`):

```solidity
interface IDexRouter {
    struct SwapStep {
        uint8 protocolId;
        address pool;
        address tokenIn;
        address tokenOut;
        uint256 amountIn;
        bytes extraData;
    }

    struct SwapRoute {
        SwapStep[] steps;
        uint256 minAmountOut;
        address recipient;
        uint256 deadline;
    }

    function swap(SwapRoute calldata route) external payable returns (uint256 amountOut);
    function WETH() external view returns (address);
}
```

Rust-side `interface::SwapRoute` mirrors this and adds `split_count` as metadata for callers and vector generation. The JSON emitted by `generate_verification_routes` uses camelCase (`protocolId`, `amountIn`, `extraData`, `minAmountOut`, `splitCount`).

### 4.2 Step fields

| Field | Value produced by `SwapRouteBuilder` |
|---|---|
| `protocolId` | `Protocol::to_protocol_id()` (table below) |
| `pool` | `PoolInfo::execution_pool_address()` — usually the pool address; for virtual sub-pools (Fermi) this is the real execution router address |
| `tokenIn` / `tokenOut` | `token_in_original` / `token_out_original`; native placeholders (`0x0`, `0xEeee...`) are mapped to `wrapped_native` |
| `amountIn` | `0` means "use remaining balance / previous step output" (see §4.4) |
| `extraData` | Protocol-specific ABI encoding (§4.3) |

### 4.3 Protocol ids and `extraData`

| `protocol_id` | Protocols | `extraData` encoding |
|---:|---|---|
| 1 | UniswapV2, SushiswapV2 | `abi.encode(bool zeroForOne)` |
| 2 | UniswapV3, SushiswapV3 | `abi.encode(bool zeroForOne)` |
| 3 | PancakeV3 | `abi.encode(bool zeroForOne)` |
| 4 | UniswapV4 | `abi.encode(((currency0, currency1, fee, tickSpacing, hooks), hookData, zeroForOne))`; `hookData` empty; `zeroForOne = inAddr < outAddr`; native maps to address zero |
| 5 | Curve | `abi.encode(uint256 poolTypeId, uint256 i, uint256 j)`; if `poolTypeId == 5` (legacy crypto meta), a fourth `address zap` from `factory_address` is appended |
| 6 | BalancerV2 | `abi.encode(bytes32 poolId)` |
| 7 | BalancerV3 | empty |
| 8 | FluidDex | `abi.encode(bool zeroForOne, bool isNativeEthInput)` |
| 9 | Ekubo | `abi.encode(address token0, address token1, bytes32 config, bool zeroForOne)`; token0/1 sorted ascending, native maps to zero; `config` from `pool_subtype` or `config` |
| 10 | ERC4626 | empty |
| 11 | AerodromeV2 | empty |
| 12 | AerodromeSlipstream, MetadexSlipstreamV3 | `abi.encode(bool zeroForOne)` |
| 13 | Sky | `abi.encode(bool zeroForOne)` |
| 15 | RocketPool | empty |
| 16 | V2Style | `abi.encode(bool zeroForOne, uint32 fee)`; fee from `fee_tier` (1/100000 units) |
| 20 | MetadexBasic | empty |
| 21 | FermiProp | empty |
| 22 | StelaxisProp, TempestProp, KipseliProp, GoliathProp, BopAmmProp, JoltProp, TaurusFiProp | empty (all execute through the PropAMMRouter lane) |
| 23 | MetricProp | `abi.encode(bool zeroForOne)` |

Ids not listed above are unused. This mapping must stay synchronized with the deployed `DexRouter` implementation.

### 4.4 Split and amount semantics

`SwapRouteBuilder` sorts split allocations by `amount_in` ascending and emits steps for each split in that order:

- **First hop of the last (largest) split**: `amountIn = 0` — the router spends the remaining input balance. This avoids rounding dust across splits.
- **First hop of every other split**: `amountIn = allocation.amount_in`.
- **All subsequent hops** in a split: `amountIn = 0` — the router forwards the previous hop's output.
- `split_count` records how many split allocations produced the route (0 for an empty route).
- `minAmountOut`: `0` for the liquidation entry (`SwapRouteBuilder::build`; the liquidation contract enforces repayment constraints separately); the caller's `min_output_amount` for the generic swap entry (`build_with_min_out`).
- `recipient` / `deadline`: set from the request or build time. Liquidation uses the request `recipient` and `deadline = now + 900s`; generic swap forwards the caller's `recipient` and `deadline` (Unix seconds).

A route with no steps is returned as an empty `SwapRoute` (`SwapRoute::empty()`), with zero values and default recipient/deadline; for a same-asset generic swap the empty route still carries the caller's `min_amount_out`, `recipient`, and `deadline`.

## 5. Generic swap contract

The generic entry (`SwapCalculator`) shares the `SwapRoute` ABI in §4 and adds the following request/result surface.

### 5.1 Request types

```rust
pub struct SwapRequest {
    pub input_asset: Address,
    pub output_asset: Address,
    pub input_amount: U256,
    pub min_output_amount: U256,
    pub recipient: Address,
    pub deadline: u64,          // Unix seconds, written to SwapRoute.deadline
    pub use_split: Option<bool>, // None = input USD value >= split_routing_threshold_usd
}

pub struct SwapCalculationRequest {
    pub swap: SwapRequest,
    pub pricing: RoutePricingContext,
}

pub struct SwapBatchRequest {
    pub swaps: Vec<SwapRequest>,
    pub pricing: Arc<RoutePricingSnapshot>,
}
```

### 5.2 Result type

```rust
pub struct SwapResult {
    pub route: SwapRoute,        // single route, min_amount_out / recipient / deadline populated
    pub amount_out: U256,        // simulated output of the route
    pub estimated_gas: u64,      // sum of split gas estimates (0 for same-asset)
}
```

### 5.3 Behavior and errors

- **Success**: simulated output must cover `min_output_amount`; the routed input is always `input_amount`.
- **`RouteError::InsufficientOutput`**: returned when simulated output (or `input_amount` for a same-asset swap) is below `min_output_amount`; fields `max_output`, `expected`, `token_in`, `token_out`, `amount_in`. There is no downgrade/re-scale pass.
- **No usable path**: returns an untyped `anyhow` error (`No valid path found from <token_in> to <token_out>`), not `RouteError::NoRouteFound` (which is specific to `replay_cached_routes`).
- **Same-asset**: returns an empty-step `SwapRoute` with `amount_out = input_amount`, `estimated_gas = 0`; still fails with `InsufficientOutput` if `input_amount < min_output_amount`.
- **Split**: enabled explicitly via `use_split: Some(bool)`, or by default when the input USD value (using `input_token_price_usd`) is >= `split_routing_threshold_usd`; split allocation follows §4.4 step layout and the same 10 bps tolerance ranking.
- **Batch**: `batch_calculate_swaps` builds one snapshot over the union of all non-same-asset pairs, shares one `RoutePricingSnapshot`, runs in parallel, and returns `Vec<anyhow::Result<SwapResult>>` with one item per request in request order. Missing token price in the pricing snapshot falls back to `1.0`.
- **Timing**: each call emits one `dex_aggregator::timing` event with `kind=swap` (`batch=true` for batch items).
- **Not provided**: slippage protection, deadline enforcement, and route simulation against fresh state; `minAmountOut` / `deadline` are forwarded for the caller's executor to enforce.

## 6. Caller responsibilities (not provided by this crate)

The caller remains responsible for:

1. **Liquidation mapping**: `input_asset` = collateral sold, `output_asset` = debt asset required, `input_amount` = collateral amount to swap, `target_output_amount` = debt amount to cover, `incentive_factor` = liquidation bonus as a multiplier (for example `1.05`, not bps or raw WAD). For generic swaps, `input_amount` is the exact amount to sell and `min_output_amount` is the minimum acceptable output.
2. **Pricing inputs**: gas price in wei and token/native USD prices in `RoutePricingContext` / `RoutePricingSnapshot`.
3. **State freshness**: triggering calculations against a sufficiently fresh `StateSpace` and deciding whether stale state is acceptable.
4. **Executing routes**: encoding calldata, setting approvals/recipient, handling slippage (liquidation routes carry `minAmountOut = 0` and are enforced by the liquidation contract; generic swap forwards the caller's `min_output_amount` into `minAmountOut` and the executor must enforce it, along with `deadline`), MEV protection, transaction submission.
5. **On-chain validation**: ensuring the deployed `DexRouter` protocol ids and `extraData` decoders match the versions encoded here (use `just fork-verify-routes` to validate vectors on a fork).
6. **Aave/Morpho semantics**: very specifically, `incentive_factor` must be a multiplier such as `1.05`; bps/WAD conversions happen in the calling project. Morpho `repaidShares` never enters this crate.
