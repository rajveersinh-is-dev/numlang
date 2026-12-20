#!/usr/bin/env python3
"""Shared statistical estimators for NumLang benchmark scripts.

Single source of truth for the inferential layer used by
`ci_regression_guard.py` (and available to the other benchmark scripts).
The protocol, estimand and assumptions are documented in docs/STATISTICS.md.

Estimand: theta = median(Base) / median(SC) over unpaired rounds (theta > 1
means the supercompiler is faster).  Primary interval: exact distribution-free
Hodges-Lehmann; sensitivity check: seeded percentile bootstrap.
"""

import math
import random
import statistics

# Hardware-counter quantization floor: cells at or below this are folded.
FOLDED_NS_THRESHOLD = 500
# Practical effect threshold of the strict win rule (5%).
WIN_EFFECT_PCT = 5.0
REGRESSION_BOUND = 1.0 - WIN_EFFECT_PCT / 100.0

# Bootstrap cross-check configuration.
BOOTSTRAP_SAMPLES = 10000
BOOTSTRAP_SEED = 0x4E554D4C  # "NUML"
# Below this many usable rounds per system a percentile bootstrap is too
# fragile to be presented as a 95% interval; the cell is reported as
# insufficient instead of being silently ranked.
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
    """Parse the CSV `raw_rounds_ns` column ('12;13;...') into integers."""
    if not raw_str or not raw_str.strip():
        return []
    return [int(x.strip()) for x in raw_str.split(";") if x.strip().isdigit()]
