//! Parallel Multi-Threaded Supercompiler Engine.
//!
//! Concurrently drives and supercompiles independent MIR functions across CPU cores
//! using scoped threads and dynamic work-stealing, accelerating project-wide optimization throughput.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use super::drive::SupercompilerStats;
use super::{supercompile_mir_function_with_program, SupercompileMode};
use crate::mir::lower::{MirFunction, MirProgram};

/// Dynamically drives supercompilation across functions using a work-stealing queue.
pub fn supercompile_mir_functions_work_stealing(
    functions: Vec<MirFunction>,
    program_snapshot: Arc<Vec<MirFunction>>,
    mode: SupercompileMode,
    objective: &str,
    num_threads: usize,
) -> (Vec<MirFunction>, SupercompilerStats) {
    let total_funcs = functions.len();
    // Worker count is clamped by the global resource budget (never the whole
    // machine) and by the amount of work.
    let threads_count = crate::resource::worker_count(num_threads, total_funcs);

    if total_funcs == 0 {
        return (Vec::new(), SupercompilerStats::default());
    }

    let nodes_explored = Arc::new(AtomicUsize::new(0));
    let branches_pruned = Arc::new(AtomicUsize::new(0));
    let loops_collapsed = Arc::new(AtomicUsize::new(0));
    let knots_tied = Arc::new(AtomicUsize::new(0));

    let work_items: VecDeque<(usize, MirFunction)> = functions.into_iter().enumerate().collect();
    let work_queue = Arc::new(Mutex::new(work_items));
    let output_slots: Arc<Mutex<Vec<Option<MirFunction>>>> =
        Arc::new(Mutex::new((0..total_funcs).map(|_| None).collect()));

    let objective_str = objective.to_string();

    thread::scope(|s| {
        let mut handles = Vec::new();
        for _ in 0..threads_count {
            let snapshot = Arc::clone(&program_snapshot);
            let queue = Arc::clone(&work_queue);
            let out_slots = Arc::clone(&output_slots);
            let n_exp = Arc::clone(&nodes_explored);
            let b_prun = Arc::clone(&branches_pruned);
            let l_coll = Arc::clone(&loops_collapsed);
            let k_tied = Arc::clone(&knots_tied);
            let obj = objective_str.clone();

            let handle = s.spawn(move || loop {
                let next_item = {
                    match queue.lock() {
                        Ok(mut q) => q.pop_front(),
                        Err(poisoned) => poisoned.into_inner().pop_front(),
                    }
                };

                let Some((idx, mut func)) = next_item else {
                    break;
                };

                if !super::func_is_impure(&func) {
                    let (new_func, mut stats) = match mode {
                        SupercompileMode::Classic => {
                            supercompile_mir_function_with_program(&func, &snapshot)
                        }
                        SupercompileMode::Distill => {
                            let driver = super::SupercompilerDriver::new(&func)
                                .with_program_functions(&snapshot);
                            let mut tree = driver.run();
                            let mut interner_clone = tree.interner.clone();
                            let mut distill =
                                super::distill::DistillationEngine::new(&func, &mut interner_clone);
                            let folds = distill.distill_process_tree(&mut tree);
                            let mut s = tree.stats.clone();
                            s.loops_collapsed += folds;
                            (
                                super::residualize::residualize_process_tree(&tree, &func),
                                s,
                            )
                        }
                        SupercompileMode::Mrsc => {
                            let mrsc_engine = super::mrsc::MultiResultEngine::new(&func, &snapshot);
                            let (best_res, best_tree, _) = match obj.as_str() {
                                "branch" => mrsc_engine
                                    .explore_and_select(&super::mrsc::MinDynamicBranchObjective),
                                "pareto" => {
                                    mrsc_engine.explore_and_select(&super::mrsc::ParetoObjective)
                                }
                                _ => mrsc_engine
                                    .explore_and_select(&super::mrsc::MinCodeSizeObjective),
                            };
                            (best_res, best_tree.stats.clone())
                        }
                        SupercompileMode::MrscExhaustive => {
                            let mrsc_obj = match obj.as_str() {
                                "speed" => super::mrsc::MrscObjective::Speed,
                                "size" => super::mrsc::MrscObjective::Size,
                                _ => super::mrsc::MrscObjective::Balanced,
                            };
                            let config = super::mrsc_oracle::IddfsOracleConfig {
                                min_depth: 2,
                                max_depth: 24,
                                step_depth: 2,
                                objective: mrsc_obj,
                                exhaustive: true,
                            };
                            let oracle =
                                super::mrsc_oracle::MrscOracleEngine::new(&func, &snapshot, config);
                            let (_frontier, winner) = oracle.explore_iddfs();
                            (winner.residual, winner.tree.stats.clone())
                        }
                    };

                    // Same acceptance gate as the sequential driver.  For
                    // Distill/MRSC modes this is the conservative Classic
                    // gate (no profitability bonus), so the parallel path can
                    // never accept a residual the sequential path rejects.
                    if super::residual_is_acceptable(&func, &new_func, &stats) {
                        func = new_func;
                    } else {
                        super::reset_reverted_stats(&mut stats, &func);
                    }

                    n_exp.fetch_add(stats.nodes_explored, Ordering::Relaxed);
                    b_prun.fetch_add(stats.branches_pruned, Ordering::Relaxed);
                    l_coll.fetch_add(stats.loops_collapsed, Ordering::Relaxed);
                    k_tied.fetch_add(stats.knots_tied, Ordering::Relaxed);
                }

                match out_slots.lock() {
                    Ok(mut slots) => slots[idx] = Some(func),
                    Err(poisoned) => poisoned.into_inner()[idx] = Some(func),
                }
            });
            handles.push(handle);
        }

        for h in handles {
            let _ = h.join();
        }
    });

    let raw_results = match output_slots.lock() {
        Ok(mut s) => std::mem::take(&mut *s),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    };

    let processed: Vec<MirFunction> = raw_results.into_iter().flatten().collect();

    let stats = SupercompilerStats {
        nodes_explored: nodes_explored.load(Ordering::Relaxed),
        branches_pruned: branches_pruned.load(Ordering::Relaxed),
        loops_collapsed: loops_collapsed.load(Ordering::Relaxed),
        knots_tied: knots_tied.load(Ordering::Relaxed),
        calls_inlined: 0,
        sc_bce_eliminated: 0,
        residual_block_count: 0,
        residual_stmt_count: 0,
        time_spent_ms: 0,
    };

    (processed, stats)
}

/// Supercompiles an entire MIR program across multiple CPU threads concurrently using dynamic work-stealing.
pub fn supercompile_mir_program_parallel(
    program: &mut MirProgram,
    mode: SupercompileMode,
    objective: &str,
    num_threads: usize,
) -> SupercompilerStats {
    let threads_count = crate::resource::worker_count(num_threads, program.functions.len());

    // If small number of functions, use standard path
    if program.functions.len() <= 1 || threads_count <= 1 {
        return super::supercompile_mir_program_with_mode(program, mode, objective);
    }

    let program_funcs_snapshot = Arc::new(program.functions.clone());
    let funcs = std::mem::take(&mut program.functions);

    let (processed, stats) = supercompile_mir_functions_work_stealing(
        funcs,
        program_funcs_snapshot,
        mode,
        objective,
        threads_count,
    );

    program.functions = processed;
    stats
}

/// Resolves how many workers a parallel map may actually use.
///
/// Returns `1` when no parallelism was requested (`requested == 0`), when
/// profiling is active (the supercompiler profile is thread-local, so work
/// must stay on the caller thread), or when there is nothing to parallelise
/// (`work_items <= 1`).  Otherwise the request is clamped by the process-wide
/// resource budget via [`crate::resource::worker_count`].
pub fn resolve_worker_count(requested: usize, work_items: usize, profiling: bool) -> usize {
    if requested == 0 || profiling || work_items <= 1 {
        1
    } else {
        crate::resource::worker_count(requested, work_items)
    }
}

/// Maps `f` over `items` on at most `workers` scoped threads and returns the
/// results in input order.
///
/// `workers <= 1` (or a single item) runs inline on the caller thread, which
/// keeps thread-local state and stack behaviour identical to the sequential
/// path.  A worker panic is re-raised on the caller after every worker has
/// been joined, matching sequential panic semantics.
pub fn parallel_map_ordered<T, R, F>(items: Vec<T>, workers: usize, f: F) -> Vec<R>
where
    T: Send,
    R: Send,
    F: Fn(usize, T) -> R + Sync,
{
    let total = items.len();
    let workers = workers.max(1).min(total.max(1));
    if workers == 1 {
        return items
            .into_iter()
            .enumerate()
            .map(|(idx, item)| f(idx, item))
            .collect();
    }

    let queue = Mutex::new(items.into_iter().enumerate().collect::<VecDeque<_>>());
    let slots: Mutex<Vec<Option<R>>> = Mutex::new((0..total).map(|_| None).collect());
    let f = &f;

    let panic_payload = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let queue = &queue;
            let slots = &slots;
            handles.push(scope.spawn(move || loop {
                let next = match queue.lock() {
                    Ok(mut q) => q.pop_front(),
                    Err(poisoned) => poisoned.into_inner().pop_front(),
                };
                let Some((idx, item)) = next else {
                    break;
                };
                let value = f(idx, item);
                match slots.lock() {
                    Ok(mut slots) => slots[idx] = Some(value),
                    Err(poisoned) => poisoned.into_inner()[idx] = Some(value),
                }
            }));
        }
        let mut payload = None;
        for handle in handles {
            if let Err(err) = handle.join() {
                payload.get_or_insert(err);
            }
        }
        payload
    });

    if let Some(payload) = panic_payload {
        std::panic::resume_unwind(payload);
    }

    let slots = match slots.into_inner() {
        Ok(slots) => slots,
        Err(poisoned) => poisoned.into_inner(),
    };
    // Every queued item is popped exactly once and a panic would already have
    // been resumed, so no slot can be empty here.
    let mapped: Vec<R> = slots.into_iter().flatten().collect();
    debug_assert_eq!(mapped.len(), total);
    mapped
}

#[cfg(test)]
mod ordered_parallel_tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;

    #[test]
    fn preserves_input_order() {
        let out = parallel_map_ordered((0..100).collect(), 4, |_, v| v * 2);
        assert_eq!(out, (0..100).map(|v| v * 2).collect::<Vec<_>>());
    }

    #[test]
    fn caps_worker_threads() {
        let ids: Mutex<HashSet<std::thread::ThreadId>> = Mutex::new(HashSet::new());
        let out = parallel_map_ordered((0..100).collect(), 4, |_, v| {
            ids.lock().unwrap().insert(std::thread::current().id());
            v
        });
        assert_eq!(out.len(), 100);
        let count = ids.lock().unwrap().len();
        assert!((1..=4).contains(&count), "used {count} threads");
    }

    #[test]
    fn single_worker_runs_inline() {
        let caller = std::thread::current().id();
        let out = parallel_map_ordered(vec![1, 2, 3], 1, |_, v| {
            assert_eq!(std::thread::current().id(), caller);
            v + 1
        });
        assert_eq!(out, vec![2, 3, 4]);
    }

    #[test]
    #[should_panic(expected = "boom")]
    fn propagates_worker_panic() {
        let _ = parallel_map_ordered((0..10).collect(), 4, |_, v| {
            if v == 3 {
                panic!("boom");
            }
            v
        });
    }

    #[test]
    fn resolve_worker_count_respects_sequential_cases() {
        // No request, profiling, and a single work item all stay sequential.
        assert_eq!(resolve_worker_count(0, 100, false), 1);
        assert_eq!(resolve_worker_count(8, 100, true), 1);
        assert_eq!(resolve_worker_count(1, 100, false), 1);
        // An explicit request is still bounded by the global resource budget.
        assert!(
            resolve_worker_count(1000, 100, false) <= crate::resource::global().max_worker_threads
        );
    }
}
