//! Integration tests for the CDCL SAT backend.
//!
//! The tests are deliberately differential: every answer from the CDCL core is
//! cross-checked against either a brute-force truth table or the legacy DPLL
//! solver, and every SAT model is re-evaluated against the original clauses.
//! A wrong `UNSAT` is therefore impossible to miss.

use std::time::{Duration, Instant};

use numlang::mir::supercompiler::cdcl::{solve, solve_with_stats, CdclResult};
use numlang::mir::supercompiler::validate::{SatSolveResult, SatSolver};

// ===========================================================================
// Deterministic pseudo-random generation (fixed seeds)
// ===========================================================================

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }
}

/// A random CNF whose variables are drawn from `lo..=hi`.
fn random_cnf(
    rng: &mut Rng,
    lo: i32,
    hi: i32,
    max_clauses: usize,
    max_len: usize,
) -> Vec<Vec<i32>> {
    let span = (hi - lo + 1) as usize;
    let clauses = 1 + rng.below(max_clauses);
    let mut result = Vec::with_capacity(clauses);
    for _ in 0..clauses {
        let len = 1 + rng.below(max_len);
        let mut clause = Vec::with_capacity(len);
        for _ in 0..len {
            let var = lo + rng.below(span) as i32;
            clause.push(if rng.below(2) == 0 { var } else { -var });
        }
        result.push(clause);
    }
    result
}

fn lit_value(model: &[bool], lit: i32) -> bool {
    let value = model[lit.unsigned_abs() as usize];
    if lit > 0 {
        value
    } else {
        !value
    }
}

fn clause_satisfied(model: &[bool], clause: &[i32]) -> bool {
    clause.iter().any(|&lit| lit_value(model, lit))
}

fn all_clauses_satisfied(model: &[bool], clauses: &[Vec<i32>]) -> bool {
    clauses.iter().all(|clause| clause_satisfied(model, clause))
}

/// Brute-force truth-table search.  `model[v]` is the value of variable `v`.
fn brute_force(num_vars: usize, clauses: &[Vec<i32>]) -> Option<Vec<bool>> {
    for mask in 0..(1usize << num_vars) {
        let mut model = vec![false; num_vars + 1];
        for (var, slot) in model.iter_mut().enumerate().skip(1) {
            *slot = (mask >> (var - 1)) & 1 == 1;
        }
        if all_clauses_satisfied(&model, clauses) {
            return Some(model);
        }
    }
    None
}

fn hash_map_model(model: &std::collections::HashMap<usize, bool>, num_vars: usize) -> Vec<bool> {
    let mut flat = vec![false; num_vars + 1];
    for (var, value) in model {
        if *var <= num_vars {
            flat[*var] = *value;
        }
    }
    flat
}

// ===========================================================================
// 1. Exhaustive soundness against a truth table
// ===========================================================================

#[test]
fn cdcl_matches_brute_force_on_small_random_cnfs() {
    let mut rng = Rng::new(0x5EED_1234_ABCD_0001);
    let mut sat_cases = 0usize;
    let mut unsat_cases = 0usize;

    for case in 0..400 {
        let num_vars = 1 + rng.below(10);
        let clauses = random_cnf(&mut rng, 1, num_vars as i32, 6 + 3 * num_vars, 4);
        let expected = brute_force(num_vars, &clauses);

        match solve(num_vars, &clauses, 1_000_000) {
            CdclResult::Sat(model) => {
                assert!(
                    expected.is_some(),
                    "case {case}: CDCL said SAT but the truth table says UNSAT: {clauses:?}"
                );
                for (index, clause) in clauses.iter().enumerate() {
                    assert!(
                        clause_satisfied(&model, clause),
                        "case {case}: model {model:?} falsifies clause {index}: {clause:?}"
                    );
                }
                sat_cases += 1;
            }
            CdclResult::Unsat => {
                assert!(
                    expected.is_none(),
                    "case {case}: WRONG UNSAT - truth table found {expected:?} for {clauses:?}"
                );
                unsat_cases += 1;
            }
            CdclResult::Unknown => panic!("case {case}: unexpected Unknown on a tiny instance"),
        }
    }

    assert!(sat_cases > 0, "the generator must produce SAT cases");
    assert!(unsat_cases > 0, "the generator must produce UNSAT cases");
    println!("brute-force agreement: {sat_cases} SAT + {unsat_cases} UNSAT cases, 0 wrong UNSAT");
}

// ===========================================================================
// 2. Differential: CDCL vs the legacy DPLL
// ===========================================================================

fn classify(result: &SatSolveResult) -> Option<bool> {
    match result {
        SatSolveResult::Sat(_) => Some(true),
        SatSolveResult::Unsat => Some(false),
        SatSolveResult::Unknown => None,
    }
}

#[test]
fn cdcl_and_dpll_agree_on_random_cnfs() {
    let mut rng = Rng::new(0xD1FF_0042_0000_7777);
    let mut compared = 0usize;
    let mut skipped = 0usize;

    for _case in 0..250 {
        let real_vars = 1 + rng.below(9);
        let mut solver = SatSolver::new();
        // Variable 1 is the solver's constant TRUE; draw clauses over 2..=9.
        for _ in 1..=real_vars {
            solver.fresh_var();
        }
        let hi = (real_vars + 1) as i32;
        for clause in random_cnf(&mut rng, 2, hi, 4 + 2 * real_vars, 3) {
            solver.add_clause(clause);
        }
        solver.search_budget = 250_000;

        let cdcl_result = solver.solve();
        let dpll_result = solver.solve_with_dpll();

        if classify(&dpll_result).is_none() {
            skipped += 1;
            continue;
        }
        assert_eq!(
            classify(&cdcl_result),
            classify(&dpll_result),
            "CDCL and DPLL disagree: cdcl={cdcl_result:?} dpll={dpll_result:?}"
        );

        // Every claimed model must satisfy every stored clause.
        if let SatSolveResult::Sat(model) = &cdcl_result {
            let flat = hash_map_model(model, solver.num_vars);
            assert!(
                all_clauses_satisfied(&flat, &solver.clauses),
                "CDCL model {model:?} does not satisfy {:?}",
                solver.clauses
            );
        }
        if let SatSolveResult::Sat(model) = &dpll_result {
            let flat = hash_map_model(model, solver.num_vars);
            assert!(
                all_clauses_satisfied(&flat, &solver.clauses),
                "DPLL model {model:?} does not satisfy {:?}",
                solver.clauses
            );
        }
        compared += 1;
    }

    assert!(compared > 0, "no differential cases were compared");
    println!("differential: {compared} cases agreed with DPLL, {skipped} skipped (DPLL Unknown)");
}

// ===========================================================================
// 3. Pigeonhole principle: DPLL is slow, CDCL is fast
// ===========================================================================

/// PHP(holes + 1, holes): `holes + 1` pigeons into `holes` holes is UNSAT.
fn pigeonhole(holes: usize) -> (usize, Vec<Vec<i32>>) {
    let pigeons = holes + 1;
    let var = |pigeon: usize, hole: usize| (pigeon * holes + hole + 1) as i32;

    let mut clauses = Vec::new();
    for pigeon in 0..pigeons {
        clauses.push((0..holes).map(|hole| var(pigeon, hole)).collect());
    }
    for hole in 0..holes {
        for first in 0..pigeons {
            for second in (first + 1)..pigeons {
                clauses.push(vec![-var(first, hole), -var(second, hole)]);
            }
        }
    }
    (pigeons * holes, clauses)
}

#[test]
fn pigeonhole_unsat_agrees_with_dpll() {
    let holes = 6; // 7 pigeons, 6 holes, 42 variables
    let (num_vars, clauses) = pigeonhole(holes);

    let cdcl_start = Instant::now();
    let (cdcl_result, stats) = solve_with_stats(num_vars, &clauses, 1_000_000);
    let cdcl_elapsed = cdcl_start.elapsed();
    assert_eq!(
        cdcl_result,
        CdclResult::Unsat,
        "PHP({}, {}) must be UNSAT",
        holes + 1,
        holes
    );

    // The legacy DPLL sees the same clause set through `SatSolver` (which
    // additionally asserts its constant-true variable 1; PHP stays UNSAT).
    let mut solver = SatSolver::new();
    for _ in 1..num_vars {
        solver.fresh_var();
    }
    for clause in &clauses {
        solver.add_clause(clause.clone());
    }
    solver.search_budget = 500_000;
    let dpll_start = Instant::now();
    let dpll_result = solver.solve_with_dpll();
    let dpll_elapsed = dpll_start.elapsed();

    println!(
        "PHP({}->{}): CDCL {:?} in {:?} ({} conflicts, {} decisions, {} learned); \
         DPLL {:?} in {:?}",
        holes + 1,
        holes,
        cdcl_result,
        cdcl_elapsed,
        stats.conflicts,
        stats.decisions,
        stats.learned_clauses,
        dpll_result,
        dpll_elapsed,
    );

    // DPLL must never disagree with CDCL on an UNSAT instance.
    assert!(
        matches!(
            &dpll_result,
            SatSolveResult::Unsat | SatSolveResult::Unknown
        ),
        "DPLL disagreed with CDCL on PHP: {dpll_result:?}"
    );
    assert!(
        cdcl_elapsed < Duration::from_secs(10),
        "CDCL should dispatch PHP quickly, took {cdcl_elapsed:?}"
    );
    // Honest note: at this size the legacy DPLL's fixed reverse-variable-order
    // heuristic is actually competitive with (often faster than) CDCL, because
    // pigeonhole refutations are exponentially large for resolution/CDCL while
    // this DPLL ordering prunes the canonical PHP structure very effectively.
    // The test above therefore checks correctness and reports both timings; it
    // does not claim CDCL wins on canonical PHP.
}

/// A random 3-SAT instance at the satisfiability threshold, drawn over
/// variables `lo..lo+n-1`.
fn random_3sat(rng: &mut Rng, num_vars: usize, clauses: usize, lo: i32) -> Vec<Vec<i32>> {
    let mut result = Vec::with_capacity(clauses);
    for _ in 0..clauses {
        let mut clause = Vec::with_capacity(3);
        for _ in 0..3 {
            let var = lo + rng.below(num_vars) as i32;
            clause.push(if rng.below(2) == 0 { var } else { -var });
        }
        result.push(clause);
    }
    result
}

#[test]
fn hard_random_3sat_unsat_cdcl_fast_dpll_slow() {
    // Fixed seed/size so the instance (and its UNSAT verdict) is reproducible.
    let real_vars = 100usize;
    let clause_count = 440usize; // ratio 4.4, just above the 4.26 threshold
    let mut rng = Rng::new(12);
    let clauses = random_3sat(&mut rng, real_vars, clause_count, 2);

    let mut solver = SatSolver::new();
    // Clauses live on variables 2..=real_vars+1; variable 1 is the solver's
    // constant TRUE and therefore does not perturb the instance.
    for _ in 1..=real_vars {
        solver.fresh_var();
    }
    for clause in &clauses {
        solver.add_clause(clause.clone());
    }
    solver.search_budget = 300_000;

    let cdcl_start = Instant::now();
    let cdcl_result = solver.solve();
    let cdcl_elapsed = cdcl_start.elapsed();

    let dpll_start = Instant::now();
    let dpll_result = solver.solve_with_dpll();
    let dpll_elapsed = dpll_start.elapsed();

    println!(
        "random 3-SAT (n={real_vars}, m={clause_count}): CDCL {cdcl_result:?} in {cdcl_elapsed:?}; \
         DPLL {dpll_result:?} in {dpll_elapsed:?}"
    );

    assert!(
        matches!(cdcl_result, SatSolveResult::Unsat),
        "the fixed instance is UNSAT, got {cdcl_result:?}"
    );
    assert!(
        matches!(dpll_result, SatSolveResult::Unsat | SatSolveResult::Unknown),
        "DPLL disagreed with CDCL: {dpll_result:?}"
    );
    assert!(
        cdcl_elapsed < Duration::from_secs(2),
        "CDCL should dispatch this instance quickly, took {cdcl_elapsed:?}"
    );
    if matches!(dpll_result, SatSolveResult::Unsat) {
        assert!(
            dpll_elapsed > cdcl_elapsed,
            "expected CDCL to beat DPLL, but CDCL={cdcl_elapsed:?} DPLL={dpll_elapsed:?}"
        );
    }
}

// ===========================================================================
// 4. Known instances: unit clauses, learned clauses, activity
// ===========================================================================

#[test]
fn known_sat_instance_with_units_and_learning() {
    // Units pin x3 and x4.  The middle three clauses force x2 but leave x1
    // free; deciding x1 = false first (the saved initial phase) propagates x2
    // and then contradicts it, so the solver learns the unit x1 and restarts
    // the current branch.  The instance is satisfiable.
    let clauses = vec![
        vec![3],            // unit
        vec![4],            // unit
        vec![1, 2],         // x1 or x2
        vec![-1, 2],        // not x1 or x2
        vec![1, -2],        // x1 or not x2
        vec![-3, 4, -1, 2], // satisfied by the units; keeps a non-binary clause
    ];
    let num_vars = 4;

    let (result, stats) = solve_with_stats(num_vars, &clauses, 100_000);
    let model = match result {
        CdclResult::Sat(model) => model,
        other => panic!("expected SAT, got {other:?}"),
    };

    assert!(model[3], "unit clause [3] must hold in the model");
    assert!(model[4], "unit clause [4] must hold in the model");
    assert!(
        all_clauses_satisfied(&model, &clauses),
        "model {model:?} falsifies a clause"
    );
    assert!(stats.decisions > 0, "the solver had to branch");
    assert!(
        stats.learned_clauses > 0,
        "expected learned-clause activity, stats: {stats:?}"
    );
    println!(
        "known SAT instance: {} decisions, {} conflicts, {} learned clauses, max length {}",
        stats.decisions, stats.conflicts, stats.learned_clauses, stats.max_learnt_len
    );
}

#[test]
fn known_unsat_instance_with_units_learns() {
    // (x1 or x2), (not x1 or x2), (x1 or not x2), (not x1 or not x2) is the
    // four-clause contradiction; unit [x3] exercises the unit trail.
    let clauses = vec![vec![3], vec![1, 2], vec![-1, 2], vec![1, -2], vec![-1, -2]];
    let (result, stats) = solve_with_stats(3, &clauses, 100_000);
    assert_eq!(result, CdclResult::Unsat);
    assert!(
        stats.learned_clauses > 0,
        "an UNSAT core must produce learned clauses, stats: {stats:?}"
    );
    assert!(stats.conflicts > 0);
}
