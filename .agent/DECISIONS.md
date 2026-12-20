# Decision Log

## D-001: Work on branch `agent/autonomous-improvements`
Isolate autonomous work from `master`. No force-push, no history rewrite.

## D-002: Statistical primary estimator = exact Hodges-Lehmann
Alternatives considered:
- Order statistics `[X_(2), X_(29)]` (previous): rejected, coverage ~100%,
  mislabelled as 95%.
- Percentile bootstrap: kept as a sensitivity cross-check only; approximate
  coverage at n=30 and no pairing justification.
- BCa bootstrap: deferred; more code and still approximate.
HL is exact under a shift model, deterministic (no RNG), and stdlib-only.

## D-003: Resource budget lives in `src/resource.rs`
- CPU cap derived from `available_parallelism()`: target 80%, hard ceiling 90%,
  clamped so a requested thread count can never oversubscribe the machine.
- Memory budget is env-only (`NUMLANG_MEM_BUDGET_MB`): portable RAM detection
  needs platform FFI and the crate root denies unsafe code.
- Worker count is also clamped by the number of work items.

## D-004: Remove the whole-program clone in `build_fused_from_summaries`
Instead of cloning `program` and appending a synthetic function, pass the
synthetic return type through a `return_ty_overrides` map consulted *after*
real functions, preserving the old lookup order exactly.

## D-005: Memoize `is_embedded` on exact `(t1, t2)` pairs
Terms are hash-consed and acyclic, so the predicate is pure over each pair;
the memo only removes repeated work. Full-equality semantics unchanged.
