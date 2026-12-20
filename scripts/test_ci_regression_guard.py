#!/usr/bin/env python3
"""Unit tests for the statistical core of scripts/ci_regression_guard.py.

Run with:  python -m unittest scripts.test_ci_regression_guard -v
(or:       python scripts/test_ci_regression_guard.py)
"""

import contextlib
import csv
import io
import math
import random
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from bench_stats import (
    BOOTSTRAP_SEED,
    MIN_ROUNDS_FOR_CI,
    calc_ratio_stats,
    hodges_lehmann_ratio,
    mann_whitney_counts,
    parse_raw_rounds,
    percentile,
)

from ci_regression_guard import run_regression_guard


class MannWhitneyTests(unittest.TestCase):
    def test_counts_sum_to_binomial(self):
        for m, n in ((1, 1), (3, 4), (10, 10)):
            self.assertEqual(sum(mann_whitney_counts(m, n)), math.comb(m + n, m))

    def test_uniform_distribution_for_small_case(self):
        # m=n=1: U is 0 or 1, one rank assignment each.
        self.assertEqual(mann_whitney_counts(1, 1), [1, 1])


class HodgesLehmannTests(unittest.TestCase):
    def _rounds(self, center, n=30, seed=1, spread=0.05):
        rng = random.Random(seed)
        return [max(1, int(rng.gauss(center, center * spread))) for _ in range(n)]

    def test_insufficient_rounds_returns_none(self):
        n = MIN_ROUNDS_FOR_CI - 1
        self.assertIsNone(hodges_lehmann_ratio([1000] * n, [100] * n))

    def test_deterministic(self):
        base = self._rounds(1000)
        sc = self._rounds(100)
        self.assertEqual(
            hodges_lehmann_ratio(base, sc), hodges_lehmann_ratio(base, sc)
        )

    def test_identical_distributions_contain_one(self):
        base = self._rounds(500)
        sc = self._rounds(500, seed=2)
        stats = hodges_lehmann_ratio(base, sc)
        self.assertLessEqual(stats["ci95_low"], 1.0)
        self.assertGreaterEqual(stats["ci95_high"], 1.0)
        self.assertGreater(stats["p_regression"], 0.05)

    def test_clear_slowdown_is_detected(self):
        base = [1000 + i for i in range(30)]
        sc = [2000 + i for i in range(30)]
        stats = hodges_lehmann_ratio(base, sc)
        self.assertLess(stats["ci95_high"], 0.95)
        self.assertLess(stats["p_regression"], 0.01)

    def test_clear_speedup_is_detected(self):
        base = [2000 + i for i in range(30)]
        sc = [1000 + i for i in range(30)]
        stats = hodges_lehmann_ratio(base, sc)
        self.assertGreater(stats["ci95_low"], 1.05)
        self.assertGreater(stats["p_regression"], 0.99)

    def test_order_within_system_is_irrelevant(self):
        base = self._rounds(1000)
        sc = self._rounds(200)
        shuffled = base[:]
        random.Random(3).shuffle(shuffled)
        self.assertEqual(
            hodges_lehmann_ratio(base, sc), hodges_lehmann_ratio(shuffled, sc)
        )

    def test_coverage_under_null_is_approximately_nominal(self):
        # Fixed seed => deterministic; exact under a shift model, so the
        # interval should contain 1 for a large majority of null samples.
        rng = random.Random(12345)
        covered = 0
        trials = 200
        n = 12
        for _ in range(trials):
            base = [rng.lognormvariate(0.0, 0.4) for _ in range(n)]
            sc = [rng.lognormvariate(0.0, 0.4) for _ in range(n)]
            stats = hodges_lehmann_ratio(base, sc)
            if stats["ci95_low"] <= 1.0 <= stats["ci95_high"]:
                covered += 1
        # Exact nominal coverage is 95%; allow simulation noise around it.
        self.assertGreaterEqual(covered / trials, 0.90)
        self.assertLessEqual(covered / trials, 0.995)


class PercentileTests(unittest.TestCase):
    def test_single_value(self):
        self.assertEqual(percentile([7.0], 0.5), 7.0)

    def test_median_of_even_sample_is_interpolated(self):
        self.assertEqual(percentile([1.0, 2.0, 3.0, 4.0], 0.5), 2.5)

    def test_endpoints(self):
        values = [1.0, 2.0, 3.0]
        self.assertEqual(percentile(values, 0.0), 1.0)
        self.assertEqual(percentile(values, 1.0), 3.0)

    def test_empty(self):
        self.assertIsNone(percentile([], 0.5))


class RatioStatsTests(unittest.TestCase):
    def _rounds(self, center, n=30, seed=1):
        rng = random.Random(seed)
        return [max(1, int(rng.gauss(center, center * 0.05))) for _ in range(n)]

    def test_insufficient_rounds_returns_none(self):
        n = MIN_ROUNDS_FOR_CI - 1
        self.assertIsNone(calc_ratio_stats([1000] * n, [100] * n))

    def test_zero_and_negative_rounds_are_discarded(self):
        stats = calc_ratio_stats([1000] * 20 + [0, -5], [100] * 20)
        self.assertIsNotNone(stats)
        self.assertEqual(stats["n_base"], 20)

    def test_deterministic(self):
        base = self._rounds(1000)
        sc = self._rounds(100)
        first = calc_ratio_stats(base, sc)
        second = calc_ratio_stats(base, sc)
        self.assertEqual(first, second)
        # Explicit seed argument is honored and recorded nowhere mutable.
        self.assertEqual(calc_ratio_stats(base, sc, seed=BOOTSTRAP_SEED), first)

    def test_identical_distributions_interval_contains_one(self):
        base = self._rounds(500)
        sc = self._rounds(500, seed=2)
        stats = calc_ratio_stats(base, sc)
        self.assertLessEqual(stats["ci95_low"], 1.0)
        self.assertGreaterEqual(stats["ci95_high"], 1.0)
        self.assertGreater(stats["boot_prob_ratio_ge_one"], 0.05)

    def test_clear_slowdown_is_detected(self):
        base = [1000 + i for i in range(30)]
        sc = [2000 + i for i in range(30)]
        stats = calc_ratio_stats(base, sc)
        self.assertLess(stats["ci95_high"], 0.95)
        self.assertLess(stats["boot_prob_ratio_ge_one"], 0.01)

    def test_point_estimate_is_ratio_of_medians(self):
        base = list(range(100, 130))
        sc = list(range(10, 40))
        stats = calc_ratio_stats(base, sc)
        expected = 114.5 / 24.5  # medians of even-length samples
        self.assertAlmostEqual(stats["median"], expected, places=9)

    def test_order_within_system_is_irrelevant(self):
        base = self._rounds(1000)
        sc = self._rounds(200)
        shuffled_base = base[:]
        random.Random(3).shuffle(shuffled_base)
        self.assertEqual(
            calc_ratio_stats(base, sc)["ci95_low"],
            calc_ratio_stats(shuffled_base, sc)["ci95_low"],
        )


class RawRoundsParsingTests(unittest.TestCase):
    def test_parses_semicolon_separated(self):
        self.assertEqual(parse_raw_rounds("10; 20;30"), [10, 20, 30])

    def test_empty(self):
        self.assertEqual(parse_raw_rounds(""), [])
        self.assertEqual(parse_raw_rounds(None), [])


class RegressionGuardPolicyTests(unittest.TestCase):
    """End-to-end policy tests on synthetic CSVs (folding, skipping, vacuity)."""

    HEADER = [
        "benchmark_id", "group", "name", "expected_exit", "system",
        "min_ns", "median_ns", "p95_ns", "geomean_ns", "status", "raw_rounds_ns",
    ]

    def _run(self, rows):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "results.csv"
            with open(path, "w", newline="", encoding="utf-8") as handle:
                writer = csv.writer(handle)
                writer.writerow(self.HEADER)
                for bid, system, median, rounds in rows:
                    writer.writerow([
                        bid, "G1: Deforestation", "synthetic", 0, system,
                        median, median, median, median, "SUCCESS",
                        ";".join(str(r) for r in rounds),
                    ])
            with contextlib.redirect_stdout(io.StringIO()):
                return run_regression_guard(path)

    @staticmethod
    def _rounds(value, n=30):
        return [value] * n

    def test_no_regression_passes(self):
        rows = [
            ("a", "NumLang-Base", 1000, self._rounds(1000)),
            ("a", "NumLang-SC", 990, self._rounds(990)),
        ]
        self.assertEqual(self._run(rows), 0)

    def test_clear_regression_fails(self):
        rows = [
            ("a", "NumLang-Base", 1000, self._rounds(1000)),
            ("a", "NumLang-SC", 5000, self._rounds(5000)),
        ]
        self.assertEqual(self._run(rows), 1)

    def test_folded_cell_is_tolerated(self):
        rows = [
            ("folded", "NumLang-Base", 1000, self._rounds(1000)),
            ("folded", "NumLang-SC", 100, self._rounds(100)),
            ("normal", "NumLang-Base", 1000, self._rounds(1000)),
            ("normal", "NumLang-SC", 990, self._rounds(990)),
        ]
        self.assertEqual(self._run(rows), 0)

    def test_vacuous_run_is_not_reported_as_success(self):
        # Fewer rounds than MIN_ROUNDS_FOR_CI on every cell: nothing is
        # evaluable, so the guard must not claim success.
        rows = [
            ("a", "NumLang-Base", 1000, self._rounds(1000, n=5)),
            ("a", "NumLang-SC", 990, self._rounds(990, n=5)),
        ]
        self.assertEqual(self._run(rows), 2)




if __name__ == "__main__":
    unittest.main()
