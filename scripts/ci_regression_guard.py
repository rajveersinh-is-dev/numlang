#!/usr/bin/env python3
"""
ci_regression_guard.py: Enforce performance non-regression invariant for CI.

Verifies, per the NumLang Benchmark Contract (BENCHMARK_CONTRACT.md), that the NumLang-SC
supercompiler does not exhibit a statistically significant residual regression versus the
NumLang-Base residual runtime on any canonical benchmark.

Contract rule (strict win rule):
- A NumLang-SC benchmark is a strict win when the 95% confidence interval of the
  Base/SC runtime ratio excludes 1.0 AND the effect is >= 5% (ratio lower bound > 1.05).
- A real regression (residual slowdown of SC relative to Base beyond noise) is when the
  95% CI upper bound of the Base/SC ratio falls below 0.95 (SC slower than Base by >= 5%
  with CI excluding 1.0) -> the baseline strictly wins.

The primary interval is an exact distribution-free Hodges-Lehmann 95% interval
for the Base/SC ratio (shift model), with a deterministic percentile bootstrap
reported as a sensitivity cross-check; neither is an order-statistic heuristic.
The estimand is median(Base)/median(SC) over unpaired rounds (the two systems are
timed in separate process blocks, so index pairing is unjustified). Cells with
fewer than MIN_ROUNDS_FOR_CI usable rounds are reported as insufficient rather
than ranked, and a run where no cell could be evaluated is not reported as
success.

Failures:
- The guard FAILS (exit 1) when any evaluable benchmark shows a real regression.
- Folded cells (SC median within the hardware performance counter quantization
  floor of <= 500 ns) are tolerated per the contract's folded policy and are
  never treated as wins or regressions.

Deliverable for Phase C (Profitability Gate & Ablation Study).
"""

import argparse
import csv
import math
import random
import statistics
import sys
from collections import OrderedDict
from pathlib import Path

# Configure utf-8 encoding for standard output on Windows consoles
if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8")
if hasattr(sys.stderr, "reconfigure"):
    sys.stderr.reconfigure(encoding="utf-8")

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CSV = ROOT / "bench" / "data" / "showdown_results.csv"
SAMPLE_CSV = ROOT / "bench" / "data" / "showdown_results_sample.csv"

# Frozen by BENCHMARK_CONTRACT.md.
FOLDED_NS_THRESHOLD = 500
WIN_EFFECT_PCT = 5.0
REGRESSION_BOUND = 1.0 - WIN_EFFECT_PCT / 100.0

# Statistical protocol (contract v1.1 proposal, documented in
# docs/STATISTICS.md):
# - The two systems are timed in separate process runs, so their rounds are
#   NOT paired. Pairing them by list index (the previous implementation) is
#   unjustified.
# - The estimand is the ratio of central tendency Base/SC (values > 1 mean
#   the supercompiler is faster). We use ratio of medians, which is robust to
#   the heavy right tail of timing noise.
# - The 95% interval is a percentile bootstrap over independent resamples of
#   each system's rounds (Efron & Tibshirani, "An Introduction to the
#   Bootstrap", 1993, ch. 13). It is an approximate, not exact, interval; its
#   coverage relies on rounds being i.i.d. within a system, which is why
#   rounds must not be contaminated by concurrent workloads.
# - The bootstrap is deterministic: a fixed seed makes CI decisions
#   reproducible bit-for-bit across machines.
BOOTSTRAP_SAMPLES = 10000
BOOTSTRAP_SEED = 0x4E554D4C  # "NUML"
# Below this many usable rounds per system a percentile bootstrap is too
# fragile to be presented as a 95% interval; the cell is reported as
# INSUFFICIENT instead of being silently ranked.
MIN_ROUNDS_FOR_CI = 10


def percentile(sorted_values, q):
    """Linear-interpolation percentile (same convention as numpy's default)."""
    if not sorted_values:
        return None
    if len(sorted_values) == 1:
        return sorted_values[0]
    pos = (len(sorted_values) - 1) * q
    lo = math.floor(pos)
    hi = math.ceil(pos)
    if lo == hi:
        return sorted_values[int(pos)]
    frac = pos - lo
    return sorted_values[lo] + (sorted_values[hi] - sorted_values[lo]) * frac


def mann_whitney_counts(m, n):
    """Counts of the Mann-Whitney U statistic: [c_0, ..., c_{m*n}].

    c_u is the number of rank assignments with U = u; the polynomial is the
    Gaussian binomial coefficient [m+n choose m]_q, computed by the recurrence
    P(i,j) = q^j * P(i-1,j) + P(i,j-1).
    """
    prev = [[1] for _ in range(n + 1)]  # P(0,j) = 1
    for i in range(1, m + 1):
        cur = [None] * (n + 1)
        cur[0] = [1]  # P(i,0) = 1
        for j in range(1, n + 1):
            a = prev[j]
            b = cur[j - 1]
            poly = [0] * (i * j + 1)
            for idx, v in enumerate(a):
                poly[idx + j] += v
            for idx, v in enumerate(b):
                poly[idx] += v
            cur[j] = poly
        prev = cur
    return prev[n]


def hodges_lehmann_ratio(base_raw, sc_raw, alpha=0.05):
    """Exact distribution-free CI for the Base/SC ratio (shift model).

    Hodges-Lehmann estimator (Hodges & Lehmann 1963, Ann. Math. Statist.
    34(2):598-611): with D = {log Base_i - log SC_j}, the point estimate is the
    median of D and the interval is [D_(k+1), D_(N-k)] (1-indexed) where k is
    the largest value with P(U <= k) <= alpha/2 under the Mann-Whitney null
    distribution. Under a pure shift model (the two log-time distributions
    differ only by location) theta = median(Base)/median(SC) with exact
    coverage >= 1 - alpha. Deterministic: no RNG.
    """
    base = [float(x) for x in base_raw if x > 0]
    sc = [float(x) for x in sc_raw if x > 0]
    if len(base) < MIN_ROUNDS_FOR_CI or len(sc) < MIN_ROUNDS_FOR_CI:
        return None
    x = sorted(math.log(v) for v in base)
    y = sorted(math.log(v) for v in sc)
    m, n = len(x), len(y)
    diffs = sorted(a - b for a in x for b in y)
    total = math.comb(m + n, m)
    counts = mann_whitney_counts(m, n)
    cumulative = 0
    k = -1
    for u, c in enumerate(counts):
        if (cumulative + c) / total > alpha / 2:
            break
        cumulative += c
        k = u
    if k < 0:
        return None
    n_diffs = len(diffs)
    # One-sided p-value for H0: shift >= 0 (SC not slower), from the observed
    # U statistic (#pairs with log Base > log SC), not from the critical value.
    u_obs = sum(1 for a in x for b in y if a > b)
    p_regression = sum(counts[: u_obs + 1]) / total
    return {
        "median": math.exp(statistics.median(diffs)),
        "ci95_low": math.exp(diffs[k]),
        "ci95_high": math.exp(diffs[n_diffs - 1 - k]),
        "p_regression": p_regression,
        "n_base": m,
        "n_sc": n,
        "method": "Hodges-Lehmann (exact, shift model)",
    }


def calc_ratio_stats(base_raw, sc_raw, samples=BOOTSTRAP_SAMPLES, seed=BOOTSTRAP_SEED):
    """Bootstrap 95% CI for the Base/SC ratio of medians (unpaired rounds).

    Returns None when there is not enough data for a defensible interval.
    """
    base = [float(x) for x in base_raw if x > 0]
    sc = [float(x) for x in sc_raw if x > 0]
    if len(base) < MIN_ROUNDS_FOR_CI or len(sc) < MIN_ROUNDS_FOR_CI:
        return None

    # Canonical order: bootstrap draws depend only on the multiset of rounds,
    # so the interval is reproducible regardless of measurement order.
    base.sort()
    sc.sort()

    point = statistics.median(base) / statistics.median(sc)
    rng = random.Random(seed)
    boot = []
    for _ in range(samples):
        b = statistics.median(rng.choices(base, k=len(base)))
        s = statistics.median(rng.choices(sc, k=len(sc)))
        if s > 0:
            boot.append(b / s)
    if not boot:
        return None
    boot.sort()
    return {
        "median": point,
        "ci95_low": percentile(boot, 0.025),
        "ci95_high": percentile(boot, 0.975),
        # Probability that an independent-resample ratio is >= 1.  This is a
        # heuristic summary of the bootstrap distribution, NOT a p-value (no
        # null re-centring); it is not used for any decision.
        "boot_prob_ratio_ge_one": sum(1 for r in boot if r >= 1.0) / len(boot),
        "n_base": len(base),
        "n_sc": len(sc),
        "method": "percentile bootstrap",
    }


def parse_raw_rounds(raw_str):
    if not raw_str or not raw_str.strip():
        return []
    return [int(x.strip()) for x in raw_str.split(";") if x.strip().isdigit()]


def run_regression_guard(csv_path: Path, threshold: float = REGRESSION_BOUND) -> int:
    if not csv_path.exists():
        if SAMPLE_CSV.exists():
            csv_path = SAMPLE_CSV
        else:
            sys.stderr.write(f"Error: CSV file not found: {csv_path}\n")
            return 2

    benchmarks = OrderedDict()
    with open(csv_path, "r", encoding="utf-8") as f:
        reader = csv.DictReader(f)
        for row in reader:
            bid = row["benchmark_id"]
            if bid not in benchmarks:
                benchmarks[bid] = {"name": row["name"], "group": row["group"], "systems": {}}
            raw = parse_raw_rounds(row.get("raw_rounds_ns", ""))
            benchmarks[bid]["systems"][row["system"]] = {
                "median_ns": int(row.get("median_ns") or 0),
                "raw": raw,
            }

    regressions = []
    folded = []
    skipped = 0
    evaluated = 0

    print("=" * 78)
    print(f"CI RUNTIME REGRESSION GUARD (strict win rule: SC win iff ratio CI > {1.0 / (1.0 - WIN_EFFECT_PCT / 100.0):.2f} AND effect >= {WIN_EFFECT_PCT}%; regression iff upper CI < {threshold})")
    print(f"Data source: {csv_path}")
    print("=" * 78)

    for bid, data in benchmarks.items():
        base_data = data["systems"].get("NumLang-Base")
        sc_data = data["systems"].get("NumLang-SC")

        if not base_data or not sc_data:
            continue

        if not base_data.get("raw") or not sc_data.get("raw"):
            # No measurable rounds recorded -> nothing to guard (NOT_INSTALLED / unmeasured).
            skipped += 1
            continue

        sc_median = sc_data["median_ns"]
        base_median = base_data["median_ns"]
        if sc_median <= FOLDED_NS_THRESHOLD:
            # Contract policy: the SC cell is at the counter quantization floor,
            # so it is not evaluable and is never a win or a regression.
            folded.append(bid)
            print(f"  [FOLD] {bid:15} | Base: {base_median:>10} ns | SC: {sc_median:>10} ns | Folded (<=500ns) - tolerated")
            continue

        stats = hodges_lehmann_ratio(base_data["raw"], sc_data["raw"])
        boot = calc_ratio_stats(base_data["raw"], sc_data["raw"])
        if stats is None:
            skipped += 1
            print(f"  [SKIP] {bid:15} | fewer than {MIN_ROUNDS_FOR_CI} usable rounds - not ranked")
            continue
        evaluated += 1

        r_med = stats["median"]
        r_low = stats["ci95_low"]
        r_high = stats["ci95_high"]
        cross = (
            f" | boot[{boot['ci95_low']:.2f}-{boot['ci95_high']:.2f}]"
            if boot
            else ""
        )

        # Regression condition: SC is significantly slower than Base (upper bound of Base/SC < threshold)
        if r_high < threshold:
            regressions.append({
                "id": bid,
                "name": data["name"],
                "group": data["group"],
                "base_median_ns": base_data["median_ns"],
                "sc_median_ns": sc_data["median_ns"],
                "ratio_median": r_med,
                "ci95_low": r_low,
                "ci95_high": r_high,
            })
            print(f"  [FAIL] {bid:15} | Base: {base_data['median_ns']:>10} ns | SC: {sc_data['median_ns']:>10} ns | "
                  f"HL: {r_med:.2f}x [{r_low:.2f}-{r_high:.2f}] n={stats['n_base']}/{stats['n_sc']} "
                  f"p={stats['p_regression']:.3f}{cross} (REGRESSION)")
        else:
            print(f"  [PASS] {bid:15} | Base: {base_data['median_ns']:>10} ns | SC: {sc_data['median_ns']:>10} ns | "
                  f"HL: {r_med:.2f}x [{r_low:.2f}-{r_high:.2f}] n={stats['n_base']}/{stats['n_sc']} "
                  f"p={stats['p_regression']:.3f}{cross}")

    print("=" * 78)
    if regressions:
        print(f"ERROR: {len(regressions)} of {evaluated} evaluated benchmarks regressed beyond noise threshold ({threshold})!")
        for reg in regressions:
            print(f"  - {reg['id']} ({reg['name']}): Ratio {reg['ratio_median']:.2f}x [{reg['ci95_low']:.2f}-{reg['ci95_high']:.2f}]")
        return 1

    if evaluated == 0:
        print(
            f"ERROR: no benchmark cell could be evaluated ({skipped} skipped, "
            f"{len(folded)} folded) - refusing to report a vacuous success."
        )
        return 2

    fold_note = f" ({len(folded)} folded/tolerated)" if folded else ""
    skip_note = f" ({skipped} skipped)" if skipped else ""
    print(f"SUCCESS: All {evaluated} evaluated benchmarks maintained ratio >= 1.0 within noise threshold [upper CI >= {threshold}].{fold_note}{skip_note}")
    print("0 regressions detected.")
    print("Interval: exact Hodges-Lehmann 95% CI (shift model); bootstrap is a sensitivity cross-check.")
    print("=" * 78)
    return 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="NumLang CI Runtime Regression Guard")
    parser.add_argument("--csv", type=Path, default=DEFAULT_CSV, help="Path to showdown_results.csv")
    parser.add_argument("--threshold", type=float, default=REGRESSION_BOUND, help="Regression ratio threshold (default 0.95)")
    args = parser.parse_args()
    sys.exit(run_regression_guard(args.csv, args.threshold))
