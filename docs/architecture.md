# dex-aggregator Architecture

## Goal

Extract the mature DEX route calculation logic from the Aave liquidation project into a reusable crate that can be shared by Aave and Morpho liquidation systems.

The key design rule is:

```text
Aave / Morpho own liquidation semantics.
dex-aggregator owns DEX route calculation.
```

## Module Responsibilities

### `config.rs`

Defines `DexAggregatorConfig` and `AmmSyncIntervals`.

Configuration includes:

- chain id
- PoolIndex path
- wrapped native token
- native token aliases
- bridge tokens
- ignored tokens
- split routing configuration
- AMM sync intervals
- realtime websocket endpoints

### `pricing.rs`

Defines request-time price data.

`RoutePricingContext` is used for single route calculation.

`RoutePricingSnapshot` is used for batch route calculation and is wrapped by `Arc` so many requests can share the same price map without cloning.

### `notifier.rs`

Defines the optional notification abstraction.

The crate uses `DexAggregatorNotifier` only for operational warnings. Notification failure must not affect route calculation.

### `pool_index.rs`

Loads and indexes existing NDJSON PoolIndex data.

Important design decision:

- `PoolIndex` owns `AddressNormalizer`.
- Query-time token normalization uses `self.normalizer`.
- No global normalizer is used for runtime routing.

### `path_finder.rs`

Finds direct, bridge, and 3-hop paths.

It depends on `PoolIndex` for pair lookup and token normalization.

### `split_optimizer.rs`

Keeps the existing split routing algorithm from Aave.

First extraction phase does not redesign downgrade or split strategy.

### `swap_route_builder.rs`

Builds Solidity-compatible `SwapRoute` and protocol-specific `extraData`.

This module must stay aligned with the deployed liquidation contract `DexRouter` protocol ids and ABI.

### `aggregator.rs`

Main runtime:

- loads PoolIndex
- builds AMMs
- syncs `StateSpaceManager`
- starts AMM state subscription
- exposes `RouteCalculator`

## Public API

### Initialization

```rust
let aggregator = DexAggregator::from_config(provider, config).await?;
```

With notifier:

```rust
let aggregator = DexAggregator::from_config_with_notifier(
    provider,
    config,
    Arc::new(AppDexAggregatorNotifier),
).await?;
```

### Single Route

```rust
let result = aggregator
    .calculate_routes(RouteCalculationRequest {
        route: RouteRequest {
            input_asset,
            output_asset,
            input_amount,
            target_output_amount,
            recipient,
            incentive_factor,
        },
        pricing: RoutePricingContext {
            gas_price_wei,
            native_token_price_usd,
            input_token_price_usd,
            output_token_price_usd,
        },
    })
    .await?;
```

### Batch Routes

```rust
let result = aggregator
    .batch_calculate_routes(RouteBatchRequest {
        routes,
        pricing: Arc::new(RoutePricingSnapshot {
            gas_price_wei,
            native_token_price_usd,
            token_prices_usd,
        }),
    })
    .await;
```

## Aave Mapping

```text
input_asset = collateral asset
output_asset = debt asset
input_amount = collateral amount to swap
target_output_amount = debt amount that must be covered
incentive_factor = liquidation bonus converted to multiplier
```

`incentive_factor` must be passed as a multiplier. Aave bps values must be
converted by the calling project before calling dex-aggregator:

```text
10500 bps -> 1.05
10000 bps -> 1.00
```

Aave owns:

- user health-factor monitoring
- liquidation opportunity generation
- pricing context construction
- transaction sending
- notification implementation

## Morpho Mapping

```text
input_asset = market collateral token
output_asset = market loan token
input_amount = expected seized assets
target_output_amount = expected repaid assets with safety buffer
incentive_factor = Morpho liquidation incentive converted to multiplier
```

`incentive_factor` must use the same multiplier format as Aave. If the
Morpho-side value is represented as raw WAD, the calling project must convert
it before calling dex-aggregator:

```text
1050000000000000000 WAD -> 1.05
1000000000000000000 WAD -> 1.00
```

Morpho-specific `repaidShares` does not enter dex-aggregator.
It remains a liquidation contract parameter handled by Morpho monitor/executor.

## Explicit Non-Goals For Phase 1

- PoolIndex generation.
- DEX protocol redesign.
- Route downgrade strategy redesign.
- App-specific notification policy.
- App-specific ignored-token business rules beyond config input.
- Direct PriceService integration.
- Executor integration.
- Database persistence.

## Current Migration Status

- Core Aave DEX route modules copied.
- Independent crate created.
- Aave `TransactionDataService` dependency removed.
- Aave `notification` dependency removed.
- Aave monitor ignored-token dependency removed.
- Request-time pricing API introduced.
- Optional notifier trait introduced.
- Instance-level PoolIndex normalizer introduced.
- `cargo check` passes.
