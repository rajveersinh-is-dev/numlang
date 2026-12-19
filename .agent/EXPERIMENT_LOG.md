# Experiment Log

Format: hypothesis -> baseline -> change -> measurement -> decision.

## E-001: Real 95% interval for the benchmark guard

- **Hypothesis**: the guard's `[X_(2), X_(29)]` interval is an order statistic
  with ~100% coverage, mislabelled as 95%, and index-pairing is unjustified
  because systems are timed in separate blocks.
- **Baseline**: `ci_regression_guard.py` at 2e90656; 6 WIN / 6 tie / 10 FOLD,
  0 regressions; nrev "7.82x [5.94-8.91]".
- **Change**: exact Hodges-Lehmann 95% interval (Mann-Whitney null, DP over the
  Gaussian binomial), seeded percentile bootstrap as a cross-check, SC-only
  folding per contract, minimum-rounds gate, correct one-sided p-value.
- **Measurement**: live CSV (SHA-256 eaf0bf45...): nrev 7.83x [7.56-8.12],
  kmp 9.86x [9.32-10.66], nested_stencil 0.97x [0.95-1.00]; 12 evaluated,
  10 folded, 0 regressions. Independent statistics reviewer reproduced the
  exact coverage (95.04% at m=n=30) and found no counterexamples.
- **Decision**: ACCEPTED (pending full suite). Remaining limitation: no
  multiplicity correction; "tie" is not evidence of equivalence.

## E-002: Global worker budget

- **Hypothesis**: `parallel.rs` uses `available_parallelism()` unclamped, so a
  compile can occupy the whole machine.
- **Change**: `src/resource.rs` (80% target, floor(90%) hard ceiling, env caps,
  memory-budget cap, work-item clamp).
- **Review finding**: the first version used `ceil` for the ceiling, allowing
  >90% on many core counts; fixed to `floor`.
- **Decision**: ACCEPTED after unit tests (5 pass) and review.

## E-003: Remove whole-program clone in distillation

- **Hypothesis**: `build_fused_from_summaries` clones the entire program per
  synthesis attempt only to expose a synthetic return type.
- **Change**: `return_ty_overrides` map consulted after real functions
  (preserving the old lookup order).
- **Status**: ACCEPTED by review (SAFE); measurement pending.

## E-004: Memoize homeomorphic embedding

- **Hypothesis**: `is_embedded` revisits the same (t1,t2) pairs exponentially
  on shared terms.
- **Change**: memo table per top-level query; pure predicate, acyclic terms.
- **Measurements**: fast_whistle_tests 6/6 pass (includes a reference
  implementation comparison and a throughput test).
- **Decision**: ACCEPTED by review (SAFE).

## E-005: MinGW linking fallback

- **Hypothesis**: Windows hosts without MSVC + Windows SDK cannot link NumLang
  output at all, making end-to-end tests unrunnable.
- **Change**: when the MSVC-style path is unavailable, link with a MinGW-w64
  driver (`-nostartfiles -Wl,-e,mainCRTStartup -Wl,--stack,16777216 -lkernel32`).
- **Measurement**: array_math_tests 8/8 pass (previously all 8 failed with
  "Linker executable not found"); clbg spectral_norm passes.
- **Decision**: ACCEPTED.

## E-006: Latent overflow in the term interner

- **Symptom**: `spectral_norm` supercompilation panicked with "attempt to add
  with overflow" at `term.rs` size computation (debug build).
- **Root cause**: tree size of a shared DAG grows exponentially; stored in
  `usize` with plain addition.
- **Change**: saturating size/depth arithmetic + regression test
  (`saturation_tests`).
- **Decision**: ACCEPTED; `spectral_norm` correctness test passes.

## E-007: Pre-existing lambda-call crash (environment)

- `fn main() -> i64 { let f: fn(i64)->i64 = |x| x+5; return f(10); }` crashes
  with 0xC0000005 on both this branch and unmodified `master` (built in an
  isolated worktree), while named function pointers work. Three
  `defunctionalize_deforestation_tests` execution tests fail for this reason.
- **Decision**: record as pre-existing; not caused by this work.
