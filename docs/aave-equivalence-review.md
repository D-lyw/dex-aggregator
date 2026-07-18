# Aave DexAggregator Equivalence Review

This document records the migration checks used to validate that the standalone
`dex-aggregator` crate preserves the original Aave project's DEX route
calculation behavior.

## Scope

The standalone crate keeps the original liquidation-route calculation model:

- `input_asset` maps to Aave `collateral_asset`.
- `output_asset` maps to Aave `debt_asset`.
- `input_amount` maps to Aave `collateral_amount`.
- `target_output_amount` maps to Aave `debt_to_cover`.
- `incentive_factor` maps to Aave `liquidation_bonus`.

`incentive_factor` is a decimal multiplier. For example, `1.05` means a 5%
liquidation incentive. Calling projects must convert protocol-native formats
before constructing `RouteRequest`.

## Code-Level Review

Files with preserved business behavior:

- `amm_builder.rs`: identical to Aave logic.
- `swap_route_builder.rs`: identical SwapRoute calldata semantics; only import
  paths changed.
- `split_optimizer.rs`: one removed assignment before `break`; no algorithmic
  effect.

Intentional standalone-crate changes:

- Aave `MarketDataProvider` dependency was removed. Callers now pass
  `RoutePricingContext` or `RoutePricingSnapshot` at request time.
- Aave notification coupling was replaced by optional `DexAggregatorNotifier`.
- Aave-specific names were neutralized, but the amount semantics above are kept.
- The global address normalizer was replaced by `PoolIndex` instance-level
  normalization. This avoids process-global state while preserving ETH/WETH
  normalization behavior for the loaded index.

## Ethereum Validation Parity

The standalone Ethereum verification script must use the same effective
configuration as Aave Ethereum mainnet:

- `split_max_splits = 8`
- Pool index: `config/pool_index_1.json` in Aave, copied to
  `test-data/pool_index_1.json` in this crate.
- Bridge tokens:
  WETH, USDC, USDT, DAI, WBTC, wstETH, USDe, waEthWETH, rETH, GHO, crvUSD.
- Aave verify mock prices:
  WETH = `2124.83`, ETHx = `2313.48`, other tokens fallback to `1.0`.

The standalone scripts were corrected to match this validation profile.

## Latest Run

Rust tests:

```text
cargo test --all-targets
17 library tests passed.
2 baseline tests passed.
```

Aave original verification, using the same live Ethereum RPC:

```text
cargo run --bin verify_ethereum_routes -- --chain-id 1
result: pass=9, fail=2
```

The two Aave failures are stale live-route assertions:

- `rETH -> WETH` expected RocketPool, but live best route selected UniswapV3.
- `osETH -> WETH` expected RocketPool in path, but live best route selected
  Curve + UniswapV3.

The standalone verification treats these two as route-existence checks, because
RocketPool discovery is covered by unit tests and the live best path may
legitimately change.

Standalone verification, using the same live Ethereum RPC:

```text
cargo run --bin verify_ethereum_routes -- \
  --pool-index-path test-data/pool_index_1.json \
  --rpc-url <ethereum-mainnet-rpc>

result: pass=11, fail=0
```

Matched route evidence:

- ETHx -> WETH uses Curve pool `0x59Ab5a5b5d617E478a2479B0cAD80DA7e2831492`
  with the same simulated output and gas as Aave in the latest run.
- DAI/USDS and USDS/DAI use Sky DaiUsds with the same output and gas.
- DAI/USDC and USDC/DAI use Sky LitePsm.
- USDS/USDC and USDC/USDS use Sky LitePsmWrapper.
- rETH -> WETH selects the same live UniswapV3 pool as Aave in the latest run.
- osETH -> WETH selects Curve `osETH -> rETH` plus the same UniswapV3
  `rETH -> WETH` hop as Aave in the latest run.
- osETH -> USDC small/medium routes are valid multi-hop routes through
  BalancerV3, ERC4626, and UniswapV3.

## What This Proves

The standalone crate preserves the original Aave route calculation path for the
covered Ethereum scenarios:

```text
PoolIndex -> AMM build/sync -> path discovery -> simple/split optimizer
-> SwapRouteBuilder -> DexRouter-compatible SwapRoute
```

The public API is protocol-neutral, but the numeric semantics are still
liquidation-route semantics.

## Remaining Strictness Limits

Live route selection is not deterministic across time because AMM state changes.
For strict byte-for-byte comparison, both Aave and the standalone crate must run
against the same fork block and the same AMM state snapshot.

Mainnet-fork route execution is validated separately through
`docs/route-validation.md`. `FORK_LATEST=true` is only a smoke-test fallback and
is not equivalent to strict `snapshotBlock` replay.
