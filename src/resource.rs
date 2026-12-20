//! Process-wide resource budget.
//!
//! The compiler is allowed to use multiple cores, but never the whole machine:
//! the operating system and unrelated user work need headroom. This module is
//! the single source of truth for "how many workers may run at once".
//!
//! Policy:
//! - Target 80% of the logical CPUs for sustained work, hard ceiling 90%.
//! - `NUMLANG_MAX_THREADS` may lower the cap (it is still clamped by the hard
//!   ceiling, so it cannot be used to oversubscribe the machine).
//! - `NUMLANG_MEM_BUDGET_MB` (optional) gives a memory budget in MiB; worker
//!   count is additionally capped by `budget / PER_WORKER_MEM_MB`.
//!
//! Memory is not probed here: doing so portably needs platform FFI, and this
//! crate denies unsafe code outside the runtime module. The budget is supplied
//! by the environment (or the orchestrator/job object) instead; the CPU part is
//! always detected.

use std::sync::OnceLock;

/// Fraction of logical CPUs targeted during sustained work.
pub const CPU_TARGET: f64 = 0.80;
/// Fraction of logical CPUs that must never be exceeded.
pub const CPU_HARD_CEILING: f64 = 0.90;
/// Conservative memory assumed per worker when a memory budget is supplied.
pub const PER_WORKER_MEM_MB: usize = 256;

/// Resolved resource budget for this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceBudget {
    /// Number of logical CPUs reported by the operating system.
    pub logical_cpus: usize,
    /// Maximum number of simultaneous workers.
    pub max_worker_threads: usize,
    /// Optional memory budget in MiB.
    pub mem_budget_mb: Option<usize>,
    /// Whether `NUMLANG_MAX_THREADS` constrained the result.
    pub threads_from_env: bool,
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.trim().parse::<usize>().ok()
}

impl ResourceBudget {
    /// Pure, deterministic budget computation (all host inputs are explicit).
    pub fn compute(
        logical_cpus: usize,
        env_threads: Option<usize>,
        env_mem_mb: Option<usize>,
    ) -> Self {
        let cpus = logical_cpus.max(1);
        let target = ((cpus as f64) * CPU_TARGET).floor() as usize;
        // Floor (not ceil) so the hard ceiling is genuinely never exceeded:
        // e.g. 12 CPUs -> 10 workers (83%), not 11 (92%).
        let hard = (((cpus as f64) * CPU_HARD_CEILING).floor() as usize).clamp(1, cpus);
        let default_cap = target.clamp(1, hard);

        let threads_from_env = env_threads.is_some();
        let cpu_cap = match env_threads {
            Some(requested) => requested.clamp(1, hard),
            None => default_cap,
        };

        let mem_cap = env_mem_mb
            .map(|mb| (mb / PER_WORKER_MEM_MB).max(1))
            .unwrap_or(usize::MAX);

        ResourceBudget {
            logical_cpus: cpus,
            max_worker_threads: cpu_cap.min(mem_cap).max(1),
            mem_budget_mb: env_mem_mb,
            threads_from_env,
        }
    }

    /// Detects the budget of the current process.
    pub fn detect() -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        Self::compute(
            cpus,
            env_usize("NUMLANG_MAX_THREADS"),
            env_usize("NUMLANG_MEM_BUDGET_MB"),
        )
    }

    /// Clamps a requested worker count.
    ///
    /// `requested == 0` means "use the budget". An explicit request is still
    /// capped by the budget's target (not merely the hard ceiling), because
    /// the budget represents the process-wide share this compiler may use.
    /// The result is always at least 1 (zero work still needs one thread) and
    /// never exceeds the number of work items, except that zero work items
    /// yields 1.
    pub fn worker_count(&self, requested: usize, work_items: usize) -> usize {
        let want = if requested == 0 {
            self.max_worker_threads
        } else {
            requested.min(self.max_worker_threads)
        };
        want.min(work_items.max(1)).max(1)
    }
}

/// The process-wide budget, computed once.
pub fn global() -> &'static ResourceBudget {
    static GLOBAL: OnceLock<ResourceBudget> = OnceLock::new();
    GLOBAL.get_or_init(ResourceBudget::detect)
}

/// Clamps a requested worker count against the process-wide budget.
pub fn worker_count(requested: usize, work_items: usize) -> usize {
    global().worker_count(requested, work_items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_machines_still_get_one_worker() {
        assert_eq!(ResourceBudget::compute(1, None, None).max_worker_threads, 1);
        assert_eq!(ResourceBudget::compute(2, None, None).max_worker_threads, 1);
        assert_eq!(ResourceBudget::compute(4, None, None).max_worker_threads, 3);
    }

    #[test]
    fn default_cap_targets_eighty_percent() {
        assert_eq!(ResourceBudget::compute(8, None, None).max_worker_threads, 6);
        assert_eq!(
            ResourceBudget::compute(12, None, None).max_worker_threads,
            9
        );
        assert_eq!(
            ResourceBudget::compute(16, None, None).max_worker_threads,
            12
        );
    }

    #[test]
    fn env_can_lower_but_never_exceed_hard_ceiling() {
        assert_eq!(
            ResourceBudget::compute(12, Some(2), None).max_worker_threads,
            2
        );
        // 90% of 12 = 10.8 -> floor 10; a request of 100 is clamped to 10.
        assert_eq!(
            ResourceBudget::compute(12, Some(100), None).max_worker_threads,
            10
        );
        assert!(ResourceBudget::compute(12, Some(100), None).threads_from_env);
    }

    #[test]
    fn memory_budget_caps_workers() {
        // 1024 MiB / 256 MiB per worker = 4 workers.
        assert_eq!(
            ResourceBudget::compute(16, None, Some(1024)).max_worker_threads,
            4
        );
        // A tiny memory budget still allows one worker.
        assert_eq!(
            ResourceBudget::compute(16, None, Some(32)).max_worker_threads,
            1
        );
    }

    #[test]
    fn worker_count_is_bounded_by_work_and_never_zero() {
        let budget = ResourceBudget::compute(12, None, None);
        assert_eq!(budget.worker_count(0, 0), 1);
        assert_eq!(budget.worker_count(0, 2), 2);
        assert_eq!(budget.worker_count(0, 1000), 9);
        assert_eq!(budget.worker_count(1000, 3), 3);
        assert_eq!(budget.worker_count(4, 1000), 4);
    }
}
