#!/usr/bin/env python3
"""Compare local SwapCalculator quotes with mainstream external DEX aggregators.

Input is the swap_quotes.json emitted by generate_verification_routes
(--swap-bench --swap-quotes). Every provider is queried with the exact same
exact-in input (tokenIn, tokenOut, amountIn) and same decimals; quotes are
normalized to raw integer outputs, gas, and gas-adjusted net output.

Providers:
  velora  - Velora (ParaSwap) /prices API (no key required, returns blockNumber)
  kyber   - KyberSwap Aggregator /routes API (keyless with x-client-id)
  1inch   - 1inch Swap API /quote (requires ONEINCH_API_KEY)
  zerox   - 0x Swap API price (requires ZEROX_API_KEY; RFQ liquidity may be included)

No API key is ever written to reports or logs.
"""

import argparse
import json
import os
import statistics
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from decimal import Decimal, getcontext
from pathlib import Path

getcontext().prec = 60

DEFAULT_TAKER = "0x0000000000000000000000000000000000000001"


def env(name, default=None):
    value = os.environ.get(name)
    if value is None or value == "":
        return default
    return value


def http_json(url, headers=None, timeout=20):
    req = urllib.request.Request(url, headers=headers or {})
    req.add_header("Accept", "application/json")
    req.add_header("User-Agent", "dex-aggregator-comparison/1.0")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as err:
        body = ""
        try:
            body = err.read().decode("utf-8", errors="replace")
        except Exception:
            pass
        short = body[:500]
        if err.code == 429 or 500 <= err.code < 600:
            raise RetryableError(f"HTTP {err.code}: {short}", body=body, status=err.code) from err
        raise ProviderError(f"HTTP {err.code}: {short}", body=body, status=err.code) from err
    except Exception as err:
        raise RetryableError(f"{type(err).__name__}: {err}") from err


class ProviderError(Exception):
    def __init__(self, message, body=None, status=None):
        super().__init__(message)
        self.body = body
        self.status = status


class RetryableError(ProviderError):
    pass


def first_key(data, keys):
    for key in keys:
        value = data.get(key)
        if value not in (None, ""):
            return value
    return None


def fetch_velora(quote, timeout):
    base = env("VELORA_API_URL", "https://api.paraswap.io").rstrip("/")
    params = urllib.parse.urlencode(
        {
            "srcToken": quote["tokenIn"],
            "destToken": quote["tokenOut"],
            "amount": quote["amountIn"],
            "srcDecimals": quote["inputDecimals"],
            "destDecimals": quote["outputDecimals"],
            "side": "SELL",
            "network": 1,
        }
    )
    warning = None
    try:
        data = http_json(f"{base}/prices?{params}", timeout=timeout)
    except ProviderError as err:
        # ParaSwap returns HTTP 400 ESTIMATED_LOSS_GREATER_THAN_MAX_IMPACT with
        # the full computed priceRoute in the body; keep it as a soft quote so
        # large-impact cases are still comparable.
        if err.status == 400 and err.body:
            try:
                data = json.loads(err.body)
            except Exception:
                raise
            if not isinstance(data, dict) or not data.get("priceRoute"):
                raise
            warning = data.get("error") or "HTTP 400 with priceRoute"
        else:
            raise
    price_route = data.get("priceRoute") or {}
    amount_out = price_route.get("destAmount")
    if amount_out is None:
        raise ProviderError(f"missing destAmount: {str(data)[:200]}")
    gas = price_route.get("gasCost")
    return {
        "amount_out": str(amount_out),
        "gas": int(gas) if gas not in (None, "") else None,
        "block_number": price_route.get("blockNumber"),
        "warning": warning,
        "raw": data,
    }


def fetch_kyber(quote, timeout):
    base = env(
        "KYBER_API_URL", "https://aggregator-api.kyberswap.com"
    ).rstrip("/")
    params = urllib.parse.urlencode(
        {
            "tokenIn": quote["tokenIn"],
            "tokenOut": quote["tokenOut"],
            "amountIn": quote["amountIn"],
        }
    )
    headers = {"x-client-id": env("KYBER_CLIENT_ID", "dex-aggregator-bench")}
    data = http_json(f"{base}/ethereum/api/v1/routes?{params}", headers, timeout=timeout)
    if data.get("code") not in (0, None):
        raise ProviderError(f"kyber code={data.get('code')} message={data.get('message')}")
    summary = (data.get("data") or {}).get("routeSummary") or {}
    amount_out = summary.get("amountOut")
    if amount_out is None:
        raise ProviderError(f"missing routeSummary.amountOut: {str(data)[:200]}")
    gas = summary.get("gas")
    return {
        "amount_out": str(amount_out),
        "gas": int(gas) if gas not in (None, "") else None,
        "block_number": data.get("blockNumber") or summary.get("blockNumber"),
        "raw": data,
    }


def fetch_oneinch(quote, timeout):
    key = env("ONEINCH_API_KEY")
    if not key:
        raise ProviderError("disabled: ONEINCH_API_KEY is not set")
    base = env("ONEINCH_API_URL", "https://api.1inch.com").rstrip("/")
    params = urllib.parse.urlencode(
        {
            "src": quote["tokenIn"],
            "dst": quote["tokenOut"],
            "amount": quote["amountIn"],
            "includeTokensInfo": "false",
            "includeProtocols": "false",
        }
    )
    headers = {"Authorization": f"Bearer {key}"}
    data = http_json(f"{base}/swap/v6.0/1/quote?{params}", headers, timeout=timeout)
    amount_out = first_key(data, ["dstAmount", "toAmount", "dst_amount"])
    if amount_out is None:
        raise ProviderError(f"missing dstAmount/toAmount: {str(data)[:200]}")
    gas = first_key(data, ["gas", "estimatedGas"])
    return {
        "amount_out": str(amount_out),
        "gas": int(gas) if gas not in (None, "") else None,
        "block_number": first_key(data, ["blockNumber", "block_number"]),
        "raw": data,
    }


def fetch_zerox(quote, timeout):
    key = env("ZEROX_API_KEY")
    if not key:
        raise ProviderError("disabled: ZEROX_API_KEY is not set")
    base = env("ZEROX_API_URL", "https://api.0x.org").rstrip("/")
    params = urllib.parse.urlencode(
        {
            "chainId": 1,
            "sellToken": quote["tokenIn"],
            "buyToken": quote["tokenOut"],
            "sellAmount": quote["amountIn"],
            "taker": DEFAULT_TAKER,
        }
    )
    headers = {"0x-api-key": key, "0x-version": "v2"}
    data = http_json(f"{base}/swap/allowance-holder/price?{params}", headers, timeout=timeout)
    amount_out = first_key(data, ["buyAmount"])
    if amount_out is None:
        raise ProviderError(f"missing buyAmount: {str(data)[:200]}")
    gas = first_key(data, ["estimatedGas", "gas"])
    if gas is None:
        tx = data.get("transaction") or {}
        gas = tx.get("gas")
    return {
        "amount_out": str(amount_out),
        "gas": int(gas) if gas not in (None, "") else None,
        "block_number": first_key(data, ["blockNumber", "block_number"]),
        "raw": data,
    }


PROVIDERS = {
    "velora": fetch_velora,
    "kyber": fetch_kyber,
    "1inch": fetch_oneinch,
    "0x": fetch_zerox,
}

PROVIDER_REQUIRED_ENV = {
    "velora": [],
    "kyber": [],
    "1inch": ["ONEINCH_API_KEY"],
    "0x": ["ZEROX_API_KEY"],
}


def rpc_block_number(rpc_url, timeout=10):
    if not rpc_url:
        return None
    body = json.dumps(
        {"jsonrpc": "2.0", "method": "eth_blockNumber", "params": [], "id": 1}
    ).encode()
    req = urllib.request.Request(
        rpc_url, data=body, headers={"Content-Type": "application/json"}
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        return int(data["result"], 16)
    except Exception as err:
        print(f"warning: failed to fetch RPC block number: {err}", file=sys.stderr)
        return None


def gas_cost_out_units(gas, gas_price_wei, native_usd, output_usd, output_decimals):
    if gas is None:
        return None
    if output_usd is None or output_usd <= 0:
        return None
    cost = (
        Decimal(gas)
        * Decimal(str(gas_price_wei))
        / Decimal(10) ** 18
        * Decimal(str(native_usd))
        / Decimal(str(output_usd))
        * (Decimal(10) ** int(output_decimals))
    )
    return cost


def human_amount(raw, decimals):
    if raw is None:
        return None
    try:
        return float(Decimal(str(raw)) / (Decimal(10) ** int(decimals)))
    except Exception:
        return None


def bps_vs(ours, theirs):
    if ours is None or theirs is None or theirs == 0:
        return None
    return float((Decimal(str(ours)) - Decimal(str(theirs))) / Decimal(str(theirs)) * 10000)


def stats(values):
    vals = [v for v in values if v is not None]
    if not vals:
        return None
    vals_sorted = sorted(vals)
    n = len(vals_sorted)
    return {
        "n": n,
        "mean": round(statistics.mean(vals_sorted), 2),
        "median": round(statistics.median(vals_sorted), 2),
        "min": round(vals_sorted[0], 2),
        "max": round(vals_sorted[-1], 2),
        "p10": round(vals_sorted[max(0, int(round(0.1 * (n - 1))))], 2),
        "p90": round(vals_sorted[min(n - 1, int(round(0.9 * (n - 1))))], 2),
    }


def classify(ours, theirs, tie_bps):
    bps = bps_vs(ours, theirs)
    if bps is None:
        return None
    if abs(bps) <= tie_bps:
        return "tie"
    return "win" if bps > 0 else "loss"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--local-quotes", required=True, help="swap_quotes.json from generate_verification_routes")
    parser.add_argument(
        "--providers",
        default="velora,kyber,1inch,0x",
        help="Comma-separated provider list (default: velora,kyber,1inch,0x)",
    )
    parser.add_argument("--output", help="JSON report output path")
    parser.add_argument("--raw-dir", help="Directory to save raw provider responses")
    parser.add_argument("--rpc-url", help="Optional HTTP JSON-RPC URL to record block before/after")
    parser.add_argument("--timeout", type=float, default=20.0)
    parser.add_argument("--retries", type=int, default=2)
    parser.add_argument("--sleep", type=float, default=0.35, help="Delay between provider requests (seconds)")
    parser.add_argument("--tie-bps", type=float, default=1.0, help="Absolute bps treated as a tie")
    parser.add_argument("--max-cases", type=int, default=0, help="Limit number of local quotes (0 = all)")
    args = parser.parse_args()

    local_path = Path(args.local_quotes)
    with open(local_path, "r", encoding="utf-8") as f:
        local = json.load(f)

    quotes = local.get("quotes", [])
    if args.max_cases > 0:
        quotes = quotes[: args.max_cases]
    if not quotes:
        raise SystemExit("no local quotes found")

    requested = [p.strip().lower() for p in args.providers.split(",") if p.strip()]
    unknown = [p for p in requested if p not in PROVIDERS]
    if unknown:
        raise SystemExit(f"unknown providers: {', '.join(unknown)}; available: {', '.join(PROVIDERS)}")

    providers_info = []
    active_providers = []
    for name in requested:
        missing = [k for k in PROVIDER_REQUIRED_ENV[name] if not env(k)]
        if missing:
            info = {"name": name, "enabled": False, "reason": f"missing env: {', '.join(missing)}"}
            providers_info.append(info)
            print(f"provider {name}: disabled ({info['reason']})", file=sys.stderr)
        else:
            info = {"name": name, "enabled": True, "reason": None}
            providers_info.append(info)
            active_providers.append(name)
    if not active_providers:
        raise SystemExit("no active external providers; set API keys or enable velora/kyber")

    if args.raw_dir:
        Path(args.raw_dir).mkdir(parents=True, exist_ok=True)

    pricing = local.get("pricing") or {}
    gas_price_wei = int(pricing.get("gasPriceWei", "1000000000"))
    native_usd = float(pricing.get("nativeTokenPriceUsd", 0.0))
    local_block = local.get("stateHead") or local.get("snapshotBlock")
    snapshot_block = local.get("snapshotBlock")

    started_at = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    rpc_before = rpc_block_number(args.rpc_url)

    cases_out = []
    provider_samples = {name: {"gross": [], "net": [], "latencies": [], "blocks": [], "compared": 0, "provider_ok": 0, "wins": 0, "ties": 0, "losses": 0} for name in active_providers}
    best_gross_values = []
    best_net_values = []
    best_counts = {"win": 0, "tie": 0, "loss": 0}
    best_net_counts = {"win": 0, "tie": 0, "loss": 0}

    for idx, quote in enumerate(quotes):
        dec_in = int(quote.get("inputDecimals", 18))
        dec_out = int(quote.get("outputDecimals", 18))
        input_usd = quote.get("inputUsd")
        local_success = bool(quote.get("success"))
        local_amount_out = int(quote["amountOut"]) if quote.get("amountOut") not in (None, "") else None
        local_gas = quote.get("estimatedGas")
        local_gas_cost = gas_cost_out_units(
            local_gas, gas_price_wei, native_usd, quote.get("outputPriceUsd"), dec_out
        )
        local_net = (
            Decimal(local_amount_out) - local_gas_cost
            if local_amount_out is not None and local_gas_cost is not None
            else None
        )
        local_info = {
            "success": local_success,
            "amountOut": str(local_amount_out) if local_amount_out is not None else None,
            "amountOutHuman": human_amount(local_amount_out, dec_out),
            "estimatedGas": local_gas,
            "gasCostOutHuman": human_amount(float(local_gas_cost), dec_out) if local_gas_cost is not None else None,
            "netOutHuman": human_amount(local_net, dec_out) if local_net is not None else None,
            "splitCount": quote.get("splitCount"),
        }

        case_providers = {}
        provider_amounts = {}
        provider_nets = {}

        for provider in active_providers:
            if not local_success or local_amount_out is None:
                case_providers[provider] = {
                    "success": False,
                    "error": "local quote failed; skipped",
                }
                continue
            start = time.time()
            result = None
            error = None
            raw_for_provider = None
            attempts = 1 + max(0, args.retries)
            for attempt in range(attempts):
                try:
                    result = PROVIDERS[provider](quote, args.timeout)
                    break
                except RetryableError as err:
                    error = str(err)
                    if attempt + 1 < attempts:
                        time.sleep(min(3.0, 0.8 * (2**attempt)))
                        continue
                except ProviderError as err:
                    error = str(err)
                    break
            latency_ms = round((time.time() - start) * 1000, 1)
            if result is None:
                case_providers[provider] = {
                    "success": False,
                    "error": error or "unknown error",
                    "latencyMs": latency_ms,
                }
                provider_samples[provider]["latencies"].append(latency_ms)
                if args.sleep > 0:
                    time.sleep(args.sleep)
                continue

            provider_amount = int(result["amount_out"])
            provider_gas = result.get("gas")
            if provider_gas is None:
                provider_gas = quote.get("estimatedGas")  # fallback to local gas only for net calc? keep None instead
                provider_gas = None
            provider_gas_cost = gas_cost_out_units(
                provider_gas, gas_price_wei, native_usd, quote.get("outputPriceUsd"), dec_out
            )
            provider_net = (
                Decimal(provider_amount) - provider_gas_cost
                if provider_gas_cost is not None
                else None
            )
            gross_bps = bps_vs(local_amount_out, provider_amount)
            net_bps = bps_vs(local_net, provider_net) if local_net is not None and provider_net is not None else None

            case_providers[provider] = {
                "success": True,
                "amountOut": str(provider_amount),
                "amountOutHuman": human_amount(provider_amount, dec_out),
                "gas": provider_gas,
                "gasCostOutHuman": human_amount(float(provider_gas_cost), dec_out) if provider_gas_cost is not None else None,
                "netOutHuman": human_amount(provider_net, dec_out) if provider_net is not None else None,
                "blockNumber": result.get("block_number"),
                "warning": result.get("warning"),
                "latencyMs": latency_ms,
                "grossBpsOursVsProvider": round(gross_bps, 2) if gross_bps is not None else None,
                "netBpsOursVsProvider": round(net_bps, 2) if net_bps is not None else None,
                "error": None,
            }
            provider_amounts[provider] = provider_amount
            if provider_net is not None:
                provider_nets[provider] = provider_net

            sample = provider_samples[provider]
            sample["compared"] += 1
            sample["provider_ok"] += 1
            sample["latencies"].append(latency_ms)
            if result.get("block_number") is not None:
                sample["blocks"].append(int(result["block_number"]))
            if gross_bps is not None:
                sample["gross"].append(gross_bps)
                cls = classify(local_amount_out, provider_amount, args.tie_bps)
                sample[{"win": "wins", "tie": "ties", "loss": "losses"}[cls]] += 1
            if net_bps is not None:
                sample["net"].append(net_bps)

            if args.raw_dir:
                raw_path = Path(args.raw_dir) / f"{idx:03d}_{provider}.json"
                raw_path.write_text(json.dumps(result.get("raw"), indent=2), encoding="utf-8")
            if args.sleep > 0:
                time.sleep(args.sleep)

        best_info = {}
        if provider_amounts:
            best_provider = max(provider_amounts, key=provider_amounts.get)
            best_amount = provider_amounts[best_provider]
            best_gross_bps = bps_vs(local_amount_out, best_amount)
            best_gross_cls = classify(local_amount_out, best_amount, args.tie_bps)
            best_info["gross"] = {
                "provider": best_provider,
                "amountOut": str(best_amount),
                "oursVsBestBps": round(best_gross_bps, 2) if best_gross_bps is not None else None,
                "result": best_gross_cls,
            }
            if best_gross_bps is not None:
                best_gross_values.append(best_gross_bps)
                if best_gross_cls:
                    best_counts[best_gross_cls] += 1
        if provider_nets and local_net is not None:
            best_net_provider = max(provider_nets, key=provider_nets.get)
            best_net = provider_nets[best_net_provider]
            best_net_bps = bps_vs(local_net, best_net)
            best_net_cls = classify(local_net, best_net, args.tie_bps)
            best_info["net"] = {
                "provider": best_net_provider,
                "netOutHuman": human_amount(best_net, dec_out),
                "oursVsBestBps": round(best_net_bps, 2) if best_net_bps is not None else None,
                "result": best_net_cls,
            }
            if best_net_bps is not None:
                best_net_values.append(best_net_bps)
                if best_net_cls:
                    best_net_counts[best_net_cls] += 1

        cases_out.append(
            {
                "name": quote.get("name"),
                "tokenIn": quote.get("tokenIn"),
                "tokenOut": quote.get("tokenOut"),
                "amountIn": quote.get("amountIn"),
                "inputDecimals": dec_in,
                "outputDecimals": dec_out,
                "inputUsd": input_usd,
                "isLarge": quote.get("isLarge"),
                "local": local_info,
                "providers": case_providers,
                "best": best_info,
            }
        )

    rpc_after = rpc_block_number(args.rpc_url)
    finished_at = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())

    by_provider = {}
    for name, sample in provider_samples.items():
        by_provider[name] = {
            "compared": sample["compared"],
            "providerSuccess": sample["provider_ok"],
            "wins": sample["wins"],
            "ties": sample["ties"],
            "losses": sample["losses"],
            "grossBpsOursVsProvider": stats(sample["gross"]),
            "netBpsOursVsProvider": stats(sample["net"]),
            "latencyMs": stats(sample["latencies"]),
            "providerBlockMin": min(sample["blocks"]) if sample["blocks"] else None,
            "providerBlockMax": max(sample["blocks"]) if sample["blocks"] else None,
        }

    report = {
        "localQuotesFile": str(local_path),
        "startedAt": started_at,
        "finishedAt": finished_at,
        "localSnapshotBlock": snapshot_block,
        "localStateHead": local.get("stateHead"),
        "rpcBlockBefore": rpc_before,
        "rpcBlockAfter": rpc_after,
        "providers": providers_info,
        "caseCount": len(cases_out),
        "summary": {
            "tieBps": args.tie_bps,
            "byProvider": by_provider,
            "oursVsBestGross": {
                "wins": best_counts["win"],
                "ties": best_counts["tie"],
                "losses": best_counts["loss"],
                "bps": stats(best_gross_values),
            },
            "oursVsBestNet": {
                "wins": best_net_counts["win"],
                "ties": best_net_counts["tie"],
                "losses": best_net_counts["loss"],
                "bps": stats(best_net_values),
            },
        },
        "cases": cases_out,
    }

    if args.output:
        output_path = Path(args.output)
    else:
        stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
        output_path = Path("benchmarks/comparison/results") / f"comparison_{snapshot_block}_{stamp}.json"
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text(json.dumps(report, indent=2), encoding="utf-8")

    # Human-readable summary
    lines = []
    lines.append(f"local quotes: {local_path}")
    lines.append(
        f"local snapshotBlock={snapshot_block} stateHead={local.get('stateHead')} | "
        f"rpcBlock={rpc_before}->{rpc_after} | cases={len(cases_out)}"
    )
    if rpc_before is not None and rpc_after is not None and rpc_before != rpc_after:
        lines.append(f"warning: RPC block changed during comparison: {rpc_before} -> {rpc_after}")
    lines.append("")
    for info in providers_info:
        if info["enabled"]:
            s = by_provider[info["name"]]
            g = s["grossBpsOursVsProvider"]
            n = s["netBpsOursVsProvider"]
            lines.append(
                f"[{info['name']}] compared={s['compared']}/{len(cases_out)} "
                f"wins/ties/losses={s['wins']}/{s['ties']}/{s['losses']} "
                f"gross bps mean/median={g['mean'] if g else None}/{g['median'] if g else None} "
                f"net bps mean/median={n['mean'] if n else None}/{n['median'] if n else None} "
                f"latencyMs mean={s['latencyMs']['mean'] if s['latencyMs'] else None}"
            )
            if s["providerBlockMin"] is not None:
                lines.append(
                    f"    provider blockNumber range: {s['providerBlockMin']}..{s['providerBlockMax']} "
                    f"(local stateHead={local.get('stateHead')})"
                )
        else:
            lines.append(f"[{info['name']}] disabled: {info['reason']}")
    best_g = report["summary"]["oursVsBestGross"]
    best_n = report["summary"]["oursVsBestNet"]
    lines.append("")
    lines.append(
        f"vs best external gross: wins/ties/losses={best_g['wins']}/{best_g['ties']}/{best_g['losses']} "
        f"bps={best_g['bps']}"
    )
    lines.append(
        f"vs best external net:   wins/ties/losses={best_n['wins']}/{best_n['ties']}/{best_n['losses']} "
        f"bps={best_n['bps']}"
    )

    markdown_path = output_path.with_suffix(".md")
    markdown_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("\n".join(lines))
    print(f"\nreport: {output_path}\nsummary: {markdown_path}")


if __name__ == "__main__":
    main()
