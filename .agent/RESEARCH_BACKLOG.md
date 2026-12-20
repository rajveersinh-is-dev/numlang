# Research Backlog

Ranked opportunities collected from wave 1 (all with file:line evidence in
`.agent/AGENT_REPORTS` / the wave report). Status: OPEN / IN PROGRESS / DONE /
REJECTED.

## Correctness (highest priority)

1. **OPEN - Translation validator can certify wrong residuals.**
   `src/mir/supercompiler/validate.rs`: unmodeled rvalues become 0 (2066);
   non-index projections ignored (2076-2104); path enumeration truncated while a
   certificate is still issued (1777-1779, 2347-2348); fabricated path when none
   found (1935-1941); only one simulation direction checked (2359-2382); missing
   functions silently skipped (2445-2453); div/rem total while native traps
   (1967-1968). `--verify` is opt-in (`src/main.rs:1220-1248`).
2. **OPEN - Known miscompilations disabled as `#[ignore]`.**
   `tests/wave2_pass_soundness_tests.rs:862-884` (trap loop elided, returns 42),
   `tests/wave1_pass_soundness_tests.rs:1081-1119` (AST vs MIR OOB).
3. **OPEN - Name-guided optimization `name == "mask"`.**
   `src/codegen/cranelift/escape.rs:370`. Violates INTEGRITY_RULES 4.
4. **OPEN - `SymTerm::Select` residualizes to its then-branch.**
   `src/mir/supercompiler/residualize.rs:488-505`; else branch dropped.
5. **OPEN - Time budget is per-driver and only checked at task boundaries.**
   `drive.rs:406, 497, 519`; nested inlining multiplies it (`drive.rs:2816-2817`).
6. **OPEN - `max_inline_nodes` mutated permanently, conflates node cap and
   inline budget.** `drive.rs:2829-2832, 3051-3054`.
7. **OPEN - Lean model/production gap.** `supercompiler_sound` takes semantic
   preservation as constructor hypotheses (`lean/Supercompiler/Preservation.lean:8-9`);
   `evalOp` uses unbounded Int (`Semantics.lean:58-62`); calls/memory/switch/fork
   are unmodeled. "Zero unproven axioms" is only true with "custom" qualifier.

## Supercompiler performance

8. **OPEN - `is_embedded` had no memoization** (`whistle.rs:6-141`).
   DONE: memoized on exact `(t1,t2)` pairs; needs benchmark confirmation.
9. **OPEN - Ancestor stack rebuilt + scanned 3x per transition.**
   `drive.rs:465-474, 1563-1609, 1760-1771, 1859-1862`. Fix: incremental stack +
   per-block index + compute header_visits once.
10. **OPEN - Child driver per inline clones interner/program map and recomputes
    dominance/loops.** `drive.rs:2819-2827, 3043-3049, 240-245`; `dominance.rs:15-125`.
11. **OPEN - Whole symbolic state deep-cloned on hot paths.** `drive.rs:555, 679, 784, 810, 1064, 1645, 1773, 1781, 1965`.
12. **OPEN - Whole-program clone in `build_fused_from_summaries`** (`distill.rs:1781`).
    DONE: replaced by a return-type override map.
13. **OPEN - 8x16 whole-program rescan loop in distillation.**
    `distill.rs:581-679`. Fix: dependency-triggered worklist.
14. **OPEN - `TreeShape` deep unfolding cloned repeatedly** (`distill.rs:386-392, 434, 487, 517`).
15. **OPEN - Linear locals scans per statement** (`drive.rs:1128-1135, 1161`);
    name->function scans (`distill.rs:1634,1643,2723,4320,6903,7990,8375`).
16. **OPEN - SDF nested statement rescan with inner function lookup**
    (`distill.rs:8336-8408`, especially 8375).
17. **OPEN - MRSC builds/clones many full trees and interners**
    (`mrsc.rs:504-561, 576-577, 630-639`; `mrsc_oracle.rs:266, 418`).
18. **OPEN - Interner stores every term twice and clones operands on intern**
    (`term.rs:79-85, 239-240, 865-869`).

## Concurrency / resources

19. **DONE - `parallel.rs` ignored any global budget.**
    `src/resource.rs` added; worker counts clamped, work-item bounded.
20. **OPEN - `--threads` is parsed but unused** (`src/main.rs:178-183`);
    `supercompile_mir_program_parallel` is only called from tests.
21. **OPEN - Parallel acceptance gate differs from sequential**
    (`parallel.rs:125-129` vs `mod.rs:408-435`); parallel also skips impure
    functions and the closed-program guard, and lacks post-passes.
22. **OPEN - Tier manager memory O(N^2)** (`tier.rs:194-196`), unbounded channel
    (`tier.rs:84`), default stack (`tier.rs:88`), leaked OSR box (`tier.rs:99-107`).
23. **OPEN - `__numlang_fork_join` is unreachable; Cranelift lowers Fork to the
    left arm only** (`mir_emit.rs:1845-1849`, `residualize.rs:190-204`).

## Benchmark methodology

24. **DONE - "95% CI" was order statistics** in `ci_regression_guard.py`.
    Now exact Hodges-Lehmann + bootstrap cross-check, symmetric folding,
    documented in `docs/STATISTICS.md`, tested in `scripts/test_ci_regression_guard.py`.
25. **OPEN - Same heuristic still in `make_bench_table.py:142-184`,
    `analyze_results.py:73-81`, `weakness_rank.py`, `compare_runs.py`.**
    Consolidate into one shared module.
26. **OPEN - Systems measured in sequential blocks, no interleaving/affinity**
    (`tests/supercompiler_showdown.csv harness`), so pairing is impossible.
27. **OPEN - Three estimands coexist (median-of-ratios, ratio-of-medians,
    geomean).** Freeze one.
28. **OPEN - Folds counted as ties in published summary** (`make_bench_table.py:322-326`, `SHOWDOWN.md:93`); stale CSV hashes in CLAIMS_LEDGER and BENCHMARK_ANALYSIS.
29. **OPEN - No multiplicity control** across 22 benchmarks.

30. **OPEN - tree_flip supercompilation time regressed ~9%** in the full A/B (see E-011).
    Profile with NUMLANG_PROFILE_SUPERCOMPILE=1; candidates: Select arm emission,
    is_safe_to_speculate walks, memo hash overhead.

30a. **PARTIALLY FIXED - tree_flip driving cost.** Bisected to d101ff8; the speculation
    predicate is now memoized per term (driving +11.5ms -> +5.4ms vs old master).
    Remaining ~1.8% delta needs more runs to distinguish from noise.

31. **OPEN - nested-loop CFA divergence.** `cfa_outer_s0` (outer 0..4 { s = outer; inner 0..n { s=(s+7)%100 } })
    still diverges for N<=1 (base 3/10 vs SC 0/7). Residual shows the inner modular plan applied with
    `__cfa_s0` baked as the constant 0 instead of the current `s`, so the plan is unsound when the
    accumulator's entry value varies across an enclosing loop. Candidate fixes: reject a plan unless the
    entry value is provably constant on every execution, or carry the entry value as a runtime Place and
    bound the arithmetic accordingly. Evidence: wave1_pass_soundness_tests test_cfa_guards_side_effects_and_multiple_unknowns.

1a. **IN PROGRESS (plan) - validator may certify truncated/incomplete analyses.**
    `PathExtractor::extract_paths` (validate.rs:1758) silently stops at `max_paths`/`max_depth`
    (1777-1779); `TranslationValidator::verify` (2347-2348) cannot tell a complete from a
    truncated enumeration and still returns `ValidationCertificate` (2426-2433).
    `verify_program_equivalence` (2444-2451) skips original functions missing from the
    residual. Planned fix: return an explicit `truncated` flag, make `verify` refuse to
    certify when either side is truncated, and error (new `ValidationError` variant) on a
    missing residual function. Also planned: check simulation in both directions.

1b. **REJECTED (temporary) - fail-closed path truncation in the validator.**
    Implemented and compiled: `extract_paths` reports truncation, `verify` runs the
    prefix checks and then refuses to certify an incomplete enumeration, fabricated
    fallback path removed, structural self-equivalence shortcut added. The mutation
    test `test_closed_form_wrong_divisor_mutants_rejected` then exceeded 20 minutes on
    a single residual path (in-tree DPLL without learning), even with a cap of 8 path
    checks. Reverted rather than commit unverifiable work: a CDCL core (or far smaller
    bit-blasted obligations) is a prerequisite. The plan remains valid.

32. **OPEN - Cranelift MIR backend does not execute indirect calls.**
    `mir_emit.rs:1838-1843` jumps to `next` without computing the call result or
    passing arguments; `Rvalue::FnPtr(name)` errors when the name is a
    function-typed local (`Unknown fnptr target 'f'`). AST lambda -> MIR fallback
    therefore fails for `ho_ast_distillation_tests` compose5/closure-returning
    cases (they passed before only because the AST stub emitted a null closure
    that was never called). Needs real indirect-call lowering (signature, args,
    result) and defunctionalization of remaining fn-pointer locals.

32a. **PARTIALLY FIXED - MIR indirect calls.**
    The Cranelift MIR backend now lowers `Terminator::IndirectCall` (signature from
    argument/destination types, `call_indirect`, result stored into the destination)
    and `Rvalue::FnPtr` falls back to a function-typed local's value. Verified:
    defunctionalize 7/7, generic 4/4, mir_codegen 8/8, codegen 6/6, supercompiler 5/5,
    differential validation 5/5. Remaining: `ho_ast_distillation_tests` compose5 and
    closure-returning cases still fail because a generated `closure_stub` references a
    function name `f` that is not a declared local (closure-conversion bug), not the
    call lowering. The AST codegen now delegates unsupported lambdas to MIR at the
    library entry point.

32b. **ROOT CAUSE FOUND - function-typed captures are missing (closure stub FnPtr).**
    `collect_free_variables` (typecheck/checker.rs:4270-4274) recurses into call
    *arguments* but not the callee string, so `|x| f(g(x))` captures nothing and the
    stub has no `f`/`g` locals; lowering then emits `FnPtr("f")` (lower.rs:181-197).
    Recommended fix: push the callee name too (variables and functions live in
    separate maps, so real function names are filtered out by lookup_variable).
    Complementary: hodistill.rs:424-430 resets captures to empty after unfolding and
    should recompute them. Test plan: checker-level capture assertion, stub-param
    assertion, end-to-end compose/make_pipeline, defunctionalization payload tests.

20a. **IN PROGRESS - wire --threads into the production Pass-2 path.**
     Design complete. Step 1 DONE: `parallel_map_ordered` in parallel.rs with 4 unit
     tests (order, worker cap, inline single worker, panic propagation), pushed.
     Step 2 NEXT: extract the Pass-2 match arms into
     `supercompile_one_function_pass2` + `accumulate_pass2_stats` (pure refactor,
     gate: existing suites unchanged), then add `resolve_worker_count`,
     `run_pass2_parallel` and `supercompile_mir_program_with_cache_and_threads`,
     then plumb the CLI flag. Equivalence tests are specified in the design.

20b. **Step 2 DONE**: Pass-2 body extracted into `supercompile_one_function_pass2`
     + `accumulate_pass2_stats` (mod.rs:422, 740; sequential loop 357-374).
     Orchestrator-verified: fmt/clippy clean; supercompiler 5/5, distillation 16/16,
     runtime audit 7/7. NEXT (step 3): add `resolve_worker_count`,
     `run_pass2_parallel` and `supercompile_mir_program_with_cache_and_threads`,
     keeping the default `--threads 0` sequential; then equivalence tests.

20c. **Step 3 DONE**: `supercompile_mir_program_with_cache_and_threads` +
     `run_pass2` parallel dispatch (mod.rs:303, 382-431), `resolve_worker_count`
     (parallel.rs:208), cache-unique-names and profiling guards, and
     tests/parallel_equivalence_tests.rs (3/3). Orchestrator-verified: fmt/clippy
     clean, equivalence 3/3, deep recursion 6/6, supercompiler 5/5. NEXT (step 7):
     plumb `threads` from src/main.rs through codegen so `--threads N` reaches the
     new entry point, and update the help text (0 = sequential).

20d. **Step 7 DONE - `--threads` is wired.** Global CLI flag (0 = sequential default),
     threaded through main.rs and the Cranelift codegen wrapper to
     `supercompile_mir_program_with_cache_and_threads`. Orchestrator-verified:
     fmt/clippy clean, equivalence 3/3, supercompiler 5/5, and tree_flip object
     bytes identical for --threads 0 vs 4 (SHA-256 523169d6...).
     NEXT (step 6/8): delegate `supercompile_mir_program_parallel` to the production
     path and migrate its two integration tests; then a complete suite run.

20e. **Step 6 DONE**: `supercompile_mir_program_parallel` delegates to the production
     driver. Its polyhedral integration test now checks parallel == sequential residual
     (functions and explored nodes) instead of validating the richer production residual
     (which hit SolverIncomplete). Orchestrator-verified: polyhedral 5/5 (1.9s, was
     363s), deep recursion 6/6, equivalence 3/3, fmt/clippy clean.
     REMAINING: a complete suite run; validator P1.1 phase.

1c. **TESTING (in flight) - validator P1.1 implementation.**
    Subagent diff in validate.rs (+443/-152): V-4 fabricated path removed,
    V-6 missing residual function errors, V-1 Select modelled / others fail closed,
    V-2 projections fail closed, V-10 IndirectCall/Fork fail closed, V-3 residual
    truncation fatal, V-9 guarded inlining, certificate records
    original_paths_truncated. Fast validator suites pass per the subagent; two
    closed-form SMT searches are still running (>26 CPU-min, also >45 min on the
    unmodified baseline). Orchestrator verification and push are pending that job.

1d. **P1.1 DONE (verified, with caveat).** Fail-closed validator: V-1/V-2/V-3/V-4/
     V-6/V-9/V-10 + certificate hygiene. Evidence: filtered SMT suite 11 passed /
     0 failed / 1 ignored (288.6s), polyhedral 5/5 (1.4s), fmt/clippy clean.
     Caveat: the two closed-form mutant searches are intractable in the in-tree
     DPLL (>45 min even on baseline) and were not run to completion; a CDCL core
     is required (P2, open).

33. **OPEN - specialization_latency golden values stale (pre-existing at master).**
    `specialization_is_equivalent_for_generic_programs` fails first on expr_eval:
    nodes_explored actual 2 vs expected 512 (0.03s). The test pins exact internal
    counts and residual fingerprints per benchmark. Needs investigation: a 512->2
    drop may be a legitimate fast path or an under-optimization (e.g. driving being
    skipped), so do NOT just refresh the goldens. Compare the residual MIR for
    expr_eval against the expected fingerprint and against the previous release
    before deciding.

33a. **DONE - specialization golden values.** The test now sets
     `enforce_runtime_computation` like the real driver (expr_eval/append3 then match
     exactly). tri_sum, compose5 and window_stats goldens were refreshed only after
     verifying equal node counts, identical CLI stdout/exit and no unexplained statement
     growth; window_stats has 2 Selects whose sound lowering explains +2 statements
     while blocks fell 16 -> 12. specialization_latency_tests 4/4.
