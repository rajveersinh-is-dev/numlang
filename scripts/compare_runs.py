#!/usr/bin/env python3
"""Compare two showdown CSV snapshots kernel-by-kernel.

Usage: python scripts/compare_runs.py BEFORE.csv AFTER.csv
Prints, for each benchmark, the SC median change and any WIN/tie/REG verdict
changes across the six comparators, then a summary of count changes.
"""

import csv
import sys
from collections import OrderedDict
from pathlib import Path

from bench_stats import FOLDED_NS_THRESHOLD as FOLDED_NS
from bench_stats import hodges_lehmann_ratio


def load(path):
    rows = OrderedDict()
    with open(path, "r", encoding="utf-8-sig") as f:
        for r in csv.DictReader(f):
            # `name` is not unique in the frozen CSV (4 distinct values for 22
            # benchmarks); benchmark_id is.
            key = (r["benchmark_id"], r["system"])
            rows[key] = r
    return rows


def verdict(row, sc_ns):
    if row.get("status") != "SUCCESS":
        return row.get("status", "?")[:4]
    try:
        med = int(row["median_ns"])
    except (ValueError, TypeError):
        return "?"
    if med <= FOLDED_NS:
        return "FOLD"
    raw = [int(x) for x in row.get("raw_rounds_ns", "").split(";") if x.strip().isdigit()]
    scraw = sc_ns
    stats = hodges_lehmann_ratio(raw, scraw)
    if not stats:
        return "tie"
    lo, hi = stats["ci95_low"], stats["ci95_high"]
    if lo > 1.05:
        return "WIN"
    if hi < 0.95:
        return "REG"
    return "tie"


def main():
    if len(sys.argv) != 3:
        print(__doc__)
        return 2
    before, after = load(sys.argv[1]), load(sys.argv[2])
    names = []
    display = {}
    for (bid, system) in before:
        if system == "NumLang-SC" and bid not in names:
            names.append(bid)
            display[bid] = before[(bid, system)].get("name", bid)
    comparators = ["NumLang-Base", "Rustc-O3", "MSVC-O2", "Clang-O3", "GCC-O3", "GHC-O2"]
    changed = 0
    for bid in names:
        sc_key = (bid, "NumLang-SC")
        b_sc = before.get(sc_key)
        a_sc = after.get(sc_key)
        if not a_sc:
            continue
        b_med = int(b_sc["median_ns"]) if b_sc else 0
        a_med = int(a_sc["median_ns"])
        delta = (a_med - b_med) / b_med * 100 if b_med else 0.0
        notes = []
        scraw = [int(x) for x in a_sc.get("raw_rounds_ns", "").split(";") if x.strip().isdigit()]
        for comp in comparators:
            b = verdict(before[(bid, comp)], [int(x) for x in b_sc.get("raw_rounds_ns", "").split(";") if x.strip().isdigit()] if b_sc else [])
            a = verdict(after[(bid, comp)], scraw)
            if a != b:
                notes.append(f"{comp}:{b}->{a}")
        flag = "  <<<" if notes or abs(delta) >= 5 else ""
        if notes or abs(delta) >= 5:
            changed += 1
        print(f"{display.get(bid, bid):<18} SC {b_med/1000:7.2f}us -> {a_med/1000:7.2f}us ({delta:+6.1f}%) {' '.join(notes)}{flag}")
    print(f"\n{changed} of {len(names)} kernels changed materially (>=5% median or verdict flip)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

