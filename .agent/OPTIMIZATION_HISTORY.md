# Optimization History

Each accepted optimization and the bottleneck that led to the next one.

1. **Statistics**: order-statistic heuristic -> exact Hodges-Lehmann (bottleneck: unverifiable regression decisions).
2. **Embedding memoization**: `is_embedded` re-walked shared term pairs -> memoized (bottleneck: whistle cost on large DAGs).
3. **Thread-local memo scratch**: per-query HashMap allocation -> reused scratch (bottleneck: allocation churn).
4. **Distillation clone removal**: whole-program clone per synthesis -> return-type override map (bottleneck: O(program) copies).
5. **Saturating term metrics**: usize overflow panic on shared DAGs -> saturating arithmetic (bottleneck: spectral_norm crash).
6. **Select residualization**: then-branch only -> real `Rvalue::Select` plus a speculation guard (bottleneck: wrong residual values).
7. **Recurrence restoration**: symbolic order-2 intrinsic was dead -> re-emitted; modulus-aware policy afterwards (bottleneck: missed O(log n) collapses).
8. **Closure MIR fallback**: AST backend emitted a null closure pointer -> fall back to the MIR backend (bottleneck: crashes/HOF tests).
9. **MinGW linking fallback**: no MSVC linker on the host -> GNU linking path (bottleneck: end-to-end tests unrunnable).
10. **Mask idiom**: name-based rotate rewrite -> literal-only (bottleneck: unsound codegen).
11. **Trap preservation**: Div/Mod treated as pure by driving/DCE -> preserved and never collapsed (bottleneck: wrong-answer miscompile).
12. **Modular soundness**: sample-fitted unmodded forms -> modulus-aware solving with non-negative guards (bottleneck: CFA divergences).
13. **Array-store plans**: scalar plan replaced loops containing stores -> projected destinations rejected (bottleneck: lost array writes).
14. **Speculation memo**: repeated `is_safe_to_speculate` walks -> per-term cache (bottleneck: tree_flip driving +11.5ms -> +5.4ms).
15. **Parallel gate parity**: parallel driver used a weaker gate -> shared `residual_is_acceptable` (bottleneck: latent divergence in the public parallel API).
