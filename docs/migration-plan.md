# Migration Plan

## Phase 1: Independent Crate

Status: complete.

- Create `/Users/d-lyw/D-lyw/dex-aggregator`.
- Copy mature Aave DEX route modules.
- Add crate-owned config, pricing, notifier, and public API.
- Remove Aave-specific service and notification dependencies.
- Keep PoolIndex generation out of scope.
- Validate with `cargo check`.

## Phase 2: Aave Integration

Planned.

- Replace Aave local `src/dex_aggregator` imports with the git/path dependency.
- Convert Aave config into `DexAggregatorConfig`.
- Implement `DexAggregatorNotifier` using current Aave notification module.
- Build `RoutePricingContext` / `RoutePricingSnapshot` from Aave price and gas services.
- Build neutral `RouteRequest` values from Aave liquidation opportunities at the call site.
- Run existing Aave v10 route and liquidation tests.

## Phase 3: Morpho Integration

Planned.

- Add `dex-aggregator` dependency to `morpho-liquidation`.
- Convert Morpho dex config into `DexAggregatorConfig`.
- Build pricing from `MarketPriceService`.
- Build neutral `RouteRequest` values from Morpho liquidation opportunities at the call site.
- Feed `AggregatedSwapRoutes.input_to_output` into Morpho v10 `collateralToLoanRoute`.
- Keep `repaidShares` in Morpho executor only.

## Phase 4: Production Validation

Planned.

- Verify route ABI encoding against v10 `DexRouter`.
- Run mainnet fork tests for known Aave liquidation case.
- Run mainnet fork tests for known Morpho liquidation case.
- Replay cached route against live AMM state.
- Confirm ignored-token suppression and notifier behavior.

## Phase 5: Optional Future Work

Not part of current extraction.

- Move PoolIndex generation into a separate tool or crate.
- Add protocol id compatibility tests against Solidity.
- Add benchmark suite for batch route calculation.
- Add route scoring strategy configuration.
