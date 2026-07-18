# Route Validation

This project validates the migrated DEX route engine with the same two-layer
model used by the original Aave liquidation project.

## 1. Offline Baseline Checks

Command:

```bash
cargo test --test baseline_data
```

What this proves:

- The migrated Ethereum `PoolIndex` fixture is parseable by the standalone crate.
- Required special-protocol pools are still present and mapped to the expected protocol type:
  SKY, Curve, and RocketPool.
- The migrated Aave route-vector baseline keeps the JSON shape expected by the
  on-chain `DexRouter` ABI.

What this does not prove:

- It does not sync live AMM state.
- It does not execute swaps on a fork.

## 2. Rust Route Selection Check

Command:

```bash
just verify-eth-routes
```

RPC is loaded from `contracts/.env` via `MAINNET_RPC_URL`, matching the Aave
contracts workflow.

What this proves:

- The standalone crate can sync live Ethereum AMM state from the supplied RPC.
- The migrated route engine can still select expected routes for key edge cases:
  SKY converters, Curve ETHx/WETH, RocketPool, and route-existence checks.
- The public neutral request API maps correctly into the original route
  calculation flow:

```text
input_asset          = asset sold by the route
output_asset         = asset required by the liquidation execution
input_amount         = available input asset amount
target_output_amount = required output asset amount
incentive_factor     = liquidation incentive multiplier, e.g. 1.06
```

## 3. Route Vector Generation

Command:

```bash
just generate-verification-routes
```

Output:

```text
test-data/verification_routes.json
```

This script ports the Aave project's broad Ethereum route stress scenarios into
the standalone crate and writes fork-test vectors:

- `snapshotBlock`
- `tokenIn`
- `tokenOut`
- `amountIn`
- `expectedAmountOut`
- `expectedGas`
- `route.steps[]`

The scenarios remain liquidation-route scenarios, but the standalone crate only
sees neutral route fields. Aave or Morpho-specific meanings are resolved by the
calling project before it builds `RouteRequest`.

## 4. Mainnet Fork DexRouter Execution

Command:

```bash
just forge-verify-routes
```

Optional overrides:

```bash
DEX_ROUTER_ADDRESS=0x... ROUTES_JSON_PATH=... just forge-verify-routes
```

The default local environment file is:

```text
contracts/.env
```

It follows the same style as the Aave contracts project:

```text
MAINNET_RPC_URL=https://...
DEX_ROUTER_ADDRESS=0x...
ROUTES_JSON_PATH=../test-data/verification_routes.json
FORK_LATEST=false
```

Use `FORK_LATEST=false` with a historical-state capable RPC for strict replay at
`snapshotBlock`. This is the default and matches the Aave contracts validation
model.

`FORK_LATEST=true` is only a smoke-test fallback. It is useful when the
configured RPC rejects historical-state fork requests, but it does not prove
exact block replay. Treat this mode as "route calldata can execute against
current live pool state", not as a replacement for strict route-vector
verification.

For slower RPCs, run route vectors in batches:

```text
ROUTE_START=0
ROUTE_LIMIT=5
```

Omit `ROUTE_LIMIT` to run all vectors.

Default router:

```text
0x926839622688B6d21DE3cEe05F0bBBD200B894bB
```

What this proves:

- Rust-generated `SwapRoute` vectors can be consumed by the deployed
  `DexRouter` ABI.
- Each route can execute against real forked Ethereum pool state at the
  generated `snapshotBlock`.
- The route produces positive output.

What this intentionally does not include:

- It does not compile or deploy a local `DexRouter` implementation.
- It does not include Aave or Morpho liquidation contracts.
- It does not validate protocol-specific liquidation profitability.

Those responsibilities stay in the Aave and Morpho liquidation repositories.
