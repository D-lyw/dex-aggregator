# Route cause analysis

Analyzed 33 non-outlier losing cases (skipped 11 outliers <= -2000.0 bps; 8 ties/better).
Dominant cause counts: {"in_index_path_not_selected": 23, "pool_missing_supported": 8, "unsupported_protocol": 1, "in_index_outside_graph": 1}
Average cause weight %: {"in_index_path_not_selected": 57.71, "in_index_outside_graph": 4.62, "pool_sync_skipped": 5.79, "unsupported_protocol": 12.73, "pool_missing_supported": 19.15}

| Case | Gap bps | Provider | In-index path not selected % | In-index outside 3-hop/bridge graph % | Missing supported pool % | Unsupported protocol % | Sync skipped % | Dominant cause | Unsupported labels | Missing labels |
|---|---:|---|---:|---:|---:|---:|---:|---|---|---|
| Direct Balancer: wstETH -> AAVE (1000 wstETH) | -425.3 | kyber | 56.2% | 4.0% | 4.0% | 24.8% | 11.0% | in_index_path_not_selected | lidox1,ringswapx1 | ekubo-v3x1,curve-stable-plainx2 |
| Real World: Mega AAVE Route (11.1k AAVE -> USDC) | -258.0 | kyber | 68.5% | 7.3% | 0.0% | 11.0% | 13.2% | in_index_path_not_selected | dollarstorex1 |  |
| Mega USDT -> WBTC (5M USDT) | -235.9 | kyber | 55.6% | 0.0% | 6.4% | 24.5% | 13.5% | in_index_path_not_selected | dollarstorex1,ringswapx1 | native-v2/fluid-dex-t1x1,pmm-2/jolt-propx2,pmm-2/aero-c |
| Mega cbBTC -> USDC (30 cbBTC) | -233.6 | kyber | 87.0% | 0.9% | 0.0% | 1.4% | 10.7% | in_index_path_not_selected | titan-propx1 |  |
| RocketPool WETH -> rETH (100 WETH) | -225.2 | velora | 8.0% | 12.0% | 80.0% | 0.0% | 0.0% | pool_missing_supported |  | ekubov3x3,uniswapv4x1 |
| Mega WETH -> USDC (Large: 5000 WETH) | -177.2 | kyber | 39.5% | 3.1% | 25.9% | 15.6% | 15.9% | in_index_path_not_selected | dollarstorex1 | pmm-2/uniswapv3x3,native-v2/uniswap-v4-stable-stablex1 |
| Mega AAVE -> WETH (Large: 3000 AAVE) | -111.2 | kyber | 75.4% | 0.0% | 0.0% | 16.6% | 8.0% | in_index_path_not_selected | titan-propx2,wilbrr-propx1 |  |
| Mega USDT -> WETH (3.5M USDT) | -109.7 | kyber | 68.6% | 0.0% | 3.6% | 26.4% | 1.5% | in_index_path_not_selected | wilbrr-propx1,dollarstorex1 | pmm-2/jolt-propx1,pmm-2/aero-clx1 |
| Replay Case: USDT -> WETH @24786118 (2862476.081 | -90.4 | velora | 85.6% | 0.0% | 2.0% | 4.0% | 8.4% | in_index_path_not_selected | nativex2 | uniswapv4-stableswapx2 |
| Mega LINK -> USDC (100k LINK) | -88.8 | kyber | 50.9% | 0.0% | 0.0% | 46.9% | 2.2% | in_index_path_not_selected | pmm-2x3,dollarstorex1 |  |
| Mega DAI -> WETH (2M DAI) | -82.3 | velora | 90.0% | 0.0% | 0.0% | 0.0% | 10.0% | in_index_path_not_selected |  |  |
| Mega SKY+AMM USDS -> WETH (1.5M USDS) | -71.3 | velora | 94.0% | 0.0% | 0.0% | 0.0% | 6.0% | in_index_path_not_selected |  |  |
| Mega WBTC -> WETH (50 WBTC) | -71.1 | kyber | 67.1% | 14.8% | 1.1% | 13.0% | 3.9% | in_index_path_not_selected | pmm-2x3,wilbrr-propx1 | ekubo-v3x1 |
| AAVE -> WETH (Medium: 500 AAVE) | -44.6 | velora | 32.0% | 0.0% | 0.0% | 68.0% | 0.0% | unsupported_protocol | titanx2 |  |
| USDe -> WETH | -43.8 | velora | 33.2% | 0.0% | 41.6% | 24.0% | 1.1% | pool_missing_supported | titanx3 | ekubov3x1 |
| USDtb -> WETH | -37.0 | kyber | 38.7% | 0.0% | 25.7% | 35.6% | 0.0% | in_index_path_not_selected | titan-propx2 | ekubo-v3x2,uniswap-v4-fairflowx1 |
| cbBTC -> WETH (500k USD) | -31.6 | velora | 76.8% | 0.0% | 0.0% | 13.5% | 9.8% | in_index_path_not_selected | titanx5 |  |
| Mega SKY+AMM WETH -> USDS (~1M USD) | -16.6 | velora | 66.0% | 0.0% | 0.0% | 2.0% | 32.0% | in_index_path_not_selected | titanx1 |  |
| WETH -> USDC (Medium: 500 WETH) | -12.5 | velora | 48.0% | 10.3% | 0.0% | 7.7% | 34.0% | in_index_path_not_selected | titanx5 |  |
| GHO -> USDT | -3.1 | velora | 74.0% | 0.0% | 6.0% | 20.0% | 0.0% | in_index_path_not_selected | titanx1 | ekubov3x1 |
| USDe -> USDC | -2.7 | kyber | 40.3% | 0.0% | 43.5% | 16.1% | 0.0% | pool_missing_supported | dollarstorex1 | ekubo-v3x1,erc4626x1 |
| sUSDe -> USDT | -2.3 | velora | 32.0% | 0.0% | 68.0% | 0.0% | 0.0% | pool_missing_supported |  | susdex2,ekubov3x1 |
| Mega USDC -> USDT (Large: 15M USDC) | -1.6 | kyber | 36.1% | 0.0% | 51.4% | 12.5% | 0.0% | pool_missing_supported | dollarstorex1 | uniswap-v4-customx2 |
| sUSDe -> USDT (extra) | -1.1 | velora | 16.0% | 0.0% | 84.0% | 0.0% | 0.0% | pool_missing_supported |  | susdex2,ekubov3x1 |
| RLUSD -> USDC | -1.0 | velora | 0.0% | 100.0% | 0.0% | 0.0% | 0.0% | in_index_outside_graph |  |  |
| eUSDe -> USDC | -0.9 | kyber | 30.6% | 0.0% | 63.5% | 5.9% | 0.0% | pool_missing_supported | kaliber-propx1 | ekubo-v3x1 |
| Mega Split: USDC -> USDT (5M USDC) | -0.5 | kyber | 27.5% | 0.0% | 71.4% | 1.1% | 0.0% | pool_missing_supported | dollarstorex1 | uniswap-v4-customx2 |
| Mega SKY+AMM USDT -> USDS (1.5M USDT) | -0.3 | velora | 86.0% | 0.0% | 4.0% | 2.0% | 8.0% | in_index_path_not_selected | nativex1 | uniswapv4-stableswapx1 |
| USDC -> USDT (Medium: 2M USDC) | -0.1 | kyber | 48.7% | 0.0% | 45.8% | 5.5% | 0.0% | in_index_path_not_selected | dollarstorex1 | uniswap-v4-customx2 |
| Mega wstETH -> WETH (1500 wstETH) | -0.1 | velora | 72.0% | 0.0% | 4.0% | 22.0% | 2.0% | in_index_path_not_selected | wstethx1 | ekubov3x1,curvestablefactoryx1,curvestableplainx1 |
| Mega SKY+AMM USDS -> USDT (1.5M USDS) | -0.0 | kyber | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% | in_index_path_not_selected |  |  |
| sDAI -> DAI (50k sDAI) | -0.0 | velora | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% | in_index_path_not_selected |  |  |
| waEthWETH -> WETH (10 waEthWETH) | -0.0 | velora | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% | in_index_path_not_selected |  |  |

## Top external labels on analyzed cases
- titan: 66
- uniswapv3: 39
- metric-v1: 39
- uniswap-v4: 29
- jolt-prop: 25
- aero-cl: 19
- aerocl: 18
- uniswapv4: 17
- goliath-prop: 13
- fluiddex: 12
- fluid-dex-t1: 10
- metric-propamm/uniswap-v4: 9
- metric-propamm/jolt-prop: 9
- dollarstore: 9
- metric-propamm: 9
- ekubov3: 8
- kipseli-prop: 7
- litepsm: 7
- metric-propamm/uniswapv3: 7
- uniswap-v4-custom: 6
