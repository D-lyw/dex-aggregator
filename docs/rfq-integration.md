# RFQ Integration Design — Bebop RFQ

> **命名更新（实现阶段）**：本文中的 `ExecutionPlan::Local` / `LocalCandidate` / `local_original` / `local_*`
> 在代码中已统一更名为 `ExecutionPlan::AmmRouter` / `AmmRouterCandidate` / `amm_router_original` / `amm_router_*`
> （选择标签 `selected` 为 `"amm_router"` / `"rfq"` / `"amm_router_fallback"` / `"amm_router_shadow_rfq"`）。语义不变。

Status: design baseline for `feat/rfq-integration`  
Scope: shared `dex-aggregator` crate (the Aave adapter is a separate downstream migration)

## 1. Goal

Add Bebop RFQ as a second complete execution candidate next to the local AMM aggregator.

For one liquidation opportunity:

```text
input (collateral) → output (debt asset) + wrapped native (WETH) profit
```

- The RFQ request is made **once at the original route request amount**.
- There is **no split between AMM and RFQ** and no hybrid execution.
- The winner is a single complete plan: local original plan, RFQ plan, or the
  existing local downgrade fallback.
- `StateSpace` and the AMM path finder are not changed. RFQ is not a pool, has
  no synchronizable reserves, and is not inserted into the pool index or path
  graph.

This crate only produces and compares candidates. On-chain execution of RFQ
(`DexRouter` and `LiquidationV9`) is a separate downstream task.

## 2. Why Bebop RFQ is a separate plan type

An observed Bebop liquidation backrun used:

- `BebopSettlement.swapAggregate(Order.Aggregate, MakerSignature[], uint256)`;
- one taker input token, two maker output tokens (USDC and WETH);
- one signed maker order plus EIP-1271 maker signature validation;
- no AMM pool call.

A `SwapStep` has one `token_in` and one `token_out`; `AggregatedSwapRoutes` has
two single-output `SwapRoute`s. Therefore a 1→N signed RFQ order cannot be
represented faithfully as the current `SwapRoute`/`SwapStep` without hiding
outputs in a side channel.

Use a dedicated plan:

```rust
enum ExecutionPlan {
    Local { routes: AggregatedSwapRoutes, downgrade_info: OutputDowngradeInfo },
    Rfq(BebopRfqPlan),
}
```

`BebopRfqPlan` is handed to the execution layer as an RFQ execution request. It
must carry at least:

```rust
struct BebopRfqPlan {
    provider_id: String,
    taker: Address,               // must equal config.taker (DexRouter)
    receiver: Address,            // must equal RouteRequest.recipient
    token_in: Address,
    amount_in: U256,
    buy: Vec<(Address, U256)>,    // aggregate outputs, e.g. debt asset + WETH
    exec_to: Address,             // whitelisted settlement
    exec_calldata: Bytes,         // original signed-order calldata, never rebuilt
    approval_target: Address,     // whitelisted spender
    expiry: U256,
    gas_estimate: u64,            // normalized before comparison, see §6
}
```

The execution layer needs a new entry (for example `swapRfq(...)`); it must
not assume the existing single-output `swap(SwapRoute)` can execute this plan.
If the project instead decides to represent RFQ as a `Protocol` step, all of the
following become mandatory: a new protocol id (`MetricProp` is currently 23),
`SwapRouteBuilder::build_extra_data`, a `DexRouter` branch and settlement
whitelist, plus an explicit contract for the extra WETH output. The dedicated
`ExecutionPlan` is the recommended path.

## 3. Public API and backwards compatibility

Do **not** add fields to `RouteRequest`.

`RouteRequest` is a public struct built with struct literals in existing
callers. Adding a field breaks compilation everywhere. The existing fields are:

```rust
RouteRequest {
    input_asset,
    output_asset,
    input_amount,
    target_output_amount,
    recipient,
    incentive_factor,
}
```

Add a method with a default implementation to `RouteCalculator`:

```rust
async fn calculate_execution_candidates(
    &self,
    request: RouteCalculationRequest, // contains RouteRequest + RoutePricingContext
    ctx: RfqContext,
) -> anyhow::Result<RouteDecision> { /* default: local-only legacy result */ }
```

`DexAggregator` overrides this method. Existing implementations/callers stay
compiled by using the default. The Aave adapter's legacy `RouteCalculator`
trait/object will need the same method or a new trait object during the Aave
integration phase.

Context contains only what is not already in the route request:

```rust
struct RfqContext {
    deadline: /* overall wait deadline; exact type may be Instant or UNIX time */,
    target_block_ts: u64,
}
```

The following come from existing inputs rather than separate duplicated fields:

- `taker` / `DexRouter`: `RfqConfig.taker`;
- `receiver`: `request.recipient`;
- `token_in`: `request.input_asset`;
- `amount_in`: `request.input_amount`;
- outputs: `request.output_asset` and the configured wrapped native token.

## 4. Candidate flow

1. Compute `local_original` using the existing public, synchronous
   `DexAggregator::compute_liquidation_route` entry
   (`src/aggregator.rs`, currently around line 919). It uses the original
   `input_amount` / `target_output_amount`, does not downgrade, and returns
   `RouteError::InsufficientOutput` when it cannot cover the target.
   Do **not** modify `calculate_optimal_route` for this purpose.
2. In parallel, ask the RFQ provider for exactly one quote at the original
   amount.
3. Wait until the supplied `deadline` (`timeout_at`), then abort the outstanding
   RFQ task. Quote timeout/failure must never fail the local candidate.
4. Hard feasibility gate on RFQ:

   ```text
   buy[output_asset] >= target_output_amount
   ```

   WETH profit cannot cover a debt-asset shortfall.
5. If both local and RFQ candidates are available, compare their absolute net
   profit under the same accounting (see §6). Never compare unit price alone.
6. If neither candidate is available at the original amount, run the existing
   local optimizer/downgrade path as fallback. RFQ is not retried at downgraded
   sizes.
7. Return all information for logs and execution:

```rust
struct RouteDecision {
    local_original: Option<LocalCandidate>,
    rfq: Option<BebopRfqPlan>,
    selected: Option<ExecutionPlan>,
    fallback_local: Option<RouteOptimizationResult>, // only when both originals fail
    comparison: Option<CandidateComparison>,
}
```

`local_original` needs to be converted from `LiquidationResult` to the
executable route representation. Reuse the existing `build_swap_routes` logic
via a helper instead of duplicating or leaving `LiquidationResult` as if it were
an executable plan.

## 5. Concurrency details

A local route calculation is CPU-bound synchronous work, while the quote is
network I/O.

- First acquire the state read lock, build/own a snapshot of only the pools
  needed for this request, then release the guard.
- Spawn the RFQ HTTP task with an `Arc<dyn RfqProvider>` and an owned request so
  it is `'static`.
- Run local calculations without holding the state guard. On a multi-thread
  Tokio runtime, ordinary synchronous local work can overlap the spawned I/O; on
  a current-thread runtime use `block_in_place` or `spawn_blocking`. Do not rely
  on runtime flavor accidentally.
- Wait with `timeout_at(deadline, handle)`. On timeout call `abort()` and await
  the handle if needed. On outer cancellation, drop/abort the RFQ task too.
- A late quote, provider error, or malformed quote returns `None` for the RFQ
  candidate; the local result still proceeds.

Only one RFQ request per opportunity, at the original amount. No RFQ calls inside
the binary/ternary search loops.

## 6. Profit and gas comparison

Current shared types:

- `AggregatedSwapRoutes.estimated_output_usd` is the WETH profit value before gas
  subtraction (gross output value), not a net field.
- `AggregatedSwapRoutes.estimated_gas` is the sum of route `SplitResult.gas_estimate`
  values. It does not include the 21,000 transaction intrinsic cost or the
  liquidation/flash-loan base overhead.
- `LiquidationResult.net_profit_usd` already subtracts its internal gas cost;
  do not subtract the same gas twice if using that field.

Required common formula:

```text
local_gross_usd = routes.estimated_output_usd
local_net_usd   = local_gross_usd - local_gas_cost_usd

rfq_debt_surplus = max(buy[output_asset] - target_output_amount, 0)
rfq_gross_usd    = usd(rfq_debt_surplus) + usd(buy[WETH])
rfq_net_usd      = rfq_gross_usd - rfq_gas_cost_usd - explicit_fees_usd
```

- Do not subtract `target_output_amount` twice.
- Compare net values with the same prices, gas price, and fee treatment.
- Include any Bebop partner/API/explicit transfer fee in the RFQ cost if it is
  not already netted out of `buy`.
- If `output_asset == WETH`, deduplicate the output set: do not request or count
  `[WETH, WETH]` as two outputs.
- The RFQ hard gate is still `buy[debt] >= target_output_amount`; profit cannot
  replace a debt shortfall.
- `target_output_amount` should represent the actual repay requirement for the
  request (including the relevant flash-loan premium/fee where applicable).

Gas normalization must be explicit:

- Bebop's quote `tx.gas` may include the 21,000 intrinsic cost and calldata
  cost; local estimates do not. Subtracting 21,000 alone is only correct if the
  estimator definitions actually match for calldata.
- Choose one accounting convention (embedded-route incremental gas or full
  transaction gas) and apply it to both sides.
- Aave's common liquidation base gas (`BASE_LIQUIDATION_GAS`, flash-loan and
  LiquidationCall overhead) must be added to both or excluded from both.
- The large signed-order calldata can be material to gas; do not ignore it when
  deciding the winner.

## 7. Quote validation (minimum)

Decode only to validate; execute the provider's original signed bytes.

1. `expiry > target_block_ts + safety margin`.
2. Decode `tx.data`; do not mutate and re-encode signed order fields.
3. `taker == config.taker`.
4. `receiver == request.recipient` (and receiver is non-zero).
5. Sell amount and token exactly equal `(input_asset, input_amount)`.
6. Buy token set equals `{output_asset, wrapped_native}` after deduplication.
7. Buy amounts match the quote JSON/response numbers exactly.
8. `tx.to` and `approval_target` are in configured whitelists; never arbitrary
   provider-supplied addresses.
9. Chain id matches.
10. Expiry, maker nonces/signatures and flags are preserved verbatim in the
    raw order payload. Do not assume a maker is always an EOA; EIP-1271 was
    observed in the real Bebop transaction.

Additional checks: reject zero/duplicate tokens, wrong decimals implicitly via
raw units, unexpected extra buy tokens, and plans whose receiver is a zero/zero
address. Treat the provider response as untrusted input.

## 8. Configuration and provider integration

Add an optional `RfqConfig` to `DexAggregatorConfig`, or add a constructor that
accepts an injected provider; a trait object is not serializable/cloneable, so
provider construction should happen when `DexAggregator::from_config` builds the
instance.

Configuration scope:

- enabled flag;
- provider kind (initially Bebop);
- API endpoint / credentials (not secret in code);
- `taker` (DexRouter);
- settlement whitelist;
- approval-target whitelist;
- request timeout / comparison margin;
- expiry safety margin.

`DexAggregator` gets `Option<Arc<dyn RfqProvider>>`. With no provider (or RFQ
disabled), the new method must behave like the old local-only path.

Suggested provider interface:

```rust
#[async_trait]
trait RfqProvider: Send + Sync {
    fn provider_id(&self) -> &'static str;
    async fn quote(&self, request: RfqQuoteRequest) -> anyhow::Result<RfqQuote>;
}
```

No long-lived quote cache: quotes are signed, maker-nonce-bound and short-lived.
A quote invalidated by settlement must not be reused; on a missed block,
re-quote only for a new opportunity.

## 9. Bebop specifics learned from the observed transaction

- Settlement: `BebopSettlement` at
  `0xbbbbbBB520d69a9775E85b458C58c648259FAD5F` on Ethereum.
- Taker execution entry:
  `swapAggregate(Order.Aggregate, MakerSignature[], uint256)`.
- This is Bebop RFQ, **not** the on-chain `BopAMM` propAMM product.
- The observed signed order had a single taker token and two maker tokens
  (`USDC`, `WETH`); the maker tokens are directly transferred to `receiver` by
  settlement. That is why a single RFQ call can directly return both assets.
- Bebop's order is one-to-many/aggregate; do not assume exactly one maker. Sum
  outputs across makers and validate the aggregate token set/amounts.
- Preserve `filledTakerAmount` semantics (0 means the order's full amount in the
  observed flow); reject unintended partial fills.
- `receiver` should normally be the liquidation contract so both outputs arrive
  there; `DexRouter` remains the taker/msg.sender that calls settlement.
- The provider's quote API may or may not expose a multi-output aggregate order
  with a contract taker. This must be confirmed before implementation; we cannot
  fabricate a maker-signed order from a single-output quote.

## 10. Downstream boundaries (not implemented in this phase)

For completeness, the later execution work must include:

- A new `DexRouter` RFQ branch/entry and whitelist enforcement;
- Approving the input token from `DexRouter` to BebopSettlement before the call;
- Setting `order.receiver` to `LiquidationV9` (via `RouteRequest.recipient`) and
  measuring the debt-asset delta;
- Handling the directly delivered WETH in `LiquidationV9`: current logic only
  processes surplus of the debt asset through `profitToEthRoute`; WETH received
  directly from the RFQ order must be unwrapped/accounted into ETH profit;
- Executor consuming `ExecutionPlan` instead of assuming `AggregatedSwapRoutes`,
  and using RFQ output/gas figures for profit and builder bid calculation;
- Updating the Aave compatibility adapter's `RouteCalculator` trait object so the
  new method is reachable.

## 11. Tests before code lands

- Mock `RfqProvider` tests: RFQ wins, local wins, only one valid, timeout,
  provider error, malformed/expired quote, debt shortfall, duplicate WETH output.
- Profit/gas comparison tests covering gross-vs-net and no-double-subtraction.
- Bebop payload decoder/validator tests using an observed transaction fixture;
  no live API calls in unit tests.
- Concurrency/timeout cancellation tests.
- No RFQ call at reduced/downgraded sizes.
- No live signed quote replay across different taker addresses or expired blocks;
  fork tests need a fresh quote for the test taker.

## 12. Open questions that must be answered before implementation

1. Bebop `/quote` multi-buy parameter form and `limit_amount` semantics.
2. Whether the current `DexRouter.swap` can execute RFQ, or a new entry is
   required; who approves the input token and from which contract balance.
3. Final choice of `receiver` (recommended: `LiquidationV9` via
   `RouteRequest.recipient`).
4. Exact `tx.to` / `approvalTarget` whitelist addresses.
5. API key and risk policy for contract takers such as `DexRouter`.
6. Typical quote expiry and authoritative source of `target_block_ts`.
