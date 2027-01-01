# Route Calculation Pipeline

This document walks through what happens inside one `calculate_routes` call, from the initial state snapshot to the final `SwapRoute` pair. The public request/response contract is in [`contracts.md`](contracts.md); architectural context is in [`design.md`](design.md).

## 1. End-to-end flow

```mermaid
flowchart TD
    A["calculate_routes(request)"] --> B["Snapshot relevant AMM state<br/>(input/output + output/WETH, 3-hop pools)"]
    B --> C["calculate_optimal_route"]
    C --> D["Initial Full compute<br/>compute_liquidation_route_internal(Full)"]
    D -->|Ok| E{"net_profit margin >=<br/>(incentive - 1) * 0.75 ?"}
    D -->|InsufficientOutput| F["Scenario 1: binary scale downgrade<br/>8 rounds of FeasibilityOnly"]
    D -->|other error| Z["Return error"]
    F -->|no feasible scale| Z
    F -->|feasible left found| G["Full recompute at left scale<br/>is_downgraded = true"]
    G --> E
    E -->|yes| H["build_swap_routes"]
    E -->|no| I["Scenario 2: ternary profit search<br/>FastFeasibility estimates"]
    I --> H
    H --> J["RouteOptimizationResult"]
```

Path discovery, evaluation, and split optimization are shared between the initial call, the final Full recomputation, and each binary/ternary search probe. They are described first.

## 2. Path discovery: `discover_paths`

`DexAggregator::discover_paths(token_in, token_out, include_3hop)` performs pure graph traversal over `PoolIndex`. It never reads AMM state, prices, or amounts.

```mermaid
flowchart LR
    START["discover_paths(token_in, token_out, include_3hop)"] --> DIRECT["1-hop: find_direct_paths<br/>up to 128 pools per leg<br/>+ ERC4626 wrap/unwrap expansion"]
    START --> BRIDGE["2-hop: find_bridge_paths<br/>token_in -> bridge -> token_out<br/>10 pools per leg, bridge_tokens list"]
    START --> HOP3{"include_3hop ?"}
    HOP3 -->|yes| THREE["3-hop: find_3hop_paths<br/>token_in -> bridge1 -> bridge2 -> token_out<br/>ordered bridge pairs, 10 pools per leg"]
    HOP3 -->|no| SKIP["skip"]
    DIRECT --> MERGE["Concatenate in order:<br/>direct, bridge, 3-hop"]
    BRIDGE --> MERGE
    THREE --> MERGE
    SKIP --> MERGE
    MERGE --> DEDUP["Deduplicate by hop key sequence:<br/>(pool.address, token_in_original, token_out_original)"]
    DEDUP --> CACHE["TopologyCache (instance LRU, 256)<br/>key: normalized pair + include_3hop"]
    CACHE --> OUT["Arc&lt;[SwapPath]&gt; (public API returns Vec)"]
```

### 2.1 SwapHop construction

Each hop carries normalized and original token addresses:

```rust
SwapHop {
    pool: Arc<PoolInfo>,
    token_in: Address,           // normalized
    token_out: Address,          // normalized
    zero_for_one: bool,          // based on token index in pool, not address order
    token_in_original: Address,  // actual pool token address used by simulate_swap
    token_out_original: Address,
}
```

Normalization maps native ETH aliases (zero address / `0xEeee...` / configured `native_aliases`) to the wrapped native token. `zero_for_one` is derived from `TokenInfo.index` ordering (`in_info.index < out_info.index`) rather than numeric address comparison, because some protocols (for example SKY LitePsmWrapper) rely on semantic token order.

### 2.2 Leg expansion and ERC4626

`find_leg_paths(src, dst, limit)` returns `Vec<Vec<SwapHop>>`, supporting four cases:

| Case | Sequence |
|---|---|
| A | direct pool `src -> dst` |
| B | `src (asset) -> src vault` (deposit hop) then `vault -> dst` pool |
| C | `src -> dst vault` pool then `dst vault -> dst (asset)` (redeem hop) |
| D | `src asset -> src vault -> dst vault -> dst asset` |

ERC4626 maps (`asset -> vaults`, `vault -> asset`) are derived once from `PoolIndex` when `DirectPoolFinder` is created. A "direct" path can therefore contain more than one `SwapHop` when ERC4626 wrap/unwrap hops are involved.

### 2.3 Limits

| Constant | Value | Applies to |
|---|---:|---|
| `MAX_DIRECT_POOLS` | 128 | pools per lookup in direct legs |
| `MAX_BRIDGE_LEG_POOLS` | 10 | pools per leg in bridge / 3-hop paths |
| `MAX_PATH_HOPS` | 6 | combined hop count for bridge and 3-hop paths |
| `bridge_tokens` | config | tokens eligible as intermediate hops |

Deduplication keeps the first occurrence of an identical `(pool, token_in_original, token_out_original)` sequence, preserving the `direct → bridge → 3-hop` ordering.

Topology is cached per `DexAggregator` instance; a cache miss computes the full traversal. Empty path lists are cached as well.

## 3. Path evaluation: `evaluate_paths`

`evaluate_paths(paths, amount_in, state, gas_to_token_multiplier, token_in_decimals, token_in_price_usd, skip_full_sim)` runs in two rounds.

### 3.1 Round 1: probes and scoring

Three probe amounts are derived from `amount_in`:

- `probe_s = max(amount_in / 50, 1)` — 2% probe
- `probe_l = max(amount_in / 5, 1)` — 20% probe
- `probe_m = max(amount_in / 20, 1)` — 5% fallback probe

For each candidate path (in parallel via Rayon):

1. Simulate `probe_s`; discard the path if the output is zero.
2. Simulate `probe_l`; if non-zero, the path gets `DepthTier::Full`.
3. If `probe_l` fails, simulate `probe_m`; if non-zero, the path gets `DepthTier::Medium`, otherwise discard.

Score:

```text
depth_ratio_guard = min(effective_out * probe_s, out_s * effective_probe)
score = effective_out * depth_ratio_guard / (out_s * effective_probe)
if Medium: score >>= 1
net_score = score - gas_cost
```

`gas_cost` is estimated for the full `amount_in` (not the probe amount) using `estimate_gas_with_amount(...) * gas_to_token_multiplier`.

Candidates are sorted by `net_score` descending.

### 3.2 Round 2: full-amount simulation of top candidates

Unless `skip_full_sim` is true (only in `FastFeasibility` mode), the first 10 `Full`-tier candidates are simulated at the full `amount_in`:

- `full_output` is stored;
- `net_output = full_output - gas_cost(full amount)`;
- `Medium` paths are never full-simulated at this stage.

Final ordering: paths with `full_output` come first, ordered by `net_output` descending; remaining paths follow in `net_score` order.

### 3.3 Smart 3-hop fallback

After the first evaluation without 3-hop paths, `compute_route_cached` decides whether to expand to 3-hop:

```text
need_3hop = !skip_full_sim
            && (full_tier_count < 3
                || (target_output_amount > 0 && best_output < target_output_amount))
```

If `need_3hop` is true, it discovers with `include_3hop=true`. Only when the path list grows does it re-evaluate the full set (direct + bridge + 3-hop) and replace the evaluated list.

## 4. Split optimization: `SplitOptimizer`

Split optimization is attempted when `use_split && !skip_full_sim`, subject to one feasibility exception described below.

### 4.1 Candidate selection

`select_candidates_for_shared_marginal`:

1. Take the global top `SHARED_MARGINAL_TOPK = 8` evaluated paths.
2. Add up to `SHARED_MARGINAL_MAX_CANDIDATES = 16` entries by first-hop pool diversity (best path for each new first-hop pool).
3. `SplitOptimizer` then deduplicates by pool address sequence and truncates to `candidate_limit = 12`.

### 4.2 Allocation loop

Parameters:

| Parameter | Default | Notes |
|---|---:|---|
| `max_splits` | 8 (config: `split_max_splits`) | maximum active paths |
| `min_chunk_bps` | 500 | 5% minimum chunk |
| chunk schedule (bps) | 2000, 1500, 1000, 1000, 1000, 1000, 1000, 500, 500, 500 | 10 fixed rounds summing to 100% |

Per round:

- If `remaining < min_chunk` and at least one path is active, fold the remainder into the largest allocation and stop.
- Compute `chunk = max(amount_in * bps / 10000, min_chunk).min(remaining)`.
- For each candidate (parallel):
  - skip new candidates once `active_count == max_splits` or `chunk < min_activation_chunk`;
  - compute `delta_out` with `simulate_shared_marginal(path, chunk, state, pool_usage)`;
  - `entry_cost` is charged only when the path is not yet active;
  - `mu = delta_out - entry_cost`;
  - keep the best `mu`.
- Apply the chosen chunk with `apply_shared_allocation`, which updates `pool_usage[(pool, token_in_original, token_out_original)]` by `chunk`.
- Stop early if no positive `mu` or committed output is zero.

### 4.3 Shared-pool marginal accounting

This is the core correctness mechanism for multi-path splits. For each hop:

```text
historical = pool_usage[key] + local_deltas[key]
out_with    = simulate_swap(historical + x)
out_without = (historical == 0) ? 0 : simulate_swap(historical)
marginal_out = out_with - out_without
```

Each path is therefore priced against the pool liquidity already consumed by other branches, instead of assuming independent quotes that would double-count the same pool liquidity. `apply_shared_allocation` uses the same formula but updates `pool_usage` directly during commit. The final splits are replayed in ascending allocation order to produce the reported outputs.

After the loop, any unallocated `remaining` is merged into the path with the largest allocation. During finalization, `settled_amount` is tracked; a mismatch with `amount_in` only logs a warning.

### 4.4 Sanity fallback and tolerance

- If the split result is non-empty and `split.total_amount_out > best_single_output`, the split result is returned.
- Otherwise the single best path wins. A 10 bps tolerance logic then prefers an alternative 1-hop path within the tolerance if a preferred protocol is available; `Medium`/non-1-hop paths remain unchanged.

### 4.5 Split during binary feasibility probes

`FeasibilityOnly` probes still use the same Step 1 pipeline so that the feasibility boundary matches the final `Full` evaluation. One exact shortcut applies:

```text
if mode == FeasibilityOnly
   && target_output_amount > 0
   && best_single_output >= target_output_amount
then skip split for this probe
```

Because the split result is only adopted when it exceeds the single-path output, and the binary search only consumes `Ok/Err` (the final route is always recomputed by a `Full` round), skipping split here cannot change the feasibility result, except in a very narrow boundary case where the 10 bps tolerance replaces the single-path output with a slightly lower-output alternative; this trade-off is documented in [`design-decisions.md`](design-decisions.md).

## 5. Liquidation two-step computation

`compute_liquidation_route_internal` computes two routes:

### Step 1: input asset → output asset

- If `input_asset == output_asset`, returns `SplitResult::identity(input_amount)`.
- Otherwise calls `compute_route_cached` with `use_split` and the requested compute mode.
- If `total_amount_out < target_output_amount`, returns `RouteError::InsufficientOutput { max_output, ... }` — this is what triggers binary downgrade.
- In `FeasibilityOnly`, returns the Step 1 result immediately.
- In `FastFeasibility`, estimates profit from the surplus using price ratios and gas, without Step 2.

### Step 2: surplus output asset → wrapped native

In `Full` mode:

- `surplus = step1.total_amount_out - target_output_amount`; zero surplus skips Step 2.
- If `output_asset == wrapped_native`, no swap is needed; surplus is already native.
- Otherwise `use_split_for_profit` is decided by `surplus_value_usd >= split_routing_threshold_usd`.
- **Reverse same-pool reuse**: when `input_asset == wrapped_native`, split is disabled for profit, Step 1 used a single 1-hop path, and `surplus_value_usd < threshold`, the reverse path `output_asset -> wrapped_native` is built on the same pool and simulated first. If it yields positive output, it is used directly (saves discovery and can benefit from warm on-chain storage).
- Otherwise Step 2 calls `compute_route_cached(output_asset, wrapped_native, surplus, target=0, ...)`; failure is swallowed into an empty profit route (with a warning unless suppressed by `ignored_tokens`).

Net profit:

```text
total_gas_used = gas(step1 splits) + gas(step2 splits)
net_profit_wei = max(weth_out - total_gas_used * gas_price, 0)
net_profit_usd = net_profit_wei / 1e18 * native_token_price_usd
```

`gas_to_output_multiplier` / `gas_to_weth_multiplier` convert gas price into output-token / WETH units using the request pricing context.

## 6. Compute modes

| Mode | `skip_full_sim` | Split | Step 2 | Used by |
|---|---|---|---|---|
| `Full` | false | yes (subject to threshold) | yes | initial attempt, final result, ternary final point, Step 2 |
| `FeasibilityOnly` | false | yes (with the single-covers-target shortcut) | no | binary search probes |
| `FastFeasibility` | true | no | no | ternary search probes |

`Full` returns the authoritative route; the other modes are decision helpers and their payload is not returned to the caller.

## 7. Optimal route orchestration: `calculate_optimal_route`

```mermaid
stateDiagram-v2
    [*] --> InitialFull
    InitialFull --> Done: Ok
    InitialFull --> Binary: Err InsufficientOutput
    InitialFull --> Failed: other Err
    Binary --> FinalFull: feasible scale found
    Binary --> Failed: no feasible scale
    FinalFull --> ProfitCheck
    Done --> ProfitCheck
    ProfitCheck --> Build: margin >= threshold
    ProfitCheck --> Ternary: margin < threshold
    Ternary --> Build
    Build --> [*]
```

### 7.1 Scenario 1: binary downgrade (size)

Triggered when the initial `Full` call fails with `RouteError::InsufficientOutput { max_output }`.

```text
right = min(max_output, original_target_output_amount)
min_scale = original_target_output_amount / 1000
left  = min(min_scale, right / 2)
if right == 0 -> log warning, return original error

for iter in 0..8:
    mid = (left + right) / 2
    input = original_input_amount * mid / original_target_output_amount
    use_split = usd_value(mid) >= split_routing_threshold_usd
    result = Full pipeline in FeasibilityOnly mode(mid, input, use_split)
    if Ok: left = mid; feasible = Some(mid)
    else:  right = mid

if feasible found:
    recompute Full at scale left
    is_downgraded = true
else:
    return original InsufficientOutput error
```

Properties: monotonic output makes `[0, max_output]` a valid upper bound; 8 iterations give ~1/256 (~0.4%) resolution; the final route always comes from a `Full` recomputation at the chosen scale (and its `?` propagates errors).

### 7.2 Scenario 2: ternary profit search (margin)

Runs only when Step 1 succeeded and `target_output_value_usd > 0` and:

```text
net_profit_usd / target_output_value_usd < (incentive_factor - 1.0) * 0.75
```

Search space is `[target / 100, target]` of the current (possibly already downgraded) target:

- up to 10 iterations;
- each iteration evaluates `m1 = left + (right-left)/3` and `m2 = right - (right-left)/3` using `FastFeasibility`;
- points are cached by amount (`eval_cache`) to avoid recomputation;
- early stops: 180 ms elapsed, 3 consecutive rounds without meaningful improvement (epsilon = `max(|best_profit|, 1) * 0.001`), interval width ≤ 20 bps, or (after downgrade) two negative-profit points from iteration 3 onward;
- final optimal point `(left + right) / 2` is always recomputed with `Full`; it replaces the current result only if `net_profit_usd` is strictly higher, and then `is_downgraded = true`.

`FastFeasibility` estimates profit by price ratio and skips Top-10 full simulation and split optimization, so it is only a direction estimator. Failed estimates return `-1.0` and are treated as infeasible in the ternary comparison.

## 8. Generic swap orchestration (`SwapCalculator`)

`SwapCalculator::calculate_swap` is a second, liquidation-free entry point sharing the same discovery, evaluation, split, and tolerance core:

```mermaid
flowchart LR
    REQ["calculate_swap(SwapRequest + pricing)"] --> SNAP["Snapshot state for<br/>(input_asset, output_asset)"]
    SNAP --> ROUTE["compute_route_for_swap<br/>Full mode: discover -> evaluate -> need_3hop -> split -> tolerance"]
    ROUTE --> CHECK{"total_amount_out >=<br/>min_output_amount ?"}
    CHECK -->|yes| BUILD["SwapRouteBuilder.build_with_min_out<br/>recipient / deadline / min_output_amount"]
    CHECK -->|no| ERR["RouteError::InsufficientOutput"]
    BUILD --> RES["SwapResult { route, amount_out, estimated_gas }"]
```

Differences from the liquidation entry:

| Aspect | Liquidation `calculate_routes` | Generic `calculate_swap` |
|---|---|---|
| Snapshot pairs | `(input, output)` and `(output, wrapped_native)` | `(input, output)` only |
| Route pipeline | Full / FeasibilityOnly / FastFeasibility modes | one `Full` route calculation |
| Target semantics | `target_output_amount` triggers `InsufficientOutput` → binary downgrade search | `min_output_amount` is a minimum-out threshold only; no downgrade |
| Profit search | ternary search when net margin is below threshold | none (`incentive_factor` not used) |
| Second leg | `profit_to_native` (surplus → wrapped native) | none |
| Split trigger | USD value of target / surplus / mid target >= threshold | `use_split` override, or input amount USD value >= threshold |
| `minAmountOut` | fixed 0 (enforced by liquidation contract) | caller supplies `min_output_amount` |
| `deadline` | `now + 900s` | caller supplies Unix seconds |
| Same-asset input/output | `SplitResult::identity` inside Step 1 | empty-step `SwapRoute`, `amount_out = input_amount`, gas 0 |
| Result | `AggregatedSwapRoutes` + downgrade info | single `SwapRoute` + simulated output + gas |

`calculate_swap` still records the same `RouteTimingStats` and emits the per-call `route_timing ... kind=swap` tracing event; there is no separate `calculate_swap_with_timing` method.

## 9. Building `SwapRoute`

`build_swap_routes` converts the two `SplitResult`s:

- `input_to_output`: built from the Step 1 result.
- `profit_to_native`: built from the Step 2 result.
- Gas estimates are summed per route and combined; `estimated_output` is the wrapped-native profit; `simulated_amount_out` is `input_to_output.total_amount_out`.
- Deadline is `now + 900` seconds at the time of the result build.

`SwapRouteBuilder::build`:

1. Sorts splits by `amount_in` ascending.
2. For each split, emits one `SwapStep` per hop.
3. The first hop of the largest (last) split uses `amount_in = 0`, meaning "use remaining token balance" on-chain; the first hop of every other split carries its allocated amount; all subsequent hops use `amount_in = 0` ("use previous step output").
4. `pool` is the protocol's execution pool address (`execution_pool_address()`, which differs from the state-space key for virtual sub-pool protocols such as Fermi).
5. Native token placeholders are mapped to `wrapped_native` in `token_in` / `token_out`.
6. `extraData` is protocol-specific (see [`contracts.md`](contracts.md#4-swaproute--dexrouter-abi)).
7. `min_amount_out = 0` for the liquidation entry (`build`); the generic swap entry uses `build_with_min_out` with the caller's `min_output_amount`.
8. `minAmountOut = 0`; liquidation contracts enforce repayment checks separately.

## 10. Timing instrumentation

Every calculation can be profiled with `RouteTimingStats` (see [`design.md`](design.md#9-observability)):

- phase nanoseconds: `snapshot`, `initial_full`, `binary`, `ternary`, `discover`, `evaluate`, `split`;
- counters: path simulations and hops, discovery calls / 3-hop calls / topology hits & misses, evaluation calls / candidates / probe & full simulations / 3-hop fallbacks, split calls / rounds / candidates / marginal evaluations / simulate counts, binary rounds & points, ternary rounds & points, and mode call counts.

Timers are inclusive per phase and may overlap (for example `binary` contains `evaluate` and `split` work); the topology cache makes `discover` near zero on repeated pairs.
