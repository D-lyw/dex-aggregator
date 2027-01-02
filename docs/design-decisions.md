# Design Decisions, Approximations, and Performance

This document records why the route engine is shaped the way it is, which approximations are intentional, how performance is measured, and what remains open for future work.

## 1. Core design invariants

These invariants are load-bearing correctness properties. Any optimization that changes them must be evaluated with an accuracy harness, not only a latency benchmark.

| # | Invariant | Where it lives | Why it matters |
|---|---|---|---|
| D1 | Probe ladder: 2% → 20% probe → 5% fallback defines `Full` / `Medium` depth tiers | `aggregator.rs::evaluate_paths` | Two cheap simulations reject dead/shallow paths; probe ratios are adaptive to amount |
| D2 | Deep-pool score (`effective_out`, depth-retention guard, `Medium >> 1`) | `evaluate_paths` | Prevents selecting shallow pools with high spot price that blow up on the full amount |
| D3 | Round-2 full simulation only for top-10 `Full`-tier candidates, re-ranked by gas-adjusted `net_output` | `evaluate_paths` | Full simulation is expensive; probes pre-filter candidates |
| D4 | Gas is estimated with amount-dependent protocol gas tables, not a constant | `types.rs`, `path_finder.rs` | Large trades use more gas on V3/Curve etc.; ranking must be gas-aware |
| D5 | Pool ordering: protocol priority, then `total_liquidity_usd` | `pool_index.rs` | Candidate order must not depend on hash-map iteration order |
| D6 | 10 bps tolerance prefers a preferred-protocol 1-hop path when net profit is within 10 bps | `aggregator.rs` | Slightly lower modeled profit can be better on-chain (execution reliability / gas) |
| D7 | 3-hop is conditional, not always on | `compute_route_cached` | Expands the search space only when the 2-hop result is thin or below target |
| D8 | Split uses shared-pool marginal accounting plus one-time `entry_cost` | `SplitOptimizer` | Multiple paths sharing a pool must not double-count the same liquidity |
| D9 | Single-path sanity fallback: an adopted split must beat the best single path's output | `compute_route_cached` | Discrete allocation can otherwise return a worse result than a single route |
| D10 | Tail reconciliation + final replay + conserved input (`settled_amount == amount_in` invariant) | `SplitOptimizer` | An optimizer's numbers must match what the router can execute |
| D11 | Binary search uses `FeasibilityOnly` with the same Step-1 pipeline as `Full`; final scale is always recomputed with `Full` | `calculate_optimal_route` | Avoids "binary says feasible, final Full fails" |
| D12 | Ternary uses `FastFeasibility` only as a direction estimate, caches evaluated points, and accepts only a `Full`-verified point with higher profit | `calculate_optimal_route` | Cheap probing with exact final acceptance; bounded runtime via early stops |

## 2. Intentional approximations and trade-offs

| Area | Approximation | Direction / consequence | Guardrail / status |
|---|---|---|---|
| Candidate recall | Top-10 full simulations (`max_full_sim = 10`) | Can miss a path ranked 11th by probes but better at full amount | Known accuracy gap; needs oracle before changing |
| 3-hop recall | Each leg capped at 10 pools; 6-hop total cap | Candidate set capped (for heavy pairs still thousands of paths) | Keeps combinatorial explosion bounded |
| Split granularity | 10 fixed chunk rounds `[2000,1500,1000×5,500×3]` bps, max 8 active paths, 5% minimum chunk | Greedy discrete allocation, usually conservative vs continuous optimum | Sanity fallback + conservation replay protect correctness |
| Protocol tolerance | 10 bps tolerance, preferred 1-hop substitution | Intentionally accepts up to ~10 bps modeled net loss for execution stability | Keeps execution reliability; raw output may be slightly lower |
| Binary precision | Fixed 8 iterations ≈ 1/256 (~0.4%) interval | Final downgraded scale may be slightly below the true maximum feasible scale | Deterministic latency; final `Full` recompute validates |
| Binary feasibility split shortcut | Skip split in `FeasibilityOnly` when single-path output already covers target | Saves split work in clearly-feasible probes; can flip `Ok/Err` only in a narrow boundary where the 10 bps tolerance selects an alternative 1-hop whose output dips below target *and* split would have won | Accepted trade-off (documented; binary ignores probe payload; final route always `Full`) |
| Ternary profit search | Assumes unimodal profit in the searched range `[target/100, target]`; `FastFeasibility` estimate; early stops (180 ms, 3 no-improve rounds, 20 bps width) | Heuristic; may stop short of a non-unimodal global optimum | Final point `Full`-verified and accepted only if profit improves |
| Evaluation score scale | Gas is charged at full `amount_in` while the probe score is ~20% amount | Gas may dominate score for small amounts / high gas; less relevant for large liquidation sizes | Low-priority refinement |
| `use_split` threshold | Computed independently in several places (initial Full, binary mid, ternary point, Step2 surplus) using USD value ≥ 200k; generic swap uses the input amount USD value (or explicit `use_split`) | Same decimal USD test, different basis (target/surplus vs input) | Consistency is by convention, not a shared helper; each entry uses the amount it optimizes |
| Generic swap `min_output_amount` | Hard threshold check after the single `Full` pass; failure returns `InsufficientOutput`, never rescales input | Caller controls the traded size; no liquidation target to satisfy across legs | Error carries `max_output` so the caller can decide whether to retry smaller; no hidden downgrade |
| Generic swap split trigger | `use_split: Some(bool)` overrides; `None` splits when input USD value ≥ `split_routing_threshold_usd` | Unlike liquidation (target/surplus USD), the input is the only known size; split engages purely on trade size | Caller can force split on/off for small or unpriced tokens (`input_token_price_usd` may be inaccurate) |
| Generic swap snapshot scope | Snapshot only pools discovered for `(input, output)`; same-asset skips snapshot entirely | Smaller clone and faster small swaps; no `profit_to_native` pair needed | Falls back to full state clone if any discovered pool is missing, same as liquidation |
| Generic swap gas ranking | Gas converted to output-token units via `gas_price * native_price / output_price`; multiplier is `0` if output price is missing/invalid | Unpriced output makes gas cost ignored rather than rejecting the route | Caller should supply `output_token_price_usd` when gas-aware ranking matters |
| Generic swap tolerance interaction | The 10 bps preferred-1-hop tolerance runs before the `min_output_amount` check | A tolerated 1-hop path can be up to ~10 bps below the best path, so a route that barely meets `min_output_amount` on the best path can fail with `InsufficientOutput` after tolerance substitution | Intentional consistency with liquidation ranking; caller can lower `min_output_amount` slightly or treat the error as a retry signal |
| Error sentinel | `-1.0` represents failed profit estimate in ternary points | Profit is otherwise non-negative, so distinguishable | Readability/robustness concern only |
| Snapshot fallback | Missing pools → full `state_guard.clone()` | Correct but slower; silently falls back | Observability gap (warn/counter could be added) |
| Topology cache | Assumes `PoolIndex` is immutable after startup | Safe today (no reload path); future hot-reload must add index epoch invalidation | Verified in `design.md`; cache key includes normalized pair and `include_3hop` |
| Tie determinism | Pair buckets sort by `(priority, liquidity_usd desc, pool address asc)` | Address tie-break makes equal priority/liquidity ordering independent of `HashMap` iteration order | Implemented (`sort_pools_by_priority_and_liquidity`); unit-tested for tied pools |

## 3. Performance baseline

Measured with the bundled `generate_verification_routes` scenarios (52 cases, release build) on an Ethereum mainnet snapshot, using snapshot-time token prices. Numbers are single-run wall-clock sums of per-case `calc_time`; treat them as indicative, not contractual.

| Metric | Without topology cache | With warm topology cache |
|---|---:|---:|
| Successful / failed cases | 50 / 2 | 50 / 2 |
| Total duration (52 cases) | 687 ms | **389 ms** |
| Average successful case | 12.0 ms | 6.7 ms |
| p50 / p95 / max successful | 7 / 32 / 141 ms | 2 / 21 / 92 ms |
| `snapshot` time (sum) | 155.3 ms | **14.6 ms** |
| `discover` time (sum) | 132.7 ms | **0 ms** (all cache hits) |
| Binary search cases | 13 | 13 |
| Total path simulations | 117,618 | 113,701 |
| Split calls | 75 | 75 |
| Topology cache hits / misses | — | 181 / 0 |

Breakdown of the warm-cache run:

| Category | Cases | Sum | Average | Max |
|---|---:|---:|---:|---:|
| Small, non-downgraded | 11 | 4 ms | 0.4 ms | 1 ms |
| Large, direct (no binary) | 27 | 112 ms | 4.1 ms | 21 ms |
| Triggered binary search | 13 | 268 ms | 20.6 ms | 92 ms |
| Final `downgraded = true` | 12 | 220 ms | 18.3 ms | 92 ms |

Interpretation:

- Small / normal swaps are dominated by fixed per-request snapshot and discovery work; with the instance topology cache they drop to sub-millisecond route time.
- Large direct splits are cheap (split cost typically 0.5–4 ms).
- Extreme latency concentrates in the binary-search path: 13 binary cases account for ~69% of total, and the three slowest cases (92 / 58 / 47 ms) all ran 8-round binary search. Inside those cases the remaining cost is repeated path evaluation (especially 3-hop candidate sets) and split optimization during `FeasibilityOnly` probes.

Generic swap baseline (2027-01-01, snapshot block 26755085, warm topology cache, release build, 52 scenarios through `calculate_swap`):

| Metric | Value |
|---|---:|
| Success / failure | 52 / 0 |
| Total duration | 82 ms (avg 1.6 ms, p50 1 ms, p95 4 ms, max 13 ms) |
| Snapshot / evaluate / split (sum) | 7.3 ms / 48.4 ms / 49.7 ms |
| Cases above 200k USD split threshold | 38 |
| Binary / ternary phases | 0 (generic swap never runs downgrade search) |

The swap baseline shares snapshot block 26755085 with the current combined
report in `benchmarks/baselines/timing_report_20270101_warm.json`; its
liquidation total on that block is 562 ms, so do not mix it with the earlier
26750213 baseline (389 ms). The two biggest swap costs are candidate evaluation
and split optimization at large amounts; the slowest swap is
`Extreme Mega wstETH -> WETH (100k)` at 13 ms (11.2 ms split).

### Measurement notes

- `snapshot` and `discover` timers are inclusive and overlap with downstream phases; `evaluate` / `split` accumulate across all compute modes within a request.
- Topology cache hits/misses are reported separately (`topo_hits` / `topo_misses` in the timing log and `topology_cache_*` in JSON).
- Benchmark prices were refreshed to the snapshot block's historical market values; the two remaining failing scenarios are a fixed-target replay case that is genuinely short by ~5% and an `ezETH` data/coverage failure unrelated to pricing.
- A `--warmup-cache` pass models a long-running process that has already served the relevant pairs (analogous to a startup precompute pass over potential users).
- The warm-cache report is stored at `benchmarks/baselines/timing_report_v3_warm.json`; use `benchmarks/scripts/summarize_timing.py` / `compare_timing.py` for new runs.

## 4. Known limitations and future work

### Accuracy measurement (next foundational step)

Add an oracle harness that runs the same requests twice on one snapshot: default parameters versus a reference configuration (`max_full_sim` unbounded, larger per-leg caps, 16 binary rounds, finer split grid). Report `output_gap_bp`, `profit_gap_bp`, `target_gap_bp`, `route_flip_rate`, and `detection_miss`. Any search-space optimization (below) should be gated on `detection_miss == 0` and agreed gap bounds.

### Candidate performance directions

1. **Binary candidate reuse with boundary fallback**: reuse the initial evaluation's candidate set across binary rounds; fall back to full evaluation when the probe is within a small relative distance of target. Requires oracle validation.
2. **Upper-bound pruning for 3-hop candidates**: compute a fee-adjusted marginal-price product upper bound before probe simulation; prune paths whose upper bound cannot beat the current best. Must prove bounds and falls back for non-CFMM pools.
3. **Closed-form / interpolation search for binary**: for pure constant-product paths, output is a fractional function of input; a closed-form inverse or secant interpolation can tighten bounds and cut 8 rounds to ~3–5, with final `Full` verification.
4. **Parameterization (`SearchTuning`)**: move hard-coded constants (`max_full_sim = 10`, candidate caps, chunk schedule, binary rounds, ternary limits, tolerance) into a configurable defaults-preserving struct to support oracle/reference runs.
5. **State freshness metrics**: expose snapshot block / state sync lag per request (local-state staleness is an accuracy ceiling independent of routing heuristics).

### Non-goals

- Global continuous optimization across the whole graph (current design follows the common candidate-generation → allocation → net-of-gas ranking paradigm, not a full convex solver).
- Arbitrary multi-hop beyond the configured 3-hop bridge structure.
- Generating `PoolIndex` or executing/broadcasting swaps.
