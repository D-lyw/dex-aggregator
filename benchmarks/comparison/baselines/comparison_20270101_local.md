local quotes: benchmarks/results/comparison_local_20270101/swap_quotes.json
local snapshotBlock=26755848 stateHead=26755848 | rpcBlock=None->None | cases=52

[velora] compared=52/52 wins/ties/losses=2/14/36 gross bps mean/median=-712.81/-39.87 net bps mean/median=-713.62/-39.61 latencyMs mean=1228.19
    provider blockNumber range: 26755987..26755999 (local stateHead=26755848)
[kyber] compared=52/52 wins/ties/losses=1/15/36 gross bps mean/median=-1809.25/-37.36 net bps mean/median=-1809.19/-34.98 latencyMs mean=920.89

vs best external gross: wins/ties/losses=1/15/36 bps={'n': 52, 'mean': -1823.03, 'median': -40.36, 'min': -9999.11, 'max': 19.48, 'p10': -8736.89, 'p90': 0.0}
vs best external net:   wins/ties/losses=1/16/35 bps={'n': 52, 'mean': -1823.19, 'median': -39.61, 'min': -10004.11, 'max': 19.39, 'p10': -8736.9, 'p90': 0.0}
