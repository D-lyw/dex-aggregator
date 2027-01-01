#!/usr/bin/env python3
"""Compare two route timing reports by kind + case name and aggregate phase.

Usage:
    python3 benchmarks/scripts/compare_timing.py <old_report.json> <new_report.json>
"""

import json
import sys
from pathlib import Path

PHASES = [
    ("total", "total_nanos"),
    ("snapshot", "snapshot_nanos"),
    ("initial_full", "initial_full_nanos"),
    ("binary", "binary_nanos"),
    ("ternary", "ternary_nanos"),
    ("discover", "discover_nanos"),
    ("evaluate", "evaluate_nanos"),
    ("split", "split_nanos"),
]

COUNTERS = [
    "simulate_calls",
    "simulate_hops",
    "evaluate_calls",
    "evaluate_candidates",
    "split_calls",
    "split_rounds",
    "split_eval_sims",
    "split_apply_sims",
    "binary_rounds",
    "ternary_rounds",
    "topology_cache_hits",
    "topology_cache_misses",
]


def case_kind(case):
    return case.get("kind", "liquidation")


def case_key(case):
    return (case_kind(case), case.get("name", ""))


def timing(case, key):
    return case.get("timing", {}).get(key, 0)


def load(path):
    with open(path, "r", encoding="utf-8") as f:
        return json.load(f)


def main():
    if len(sys.argv) != 3:
        print(__doc__.strip())
        sys.exit(1)
    old_path = Path(sys.argv[1])
    new_path = Path(sys.argv[2])
    old = load(old_path)
    new = load(new_path)
    old_cases = old.get("cases", [])
    new_cases = new.get("cases", [])

    print(f"old: {old_path} (block {old.get('snapshotBlock')}, {len(old_cases)} cases)")
    print(f"new: {new_path} (block {new.get('snapshotBlock')}, {len(new_cases)} cases)")
    if old.get("snapshotBlock") != new.get("snapshotBlock"):
        print("note: snapshotBlock differs; cross-block deltas are indicative only")

    if not old_cases or not new_cases:
        return

    print("\naggregate (all kinds):")
    old_total = sum(c.get("duration_ms", 0) for c in old_cases)
    new_total = sum(c.get("duration_ms", 0) for c in new_cases)
    print(
        f"  duration_ms sum  {old_total:7d} -> {new_total:7d} "
        f"({new_total - old_total:+d}, {(new_total - old_total) / max(old_total, 1) * 100:+.1f}%)"
    )
    for label, key in PHASES:
        if label == "total":
            continue
        o = sum(timing(c, key) for c in old_cases) / 1e6
        n = sum(timing(c, key) for c in new_cases) / 1e6
        pct = (n - o) / o * 100 if o else 0.0
        print(f"  {label:14s} {o:8.1f} -> {n:8.1f} ms ({n - o:+8.1f}, {pct:+.1f}%)")

    print("\nby kind:")
    old_kinds = {}
    new_kinds = {}
    for c in old_cases:
        old_kinds[case_kind(c)] = old_kinds.get(case_kind(c), 0) + 1
    for c in new_cases:
        new_kinds[case_kind(c)] = new_kinds.get(case_kind(c), 0) + 1
    for kind in sorted(set(old_kinds) | set(new_kinds)):
        o = [c for c in old_cases if case_kind(c) == kind]
        n = [c for c in new_cases if case_kind(c) == kind]
        os_ = sum(c.get("duration_ms", 0) for c in o)
        ns_ = sum(c.get("duration_ms", 0) for c in n)
        print(f"  {kind:12s} n {len(o):3d} -> {len(n):3d}   sum_ms {os_:5d} -> {ns_:5d} ({ns_ - os_:+d})")

    print("\ncounters (all kinds):")
    for key in COUNTERS:
        o = sum(timing(c, key) for c in old_cases)
        n = sum(timing(c, key) for c in new_cases)
        pct = (n - o) / o * 100 if o else 0.0
        print(f"  {key:24s} {o:10d} -> {n:10d} ({n - o:+10d}, {pct:+.1f}%)")

    old_by_key = {case_key(c): c for c in old_cases}
    new_by_key = {case_key(c): c for c in new_cases}
    only_old = sorted(set(old_by_key) - set(new_by_key))
    only_new = sorted(set(new_by_key) - set(old_by_key))
    if only_old:
        shown = only_old[:8]
        print(f"\nonly in old ({len(only_old)}):")
        for kind, name in shown:
            print(f"  - [{kind}] {name}")
        if len(only_old) > len(shown):
            print(f"  ... {len(only_old) - len(shown)} more")
    if only_new:
        shown = only_new[:8]
        print(f"\nonly in new ({len(only_new)}):")
        for kind, name in shown:
            print(f"  + [{kind}] {name}")
        if len(only_new) > len(shown):
            print(f"  ... {len(only_new) - len(shown)} more")

    rows = []
    for key in sorted(set(old_by_key) & set(new_by_key)):
        o = old_by_key[key]
        n = new_by_key[key]
        rows.append(
            (
                n.get("duration_ms", 0) - o.get("duration_ms", 0),
                key[0],
                key[1],
                o.get("duration_ms", 0),
                n.get("duration_ms", 0),
                o.get("success"),
                n.get("success"),
            )
        )

    print("\nlargest regressions (new - old):")
    for delta, kind, name, o, n, old_ok, new_ok in sorted(rows, reverse=True)[:10]:
        if delta <= 0:
            break
        flag = "" if old_ok == new_ok else f" success {old_ok}->{new_ok}"
        print(f"  {delta:+4d}ms  {o:4d} -> {n:4d}ms  [{kind}] {name[:52]}{flag}")

    print("\nlargest improvements (new - old):")
    for delta, kind, name, o, n, old_ok, new_ok in sorted(rows)[:10]:
        if delta >= 0:
            break
        flag = "" if old_ok == new_ok else f" success {old_ok}->{new_ok}"
        print(f"  {delta:+4d}ms  {o:4d} -> {n:4d}ms  [{kind}] {name[:52]}{flag}")


if __name__ == "__main__":
    main()
