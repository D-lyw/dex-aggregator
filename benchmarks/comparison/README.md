# External aggregator comparison

Compare the local **generic exact-in swap** path (`SwapCalculator::calculate_swap`)
against mainstream external DEX aggregators on the same 52 benchmark scenarios
and the same `(token_in, token_out, amount_in)` inputs.

This compares quoted outputs and gas, not executable calldata: external
aggregator routes use their own routers and cannot be executed through this
crate's `DexRouter`. For liquidation routes (`calculate_routes` with
`target_output_amount` / downgrade / profit-to-native), do not compare directly
against these exact-in quotes.

## Workflow

1. Produce local swap quotes (requires an Ethereum RPC; the full benchmark run
   also writes `swap_quotes.json`):

   ```bash
   MAINNET_RPC_URL=... BENCH_NAME=comparison_local just bench-routes warm
   # -> benchmarks/results/comparison_local/swap_quotes.json
   ```

   Or run the binary directly:

   ```bash
   cargo run --release --bin generate_verification_routes -- \
     --pool-index-path tests/fixtures/pool_index_1.json \
     --output /tmp/routes.json \
     --timing-report /tmp/timing_report.json \
     --swap-bench \
     --swap-quotes /tmp/swap_quotes.json \
     --rpc-url "$MAINNET_RPC_URL"
   ```

2. Query external aggregators with the same inputs and produce a comparison
   report:

   ```bash
   python3 benchmarks/comparison/scripts/compare_external.py \
     --local-quotes benchmarks/results/comparison_local/swap_quotes.json \
     --providers velora,kyber \
     --output benchmarks/comparison/results/comparison_local.json \
     --raw-dir benchmarks/comparison/results/raw_local
   ```

   Run the external queries immediately after the local run finishes so the
   snapshot block difference is as small as possible. The report records the
   local `stateHead`, optional RPC block before/after (`--rpc-url` HTTP
   endpoint), and provider block numbers where returned.

3. Inspect the summary and per-case details:

   ```bash
   cat benchmarks/comparison/results/comparison_local.md
   jq '.summary' benchmarks/comparison/results/comparison_local.json
   jq '.cases[] | select(.best.gross.oursVsBestBps < -20) |
     {name, local: .local.amountOutHuman, best: .best.gross}' \
     benchmarks/comparison/results/comparison_local.json
   ```

## Recorded baseline

`baselines/comparison_20270101_local.json` / `.md` (local state `snapshotBlock=26755848`,
`stateHead=26755848`; Velora returned block range `26755987..26755999`; Kyber did not
return a block number). Conditions are similar but **not block-identical**: the local
AMM sync took ~25 minutes, so external quotes were fetched ~140 blocks later; treat
differences below ~50 bps as noisy until a closer-block run is available.

- 52/52 generic swap cases had successful local routes and successful Velora + Kyber
  quotes (10 Velora responses were HTTP 400 `ESTIMATED_LOSS_GREATER_THAN_MAX_IMPACT`
  with a valid `priceRoute` in the body; the adapter keeps these as soft quotes and
  records the warning).
- Versus best external gross output: 1 win / 15 ties (within 1 bp) / 36 losses,
  median -40.4 bps, p90 0 bps.
- Versus each provider median: Velora -39.9 bps, Kyber -37.4 bps.
- 22/52 cases were within 5 bps of the best external output; 25 cases within 100 bps.
- **11 severe outliers** (`< -2000 bps`) concentrated in rsETH / ezETH / osETH / rETH /
  weETH and extreme wstETH cases, where local output is near zero or far below
  external. These are liquidity/state/pool-coverage anomalies (e.g. local rsETH
  routes only through one small pool; external routes through wide on-chain venues),
  not ordinary route-quality differences. Investigate `PoolIndex` coverage and
  AMM state sync for those assets before optimizing the router.
- Routes with moderate losses (roughly -100 to -500 bps: wstETH→AAVE, AAVE→USDC,
  USDT→WBTC, cbBTC→USDC, WETH→USDC large) are the candidates for aggregator logic
  / split-optimization comparisons once the outliers are explained.

## Providers

| Provider | Key required | Env | Notes |
|---|---|---|---|
| `velora` (ParaSwap) | no | `VELORA_API_URL` (optional) | `/prices`, side=SELL; returns `blockNumber`; no integrator fee |
| `kyber` | no | `KYBER_API_URL`, `KYBER_CLIENT_ID` | Aggregator `/ethereum/api/v1/routes`; set `x-client-id` to your app name; public rate limit ~3 rps |
| `1inch` | yes | `ONEINCH_API_KEY`, `ONEINCH_API_URL` | Swap API v6.0 `/quote`; default base `https://api.1inch.com` |
| `0x` | yes | `ZEROX_API_KEY`, `ZEROX_API_URL` | `/swap/allowance-holder/price` with `0x-version: v2`; may include RFQ liquidity |

Providers whose key is missing are reported as `disabled` in the report, not
treated as failures. API keys are read from the environment and are never
written to reports or raw response files.

## Metrics

For every case and provider the report stores:

- `amountOut` (raw integer), `amountOutHuman` (token decimals applied)
- `gas` and gas-adjusted net output, using the local pricing context
  (`gasPriceWei`, `nativeTokenPriceUsd`, `outputPriceUsd`)
- `grossBpsOursVsProvider = (ours - provider) / provider * 10000`
  (positive means our output is higher)
- `netBpsOursVsProvider` with the same formula on gas-adjusted output
- `blockNumber` (when the provider exposes it) and request latency
- optional raw provider response in `--raw-dir`

Aggregate sections report per-provider wins/ties/losses (tie threshold default
1 bps, configurable via `--tie-bps`), bps distributions (mean/median/min/max/p10/p90),
and `oursVsBestGross` / `oursVsBestNet` against the best successful provider
per case.

## Fairness and limitations

- **Blocks/state**: external APIs quote against their latest state; the local
  snapshot comes from a multi-minute AMM sync. Treat small bps differences as
  noise unless blocks are close; large differences should be re-checked from
  `blockNumber`/`raw` details.
- **Liquidity coverage**: the local engine only routes through pools in the
  configured `PoolIndex` (507 pools in `tests/fixtures/pool_index_1.json`) and
  supported protocols; external aggregators see wider liquidity and may include
  RFQ/market-maker liquidity (especially 0x; Kyber V1 routes also advertise RFQ).
- **Fees/slippage**: quote endpoints are called without integrator fees; slippage
  parameters are not used for comparison (expected output is compared, not
  `minAmountOut`).
- **Gas**: external `gas` estimates differ in methodology; net comparison uses
  a common gas price/ETH price and should be read as indicative.
- **Execution**: this is a quote-quality comparison; it does not prove on-chain
  execution equivalence. Use the fork `DexRouter` validation for local
  executability.


## Route cause analysis

Run `analyze_route_causes.py` after `compare_external.py` with `--raw-dir` populated:

```bash
python3 benchmarks/comparison/scripts/analyze_route_causes.py \
  --comparison benchmarks/comparison/results/comparison_20270101_local.json \
  --local-quotes benchmarks/results/comparison_local_20270101/swap_quotes.json \
  --raw-dir benchmarks/comparison/results/raw_20270101_local \
  --pool-index tests/fixtures/pool_index_1.json \
  --sync-log benchmarks/results/comparison_local_20270101/run.log \
  --output benchmarks/comparison/results/route_cause_analysis.json
```

It parses the best external provider's raw route, resolves every external pool
against `tests/fixtures/pool_index_1.json` (address, V4 poolId prefix, or config/venue
aliases), weights route branches/flow by share of the order, and classifies each
flow into: `in_index_path_not_selected`, `in_index_outside_graph` (>3 hops or
non-bridge intermediate), `pool_missing_supported`, `pool_sync_skipped`, or
`unsupported_protocol`.

### Findings for the 2027-01-01 run (`baselines/route_cause_analysis_20270101.*`)

PropAMM venues are resolved by `(venue address / venue name, token pair)` against
PoolIndex, because external aggregators identify them by venue (Velora labels
them `titan` with `data.venue` + `poolIdentifiers: titan_<venue>`; Kyber uses
`0x<venue>_<tokenA>_<tokenB>` or `kipseli-prop_<tA>_<tB>`), not by our virtual
pool address.

Excluded 11 severe outliers (`<= -2000 bps`); analyzed 33 non-outlier losing
cases:

| Dominant cause | Cases | Avg flow weight |
|---|---:|---:|
| `in_index_path_not_selected` (pools indexed and within 3-hop bridge graph, local didn't select/split) | 23 | 57.7% |
| `pool_missing_supported` (protocol supported, pool/pair absent from PoolIndex) | 8 | 19.2% |
| `unsupported_protocol` (venue not supported/indexed: blockzen, wilbrr, dollarstore, pmm-2, ...) | 1 | 12.7% |
| `in_index_outside_graph` (>3 hops / non-bridge intermediate) | 1 | 4.6% |
| `pool_sync_skipped` (indexed but failed/skipped during AMM sync) | 0 | 5.8% |

**Important caveat for this run**: the benchmark constructed the aggregator,
ran the 104 cases within ~0.6 s, and exited before the Titan pAMM stream
subscribed/applied any snapshot (see `run.log`: stream auto-enabled at
07:38:32.457, first route at 07:38:32.572, process done at 07:38:33.197; no
"Connected to Titan"/"titan overrides applied" logs; zero PropAMM protocol ids
in the 52 local swap routes). Without the Titan stream, PropAMM pools fail
their `quote_is_fresh()` gate (`quote_slot/quote_block` absent or not equal to
`processed_head + 1`) and are dropped as `stale quote`. So the
`in_index_path_not_selected` share above is biased: part of it is PropAMM pools
being unprimed in this measurement, not search failure. Re-run after waiting
for the Titan stream (and realtime head) to become active before comparing.
