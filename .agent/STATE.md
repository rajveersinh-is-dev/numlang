# Autonomous Operation State

## Environment

- Repository: https://github.com/rajveersinh-is-dev/numlang
- Branch: `agent/autonomous-improvements` (merged with origin/master 6166446 in `17a85a3`)
- Head: `b29700c` (after the modular-soundness fixes)
- Host: Windows, 12 logical CPUs, ~15.7 GB RAM; Rust stable 1.100.1 GNU host + MinGW-w64
  at `C:\tools\mingw64\bin`; `CARGO_BUILD_JOBS=6`; one heavy workload at a time.

## Verification (latest)

- `cargo fmt -- --check`: PASS (whole tree formatted).
- `cargo check --all-targets`, `cargo clippy --all-targets -D warnings`,
  `cargo doc --document-private-items` with `-D warnings`: PASS.
- `python scripts/claims_lint.py`: PASS with complete refs.
- `python scripts/ci_regression_guard.py` (exact Hodges-Lehmann): 0 regressions.
- `python scripts/test_ci_regression_guard.py`: 22 PASS.
- Suites: distillation 16, algebraic 12, symbolic 10, MRSC 6, closed form 7,
  runtime audit 7, differential validation 5, whistle 6, array math 8, CLBG 6,
  higher order 4, generic 4, defunctionalization 7, coupled recurrence 16,
  general recurrence 3, polynomial recurrence 11, mutual collapse 5, modular form 5,
  strength reduction 10, termination witness 4, wave-2 soundness 7.
- wave-1 soundness: 7/8 (remaining: array-store divergence, see backlog).
- Full `cargo test`: exceeds the execution cap on this host; CI's test stage is
  structurally slow (in-tree DPLL needs >28 CPU-minutes on the 64-bit division test).

## CI

- The pushed branch's earlier CI failed only at "Check Formatting"; that is fixed by
  `a6abd6d` plus the whole-tree rustfmt commit.
- Later gates now pass locally; the test stage remains the structural blocker.

## Open bottlenecks

1. Array stores inside driven loops are lost (`cfa_array_side`).
2. Translation validator soundness gaps.
3. In-tree SMT solver incompleteness/slowness.
4. `--threads` still not wired; parallel gate differs from sequential.
5. tree_flip driving still +5.4 ms vs old master (down from +11.5 ms).

## Recent accepted work

Trap-preserving Div/Mod in driving and DCE; modulus-aware recurrence solving
(linear-mod only for modular loops, n-way results reduced, non-negative guards);
preheader entry-value invariant; speculation-check memoization; strength-reduction
count semantics; witness bookkeeping; formatting.

## Full-suite inventory (2026-12-21)

- Run: `cargo test --no-fail-fast -- --test-threads=2`, 3 build jobs, 2 test threads.
- **124 test binaries completed: 731 passed, 1 failed, 0 unexpected failures elsewhere.**
- The single failure was the `src/opt/zero_rem.rs` module doctest: indented mathematical
  prose was treated as Rust and failed to compile. Fixed by marking it a `text` block;
  `cargo test --doc` is clean afterwards.
- Ignored tests are the documented long-running/pathology cases; none failed.
- The previously intractable SMT binary now finishes in ~15 s with the CDCL core.

## Full-suite inventory (2026-12-21, after CDCL + memoization)

- `cargo test --no-fail-fast -- --test-threads=2` (3 build jobs): **EXIT 0** -
  124 test binaries, **733 passed, 0 failed**; doc tests 3 passed.
- Regenerated bench/data CSVs were restored; working tree clean.
- This supersedes the earlier partial inventory (658 passed / 1 failed).
