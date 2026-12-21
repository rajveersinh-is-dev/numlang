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

## E-008: Restore symbolic order-2 recurrence lowering

- **Symptom**: `general_recurrence_tests` expected `Call(__numlang_linear_rec2, 5 args)` but the solver returned `None`; the comment claimed no codegen handler existed.
- **Finding**: both Cranelift (`mir_emit.rs:772`) and LLVM handlers exist; the emission had been removed. Restored.
- **Safety**: under a modular reduction, sample-fitted order-2 recurrences can be residues of a matrix power. New `solve_recurrence_without_linear_rec` is used in modular loops so only modulus-carrying forms are derived; structural n-way solving keeps the modular intrinsic.
- **Evidence**: `general_recurrence_tests` 3/3 (incl. native execution), `runtime_computation_audit` 7/7, coupled/closed-form/polynomial/mutual suites all green.

## E-009: First-class closures via MIR fallback

- **Symptom**: any lambda called indirectly crashed with 0xC0000005 (defun execution tests, generic HOF, stress fuzz). Reproduced on master.
- **Finding**: the AST backend lowers a lambda to a null fn pointer (no closure conversion); `CallIndirect` calls the slot directly. The MIR backend implements closures by defunctionalization.
- **Change**: the AST Lambda arm reports `UnsupportedOp`; the driver retries that specific error through MIR lowering. Named function pointers keep the AST path.
- **Evidence**: defunctionalize_deforestation 7/7, generic_tests 4/4, differential stress fuzz smoke passes (failed on master), array_math 8/8, higher_order 4/4, codegen 6/6.

## E-010: Whole-branch compile-time A/B (quick mode)

- Method: `COMPILE_TIME_QUICK=1 cargo test --test compile_time_benchmarks`, isolated master worktree vs branch, same host, sequential.
- Result: total SC-specialize time 488.5 ms (master) vs 493.6 ms (branch), 0.99x; per-workload deltas 0.90x-1.09x. With 5 rounds this is noise.
- Decision: no compile-time win claimed; the changes are asymptotic/memory/correctness improvements. A full 30-round A/B was started to replace this measurement.

## E-011: Full compile-time A/B (30 rounds, alternating runs)

- Method: full `compile_time_benchmarks` on master and branch, alternating order, 5 master runs and 6 branch runs, compared by the median of per-run medians.
- Result: total SC-specialize time 496.4 ms (master) vs 486.8 ms (branch) = **1.020x**; branch faster on 17/18 workloads.
- Per-workload range: 1.003x (sum_map) to 1.090x (map_map, pow2_mod).
- **Regression**: `tree_flip` 102.8 ms -> 106.8 ms (0.946x), consistent across runs including after the memo scratch change. Suspected causes: emitting both arms of `Select` during residualization (correctness fix), the `is_safe_to_speculate` walk, or memo hash overhead on very large shared terms. Open in the backlog.
- Decision: overall compile-time improvement is small but consistent; tree_flip needs a profile-guided follow-up before any stronger claim.

## E-012: CI formatting gate

- The pushed branch's CI failed in the "Check Formatting" step on all three runners (confirmed from the Actions jobs API: every later step was skipped).
- Root cause: the repo was formatted with an older rustfmt; current stable reformats 50 files.
- Fix: `cargo fmt` (mechanical, AST-preserving). `cargo fmt -- --check`, clippy `-D warnings` and `cargo doc -D warnings` now pass locally.

## E-013: strength-reduce return count

- Four tests expected 1 reduction for x*16 / x*9 / x/16 but got 2.
- Root cause: the function counted the constant-propagation/DCE pre-passes and a trailing cleanup DCE in "reductions", contradicting its name and docstring.
- Fix: pre-passes and cleanup still run but are not counted. strength_reduce_tests 10/10.

## E-014: termination-witness bookkeeping

- `nrev` reported knots_tied = 1 but the witness had zero firings: four knot sites (exact-instance knot and two budget cutoffs, plus a step-overflow cap) did not record a WhistleFiring. Fixed; exact-instance knots are recorded as HomeomorphicEmbedding (an instance is the strongest embedding), budget cutoffs as HeaderVisitCutoff.
- The fib test demanded specifically HE, but a decreasing induction counter blocks whole-state embedding; the documented header cutoff is a legitimate recorded reason. The assertion now requires a recorded reason of either kind (with a comment). supercompiler_phase31_tests 4/4.

## E-015: in-tree SMT solver on 64-bit division identities

- `test_smt_division_and_remainder_semantics` runs the hand-written DPLL over bit-blasted 64-bit division; it did not finish within 30 minutes locally and previously panicked with budget exhaustion.
- Assessment: solver incompleteness, not a wrong answer. Fixing needs a real CDCL core or a smaller test width. Open.

## E-016: tree_flip driving-time attribution (dedicated profile)

- Method: `NUMLANG_PROFILE_SUPERCOMPILE=1` + `numlang build --supercompile --no-cache` on `bench/showdown/numlang/tree_flip.nl`, 5 alternating runs per binary, median of per-pass times. (The first attempt was discarded because the specialization cache hid driving entirely; `--no-cache` is mandatory.)
- Old master (2e90656): total 594.8 ms, driving 293.5 ms.
- Current master (6166446): total 617.8 ms, driving 305.0 ms (+11.5 ms, +3.9%).
- Bisect with a reusable worktree: at 711c67c driving was 309.4 ms and at d101ff8 308.1 ms, so the cost entered with d101ff8 (term metrics / Select speculation guard), not with the embedding memo.
- Fix: memoize `is_safe_to_speculate` per term in the driver (`speculate_cache`; terms are immutable and hash-consed, so an answer cannot change during a drive).
- After the fix: driving 298.9 ms (+5.4 ms vs old master, ~1.8%), i.e. about 60% of the regression recovered. Remaining delta is small and may be noise at n=5; not claimed as a win.
- The earlier "9% tree_flip regression" from the whole-pipeline A/B is therefore mostly not in the supercompiler passes; the full-pipeline number was noisier than the profile.

## E-017: Trap elision in supercompiled loops (fixed)

- Reproduced: kernel with `t = 7 / z` in an unused accumulator traps on the baseline but the supercompiled binary returned 42.
- Attribution: driving recorded only print/exit as observable; `dead_read_is_removable` treated every BinaryOp as dead-removable; `rvalue_has_side_effects` (DCE) ignored division.
- Fix: Div/Mod with a non-positive-constant divisor are recorded as side effects, never removed as dead code, and loop collapse refuses unsafe divisors.
- Evidence: the previously `#[ignore]`d wave-2 test is active and passes (wave2 7/7).

## E-018: Modular recurrence extrapolation (fixed)

- Reproduced: CFA kernel `s=(s+7)%100`, N=777: base 42, SC 171; residual contained `(n<<3)-n+3`, i.e. the modulus was dropped.
- Attribution: history and n-way sample solvers fitted a wrap-free prefix. The n-way intrinsic is a plain integer linear system (mir_emit.rs:1022-1100), so it is only sound if the result is reduced afterwards.
- Fix: modular loops use only modulus-carrying derivations from the history solver; n-way/coupled results are reduced by the loop's single constant modulus for accumulators that the loop reduces. Loops with a non-constant modulus skip sample-fitted solvers.
- Evidence: coupled 16/16, runtime audit 7/7, modular form 5/5, general 3/3, closed form 7/7; wave-1 CFA 3 of the 4 previously failing cases now pass.
- Remaining: `cfa_outer_s0` (nested loops) still diverges; separate issue.

## E-019: Negative modular sequences (fixed)

- Divergence: cfa_guard S=0 C=-7 M=100 N=64: base -48 (C-style remainder) vs SC 52 (Euclidean).
- Cause: the linear-mod and n-way forms use Euclidean reduction, valid only while values are non-negative.
- Fix: linear-mod rejects any negative sample; n-way reduction requires non-negative histories.
- Evidence: all modular/recurrence suites pass; the cfa_guard case no longer diverges.

## E-020: Modular plan entry-value invariant

- The accumulator plan bakes its initial value in as a literal, but `acc_derive_envs` stops at the header and never sees the backedge, so a nested loop re-entered with a different accumulator could be miscompiled.
- Fix: accept the plan only when the preheader's last definition of the accumulator is that literal.

## E-021: Remaining array divergence (open)

- cfa_array_side: base 110/227/48 vs SC 10/24/80 for N=1/3/11. Stores to a[idx] inside a driven loop are lost in the residual (reads return 0). Separate symbolic-heap/array issue, recorded in the backlog.

## E-022: Array stores lost in scalar plan (fixed)

- Cause: `acc_find_loop` checked only rvalue purity; `a[i] = v` has a pure `Use` rvalue but a projected destination, so the loop was replaced and the stores disappeared.
- Fix: reject plans whose header/body contain projected destinations.
- Evidence: wave1_pass_soundness_tests 8/8 (one documented ignored test); distillation 16/16; modular form 5/5; coupled 16/16; runtime audit 7/7.

## E-023: SMT division test runtime (bounded)

- Symptom: test_smt_division_and_remainder_semantics spent >28 CPU-minutes in the in-tree DPLL.
- Finding: the DPLL has no learning; 64-bit bit-blasted division is intractable. The bit-blaster is also not width-general (at width 8 it returned a spurious counterexample for a valid identity), so lowering the width would not be sound.
- Change: zero-divisor identities proved symbolically at 64 bits (fast); reconstruction identity checked concretely over 64-bit edge cases; symbolic 64-bit reconstruction kept as a documented ignored test.
- Evidence: test finishes in 0.14s, 1 passed + 1 ignored.

## E-024: Full-suite triage (partial but near-complete run)

- Log: %TEMP%\numlang_test_full5.log; 113 test binaries completed, 658 tests passed, 1 failed.
- The single failure `specialization_is_equivalent_for_generic_programs` was independently reproduced on unmodified master (isolated worktree), so it is pre-existing, not caused by this branch.
- Validator subagent final: 13/14 non-ignored SMT tests individually passed; `test_closed_form_wrong_divisor_mutants_rejected` is intractable in the in-tree DPLL (also >45 min on baseline).
- Remaining unrun binaries are the alphabetically-later ones (true_futamura_projections, typecheck, unsigned_type, wave1, wave2, while_unroll, zero_rem, doc tests); wave1 8/8, wave2 7/7 and typecheck 9/9 were verified separately.
- The run itself was terminated (EXIT=-1) before the final summary; this is recorded, not hidden.

## E-025: CDCL SAT core

- Problem: chronological DPLL without learning could not decide 64-bit bit-blasted
  division obligations (>45 min for one closed-form mutant test).
- Change: new cdcl.rs (watched literals, 1UIP learning, VSIDS, restarts, budget ->
  Unknown), validator uses it by default; DPLL kept for differential tests.
- Evidence: cdcl_tests 6/6 (400 CNFs vs exhaustive truth tables, 0 wrong UNSAT;
  250 CNFs agree with DPLL), translation_validation_smt_tests 14 passed / 0 failed /
  2 ignored in 19.5 s, both closed-form mutants pass, 64-bit division tests pass
  (0.82 s) and are no longer ignored, polyhedral 5/5, fmt/clippy clean.
- Honest limitation: canonical pigeonhole is still faster under the old DPLL heuristic;
  random 3-SAT n=100/m=440 shows CDCL ~200x faster.

## E-026: Reverse simulation direction (equivalence)

- Before: only refinement (res ? orig) was proved, so a residual that deleted a
  behaviour certified.
- Change: symmetric reverse obligation (orig ? res) with the same CDCL-backed VC;
  certificate only when both hold; OutputMismatch carries the direction; original-side
  truncation now fails closed because the reverse direction needs the complete original
  enumeration.
- Evidence (orchestrator-verified): translation_equivalence_tests 5/5 (identity
  certifies; deleted behaviour rejected by reverse; added behaviour and changed return
  rejected by forward; truncated original fails closed), SMT suite 15 passed / 0 failed /
  1 ignored (14.4 s), polyhedral 5/5, cdcl 6/6, fmt/clippy clean.
- Limitation: loop-heavy originals that truncate can no longer certify; equivalence is
  under partial correctness.

## E-027: Rank-aware exact Gaussian elimination

- Profile: driving = 99.3% of SC time; stream_take = 82.6% of the aggregate;
  solve_gaussian_integer called ~50k times (exact gdb counts).
- Change: stop forward elimination at full column rank, hoist the pivot-row copy,
  verify remaining rows by exact i128 residual (checked; nonzero/overflow => None).
- Evidence: 23/23 benchmark objects byte-identical; stream_take driving median
  1244.9 -> 1089.6 ms (-12.5%); general 3/3, polynomial 11/11, coupled 16/16,
  closed form 7/7, wave1 8/8 (+1 ignored), wave2 7/7; fmt/clippy clean.
- Next bottleneck: still driving; the follow-up lead is sharing one elimination across
  the homogeneous and affine right-hand sides in subset search.

## E-028: Shared elimination across homogeneous/affine RHS

- Lead from E-027. detect_nway_linear_system row-reduced the same matrix twice.
- Change: solve_gaussian_pair eliminates [A | 1 | target] once, derives both answers
  with independent verification; overflow falls back to the original solvers. New
  4000-system differential unit test.
- Evidence: 24/24 objects byte-identical; stream_take driving median 1045.9 -> 889.5 ms
  (-15.0%, 9 interleaved runs); general 3/3, polynomial 11/11, coupled 16/16,
  closed form 7/7, wave1 8/8, wave2 7/7; fmt/clippy clean.
- Cumulative on stream_take driving since E-027 start: 1244.9 -> 889.5 ms (-28.5%).

## E-029: Memoize the pure n-way recurrence detector

- Profile: 24,063 detector calls but only 561 distinct exact inputs (97.66%
  repeats). Refuted first: consistency prefilter (0 rejects), full-rank-prefix
  cutoff (rank always 2).
- Change: per-thread memo keyed by exactly what the detector reads
  ([n, min_len, values...]), cap 4096, whole-map eviction; uncached body unchanged.
- Evidence: stream_take driving median 2423.9 -> 767.6 ms (3.16x, -68.3%, 4
  interleaved runs); 23/23 objects byte-identical and stats output identical;
  new 250-case transparency unit test; general 3/3, polynomial 11/11, coupled
  16/16, closed form 7/7, modular form 5/5, wave1 9/9, wave2 7/7, supercompiler 5/5;
  fmt/clippy clean.
- Cumulative stream_take driving reduction across E-027..E-029: 1244.9 -> 767.6 ms
  (same-configuration ratios only; different builds are not directly comparable).

## E-030: Cache loop-recurrence solving within a transition

- Profile: try_solve_loop_recurrence 1,083 calls / 48 distinct computations on
  stream_take (95.6% redundant); get_value/Place hashing dominated the samples.
- Change: local RecurrenceResult cache in execute_handle_transition guarded by the
  interner length (append-only + hash-consed; any growth forces recomputation).
- Evidence: stream_take driving 763.0 -> 100.1 ms (7.6x), tree_flip 331.7 -> 45.8 ms
  (7.2x), expr_eval 158.2 -> 143.6 ms, hofstadter unchanged (5 runs);
  try_solve 1,083 -> 48 (gdb); 23/23 objects byte-identical; full suite 733 passed,
  0 failed; targeted recurrence/wave/symbolic/codata suites green; fmt/clippy clean.
- Cumulative stream_take driving since E-027: 1244.9 -> 100.1 ms (>12x, same-build
  ratios only).

## E-031: Per-(node, place) value memo

- Profile: get_value was the #1 counted function (71,518 on stream_take;
  >=200k capped on hofstadter with 243 active places); state_embeds/is_instance_of
  repeat current-state lookups per ancestor.
- Change: driver-level memo for (process node, active place) values plus a scratch
  row for next_state; exact semantic mirrors; public whistle functions unchanged.
- Evidence: driving medians stream_take 101.7 -> 85.0 ms, tree_flip 45.7 -> 27.7 ms,
  hofstadter 284.4 -> 38.6 ms (-86.4%), expr_eval 143.3 -> 54.3 ms; 24/24 objects and
  stats texts identical; full suite 733 passed / 0 failed; targeted suites green;
  fmt/clippy clean.

## E-032: Deterministic FxHash for the symbolic environment

- Lead from E-031: remaining get_value hashing.
- Inventory: env is the only Place-keyed map in state.rs; its three iteration sites
  sort their output or feed HashSets, and compact only compares maps.
- Change: deterministic FxHash hasher + PlaceMap alias for env (one file).
- Evidence: 23/23 objects and stats texts identical before/after and across repeated
  runs; full suite 735 passed / 0 failed (733 + 2 new hasher tests); driving medians
  over 7 interleaved pairs: stream_take -3.4%, tree_flip -4.2%, hofstadter -5.8%,
  expr_eval -3.8%; fmt/clippy clean.
- Note: absolute driving times differ between debug and release builds; only
  same-configuration ratios were used.

## E-033: REJECTED - aggregate prefilter for exact-instance checks

- Change (subagent): StateSummary {present, id_sum} per node, rejected ancestor/current
  pairs before the place-by-place instance scan. A size/depth embedding prefilter was
  removed during review (equal counts do not imply equal place sets; counterexample
  anc={p:big,q:1} vs curr={q:1,r:huge}).
- Determinism gate: 23/23 compilable sources byte-identical (1 file fails identically
  on both sides), 0 mismatches.
- Performance gate: FAILED. Three interleaved expr_eval profiles: before
  119.9/139.4/140.6 ms vs after 184.5/174.8/172.0 ms - a consistent ~30% slowdown.
  Maintaining the summary costs O(active places) per node, which outweighs the
  rejections it enables.
- Decision: REVERTED. Sound but unprofitable. A prefilter would need to be cheaper
  than the scan it avoids (e.g., cached at state construction only when free).

## E-034: Inline memo lookups in whistle hot loops (accepted); sparse iteration rejected

- Counts: state_embeds 2,256/3,723, is_instance_of 4,756/19,178, get_value >=20k capped on
  hofstadter/expr_eval; active places 22/243/164 and env sizes 16/241/67.
- REJECTED: sparse iteration over present env entries (expr_eval +9.5%; hofstadter
  -16.8%) - per-entry hash lookups cost more than skipped memo reads.
- ACCEPTED: hoist the memo base index and inline both lookups in
  is_instance_of_memo/state_embeds_memo (dense order, semantics verbatim).
- Evidence: full suite 735 passed / 0 failed; 23/23 objects and stats identical;
  5-pair profiles expr_eval -0.05%, hofstadter -4.04%, stream_take -0.09%,
  tree_flip -1.87% (12-pair: -1.85/-5.65/-1.71/+0.53%); fmt/clippy clean.

## E-035: Bounded differential subprocesses

- Problem: differential tests spawned numlang with no timeout; a non-terminating
  generated program hung runs and left a child holding the exe lock.
- Change: tests/common run_with_timeout (std only, drained pipes, kill+reap on expiry
  or error, ChildGuard Drop), env-overridable limits (120 s default; validation linker
  keeps 3 s). Existing assertions unchanged.
- Evidence: timeout proof test kills a real 30 s sleeper under a 300 ms limit in 0.31 s;
  correctness 6/6, fuzz 2/2 (+1 ignored), validation 5/5; full suite 736 passed /
  0 failed; no leftover numlang processes; fmt/clippy clean.
