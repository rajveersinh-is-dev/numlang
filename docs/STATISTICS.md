# Benchmark Statistics Protocol

Status: implemented in `scripts/ci_regression_guard.py`; supersedes the
order-statistic heuristic previously labelled "95% CI".

## Estimand

For a benchmark cell with raw round times `Base_1..Base_m` and `SC_1..SC_n`
(nanoseconds, in-process counters), the reported quantity is

    theta = median(Base) / median(SC)

so `theta > 1` means the supercompiler is faster. Rounds from different systems
are **not paired**: the harness times each system in a separate block of runs
(`tests/supercompiler_showdown.rs`), so index-wise pairing is unjustified.

## Primary interval: exact Hodges-Lehmann

Let `x_i = log Base_i`, `y_j = log SC_j`, and `D = {x_i - y_j}` (m*n values).

- Point estimate: `median(D)`, reported as `exp(median(D))`.
- Interval: sort `D`; with `U` the Mann-Whitney statistic and `k` the largest
  value with `P(U <= k) <= alpha/2` under the null distribution, the 95%
  interval is `[exp(D_(k+1)), exp(D_(N-k))]` (1-indexed).
- For `m = n = 30`, `k = 317`, giving `[D_(318), D_(583)]` and coverage
  95.04%.

Assumption: the two log-time distributions differ by a shift (same shape). If
they do not, the interval remains a valid interval for the median of pairwise
log differences, which must then be named as the estimand.

Ties: exactness is derived under continuous distributions. Repeated identical
timings (e.g. counter-quantized values) can only make the interval wider in the
simulations performed, never narrower, but exact coverage is not guaranteed.

References: Hodges & Lehmann (1963), *Ann. Math. Statist.* 34(2):598-611;
Lehmann (1975), *Nonparametrics*; Hollander & Wolfe, *Nonparametric
Statistical Methods*.

## Sensitivity cross-check: percentile bootstrap

An independent-resample percentile bootstrap of `median(Base)/median(SC)`,
`B = 10000`, fixed seed `0x4E554D4C`, canonical (sorted) input order so results
are reproducible bit-for-bit. Reported next to the HL interval; it is not used
for the pass/fail decision. Percentile intervals are approximate; BCa would be
the next refinement.

## Decision rule (contract v1.0, unchanged)

- Regression if the upper 95% bound of `Base/SC` is `< 0.95`.
- Strict win if the lower bound is `> 1.05` (contract) / `> 1.0526` (exact 5%).
- Otherwise no decision (currently printed as PASS/tie).

Known limitations, deliberately not hidden:

- "Tie" means failure to reject, not evidence of no effect. A future contract
  revision should split it into EQUIVALENT (TOST) and INCONCLUSIVE.
- No multiplicity correction is applied; with 22 benchmarks the family-wise
  error rate is much larger than 5%. Holm-Bonferroni is the planned fix.
- Folded cells (`median <= 500 ns` in either system) are excluded from ranking
  because the hardware counter quantization floor dominates there.

## Reproducing

    python scripts/ci_regression_guard.py          # guard on the frozen CSV
    python scripts/test_ci_regression_guard.py      # unit + coverage tests

The estimators live in `scripts/bench_stats.py` (single source of truth);
`ci_regression_guard.py` only handles CSV loading and the decision policy.
