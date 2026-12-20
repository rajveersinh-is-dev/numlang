//! Equivalence tests for the threaded Pass 2 driver.
//!
//! The parallel loop processes every function against the same pre-Pass-2
//! snapshot, so its residual program and aggregated statistics must be
//! bit-for-bit identical to the sequential loop.

use numlang::mir::lower::{lower_program, MirFunction, MirProgram};
use numlang::mir::supercompiler::{
    supercompile_mir_program_with_cache, supercompile_mir_program_with_cache_and_threads,
    SupercompileMode, SupercompilerStats,
};
use numlang::parser::parse;
use numlang::token::tokenize;
use numlang::typecheck::typecheck;

fn get_mir(source: &str) -> MirProgram {
    let tokens = tokenize(source).expect("Tokenize failed");
    let program = parse(&tokens).expect("Parse failed");
    let mut typed = typecheck(&program).expect("Typecheck failed");
    typed.desugar_for_loops();
    lower_program(&typed)
}

/// Lowers `source` afresh and supercompiles it with `threads` Pass-2 workers.
fn run(source: &str, threads: usize) -> (Vec<MirFunction>, SupercompilerStats) {
    let mut mir = get_mir(source);
    let stats = supercompile_mir_program_with_cache_and_threads(
        &mut mir,
        SupercompileMode::Classic,
        "size",
        false,
        None,
        threads,
    );
    (mir.functions, stats)
}

/// Asserts the eight Pass-2 counters (and the program-wide extras) match.
fn assert_stats_equal(seq: &SupercompilerStats, par: &SupercompilerStats, name: &str) {
    assert_eq!(
        seq.nodes_explored, par.nodes_explored,
        "{name}: nodes_explored"
    );
    assert_eq!(
        seq.branches_pruned, par.branches_pruned,
        "{name}: branches_pruned"
    );
    assert_eq!(
        seq.loops_collapsed, par.loops_collapsed,
        "{name}: loops_collapsed"
    );
    assert_eq!(seq.knots_tied, par.knots_tied, "{name}: knots_tied");
    assert_eq!(
        seq.calls_inlined, par.calls_inlined,
        "{name}: calls_inlined"
    );
    assert_eq!(
        seq.sc_bce_eliminated, par.sc_bce_eliminated,
        "{name}: sc_bce_eliminated"
    );
    assert_eq!(
        seq.residual_block_count, par.residual_block_count,
        "{name}: residual_block_count"
    );
    assert_eq!(
        seq.residual_stmt_count, par.residual_stmt_count,
        "{name}: residual_stmt_count"
    );
}

/// A small corpus: many functions, a closed program, a recursive one, and an
/// array/loop pipeline.
const CORPUS: &[(&str, &str)] = &[
    (
        "many_functions",
        r#"
        fn inc(x: i64) -> i64 { return x + 1; }
        fn double(x: i64) -> i64 { return x * 2; }
        fn combine(x: i64) -> i64 { return double(inc(x)); }
        fn main() -> i64 { return combine(3); }
        "#,
    ),
    (
        "closed_program",
        r#"
        fn accumulate(n: i64) -> i64 {
            let mut total: i64 = 0;
            let mut i: i64 = 0;
            while i < n {
                total = total + i * i;
                i = i + 1;
            }
            return total;
        }

        fn main() -> i64 {
            return accumulate(5);
        }
        "#,
    ),
    (
        "recursive",
        r#"
        fn fib(n: i64) -> i64 {
            if n <= 1 {
                return n;
            } else {
                return fib(n - 1) + fib(n - 2);
            }
        }

        fn main() -> i64 {
            return fib(8);
        }
        "#,
    ),
    (
        "array_pipeline",
        r#"
        fn map_scale(xs: [i64; 4]) -> [i64; 4] {
            let mut out: [i64; 4] = [0, 0, 0, 0];
            for i in 0..4 {
                out[i] = xs[i] * 3;
            }
            return out;
        }

        fn sum4(xs: [i64; 4]) -> i64 {
            let mut s: i64 = 0;
            for i in 0..4 {
                s = s + xs[i];
            }
            return s;
        }

        fn pipeline(xs: [i64; 4]) -> i64 {
            return sum4(map_scale(xs));
        }

        fn main() -> i64 {
            let xs: [i64; 4] = [1, 2, 3, 4];
            return pipeline(xs);
        }
        "#,
    ),
];

#[test]
fn threaded_matches_sequential() {
    for (name, source) in CORPUS {
        let (seq_funcs, seq_stats) = run(source, 0);
        let (par_funcs, par_stats) = run(source, 4);
        assert_eq!(seq_funcs, par_funcs, "{name}: functions differ");
        assert_stats_equal(&seq_stats, &par_stats, name);
    }
}

#[test]
fn threads_zero_is_sequential() {
    for (name, source) in CORPUS {
        let mut mir_seq = get_mir(source);
        let seq_stats = supercompile_mir_program_with_cache(
            &mut mir_seq,
            SupercompileMode::Classic,
            "size",
            false,
            None,
        );

        let mut mir_zero = get_mir(source);
        let zero_stats = supercompile_mir_program_with_cache_and_threads(
            &mut mir_zero,
            SupercompileMode::Classic,
            "size",
            false,
            None,
            0,
        );

        assert_eq!(
            mir_seq.functions, mir_zero.functions,
            "{name}: functions differ"
        );
        assert_stats_equal(&seq_stats, &zero_stats, name);
    }
}

#[test]
fn deterministic_across_runs() {
    for (name, source) in CORPUS {
        let mut baseline: Option<Vec<MirFunction>> = None;
        for run_idx in 0..5 {
            let funcs = run(source, 4).0;
            match &baseline {
                None => baseline = Some(funcs),
                Some(expected) => {
                    assert_eq!(expected, &funcs, "{name}: run {run_idx} differs")
                }
            }
        }
    }
}
