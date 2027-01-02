#!/usr/bin/env python3
"""Explain per-case output gaps by comparing local vs external route pools.

For each non-outlier underperforming case from a compare_external.py report:
- parse the best external provider's raw route
- resolve each external pool against the raw PoolIndex (address, V4 poolId
  prefix, or config/venue aliases)
- classify every route fragment by root cause:
    unsupported_protocol        venue/protocol not supported by this crate
    pool_missing_supported      protocol supported, pool absent from PoolIndex
    pool_sync_skipped           in PoolIndex but skipped/failed during sync
    in_index_outside_graph      all pools in index, but path is outside our
                                discovery limits (>3 hops or non-bridge intermediate)
    in_index_path_not_selected  all pools in index and path is within our
                                3-hop bridge graph, yet local route did not use it
- weight branches/flow edges by their share of the external order.

Outputs JSON + Markdown. Usage:
  python3 benchmarks/comparison/scripts/analyze_route_causes.py \
    --comparison benchmarks/comparison/results/comparison_20270101_local.json \
    --local-quotes benchmarks/results/comparison_local_20270101/swap_quotes.json \
    --raw-dir benchmarks/comparison/results/raw_20270101_local \
    --pool-index tests/fixtures/pool_index_1.json \
    --sync-log benchmarks/results/comparison_local_20270101/run.log \
    --output benchmarks/comparison/results/route_cause_analysis.json
"""

import argparse
import collections
import json
import re
import sys
from pathlib import Path

BRIDGE_TOKENS = {
    "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",  # WETH
    "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",  # USDC
    "0xdac17f958d2ee523a2206206994597c13d831ec7",  # USDT
    "0x6b175474e89094c44da98b954eedeac495271d0f",  # DAI
    "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599",  # WBTC
    "0x7f39c581f595b53c5cb19bd0b3f8da6c935e2ca0",  # wstETH
    "0x4c9edd5852cd905f086c759e8383e09bff1e68b3",  # USDe
    "0x0bfc9d54fc184518a81162f8f99c2eaca081202",  # waEthWETH
    "0xae78736cd615f374d3085123a210448e74fc6393",  # rETH
    "0x40d16fc0246ad3160ccc09b8d0d3a2cd28ae6c2f",  # GHO
    "0xf939e0a03fb07f59a73314e73794be0e57ac1b4e",  # crvUSD
}

MASK_UNSUPPORTED = 1
MASK_MISSING_SUPPORTED = 2
MASK_SYNC_SKIPPED = 4
MASK_OUTSIDE_GRAPH = 8

CAUSE_LABELS = {
    MASK_UNSUPPORTED: "unsupported_protocol",
    MASK_MISSING_SUPPORTED: "pool_missing_supported",
    MASK_SYNC_SKIPPED: "pool_sync_skipped",
    MASK_OUTSIDE_GRAPH: "in_index_outside_graph",
    0: "in_index_path_not_selected",
}


def mask_to_cause(mask):
    for bit, name in [
        (MASK_UNSUPPORTED, "unsupported_protocol"),
        (MASK_MISSING_SUPPORTED, "pool_missing_supported"),
        (MASK_SYNC_SKIPPED, "pool_sync_skipped"),
        (MASK_OUTSIDE_GRAPH, "in_index_outside_graph"),
    ]:
        if mask & bit:
            return name
    return "in_index_path_not_selected"


PROTOCOL_ID_NAMES = {
    1: "uniswap_v2/sushiswap_v2",
    2: "uniswap_v3/sushiswap_v3",
    3: "pancake_v3",
    4: "uniswap_v4",
    5: "curve",
    6: "balancer_v2",
    7: "balancer_v3",
    8: "fluid_dex",
    9: "ekubo",
    10: "erc4626",
    11: "aerodrome_v2",
    12: "metadex_slipstream_v3/aerodrome_slipstream",
    13: "sky",
    15: "rocketpool",
    16: "v2_style",
    20: "metadex_basic",
    21: "fermi_prop",
    22: "propamm_router(stelaxis/tempest/kipseli/goliath/bop/jolt/taurusfi)",
    23: "metric_prop",
}


def normalize_label(label):
    return re.sub(r"[^a-z0-9_/-]+", "", (label or "").lower())


SUPPORTED_LABEL_RULES = [
    (("uniswapv3", "uniswap_v3", "uniswap-v3", "uniswap3", "sushiswapv3", "sushiswap-v3",
      "pancakeswapv3", "pancake-v3", "listav3", "lista-v3", "susde"), "uniswap_v3/supported"),
    (("uniswapv4", "uniswap_v4", "uniswap-v4"), "uniswap_v4/supported"),
    (("uniswapv2", "uniswap_v2", "uniswap-v2", "sushiswapv2", "sushiswap-v2", "pancakeswapv2"), "uniswap_v2/supported"),
    (("metric-v1", "metric_prop", "metric-propamm", "metric_propamm"), "metric_prop/supported"),
    (("jolt-prop", "kipseli-prop", "stelaxis-prop", "goliath-prop", "taurusfi-prop",
      "tempest-prop", "bop-amm", "bopamm"), "propamm/supported"),
    (("fluiddex", "fluid-dex"), "fluid_dex/supported"),
    (("curve",), "curve/supported"),
    (("balancer",), "balancer/supported"),
    (("litepsm", "lite-psm", "daiusds", "dai-usds"), "sky/supported"),
    (("erc4626", "aavev3stata", "spark"), "erc4626/supported"),
    (("rocketpool",), "rocketpool/supported"),
    (("aerocl", "aero-cl", "aerodrome"), "metadex_slipstream/aerodrome_supported"),
    (("ekubo",), "ekubo/known_protocol_no_indexed_pool"),
]


def classify_label(label):
    lab = normalize_label(label)
    for needles, canonical in SUPPORTED_LABEL_RULES:
        if any(n in lab for n in needles):
            return canonical
    return "unsupported"


def infer_dex_type(pool):
    if not pool:
        return None
    if pool.get("dex_type"):
        return pool["dex_type"]
    pool_type = (pool.get("pool_type") or "").lower()
    if pool_type == "curve":
        return "curve"
    if pool_type == "balancer":
        version = pool.get("protocol_version")
        return f"balancer_v{version}" if version else "balancer"
    return pool_type or "unknown"


def collect_hex_strings(obj, out):
    if isinstance(obj, str):
        s = obj.lower()
        if (s.startswith("0x") and len(s) in (42, 66)) or (
            len(s) == 40 and all(c in "0123456789abcdef" for c in s)
        ):
            out.append(s if s.startswith("0x") else "0x" + s)
    elif isinstance(obj, dict):
        for k, v in obj.items():
            if k in ("tokens", "token0", "token1"):
                continue
            collect_hex_strings(v, out)
    elif isinstance(obj, list):
        for v in obj:
            collect_hex_strings(v, out)


def build_pool_lookup(pools):
    addr_map = {}
    alias_map = {}
    for pool in pools:
        addr = (pool.get("address") or "").lower()
        if addr:
            addr_map[addr] = pool
            alias_map.setdefault(addr, pool)
        aliases = []
        collect_hex_strings(pool, aliases)
        for a in aliases:
            alias_map.setdefault(a, pool)
    return addr_map, alias_map


def build_venue_lookup(pools):
    """Map PropAMM venue/router/factory addresses and common venue names to dex_type.

    External aggregators label PropAMM flows by venue (e.g. Velora `titan` with
    `data.venue` + `poolIdentifiers: titan_jolt`, Kyber `0x<venue>_<t0>_<t1>` or
    `kipseli-prop_<t0>_<t1>`), not by our virtual pool address. Resolution here
    is by (venue, token pair) against our PoolIndex pairs.
    """
    venue_dex = {}
    dex_pairs = collections.defaultdict(set)
    name_aliases = {
        "jolt": "jolt_prop",
        "jolt-prop": "jolt_prop",
        "stelaxis": "stelaxis_prop",
        "stelaxis-prop": "stelaxis_prop",
        "kipseli": "kipseli_prop",
        "kipseli-prop": "kipseli_prop",
        "goliath": "goliath_prop",
        "goliath-prop": "goliath_prop",
        "tempest": "tempest_prop",
        "tempest-prop": "tempest_prop",
        "bebop": "bop_amm_prop",
        "bop-amm": "bop_amm_prop",
        "bopamm": "bop_amm_prop",
        "taurusfi": "taurusfi_prop",
        "taurusfi-prop": "taurusfi_prop",
        "fermi": "fermi_prop",
        "fermi-prop": "fermi_prop",
    }
    found_dex = set()
    for pool in pools:
        dex = infer_dex_type(pool)
        if not dex:
            continue
        t0, t1 = pool.get("token0"), pool.get("token1")
        pair = tuple(sorted([t0.lower(), t1.lower()])) if t0 and t1 else None
        if pair:
            dex_pairs[dex].add(pair)
        found_dex.add(dex)
        candidates = []
        if pool.get("address"):
            candidates.append(pool["address"])
        if pool.get("factory"):
            candidates.append(pool["factory"])
        try:
            cfg = json.loads(pool.get("config") or "{}")
        except Exception:
            cfg = {}
        if isinstance(cfg, dict):
            for key in ("venue", "router", "prop_amm"):
                val = cfg.get(key)
                if isinstance(val, str) and val.startswith("0x") and len(val) == 42:
                    candidates.append(val)
        for addr in candidates:
            venue_dex.setdefault(addr.lower(), dex)
    for alias, dex in name_aliases.items():
        if dex in found_dex:
            venue_dex[alias] = dex
    return venue_dex, dex_pairs


def resolve_pool(pid, addr_map, alias_map):
    if not pid:
        return None, None
    pid = pid.lower()
    if not pid.startswith("0x"):
        pid = "0x" + pid
    if pid in addr_map:
        return addr_map[pid], "address"
    if len(pid) == 66:
        prefix = pid[:42]
        if prefix in addr_map:
            return addr_map[prefix], "v4_poolid_prefix"
    if pid in alias_map:
        return alias_map[pid], "alias"
    return None, None


def load_sync_skipped(log_path):
    skipped = set()
    if not log_path or not Path(log_path).exists():
        return skipped
    ansi = re.compile(r"\x1b\[[0-9;]*m")
    text = ansi.sub("", Path(log_path).read_text(encoding="utf-8", errors="replace"))
    for m in re.findall(r"skipping pool in batch pool=(0x[0-9a-fA-F]{40})", text):
        skipped.add(m.lower())
    for m in re.findall(r"Filtering out.*pool_id=(0x[0-9a-fA-F]{64})", text):
        skipped.add(m.lower())
    return skipped


def classify_pool(
    pool_id,
    label,
    addr_map,
    alias_map,
    sync_skipped,
    venue=None,
    pair=None,
    venue_dex=None,
    dex_pairs=None,
):
    pool, match_type = resolve_pool(pool_id, addr_map, alias_map)
    pool_hex = str(pool_id or "").lower()
    if pool:
        addr = (pool.get("address") or "").lower()
        dex_type = infer_dex_type(pool)
        mask = 0
        if addr in sync_skipped or pool_hex in sync_skipped:
            mask |= MASK_SYNC_SKIPPED
        return {
            "mask": mask,
            "classification": "in_index_sync_skipped" if mask else "in_index",
            "dexType": dex_type,
            "matchType": match_type,
            "matchedPoolAddress": pool.get("address"),
            "exchange": label,
            "pool": pool_id,
        }
    venue_key = str(venue or "").lower()
    if venue_key and venue_dex and venue_key in venue_dex:
        dex = venue_dex[venue_key]
        if pair and dex_pairs and pair in dex_pairs.get(dex, ()):
            return {
                "mask": 0,
                "classification": "in_index",
                "dexType": dex,
                "matchType": "venue_pair",
                "matchedPoolAddress": None,
                "exchange": label,
                "pool": pool_id,
            }
        return {
            "mask": MASK_MISSING_SUPPORTED,
            "classification": "pool_missing_supported",
            "dexType": dex,
            "matchType": "venue_pair_missing",
            "matchedPoolAddress": None,
            "exchange": label,
            "pool": pool_id,
        }
    label_class = classify_label(label)
    if label_class == "unsupported":
        return {
            "mask": MASK_UNSUPPORTED,
            "classification": "unsupported_protocol",
            "dexType": "unsupported",
            "matchType": None,
            "matchedPoolAddress": None,
            "exchange": label,
            "pool": pool_id,
        }
    return {
        "mask": MASK_MISSING_SUPPORTED,
        "classification": "pool_missing_supported",
        "dexType": label_class,
        "matchType": None,
        "matchedPoolAddress": None,
        "exchange": label,
        "pool": pool_id,
    }


def merge_dist(dst, src):
    for k, v in src.items():
        dst[k] = dst.get(k, 0.0) + v


def extract_velora_flows(raw, addr_map, alias_map, sync_skipped, venue_dex=None, dex_pairs=None):
    """Return list of path fragments: (weight_share, mask, hop_count, details)."""
    data = raw.get("priceRoute", raw)
    flows = []
    for branch in data.get("bestRoute") or []:
        branch_weight = float(branch.get("percent") or 1.0)
        swaps = branch.get("swaps") or []
        hop_tokens = []
        # distribution over masks within this branch, starting with zero mask
        dist = {0: branch_weight}
        all_segments = []
        for swap in swaps:
            st = swap.get("srcToken")
            dt = swap.get("destToken")
            if st and dt:
                hop_tokens.append((st.lower(), dt.lower()))
            exchanges = swap.get("swapExchanges") or []
            # parallel exchanges at this hop: split by srcAmount
            weights = []
            for ex in exchanges:
                try:
                    w = float(int(str(ex.get("srcAmount") or "0")))
                except Exception:
                    w = 0.0
                weights.append(w)
            total_w = sum(weights)
            if total_w <= 0:
                weights = [1.0] * len(exchanges)
                total_w = float(len(exchanges)) or 1.0
            new_dist = collections.defaultdict(float)
            for ex, w in zip(exchanges, weights):
                label = ex.get("exchange")
                pools = list(ex.get("poolAddresses") or [])
                if not pools:
                    d = ex.get("data") or {}
                    for p in d.get("path") or []:
                        hp = p.get("pool")
                        if isinstance(hp, dict) and hp.get("id"):
                            pools.append(hp["id"])
                        elif isinstance(hp, str):
                            pools.append(hp)
                if not pools:
                    continue
                venue = str((ex.get("data") or {}).get("venue") or "")
                pair = tuple(sorted([st.lower(), dt.lower()])) if st and dt else None
                # if exchange covers multiple pools in one path, take the worst mask
                infos = [
                    classify_pool(
                        pid,
                        label,
                        addr_map,
                        alias_map,
                        sync_skipped,
                        venue=venue,
                        pair=pair,
                        venue_dex=venue_dex,
                        dex_pairs=dex_pairs,
                    )
                    for pid in pools
                ]
                ex_mask = 0
                for info in infos:
                    ex_mask |= info["mask"]
                frac = w / total_w
                for mask, share in dist.items():
                    new_dist[mask | ex_mask] += share * frac
                all_segments.extend(infos)
            dist = new_dist
        # graph check based on token sequence
        hop_count = len(hop_tokens)
        intermediates = [edge[1] for edge in hop_tokens[:-1]]
        outside = hop_count > 3 or any(t not in BRIDGE_TOKENS for t in intermediates) or len(set(intermediates)) != len(intermediates)
        if outside:
            dist = {mask | MASK_OUTSIDE_GRAPH if mask == 0 else mask: share for mask, share in dist.items()}
            # Note: outside bit only applies to otherwise-in-index paths in mask_to_cause ordering
            dist = {mask: share for mask, share in dist.items()}
            # Rebuild with outside bit set for all paths that have no higher-severity bit
            rebuilt = collections.defaultdict(float)
            for mask, share in dist.items():
                if mask & (MASK_UNSUPPORTED | MASK_MISSING_SUPPORTED | MASK_SYNC_SKIPPED):
                    rebuilt[mask] += share
                else:
                    rebuilt[mask | MASK_OUTSIDE_GRAPH] += share
            dist = rebuilt
        flows.append(
            {
                "weights_by_mask": dict(dist),
                "hopCount": hop_count,
                "segments": all_segments,
            }
        )
    return data, flows


def parse_kyber_pool_id(pool_id):
    """Parse Kyber composite PropAMM identifiers.

    Forms seen: `0x<venue>_<tokenA>_<tokenB>`, `kipseli-prop_<tA>_<tB>`,
    `pmm_2_<tA>_<tB>`. Returns (venue_or_name, pair).
    """
    s = str(pool_id or "").lower()
    parts = s.split("_")
    if len(parts) < 2:
        return None, None
    addr_tokens = [p for p in parts if re.fullmatch(r"0x[0-9a-f]{40}", p)]
    if len(addr_tokens) < 2:
        return None, None
    prefix = parts[0]
    if re.fullmatch(r"0x[0-9a-f]{40}", prefix):
        # first address is the venue; remaining two are the token pair
        pair = tuple(sorted(addr_tokens[-2:]))
        return prefix, pair
    pair = tuple(sorted(addr_tokens[:2]))
    # named prefix, e.g. kipseli-prop or pmm_2
    if prefix == "pmm":
        prefix = parts[0] + "_" + parts[1]
    return normalize_label(prefix), pair


def extract_kyber_flows(raw, addr_map, alias_map, sync_skipped, venue_dex=None, dex_pairs=None):
    data = raw.get("data") or raw
    summary = data.get("routeSummary") or {}
    start = str(summary.get("tokenIn") or "").lower()
    end = str(summary.get("tokenOut") or "").lower()
    edges = []
    for split in summary.get("route") or []:
        for hop in split:
            label = hop.get("exchange") or hop.get("poolType")
            venue, pair = parse_kyber_pool_id(hop.get("pool"))
            if not pair:
                pair = tuple(sorted([str(hop.get("tokenIn") or "").lower(), str(hop.get("tokenOut") or "").lower()]))
            info = classify_pool(
                hop.get("pool"),
                label,
                addr_map,
                alias_map,
                sync_skipped,
                venue=venue,
                pair=pair,
                venue_dex=venue_dex,
                dex_pairs=dex_pairs,
            )
            edges.append(
                {
                    "tokenIn": str(hop.get("tokenIn") or "").lower(),
                    "tokenOut": str(hop.get("tokenOut") or "").lower(),
                    "swapAmount": int(str(hop.get("swapAmount") or "0") or 0),
                    "amountOut": int(str(hop.get("amountOut") or "0") or 0),
                    "info": info,
                }
            )
    token_out_sum = collections.Counter()
    for e in edges:
        token_out_sum[e["tokenIn"]] += max(e["swapAmount"], 0)
    reachable = {start}
    changed = True
    while changed:
        changed = False
        for e in edges:
            if e["tokenIn"] in reachable and e["tokenOut"] not in reachable:
                reachable.add(e["tokenOut"])
                changed = True
    indeg = collections.Counter()
    for e in edges:
        if e["tokenIn"] in reachable and e["tokenOut"] in reachable:
            indeg[e["tokenOut"]] += 1
    queue = collections.deque([t for t in reachable if indeg[t] == 0])
    topo = []
    while queue:
        t = queue.popleft()
        topo.append(t)
        for e in edges:
            if e["tokenIn"] == t and e["tokenOut"] in reachable:
                indeg[e["tokenOut"]] -= 1
                if indeg[e["tokenOut"]] == 0:
                    queue.append(e["tokenOut"])
    if len(topo) < len(reachable):
        topo = sorted(reachable, key=lambda t: 0 if t == start else 1)

    # token -> {(mask, hops, bridge_ok): share}
    dist = {start: {(0, 0, True): 1.0}}
    for token in topo:
        if token not in dist:
            continue
        total = token_out_sum[token]
        if total <= 0:
            continue
        outs = [e for e in edges if e["tokenIn"] == token]
        for e in outs:
            frac = e["swapAmount"] / total
            if frac <= 0:
                continue
            bit = e["info"]["mask"]
            if token != start and token not in BRIDGE_TOKENS:
                bit |= MASK_OUTSIDE_GRAPH
            target_dist = dist.setdefault(e["tokenOut"], {})
            for (mask, hops, bridge_ok), share in dist[token].items():
                add = share * frac
                new_key = (mask | bit, hops + 1, bridge_ok)
                target_dist[new_key] = target_dist.get(new_key, 0.0) + add

    out_raw = dist.get(end, {(0, 0, True): 1.0})
    out_dist = collections.defaultdict(float)
    total_out = sum(out_raw.values()) or 1.0
    for (mask, hops, _bridge_ok), share in out_raw.items():
        if hops > 3 and not (mask & (MASK_UNSUPPORTED | MASK_MISSING_SUPPORTED | MASK_SYNC_SKIPPED)):
            mask |= MASK_OUTSIDE_GRAPH
        out_dist[mask] += share / total_out
    return summary, [{"weights_by_mask": dict(out_dist), "edges": edges}]


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--comparison", required=True)
    ap.add_argument("--local-quotes", required=True)
    ap.add_argument("--raw-dir", required=True)
    ap.add_argument("--pool-index", default="tests/fixtures/pool_index_1.json")
    ap.add_argument("--sync-log", default=None)
    ap.add_argument("--output", default="benchmarks/comparison/results/route_cause_analysis.json")
    ap.add_argument("--outlier-bps", type=float, default=-2000.0)
    ap.add_argument("--min-loss-bps", type=float, default=0.0)
    args = ap.parse_args()

    report = json.loads(Path(args.comparison).read_text(encoding="utf-8"))
    local = json.loads(Path(args.local_quotes).read_text(encoding="utf-8"))
    pools = [json.loads(l) for l in Path(args.pool_index).read_text(encoding="utf-8").splitlines() if l.strip()]
    addr_map, alias_map = build_pool_lookup(pools)
    venue_dex, dex_pairs = build_venue_lookup(pools)
    sync_skipped = load_sync_skipped(args.sync_log)
    queries = local.get("quotes", [])
    raw_dir = Path(args.raw_dir)

    case_rows = []
    label_summary = collections.Counter()
    dominant_counts = collections.Counter()
    avg_pct = collections.defaultdict(list)
    skipped_outliers = 0
    skipped_small = 0

    for idx, case in enumerate(report.get("cases", [])):
        gap = case.get("best", {}).get("gross", {}).get("oursVsBestBps")
        if gap is None:
            continue
        if gap <= args.outlier_bps:
            skipped_outliers += 1
            continue
        if gap >= args.min_loss_bps:
            skipped_small += 1
            continue
        provider = case["best"]["gross"]["provider"]
        raw_path = raw_dir / f"{idx:03d}_{provider}.json"
        if not raw_path.exists():
            print(f"warning: missing {raw_path}", file=sys.stderr)
            continue
        raw = json.loads(raw_path.read_text(encoding="utf-8"))
        if provider == "velora":
            meta, flows = extract_velora_flows(raw, addr_map, alias_map, sync_skipped, venue_dex, dex_pairs)
        elif provider == "kyber":
            meta, flows = extract_kyber_flows(raw, addr_map, alias_map, sync_skipped, venue_dex, dex_pairs)
        else:
            continue

        quote = queries[idx] if idx < len(queries) else {}
        local_steps = quote.get("steps") or []
        local_pools = {str(s.get("pool", "")).lower() for s in local_steps if s.get("pool")}
        local_protocols = sorted(
            {PROTOCOL_ID_NAMES.get(s.get("protocolId"), f"id_{s.get('protocolId')}") for s in local_steps}
        )

        pct_by_cause = collections.defaultdict(float)
        segment_class_counts = collections.Counter()
        unsupported_labels = collections.Counter()
        missing_labels = collections.Counter()
        matched_pools = set()
        total_weight = 0.0

        for flow in flows:
            for mask, share in flow["weights_by_mask"].items():
                cause = mask_to_cause(mask)
                pct_by_cause[cause] += share
                total_weight += share
            # collect segments
            if provider == "velora":
                for info in flow["segments"]:
                    segment_class_counts[info["classification"]] += 1
                    label = info["exchange"]
                    label_summary[label] += 1
                    if info["classification"] == "unsupported_protocol":
                        unsupported_labels[label] += 1
                    elif info["classification"] == "pool_missing_supported":
                        missing_labels[label] += 1
                    if info["matchedPoolAddress"]:
                        matched_pools.add(info["matchedPoolAddress"].lower())
            else:
                seen_pool = set()
                for e in flow["edges"]:
                    info = e["info"]
                    key = (info["pool"], info["exchange"])
                    if key in seen_pool:
                        continue
                    seen_pool.add(key)
                    segment_class_counts[info["classification"]] += 1
                    label = info["exchange"]
                    label_summary[label] += 1
                    if info["classification"] == "unsupported_protocol":
                        unsupported_labels[label] += 1
                    elif info["classification"] == "pool_missing_supported":
                        missing_labels[label] += 1
                    if info["matchedPoolAddress"]:
                        matched_pools.add(info["matchedPoolAddress"].lower())

        if total_weight <= 0:
            total_weight = 1.0
        pct_by_cause = {k: round(v / total_weight * 100, 2) for k, v in pct_by_cause.items()}
        # ensure keys present
        for c in ["unsupported_protocol", "pool_missing_supported", "pool_sync_skipped", "in_index_outside_graph", "in_index_path_not_selected"]:
            pct_by_cause.setdefault(c, 0.0)
        dominant = max(pct_by_cause.items(), key=lambda kv: kv[1])[0]
        dominant_counts[dominant] += 1
        for k, v in pct_by_cause.items():
            avg_pct[k].append(v)
        matched_unused = sum(1 for p in matched_pools if p not in local_pools)
        case_rows.append(
            {
                "index": idx,
                "name": case.get("name"),
                "oursVsBestGrossBps": gap,
                "provider": provider,
                "externalFlows": len(flows),
                "segmentClassCounts": dict(segment_class_counts),
                "causeWeightPct": pct_by_cause,
                "dominantCause": dominant,
                "matchedInIndexPools": len(matched_pools),
                "matchedInIndexPoolsUnusedByLocal": matched_unused,
                "unsupportedLabels": dict(unsupported_labels),
                "missingSupportedLabels": dict(missing_labels),
                "localProtocols": local_protocols,
                "localPoolCount": len(local_pools),
            }
        )

    avg_cause = {k: round(sum(v) / len(v), 2) if v else None for k, v in avg_pct.items()}
    result = {
        "comparisonFile": args.comparison,
        "localQuotesFile": args.local_quotes,
        "poolIndexFile": args.pool_index,
        "outlierThresholdBps": args.outlier_bps,
        "skippedOutliers": skipped_outliers,
        "skippedTiesOrBetter": skipped_small,
        "analyzedCases": len(case_rows),
        "dominantCauseCounts": dict(dominant_counts),
        "averageCauseWeightPct": avg_cause,
        "externalLabelCounts": [{"label": k, "count": v} for k, v in label_summary.most_common()],
        "cases": case_rows,
    }
    out_path = Path(args.output)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(result, indent=2), encoding="utf-8")

    lines = []
    lines.append("# Route cause analysis")
    lines.append("")
    lines.append(
        f"Analyzed {len(case_rows)} non-outlier losing cases "
        f"(skipped {skipped_outliers} outliers <= {args.outlier_bps} bps; "
        f"{skipped_small} ties/better)."
    )
    lines.append(f"Dominant cause counts: {json.dumps(dict(dominant_counts), ensure_ascii=False)}")
    lines.append(f"Average cause weight %: {json.dumps(avg_cause, ensure_ascii=False)}")
    lines.append("")
    lines.append(
        "| Case | Gap bps | Provider | In-index path not selected % | In-index outside 3-hop/bridge graph % | "
        "Missing supported pool % | Unsupported protocol % | Sync skipped % | Dominant cause | Unsupported labels | Missing labels |"
    )
    lines.append("|---|---:|---|---:|---:|---:|---:|---:|---|---|---|")
    for row in sorted(case_rows, key=lambda r: r["oursVsBestGrossBps"]):
        p = row["causeWeightPct"]
        ul = ",".join(f"{k}x{v}" for k, v in list(row["unsupportedLabels"].items())[:4])
        ml = ",".join(f"{k}x{v}" for k, v in list(row["missingSupportedLabels"].items())[:4])
        lines.append(
            f"| {row['name'][:48]} | {row['oursVsBestGrossBps']:.1f} | {row['provider']} | "
            f"{p['in_index_path_not_selected']:.1f}% | {p['in_index_outside_graph']:.1f}% | "
            f"{p['pool_missing_supported']:.1f}% | {p['unsupported_protocol']:.1f}% | "
            f"{p['pool_sync_skipped']:.1f}% | {row['dominantCause']} | {ul[:55]} | {ml[:55]} |"
        )
    lines.append("")
    lines.append("## Top external labels on analyzed cases")
    for item in result["externalLabelCounts"][:20]:
        lines.append(f"- {item['label']}: {item['count']}")
    md_path = out_path.with_suffix(".md")
    md_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("\n".join(lines))
    print(f"\nreport: {out_path}\nsummary: {md_path}")


if __name__ == "__main__":
    main()
