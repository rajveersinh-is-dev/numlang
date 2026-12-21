use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::time::Instant;

use super::generalize::{
    solve_coupled_2var_recurrence, solve_recurrence, solve_recurrence_modular,
};
use super::state::{Interval, SymbolicState};
use super::term::{SymTerm, SymTermId, TermInterner};
use super::whistle::is_embedded;
use crate::ast::{BinaryOp, UnaryOp};
use crate::mir::dominance::detect_loops;
use crate::mir::lower::{MirBasicBlock, MirFunction, Rvalue, Statement};
use crate::mir::memory_ssa::MemoryVersionId;
use crate::mir::{compute_cfg, BasicBlockId, Place, Projection, Terminator};
use crate::typecheck::types::Type;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessNodeId(pub usize);

#[derive(Debug, Clone)]
pub enum ProcessEdge {
    Step(ProcessNodeId),
    BranchTrue(ProcessNodeId, SymTermId),
    BranchFalse(ProcessNodeId, SymTermId),
    Knot(ProcessNodeId),
}

/// CPS Driving task representing explicit steps in the work-queue trampoline.
#[derive(Debug, Clone)]
pub enum DriveTask {
    /// Process the current basic block and evaluate statements & terminator.
    ProcessNode {
        node_id: ProcessNodeId,
        depth: usize,
    },
    /// Handle CFG transition to `next_state` (instance checking, whistle & recurrence test, stepping).
    HandleTransition {
        from_id: ProcessNodeId,
        next_state: Box<SymbolicState>,
        depth: usize,
    },
}

#[derive(Debug, Clone)]
pub struct ProcessNode {
    pub id: ProcessNodeId,
    pub state: SymbolicState,
    pub edges: Vec<ProcessEdge>,
    pub return_term: Option<SymTermId>,
    pub overflow: bool,
    pub side_effects: Vec<SymTermId>,
}

#[derive(Debug, Clone, Default)]
pub struct SupercompilerStats {
    pub nodes_explored: usize,
    pub branches_pruned: usize,
    pub loops_collapsed: usize,
    pub knots_tied: usize,
    pub calls_inlined: usize,
    pub sc_bce_eliminated: usize,
    // Phase 35: Residual code-size metrics (set by compact.rs after compaction)
    pub residual_block_count: usize,
    pub residual_stmt_count: usize,
    /// Wall-clock milliseconds consumed by driving before completion or timeout.
    /// Only populated when a `time_budget_ms` is configured and fires.
    pub time_spent_ms: u64,
}

impl fmt::Display for SupercompilerStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "nodes: {}, branches pruned: {}, loops collapsed: {}, knots tied: {}, calls inlined: {}, sc bce eliminated: {}, residual blocks: {}, residual stmts: {}",
            self.nodes_explored, self.branches_pruned, self.loops_collapsed, self.knots_tied, self.calls_inlined, self.sc_bce_eliminated, self.residual_block_count, self.residual_stmt_count
        )
    }
}

/// A single whistle-firing event — records that the HE check detected `ancestor ⊴ descendant`
/// at node `from_id`, causing a knot to be tied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhistleFiring {
    /// The node that was being driven when the whistle fired.
    pub from_id: ProcessNodeId,
    /// The ancestor node whose state embeds into the current state.
    pub ancestor_id: ProcessNodeId,
    /// The kind of stopping: HE whistle or header-visit cutoff.
    pub kind: WhistleKind,
}

/// Result of attempting to solve a loop recurrence to closed form.
#[derive(Debug, Clone, PartialEq)]
pub enum RecurrenceResult {
    /// Successfully solved to a scalar closed-form state.
    Solved(Box<SymbolicState>),
    /// Loop contains internal branches (e.g. if-statements in body) and cannot be collapsed.
    UnsolvableBranchingBody,
    /// Loop history did not match any recognizable recurrence pattern.
    UnsolvableNoPattern,
}

#[derive(Debug, Clone, PartialEq)]
enum AccumulatorLoopResult {
    Solved(Vec<(Place, SymTermId)>, Place),
    BranchingBody,
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhistleKind {
    /// Homeomorphic embedding detected (state_embeds returned true).
    HomeomorphicEmbedding,
    /// Header visit count >= 3 (empirical cutoff; no HE check fired first).
    HeaderVisitCutoff,
}

/// A complete termination certificate for one function's process tree.
/// Presence of this struct (with a non-empty `firings` vec) proves that
/// the driving loop terminated by whistle, not by accident.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminationWitness {
    pub firings: Vec<WhistleFiring>,
}

#[derive(Debug, Clone)]
pub struct ProcessTree {
    pub nodes: Vec<ProcessNode>,
    pub root: ProcessNodeId,
    pub interner: TermInterner,
    pub stats: SupercompilerStats,
    pub witness: TerminationWitness,
}

impl ProcessTree {
    pub fn display(&self) -> String {
        let mut out = String::new();
        out.push_str("Process Tree:\n");
        for node in &self.nodes {
            out.push_str(&format!(
                "  Node #{}: block = BasicBlockId({})\n",
                node.id.0, node.state.block.0
            ));
            if let Some(ret) = node.return_term {
                out.push_str(&format!("    Return: {}\n", ret));
            }
            for edge in &node.edges {
                match edge {
                    ProcessEdge::Step(next) => {
                        out.push_str(&format!("    -> Step to Node #{}\n", next.0));
                    }
                    ProcessEdge::BranchTrue(next, cond) => {
                        out.push_str(&format!(
                            "    -> BranchTrue to Node #{} [condition: {}]\n",
                            next.0, cond
                        ));
                    }
                    ProcessEdge::BranchFalse(next, cond) => {
                        out.push_str(&format!(
                            "    -> BranchFalse to Node #{} [condition: !{}]\n",
                            next.0, cond
                        ));
                    }
                    ProcessEdge::Knot(anc) => {
                        out.push_str(&format!("    -> Knot to Ancestor Node #{}\n", anc.0));
                    }
                }
            }
        }
        out.push_str(&format!("  Stats: {}\n", self.stats));
        out
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DriverConfig {
    pub max_depth: usize,
    pub max_unroll_depth: usize,
    pub solve_recurrences: bool,
    pub inline_calls: bool,
    pub max_inline_depth: usize,
    pub max_inline_nodes: usize,
    pub inline_loop_body_calls: bool,
    /// Optional wall-clock budget for the driving trampoline. `None` (the
    /// default) means no timeout, so existing callers keep their behaviour.
    pub time_budget_ms: Option<u64>,
}

impl Default for DriverConfig {
    fn default() -> Self {
        DriverConfig {
            max_depth: 2048,
            max_unroll_depth: 0,
            solve_recurrences: true,
            inline_calls: true,
            max_inline_depth: 8,
            max_inline_nodes: 512,
            inline_loop_body_calls: false,
            time_budget_ms: None,
        }
    }
}

/// Outcome of a single trampoline run. `TimedOut` means the configured time
/// budget was exhausted and the work queue was cleared, leaving a partial tree
/// that signals graceful fallback to the baseline MIR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveOutcome {
    Completed,
    TimedOut,
}

pub struct SupercompilerDriver<'a> {
    func: &'a MirFunction,
    nodes: Vec<ProcessNode>,
    parents: Vec<Option<ProcessNodeId>>,
    interner: TermInterner,
    block_map: HashMap<BasicBlockId, &'a MirBasicBlock>,
    loop_headers: std::collections::HashSet<BasicBlockId>,
    natural_loops: HashMap<BasicBlockId, std::collections::HashSet<BasicBlockId>>,
    next_node_id: usize,
    max_depth: usize,
    active_places: Vec<Place>,
    stats: SupercompilerStats,
    program_funcs: HashMap<String, &'a MirFunction>,
    call_stack: Vec<(String, Vec<SymTermId>)>,
    pub config: DriverConfig,
    witness: TerminationWitness,
    param_refinements: HashMap<String, Interval>,
    /// Start of the current drive, used for the optional wall-clock budget.
    start_time: Instant,
    /// Set when the time budget fires; drives the fallback signal in the tree.
    timed_out: bool,
    /// Memo for [`TermInterner::is_safe_to_speculate`]: terms are immutable and
    /// hash-consed, so a term's answer never changes during a drive.
    speculate_cache: HashMap<SymTermId, bool>,
    /// Per-(process node, active place) cache of `state.env` lookups, indexed
    /// `node_id * active_places.len() + place_idx`. Node states are immutable
    /// after allocation, except the Return rewrite which clears that node's row.
    /// `Some(None)` records an absent place so misses are not recomputed.
    value_memo: Vec<Option<Option<SymTermId>>>,
    /// Same cache for the in-flight transition state (`next_state`), which is
    /// not a process node yet. Reset at the start of every transition.
    scratch_value_memo: Vec<Option<Option<SymTermId>>>,
}

impl<'a> SupercompilerDriver<'a> {
    pub fn new(func: &'a MirFunction) -> Self {
        let block_map: HashMap<BasicBlockId, &'a MirBasicBlock> =
            func.blocks.iter().map(|b| (b.id.clone(), b)).collect();

        let (preds, succs) = compute_cfg(&func.blocks);
        let all_block_ids: Vec<BasicBlockId> = func.blocks.iter().map(|b| b.id.clone()).collect();
        let entry = func.blocks[0].id.clone();
        let dom =
            crate::mir::dominance::compute_dominance(entry.clone(), &preds, &succs, &all_block_ids);
        let loop_info = detect_loops(entry, &preds, &succs, &all_block_ids, &dom);

        let mut active_places = Vec::new();
        for local in &func.locals {
            active_places.push(Place {
                local: local.name.clone(),
                projections: vec![],
            });
        }
        let n_places = active_places.len();

        let mut interner = TermInterner::new();
        let initial_param_terms: Vec<SymTermId> = func
            .params
            .iter()
            .map(|(p, ty)| {
                interner.intern_var(
                    Place {
                        local: p.clone(),
                        projections: vec![],
                    },
                    ty.clone(),
                )
            })
            .collect();

        SupercompilerDriver {
            func,
            nodes: Vec::new(),
            parents: Vec::new(),
            interner,
            block_map,
            loop_headers: loop_info.headers,
            natural_loops: loop_info.natural_loops,
            next_node_id: 0,
            max_depth: 2048,
            active_places,
            stats: SupercompilerStats::default(),
            program_funcs: HashMap::new(),
            call_stack: vec![(func.name.clone(), initial_param_terms)],
            config: DriverConfig::default(),
            witness: TerminationWitness::default(),
            param_refinements: HashMap::new(),
            start_time: Instant::now(),
            timed_out: false,
            speculate_cache: HashMap::new(),
            value_memo: Vec::new(),
            scratch_value_memo: vec![None; n_places],
        }
    }

    pub fn with_config(mut self, config: DriverConfig) -> Self {
        self.max_depth = config.max_depth;
        self.config = config;
        self
    }

    pub fn with_unroll_depth(mut self, depth: usize) -> Self {
        self.config.max_unroll_depth = depth;
        self
    }

    pub fn with_recurrence_solving(mut self, enable: bool) -> Self {
        self.config.solve_recurrences = enable;
        self
    }

    pub fn with_inlining(mut self, enable: bool) -> Self {
        self.config.inline_calls = enable;
        self
    }

    pub fn with_max_inline_depth(mut self, depth: usize) -> Self {
        self.config.max_inline_depth = depth;
        self
    }

    pub fn with_max_inline_nodes(mut self, nodes: usize) -> Self {
        self.config.max_inline_nodes = nodes;
        self
    }

    pub fn with_inline_loop_body_calls(mut self, enable: bool) -> Self {
        self.config.inline_loop_body_calls = enable;
        self
    }

    pub fn with_program_functions(mut self, funcs: &'a [MirFunction]) -> Self {
        self.program_funcs = funcs.iter().map(|f| (f.name.clone(), f)).collect();
        self
    }

    pub fn with_program_functions_map(mut self, map: HashMap<String, &'a MirFunction>) -> Self {
        self.program_funcs = map;
        self
    }

    pub fn with_call_stack(mut self, stack: Vec<(String, Vec<SymTermId>)>) -> Self {
        self.call_stack = stack;
        self
    }

    pub fn with_param_refinement(mut self, param_name: &str, iv: Interval) -> Self {
        self.param_refinements.insert(param_name.to_string(), iv);
        self
    }

    pub fn interner(&self) -> &TermInterner {
        &self.interner
    }

    pub fn interner_mut(&mut self) -> &mut TermInterner {
        &mut self.interner
    }

    pub fn run(mut self) -> ProcessTree {
        if self.func.blocks.is_empty() {
            return ProcessTree {
                nodes: Vec::new(),
                root: ProcessNodeId(0),
                interner: self.interner,
                stats: self.stats,
                witness: self.witness,
            };
        }

        let entry_id = self.func.blocks[0].id.clone();
        let mut initial_state = SymbolicState::new(entry_id, MemoryVersionId::LIVE_ON_ENTRY);

        // Bind function parameters to symbolic variables
        for (param_name, param_ty) in &self.func.params {
            let p = Place {
                local: param_name.clone(),
                projections: vec![],
            };
            let term = self.interner.intern_var(p.clone(), param_ty.clone());
            initial_state.set_value(p, term);
            if let Some(iv) = self.param_refinements.get(param_name) {
                initial_state.refine(term, iv.clone());
            }
        }

        self.run_with_initial_state(initial_state)
    }

    pub fn run_with_initial_state(mut self, initial_state: SymbolicState) -> ProcessTree {
        if self.func.blocks.is_empty() {
            return ProcessTree {
                nodes: Vec::new(),
                root: ProcessNodeId(0),
                interner: self.interner,
                stats: self.stats,
                witness: self.witness,
            };
        }

        let root_id = self.alloc_node(initial_state);
        let mut work_queue = VecDeque::new();
        work_queue.push_back(DriveTask::ProcessNode {
            node_id: root_id,
            depth: 0,
        });

        // Begin the budget at the actual drive, not at driver construction, so
        // configuration time cannot consume it.
        self.start_time = Instant::now();
        let outcome = self.trampoline_drive(&mut work_queue);

        if outcome == DriveOutcome::TimedOut {
            // Mark the root as overflow so residualization emits `Unreachable`
            // at the entry block. The existing `has_unreachable` guard in the
            // supercompilation pipeline then reverts to the original baseline
            // MIR instead of committing a partially-explored residual.
            self.timed_out = true;
            self.nodes[root_id.0].overflow = true;
            self.nodes[root_id.0].return_term = None;
            self.nodes[root_id.0].edges.clear();
        }

        self.stats.nodes_explored = self.nodes.len();

        ProcessTree {
            nodes: self.nodes,
            root: root_id,
            interner: self.interner,
            stats: self.stats,
            witness: self.witness,
        }
    }

    fn alloc_node(&mut self, state: SymbolicState) -> ProcessNodeId {
        let id = ProcessNodeId(self.next_node_id);
        self.next_node_id += 1;
        self.nodes.push(ProcessNode {
            id,
            state,
            edges: Vec::new(),
            return_term: None,
            overflow: false,
            side_effects: Vec::new(),
        });
        self.parents.push(None);
        self.value_memo
            .resize(self.value_memo.len() + self.active_places.len(), None);
        id
    }

    fn alloc_child_node(
        &mut self,
        parent_id: ProcessNodeId,
        state: SymbolicState,
    ) -> ProcessNodeId {
        let id = ProcessNodeId(self.next_node_id);
        self.next_node_id += 1;
        self.nodes.push(ProcessNode {
            id,
            state,
            edges: Vec::new(),
            return_term: None,
            overflow: false,
            side_effects: Vec::new(),
        });
        self.parents.push(Some(parent_id));
        self.value_memo
            .resize(self.value_memo.len() + self.active_places.len(), None);
        id
    }

    /// Memoized `self.nodes[node].state.get_value(&active_places[idx])`.
    fn node_value(&mut self, node: ProcessNodeId, idx: usize) -> Option<SymTermId> {
        let key = node.0 * self.active_places.len() + idx;
        if let Some(cached) = self.value_memo[key] {
            return cached;
        }
        let value = self.nodes[node.0].state.get_value(&self.active_places[idx]);
        self.value_memo[key] = Some(value);
        value
    }

    /// Memoized `curr.get_value(&active_places[idx])` for the in-flight
    /// transition state. `curr` is immutable during a transition, and the memo
    /// is cleared at the start of each one.
    fn scratch_value(&mut self, idx: usize, curr: &SymbolicState) -> Option<SymTermId> {
        if let Some(cached) = self.scratch_value_memo[idx] {
            return cached;
        }
        let value = curr.get_value(&self.active_places[idx]);
        self.scratch_value_memo[idx] = Some(value);
        value
    }

    /// Driver-local mirror of [`super::whistle::is_instance_of`] reading both
    /// sides through the per-node / per-transition value memos.
    ///
    /// The two memo lookups are inlined by hand: at `opt-level = 0` the
    /// compiler does not inline the `node_value`/`scratch_value` helpers, and
    /// this loop runs millions of times per benchmark. Iteration order,
    /// short-circuiting and the returned boolean are exactly the free
    /// function's.
    fn is_instance_of_memo(&mut self, anc_id: ProcessNodeId, curr: &SymbolicState) -> bool {
        if self.nodes[anc_id.0].state.block != curr.block {
            return false;
        }
        let n = self.active_places.len();
        let base = anc_id.0 * n;
        for idx in 0..n {
            let t_anc = match self.value_memo[base + idx] {
                Some(cached) => cached,
                None => {
                    let value = self.nodes[anc_id.0]
                        .state
                        .get_value(&self.active_places[idx]);
                    self.value_memo[base + idx] = Some(value);
                    value
                }
            };
            let t_curr = match self.scratch_value_memo[idx] {
                Some(cached) => cached,
                None => {
                    let value = curr.get_value(&self.active_places[idx]);
                    self.scratch_value_memo[idx] = Some(value);
                    value
                }
            };
            if t_anc != t_curr {
                return false;
            }
        }
        true
    }

    /// Driver-local mirror of [`super::whistle::state_embeds`] reading both
    /// sides through the per-node / per-transition value memos, with the memo
    /// lookups inlined by hand for the same reason as
    /// [`Self::is_instance_of_memo`]. `ConstInt` handling, size/depth filters
    /// and the `any_embedded` logic are kept verbatim.
    fn state_embeds_memo(&mut self, anc_id: ProcessNodeId, curr: &SymbolicState) -> bool {
        if self.nodes[anc_id.0].state.block != curr.block {
            return false;
        }
        let n = self.active_places.len();
        let base = anc_id.0 * n;
        let mut any_embedded = false;
        for idx in 0..n {
            let t_anc = match self.value_memo[base + idx] {
                Some(cached) => cached,
                None => {
                    let value = self.nodes[anc_id.0]
                        .state
                        .get_value(&self.active_places[idx]);
                    self.value_memo[base + idx] = Some(value);
                    value
                }
            };
            let t_curr = match self.scratch_value_memo[idx] {
                Some(cached) => cached,
                None => {
                    let value = curr.get_value(&self.active_places[idx]);
                    self.scratch_value_memo[idx] = Some(value);
                    value
                }
            };
            if let (Some(t_anc), Some(t_curr)) = (t_anc, t_curr) {
                // Fast O(1) identity check via canonical hash-consing:
                // if term IDs are identical, t_anc trivially embeds in t_curr!
                if t_anc == t_curr {
                    if let SymTerm::ConstInt(_, _) = self.interner.get(t_anc) {
                        continue;
                    }
                    any_embedded = true;
                    continue;
                }

                // Concrete constant values represent finite loop unrolling progress, not unbounded symbolic expression growth.
                if let (SymTerm::ConstInt(_, _), SymTerm::ConstInt(_, _)) =
                    (self.interner.get(t_anc), self.interner.get(t_curr))
                {
                    continue;
                }

                // Fast O(1) size and depth filters:
                if self.interner.size(t_anc) > self.interner.size(t_curr)
                    || self.interner.depth(t_anc) > self.interner.depth(t_curr)
                {
                    return false;
                }

                if is_embedded(t_anc, t_curr, &self.interner) {
                    any_embedded = true;
                } else {
                    return false;
                }
            }
        }
        any_embedded
    }

    pub fn reconstruct_ancestors(&self, start_id: ProcessNodeId) -> Vec<ProcessNodeId> {
        let mut ancestors = Vec::new();
        let mut curr = self.parents.get(start_id.0).copied().flatten();
        while let Some(node_id) = curr {
            ancestors.push(node_id);
            curr = self.parents.get(node_id.0).copied().flatten();
        }
        ancestors.reverse();
        ancestors
    }

    /// Returns true once the configured wall-clock budget has been exhausted.
    /// Elapsed time is recorded in `stats.time_spent_ms` at that moment.
    fn check_time_budget(&mut self) -> bool {
        if let Some(budget_ms) = self.config.time_budget_ms {
            let elapsed_ms = self.start_time.elapsed().as_millis() as u64;
            if elapsed_ms >= budget_ms {
                // Keep the telemetry strictly positive so a zero/tiny budget
                // still produces an observable timeout signal.
                self.stats.time_spent_ms = elapsed_ms.max(1);
                return true;
            }
        }
        false
    }

    /// Drives the work queue to completion, or aborts deterministically when
    /// the optional time budget fires. The check happens at task boundaries
    /// (before every task, and again after CFG transitions added new work), so
    /// the outcome never depends on timing inside an individual task.
    pub fn trampoline_drive(&mut self, work_queue: &mut VecDeque<DriveTask>) -> DriveOutcome {
        while let Some(task) = work_queue.pop_back() {
            if self.check_time_budget() {
                work_queue.clear();
                self.timed_out = true;
                return DriveOutcome::TimedOut;
            }

            let was_transition = matches!(&task, DriveTask::HandleTransition { .. });
            match task {
                DriveTask::ProcessNode { node_id, depth } => {
                    self.execute_process_node(node_id, depth, work_queue);
                }
                DriveTask::HandleTransition {
                    from_id,
                    next_state,
                    depth,
                } => {
                    self.execute_handle_transition(from_id, *next_state, depth, work_queue);
                }
            }

            // Transitions may have enqueued more tasks; check again so a long
            // chain of transitions cannot overshoot the budget.
            if was_transition && self.check_time_budget() {
                work_queue.clear();
                self.timed_out = true;
                return DriveOutcome::TimedOut;
            }
        }
        DriveOutcome::Completed
    }

    /// Whether the most recent drive was cut short by the time budget.
    pub fn timed_out(&self) -> bool {
        self.timed_out
    }

    pub fn drive_node(
        &mut self,
        node_id: ProcessNodeId,
        _ancestor_stack: &mut Vec<ProcessNodeId>,
        depth: usize,
    ) {
        let mut work_queue = VecDeque::new();
        work_queue.push_back(DriveTask::ProcessNode { node_id, depth });
        let _ = self.trampoline_drive(&mut work_queue);
    }

    fn execute_process_node(
        &mut self,
        node_id: ProcessNodeId,
        depth: usize,
        work_queue: &mut VecDeque<DriveTask>,
    ) {
        if depth >= self.max_depth || self.nodes.len() >= self.config.max_inline_nodes {
            self.nodes[node_id.0].overflow = true;
            return;
        }

        let current_state = self.nodes[node_id.0].state.clone();
        // The block map stores `&'a MirBasicBlock`; copying the reference detaches
        // it from the `&self` borrow, so statements/terminator can be borrowed
        // directly instead of deep-cloned for every process node.
        let block = match self.block_map.get(&current_state.block).copied() {
            Some(b) => b,
            None => return,
        };
        let statements = &block.statements;
        let terminator = &block.terminator;

        // Step 1: Drive all statements in current block sequentially
        let mut working_state = current_state;
        for stmt in statements {
            let is_impure = match stmt {
                Statement::Assign(_, Rvalue::Call(callee, _)) => {
                    callee == "println" || callee == "print" || callee == "exit"
                }
                _ => false,
            };
            self.drive_statement(stmt, &mut working_state);
            // A division/remainder can trap at run time.  Its result may be
            // unused in the residual, but the trap is observable, so it must be
            // preserved like a side effect.  A strictly positive constant
            // divisor cannot trap (it is neither zero nor -1).
            let is_trapping = match stmt {
                Statement::Assign(_, Rvalue::BinaryOp(BinaryOp::Div | BinaryOp::Mod, _, rhs)) => {
                    match working_state.get_value(rhs) {
                        Some(t) => {
                            !matches!(self.interner.get(t), SymTerm::ConstInt(v, _) if *v > 0)
                        }
                        None => true,
                    }
                }
                _ => false,
            };
            if is_impure || is_trapping {
                let Statement::Assign(dest, _) = stmt;
                if let Some(t) = working_state.get_value(dest) {
                    self.nodes[node_id.0].side_effects.push(t);
                }
            }
        }

        // Step 2: Handle block terminator
        match terminator {
            Terminator::Return { value } => {
                let ret_term = value.as_ref().and_then(|p| working_state.get_value(p));
                self.nodes[node_id.0].return_term = ret_term;
                self.nodes[node_id.0].state = working_state;
                // The node's state just changed: drop any memoized lookups for
                // it so the per-node memo never observes a stale env.
                let n_places = self.active_places.len();
                let row_start = node_id.0 * n_places;
                self.value_memo[row_start..row_start + n_places].fill(None);
            }
            Terminator::Branch { target } => {
                let mut next_state = working_state;
                next_state.block = target.clone();
                work_queue.push_back(DriveTask::HandleTransition {
                    from_id: node_id,
                    next_state: Box::new(next_state),
                    depth,
                });
            }
            Terminator::BranchIf {
                condition,
                then_target,
                else_target,
            } => {
                let cond_term = working_state
                    .get_value(condition)
                    .unwrap_or_else(|| self.interner.intern_var(condition.clone(), Type::Bool));

                let cond_root = working_state.path_constraints.find_leader(cond_term);

                // Check interval-based condition evaluation
                let mut is_bce_elim = false;
                let interval_eval =
                    if let SymTerm::Binary(op, left, right, _) = self.interner.get(cond_root) {
                        let l_iv = self.get_term_interval(*left, &working_state);
                        let r_iv = self.get_term_interval(*right, &working_state);
                        let res = evaluate_comparison_intervals(*op, &l_iv, &r_iv);
                        if res == Some(true) {
                            if let (Some(_), BinaryOp::Lt | BinaryOp::Le) = (r_iv.lo, op) {
                                if r_iv.lo == r_iv.hi && l_iv.definitely_nonneg() {
                                    is_bce_elim = true;
                                }
                            }
                        }
                        res
                    } else {
                        None
                    };

                // Positive constraint evaluation combined with refinement interval check
                let evaluated = working_state
                    .path_constraints
                    .evaluate_condition(cond_term, &self.interner)
                    .or(interval_eval);

                match evaluated {
                    Some(true) => {
                        self.stats.branches_pruned += 1;
                        if is_bce_elim {
                            self.stats.sc_bce_eliminated += 1;
                        }
                        let mut next_state = working_state;
                        next_state.block = then_target.clone();
                        next_state
                            .path_constraints
                            .add_condition(cond_term, true, &self.interner);
                        narrow_condition_intervals(
                            cond_term,
                            true,
                            &mut next_state,
                            &self.interner,
                        );
                        work_queue.push_back(DriveTask::HandleTransition {
                            from_id: node_id,
                            next_state: Box::new(next_state),
                            depth,
                        });
                    }
                    Some(false) => {
                        self.stats.branches_pruned += 1;
                        let mut next_state = working_state;
                        next_state.block = else_target.clone();
                        next_state
                            .path_constraints
                            .add_condition(cond_term, false, &self.interner);
                        narrow_condition_intervals(
                            cond_term,
                            false,
                            &mut next_state,
                            &self.interner,
                        );
                        work_queue.push_back(DriveTask::HandleTransition {
                            from_id: node_id,
                            next_state: Box::new(next_state),
                            depth,
                        });
                    }
                    None => {
                        let mut then_state = working_state.clone();
                        then_state.block = then_target.clone();
                        then_state
                            .path_constraints
                            .add_condition(cond_term, true, &self.interner);
                        narrow_condition_intervals(
                            cond_term,
                            true,
                            &mut then_state,
                            &self.interner,
                        );

                        let mut else_state = working_state;
                        else_state.block = else_target.clone();
                        else_state
                            .path_constraints
                            .add_condition(cond_term, false, &self.interner);
                        narrow_condition_intervals(
                            cond_term,
                            false,
                            &mut else_state,
                            &self.interner,
                        );

                        // Dead-branch pruning if an interval becomes empty
                        let then_dead = then_state.refinements.values().any(|iv| iv.is_empty());
                        let else_dead = else_state.refinements.values().any(|iv| iv.is_empty());

                        if then_dead && !else_dead {
                            self.stats.branches_pruned += 1;
                            work_queue.push_back(DriveTask::HandleTransition {
                                from_id: node_id,
                                next_state: Box::new(else_state),
                                depth,
                            });
                            return;
                        }
                        if else_dead && !then_dead {
                            self.stats.branches_pruned += 1;
                            work_queue.push_back(DriveTask::HandleTransition {
                                from_id: node_id,
                                next_state: Box::new(then_state),
                                depth,
                            });
                            return;
                        }
                        if then_dead && else_dead {
                            self.nodes[node_id.0].overflow = true;
                            return;
                        }

                        if self.nodes.len() >= self.config.max_inline_nodes {
                            let ancestors = self.reconstruct_ancestors(node_id);
                            for &anc_id in ancestors.iter().rev() {
                                if self.nodes[anc_id.0].state.block
                                    == self.nodes[node_id.0].state.block
                                {
                                    self.stats.knots_tied += 1;
                                    self.nodes[node_id.0].edges.push(ProcessEdge::Knot(anc_id));
                                    self.witness.firings.push(WhistleFiring {
                                        from_id: node_id,
                                        ancestor_id: anc_id,
                                        kind: WhistleKind::HeaderVisitCutoff,
                                    });
                                    return;
                                }
                            }
                            self.nodes[node_id.0].overflow = true;
                            return;
                        }

                        // Split into two child branches in the process tree
                        let then_node = self.alloc_child_node(node_id, then_state);
                        self.nodes[node_id.0]
                            .edges
                            .push(ProcessEdge::BranchTrue(then_node, cond_term));

                        let else_node = self.alloc_child_node(node_id, else_state);
                        self.nodes[node_id.0]
                            .edges
                            .push(ProcessEdge::BranchFalse(else_node, cond_term));

                        // Push else_node first, then then_node second so then_node is popped and explored first (DFS order)
                        work_queue.push_back(DriveTask::ProcessNode {
                            node_id: else_node,
                            depth: depth + 1,
                        });
                        work_queue.push_back(DriveTask::ProcessNode {
                            node_id: then_node,
                            depth: depth + 1,
                        });
                    }
                }
            }
            Terminator::Switch {
                value,
                targets,
                default,
            } => {
                let val_res = self.resolve_place(value, &working_state);
                let val_term = working_state
                    .get_value(&val_res)
                    .unwrap_or_else(|| self.interner.intern_var(val_res, Type::I64));
                let lead_val = working_state.path_constraints.find_leader(val_term);

                if let SymTerm::ConstInt(tag, _) = self.interner.get(lead_val) {
                    let mut matched = false;
                    for (case_val, target_bb) in targets {
                        if case_val == tag {
                            self.stats.branches_pruned += targets.len() - 1;
                            let mut next_state = working_state.clone();
                            next_state.block = target_bb.clone();
                            work_queue.push_back(DriveTask::HandleTransition {
                                from_id: node_id,
                                next_state: Box::new(next_state),
                                depth,
                            });
                            matched = true;
                            break;
                        }
                    }
                    if !matched {
                        self.stats.branches_pruned += targets.len();
                        let mut next_state = working_state;
                        next_state.block = default.clone();
                        work_queue.push_back(DriveTask::HandleTransition {
                            from_id: node_id,
                            next_state: Box::new(next_state),
                            depth,
                        });
                    }
                } else {
                    let all_case_vals: Vec<i64> = targets.iter().map(|(v, _)| *v).collect();
                    let mut arm_nodes = Vec::new();

                    for (i, (case_val, target_bb)) in targets.iter().enumerate() {
                        let mut arm_state = working_state.clone();
                        arm_state.block = target_bb.clone();
                        let case_term = self.interner.intern_int(*case_val);
                        let cond_eq = self.interner.intern_binary(
                            BinaryOp::Eq,
                            val_term,
                            case_term,
                            Type::Bool,
                        );
                        arm_state
                            .path_constraints
                            .add_condition(cond_eq, true, &self.interner);

                        for (j, &other_val) in all_case_vals.iter().enumerate() {
                            if j != i {
                                arm_state
                                    .path_constraints
                                    .add_not_equal_int(val_term, other_val);
                            }
                        }

                        let arm_node = self.alloc_child_node(node_id, arm_state);
                        self.nodes[node_id.0]
                            .edges
                            .push(ProcessEdge::BranchTrue(arm_node, cond_eq));
                        arm_nodes.push(arm_node);
                    }

                    let mut def_state = working_state;
                    def_state.block = default.clone();
                    for &v in &all_case_vals {
                        def_state.path_constraints.add_not_equal_int(val_term, v);
                    }
                    let def_node = self.alloc_child_node(node_id, def_state);
                    self.nodes[node_id.0]
                        .edges
                        .push(ProcessEdge::Step(def_node));

                    // Push def_node first, then arm_nodes in reverse order so arm_0 is visited first
                    work_queue.push_back(DriveTask::ProcessNode {
                        node_id: def_node,
                        depth: depth + 1,
                    });
                    for arm_node in arm_nodes.into_iter().rev() {
                        work_queue.push_back(DriveTask::ProcessNode {
                            node_id: arm_node,
                            depth: depth + 1,
                        });
                    }
                }
            }
            Terminator::IndirectCall {
                next,
                dest,
                callee,
                args,
            } => {
                let callee_res = self.resolve_place(callee, &working_state);
                let mut callee_term = working_state.get_value(&callee_res);
                // Follow variable aliases (e.g. `let g = f`) to the underlying closure
                // value so higher-order inlining works across function-valued
                // parameters and copy chains.
                let mut alias_hops = 0;
                while alias_hops < 8 {
                    alias_hops += 1;
                    let Some(term_id) = callee_term else {
                        break;
                    };
                    match self.interner.get(term_id).clone() {
                        SymTerm::Var(base_place, _) => {
                            let base_res = self.resolve_place(&base_place, &working_state);
                            callee_term = working_state.get_value(&base_res);
                        }
                        _ => break,
                    }
                }

                let arg_terms: Vec<SymTermId> = args
                    .iter()
                    .map(|p| {
                        let p_res = self.resolve_place(p, &working_state);
                        working_state
                            .get_value(&p_res)
                            .unwrap_or_else(|| self.interner.intern_var(p_res, Type::I64))
                    })
                    .collect();

                let mut next_state = working_state;
                next_state.block = next.clone();

                let result_term = if let Some(callee_term_id) = callee_term {
                    if let SymTerm::ClosureVal(fn_name, captured_terms, _) =
                        self.interner.get(callee_term_id).clone()
                    {
                        // Try to inline through the closure
                        let inlined = if let Some(callee_func) =
                            self.program_funcs.get(&fn_name).copied().or_else(|| {
                                self.resolve_closure_function(
                                    &fn_name,
                                    captured_terms.len(),
                                    arg_terms.len(),
                                )
                            }) {
                            let depth_ok = self.call_stack.len() < self.config.max_inline_depth;
                            let budget_ok = self.nodes.len() < self.config.max_inline_nodes;
                            if depth_ok && budget_ok {
                                self.try_drive_closure_call(
                                    callee_func,
                                    &captured_terms,
                                    &arg_terms,
                                    &next_state,
                                )
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        inlined.unwrap_or_else(|| self.interner.intern_var(dest.clone(), Type::I64))
                    } else {
                        self.interner.intern_var(dest.clone(), Type::I64)
                    }
                } else {
                    self.interner.intern_var(dest.clone(), Type::I64)
                };

                next_state.set_value(dest.clone(), result_term);
                let next_node = self.alloc_child_node(node_id, next_state);
                self.nodes[node_id.0]
                    .edges
                    .push(ProcessEdge::Step(next_node));
                work_queue.push_back(DriveTask::ProcessNode {
                    node_id: next_node,
                    depth: depth + 1,
                });
            }
            Terminator::Fork { left, .. } => {
                let mut next_state = working_state;
                next_state.block = left.clone();
                work_queue.push_back(DriveTask::HandleTransition {
                    from_id: node_id,
                    next_state: Box::new(next_state),
                    depth,
                });
            }
            Terminator::Force {
                thunk,
                result,
                cont,
            } => {
                let thunk_place = Place {
                    local: thunk.clone(),
                    projections: vec![],
                };
                let thunk_res = self.resolve_place(&thunk_place, &working_state);
                let thunk_term = working_state.get_value(&thunk_res);

                let mut next_state = working_state;
                next_state.block = cont.clone();

                let result_place = Place {
                    local: result.clone(),
                    projections: vec![],
                };
                let result_ty = self.get_dest_type(&result_place);

                let forced_term = if let Some(thunk_term_id) = thunk_term {
                    let root_id = next_state.path_constraints.find_leader(thunk_term_id);
                    if let SymTerm::Thunk(body_name, env_terms, _) =
                        self.interner.get(root_id).clone()
                    {
                        let body_func = self
                            .program_funcs
                            .get(&body_name)
                            .copied()
                            .or_else(|| {
                                if self.func.name == body_name {
                                    Some(self.func)
                                } else {
                                    None
                                }
                            })
                            .or_else(|| {
                                self.resolve_closure_function(&body_name, env_terms.len(), 0)
                            });

                        if let Some(callee_func) = body_func {
                            let depth_ok = self.call_stack.len() < self.config.max_inline_depth;
                            let budget_ok = self.nodes.len() < self.config.max_inline_nodes;
                            if depth_ok && budget_ok {
                                self.try_drive_closure_call(
                                    callee_func,
                                    &env_terms,
                                    &[],
                                    &next_state,
                                )
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                let final_result = forced_term
                    .unwrap_or_else(|| self.interner.intern_var(result_place.clone(), result_ty));
                next_state.set_value(result_place, final_result);
                let next_node = self.alloc_child_node(node_id, next_state);
                self.nodes[node_id.0]
                    .edges
                    .push(ProcessEdge::Step(next_node));
                work_queue.push_back(DriveTask::ProcessNode {
                    node_id: next_node,
                    depth: depth + 1,
                });
            }
            Terminator::TypeGuard {
                local,
                expected_tag,
                fast_path,
                deopt_stub,
            } => {
                let local_res = self.resolve_place(local, &working_state);
                let local_term = working_state
                    .get_value(&local_res)
                    .unwrap_or_else(|| self.interner.intern_var(local_res.clone(), Type::I64));
                let lead_val = working_state.path_constraints.find_leader(local_term);

                if let SymTerm::ConstInt(tag, _) = self.interner.get(lead_val) {
                    if *tag == *expected_tag {
                        self.stats.branches_pruned += 1;
                        let mut next_state = working_state;
                        next_state.block = fast_path.clone();
                        work_queue.push_back(DriveTask::HandleTransition {
                            from_id: node_id,
                            next_state: Box::new(next_state),
                            depth,
                        });
                    } else {
                        self.stats.branches_pruned += 1;
                        let mut next_state = working_state;
                        next_state.block = deopt_stub.clone();
                        work_queue.push_back(DriveTask::HandleTransition {
                            from_id: node_id,
                            next_state: Box::new(next_state),
                            depth,
                        });
                    }
                } else {
                    let mut fast_state = working_state.clone();
                    fast_state.block = fast_path.clone();
                    let tag_term = self.interner.intern_int(*expected_tag);
                    let cond_eq =
                        self.interner
                            .intern_binary(BinaryOp::Eq, local_term, tag_term, Type::Bool);
                    fast_state
                        .path_constraints
                        .add_condition(cond_eq, true, &self.interner);

                    let mut deopt_state = working_state;
                    deopt_state.block = deopt_stub.clone();
                    deopt_state
                        .path_constraints
                        .add_condition(cond_eq, false, &self.interner);

                    let fast_node = self.alloc_child_node(node_id, fast_state);
                    let deopt_node = self.alloc_child_node(node_id, deopt_state);
                    self.nodes[node_id.0]
                        .edges
                        .push(ProcessEdge::BranchTrue(fast_node, cond_eq));
                    self.nodes[node_id.0]
                        .edges
                        .push(ProcessEdge::BranchFalse(deopt_node, cond_eq));

                    work_queue.push_back(DriveTask::ProcessNode {
                        node_id: deopt_node,
                        depth: depth + 1,
                    });
                    work_queue.push_back(DriveTask::ProcessNode {
                        node_id: fast_node,
                        depth: depth + 1,
                    });
                }
            }
            Terminator::Unreachable => {}
        }
    }

    fn resolve_place(&self, p: &Place, state: &SymbolicState) -> Place {
        let mut curr_place = p.clone();
        for _ in 0..10 {
            if let Some(&base_term_id) = state.env.get(&Place {
                local: curr_place.local.clone(),
                projections: vec![],
            }) {
                let root_id = state.path_constraints.find_leader(base_term_id);
                if let SymTerm::Var(base_place, _) = self.interner.get(root_id) {
                    if base_place.local != curr_place.local || !base_place.projections.is_empty() {
                        let mut new_proj = base_place.projections.clone();
                        new_proj.extend(curr_place.projections.clone());
                        curr_place = Place {
                            local: base_place.local.clone(),
                            projections: new_proj,
                        };
                        continue;
                    }
                }
            }
            break;
        }
        curr_place
    }

    fn get_dest_type(&self, dest: &Place) -> Type {
        self.func
            .locals
            .iter()
            .find(|l| l.name == dest.local)
            .map(|l| l.ty.clone())
            .unwrap_or(Type::I64)
    }

    fn get_term_interval(&self, term: SymTermId, state: &SymbolicState) -> Interval {
        let leader = state.path_constraints.find_leader(term);
        let mut iv = state.get_refinement(leader);
        if iv == Interval::FULL && leader != term {
            iv = state.get_refinement(term);
        }
        if let SymTerm::ConstInt(v, _) = self.interner.get(leader) {
            iv = iv.meet(&Interval::exact(*v));
        } else if let SymTerm::ConstInt(v, _) = self.interner.get(term) {
            iv = iv.meet(&Interval::exact(*v));
        }
        if let Some(&(lo, hi)) = state.path_constraints.integer_bounds.get(&leader) {
            iv = iv.meet(&Interval { lo, hi });
        }
        if let Some(&(lo, hi)) = state.path_constraints.integer_bounds.get(&term) {
            iv = iv.meet(&Interval { lo, hi });
        }
        iv
    }

    fn check_statement_bce(&mut self, dest: &Place, rval: &Rvalue, state: &SymbolicState) {
        let mut check_place_index = |p: &Place| {
            for proj in &p.projections {
                if let Projection::Index(idx_place) = proj {
                    if let Some(target_decl) = self.func.locals.iter().find(|l| l.name == p.local) {
                        if let Type::Array(_, len) = &target_decl.ty {
                            let idx_res = self.resolve_place(idx_place, state);
                            if let Some(idx_term) = state.get_value(&idx_res) {
                                let iv = self.get_term_interval(idx_term, state);
                                if iv.definitely_nonneg() && iv.definitely_lt(*len as i64) {
                                    self.stats.sc_bce_eliminated += 1;
                                }
                            }
                        }
                    }
                }
            }
        };

        check_place_index(dest);
        if let Rvalue::Use(src) = rval {
            check_place_index(src);
        }
    }

    fn drive_statement(&mut self, stmt: &Statement, state: &mut SymbolicState) {
        let Statement::Assign(dest, rval) = stmt;
        self.check_statement_bce(dest, rval, state);
        let dest_ty = self.get_dest_type(dest);
        let term = match rval {
            Rvalue::Use(p) => {
                let resolved_p = self.resolve_place(p, state);
                let val_term = if let Some(Projection::Payload(i)) = resolved_p.projections.first()
                {
                    let base_place = Place {
                        local: resolved_p.local.clone(),
                        projections: vec![],
                    };
                    if let Some(base_term_id) = state.get_value(&base_place) {
                        let root_id = state.path_constraints.find_leader(base_term_id);
                        if let SymTerm::Constructor(_, _, fields, _) = self.interner.get(root_id) {
                            if let Some(&f_term) = fields.get(*i) {
                                f_term
                            } else {
                                state.get_value(&resolved_p).unwrap_or_else(|| {
                                    self.interner
                                        .intern_var(resolved_p.clone(), dest_ty.clone())
                                })
                            }
                        } else {
                            state.get_value(&resolved_p).unwrap_or_else(|| {
                                self.interner
                                    .intern_var(resolved_p.clone(), dest_ty.clone())
                            })
                        }
                    } else {
                        state.get_value(&resolved_p).unwrap_or_else(|| {
                            self.interner
                                .intern_var(resolved_p.clone(), dest_ty.clone())
                        })
                    }
                } else {
                    state.get_value(&resolved_p).unwrap_or_else(|| {
                        self.interner
                            .intern_var(resolved_p.clone(), dest_ty.clone())
                    })
                };
                let p_iv = self.get_term_interval(val_term, state);
                if p_iv != Interval::FULL {
                    state.refine(val_term, p_iv);
                }
                val_term
            }
            Rvalue::Constant(lit) => {
                let term = self.interner.intern_const(lit.clone());
                if let crate::typecheck::typed_ast::TypedLiteral::Int(v, _) = lit {
                    state.refine(term, Interval::exact(*v));
                }
                term
            }
            Rvalue::BinaryOp(op, l, r) => {
                let l_res = self.resolve_place(l, state);
                let r_res = self.resolve_place(r, state);
                let l_term = state
                    .get_value(&l_res)
                    .unwrap_or_else(|| self.interner.intern_var(l_res, Type::I64));
                let r_term = state
                    .get_value(&r_res)
                    .unwrap_or_else(|| self.interner.intern_var(r_res, Type::I64));
                let res_ty = match op {
                    BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge => Type::Bool,
                    _ => dest_ty.clone(),
                };
                let term = self.interner.intern_binary(*op, l_term, r_term, res_ty);

                let l_iv = self.get_term_interval(l_term, state);
                let r_iv = self.get_term_interval(r_term, state);
                let iv = match op {
                    BinaryOp::Add => {
                        let lo = match (l_iv.lo, r_iv.lo) {
                            (Some(a), Some(b)) => Some(a.saturating_add(b)),
                            _ => None,
                        };
                        let hi = match (l_iv.hi, r_iv.hi) {
                            (Some(a), Some(b)) => Some(a.saturating_add(b)),
                            _ => None,
                        };
                        Interval { lo, hi }
                    }
                    BinaryOp::Sub => {
                        let lo = match (l_iv.lo, r_iv.hi) {
                            (Some(a), Some(b)) => Some(a.saturating_sub(b)),
                            _ => None,
                        };
                        let hi = match (l_iv.hi, r_iv.lo) {
                            (Some(a), Some(b)) => Some(a.saturating_sub(b)),
                            _ => None,
                        };
                        Interval { lo, hi }
                    }
                    BinaryOp::Mul => {
                        let k_opt = match (l_iv.lo, l_iv.hi) {
                            (Some(k1), Some(k2)) if k1 == k2 => Some((k1, &r_iv)),
                            _ => match (r_iv.lo, r_iv.hi) {
                                (Some(k1), Some(k2)) if k1 == k2 => Some((k1, &l_iv)),
                                _ => None,
                            },
                        };

                        if let Some((k, other_iv)) = k_opt {
                            if k == 0 {
                                Interval::exact(0)
                            } else if k > 0 {
                                Interval {
                                    lo: other_iv.lo.map(|v| v.saturating_mul(k)),
                                    hi: other_iv.hi.map(|v| v.saturating_mul(k)),
                                }
                            } else {
                                Interval {
                                    lo: other_iv.hi.map(|v| v.saturating_mul(k)),
                                    hi: other_iv.lo.map(|v| v.saturating_mul(k)),
                                }
                            }
                        } else {
                            Interval::FULL
                        }
                    }
                    _ => Interval::FULL,
                };
                if iv != Interval::FULL {
                    state.refine(term, iv);
                }
                term
            }
            Rvalue::UnaryOp(op, inner) => {
                let in_res = self.resolve_place(inner, state);
                let in_term = state
                    .get_value(&in_res)
                    .unwrap_or_else(|| self.interner.intern_var(in_res, Type::I64));
                let res_ty = match op {
                    UnaryOp::Not => Type::Bool,
                    _ => dest_ty.clone(),
                };
                self.interner.intern_unary(*op, in_term, res_ty)
            }
            Rvalue::Discriminant(p) => {
                let resolved_p = self.resolve_place(p, state);
                let base_place = Place {
                    local: resolved_p.local.clone(),
                    projections: vec![],
                };
                if let Some(base_term_id) = state.get_value(&base_place) {
                    let root_id = state.path_constraints.find_leader(base_term_id);
                    if let SymTerm::Constructor(_, tag, _, _) = self.interner.get(root_id) {
                        self.interner.intern_int(*tag as i64)
                    } else {
                        self.interner.intern_discriminant(root_id)
                    }
                } else {
                    let var_id = self.interner.intern_var(base_place, Type::I64);
                    self.interner.intern_discriminant(var_id)
                }
            }
            Rvalue::EnumVariant {
                enum_name,
                variant_name,
                tag,
                fields,
            } => {
                let f_terms: Vec<SymTermId> = fields
                    .iter()
                    .map(|p| {
                        let p_res = self.resolve_place(p, state);
                        state
                            .get_value(&p_res)
                            .unwrap_or_else(|| self.interner.intern_var(p_res, Type::I64))
                    })
                    .collect();
                self.interner.intern_constructor(
                    variant_name.clone(),
                    *tag,
                    f_terms,
                    Type::Enum(enum_name.clone()),
                )
            }
            Rvalue::Call(callee, args) => {
                let arg_terms: Vec<SymTermId> = args
                    .iter()
                    .map(|p| {
                        let p_res = self.resolve_place(p, state);
                        state
                            .get_value(&p_res)
                            .unwrap_or_else(|| self.interner.intern_var(p_res, Type::I64))
                    })
                    .collect();

                // Check for mutual recursion / inter-procedural call cycle.
                // This solves the cycle by constant evaluation, so it obeys the
                // same runtime-input guard as ordinary call inlining.
                let mut cycle_res = None;
                if self.config.inline_calls {
                    if let Some(cycle_start) = self.call_stack.iter().position(|(s, _)| s == callee)
                    {
                        let cycle: Vec<String> = self.call_stack[cycle_start..]
                            .iter()
                            .map(|(s, _)| s.clone())
                            .collect();
                        let has_distinct_funcs =
                            cycle.iter().collect::<std::collections::HashSet<_>>().len() >= 2;
                        if has_distinct_funcs {
                            if let Some(closed_term) =
                                self.try_solve_call_cycle(&cycle, callee, &arg_terms)
                            {
                                self.stats.loops_collapsed += 1;
                                cycle_res = Some(closed_term);
                            }
                        }
                    }
                }

                if let Some(closed) = cycle_res {
                    closed
                } else {
                    let mut inlined_res = None;
                    if self.config.inline_calls {
                        let in_loop_body = self
                            .natural_loops
                            .values()
                            .any(|loop_blocks| loop_blocks.contains(&state.block));

                        let loop_invariance_ok =
                            if in_loop_body && !self.config.inline_loop_body_calls {
                                self.all_args_loop_invariant(&arg_terms, &state.block)
                            } else {
                                true
                            };

                        let callee_count =
                            self.call_stack.iter().filter(|(s, _)| s == callee).count();
                        let depth_ok = self.call_stack.len() < self.config.max_inline_depth
                            && callee_count < self.config.max_inline_depth;

                        let is_recursive = self.call_stack.iter().any(|(s, _)| s == callee);
                        let recursion_ok = if is_recursive {
                            if let Some((_, prev_args)) =
                                self.call_stack.iter().rev().find(|(s, _)| s == callee)
                            {
                                if prev_args.len() == arg_terms.len() {
                                    arg_terms
                                        .iter()
                                        .zip(prev_args.iter())
                                        .any(|(&curr, &prev)| {
                                            self.is_argument_strictly_decreasing(prev, curr)
                                        })
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            true
                        };

                        let budget_ok = self.nodes.len() < self.config.max_inline_nodes;

                        if loop_invariance_ok && depth_ok && budget_ok && recursion_ok {
                            if let Some(callee_func) = self.program_funcs.get(callee).copied() {
                                inlined_res = self.try_drive_interprocedural_call(
                                    callee_func,
                                    &arg_terms,
                                    state,
                                );
                                if inlined_res.is_some() {
                                    self.stats.calls_inlined += 1;
                                }
                            }
                        }
                    }

                    inlined_res.unwrap_or_else(|| {
                        self.interner
                            .intern_call(callee.clone(), arg_terms, dest_ty.clone())
                    })
                }
            }
            Rvalue::Phi(incoming) => {
                let mut phi_ops = Vec::new();
                for (b, p) in incoming {
                    let p_res = self.resolve_place(p, state);
                    if let Some(t) = state.get_value(&p_res) {
                        phi_ops.push((b.clone(), t));
                    }
                }
                self.interner.intern_phi(phi_ops, dest_ty.clone())
            }
            Rvalue::Alloc(inner_place) => {
                let in_res = self.resolve_place(inner_place, state);
                let inner_term = state
                    .get_value(&in_res)
                    .unwrap_or_else(|| self.interner.intern_var(in_res, Type::I64));
                state.next_heap_id += 1;
                let addr_term = self.interner.intern_ref(inner_term, dest_ty.clone());
                state.symbolic_heap.insert(addr_term, inner_term);
                addr_term
            }
            Rvalue::Load(ptr_place) => {
                let ptr_res = self.resolve_place(ptr_place, state);
                let ptr_term = state.get_value(&ptr_res).unwrap_or_else(|| {
                    self.interner
                        .intern_var(ptr_res, Type::Ptr(Box::new(dest_ty.clone())))
                });
                state
                    .symbolic_heap
                    .get(&ptr_term)
                    .copied()
                    .unwrap_or_else(|| self.interner.intern_deref(ptr_term, dest_ty.clone()))
            }
            Rvalue::ClosureAlloc { fn_name, captured } => {
                let captured_terms: Vec<SymTermId> = captured
                    .iter()
                    .map(|p| {
                        let p_res = self.resolve_place(p, state);
                        state
                            .get_value(&p_res)
                            .unwrap_or_else(|| self.interner.intern_var(p_res, Type::I64))
                    })
                    .collect();
                self.interner
                    .intern_closure_val(fn_name.clone(), captured_terms, dest_ty)
            }
            Rvalue::FnPtr(fn_name) => {
                self.interner
                    .intern_closure_val(fn_name.clone(), vec![], dest_ty)
            }
            Rvalue::Thunk { body, env } => {
                let env_terms: Vec<SymTermId> = env
                    .iter()
                    .map(|name| {
                        let p = Place {
                            local: name.clone(),
                            projections: vec![],
                        };
                        let p_res = self.resolve_place(&p, state);
                        state
                            .get_value(&p_res)
                            .unwrap_or_else(|| self.interner.intern_var(p_res, Type::I64))
                    })
                    .collect();
                self.interner.intern_thunk(body.clone(), env_terms, dest_ty)
            }
            _ => self.interner.intern_var(dest.clone(), dest_ty),
        };

        state.set_value(dest.clone(), term);
    }

    pub fn handle_transition(
        &mut self,
        from_id: ProcessNodeId,
        next_state: SymbolicState,
        _ancestor_stack: &mut Vec<ProcessNodeId>,
        depth: usize,
    ) {
        let mut work_queue = VecDeque::new();
        work_queue.push_back(DriveTask::HandleTransition {
            from_id,
            next_state: Box::new(next_state),
            depth,
        });
        let _ = self.trampoline_drive(&mut work_queue);
    }

    fn execute_handle_transition(
        &mut self,
        from_id: ProcessNodeId,
        next_state: SymbolicState,
        depth: usize,
        work_queue: &mut VecDeque<DriveTask>,
    ) {
        // `next_state` is fixed for this transition; start with an empty memo.
        self.scratch_value_memo.fill(None);
        let ancestor_stack = self.reconstruct_ancestors(from_id);

        // Recurrence queries repeat within one transition: once for the header
        // visit below and again for every embedding ancestor in the whistle
        // loop, always with the same ancestor state, current state and ancestor
        // stack. `try_solve_loop_recurrence` is a pure function of those inputs
        // apart from hash-consed interning, so its result can be reused while
        // the interner is unchanged. The interner is append-only: a different
        // length means different term ids, which would also seed MSG's
        // `next_var_id` differently, so any growth forces a recomputation.
        let mut recurrence_cache: Option<(RecurrenceResult, usize)> = None;
        let mut solve_recurrence = |this: &mut Self,
                                    anc: &SymbolicState,
                                    curr: &SymbolicState,
                                    stack: &[ProcessNodeId]|
         -> RecurrenceResult {
            if let Some((cached, _)) = recurrence_cache
                .as_ref()
                .filter(|(_, cached_len)| *cached_len == this.interner.len())
            {
                return cached.clone();
            }
            let result = this.try_solve_loop_recurrence(anc, curr, stack);
            recurrence_cache = Some((result.clone(), this.interner.len()));
            result
        };

        // 1. Knot-tying test: is next_state an exact instance of an ancestor?
        let header_visits = ancestor_stack
            .iter()
            .filter(|&&anc_id| self.nodes[anc_id.0].state.block == next_state.block)
            .count();

        let should_try_knot = header_visits >= self.config.max_unroll_depth;

        if should_try_knot {
            for &anc_id in ancestor_stack.iter().rev() {
                if self.is_instance_of_memo(anc_id, &next_state) {
                    // Knot tied! Fold back to ancestor loop header.  An exact
                    // instance is the strongest possible embedding, so it is
                    // recorded as a homeomorphic-embedding firing.
                    self.stats.knots_tied += 1;
                    self.nodes[from_id.0].edges.push(ProcessEdge::Knot(anc_id));
                    self.witness.firings.push(WhistleFiring {
                        from_id,
                        ancestor_id: anc_id,
                        kind: WhistleKind::HomeomorphicEmbedding,
                    });
                    return;
                }
            }
        }

        // Budget cap check: if node count reaches max_inline_nodes, tie knot to earliest matching ancestor
        if self.nodes.len() >= self.config.max_inline_nodes {
            for &anc_id in ancestor_stack.iter() {
                if self.nodes[anc_id.0].state.block == next_state.block {
                    self.stats.knots_tied += 1;
                    self.nodes[from_id.0].edges.push(ProcessEdge::Knot(anc_id));
                    self.witness.firings.push(WhistleFiring {
                        from_id,
                        ancestor_id: anc_id,
                        kind: WhistleKind::HeaderVisitCutoff,
                    });
                    return;
                }
            }
            if let Some(&first_anc) = ancestor_stack.first() {
                self.stats.knots_tied += 1;
                self.nodes[from_id.0]
                    .edges
                    .push(ProcessEdge::Knot(first_anc));
                self.witness.firings.push(WhistleFiring {
                    from_id,
                    ancestor_id: first_anc,
                    kind: WhistleKind::HeaderVisitCutoff,
                });
                return;
            }
        }

        // 2. Whistle test: does an ancestor loop header embed next_state or have repeated visits?
        let is_loop_header = self.loop_headers.contains(&next_state.block);
        if is_loop_header && self.config.solve_recurrences {
            let header_visits = ancestor_stack
                .iter()
                .filter(|&&anc_id| self.nodes[anc_id.0].state.block == next_state.block)
                .count();

            let has_internal_branch =
                self.natural_loops
                    .get(&next_state.block)
                    .is_some_and(|blocks| {
                        blocks.iter().any(|b_id| {
                            *b_id != next_state.block
                                && self
                                    .block_map
                                    .get(b_id)
                                    .is_some_and(|b| match &b.terminator {
                                        Terminator::BranchIf {
                                            then_target,
                                            else_target,
                                            ..
                                        } => {
                                            blocks.contains(then_target)
                                                && blocks.contains(else_target)
                                        }
                                        Terminator::Switch {
                                            targets, default, ..
                                        } => {
                                            targets.iter().all(|(_, t)| blocks.contains(t))
                                                && blocks.contains(default)
                                        }
                                        _ => false,
                                    })
                        })
                    });

            if header_visits >= 3 || (header_visits >= 1 && has_internal_branch) {
                if let Some(&first_anc_id) = ancestor_stack
                    .iter()
                    .find(|&&anc_id| self.nodes[anc_id.0].state.block == next_state.block)
                {
                    let anc_state = self.nodes[first_anc_id.0].state.clone();
                    match solve_recurrence(self, &anc_state, &next_state, &ancestor_stack) {
                        RecurrenceResult::Solved(solved_state) => {
                            self.stats.loops_collapsed += 1;
                            let next_node = self.alloc_child_node(from_id, *solved_state);
                            self.nodes[from_id.0]
                                .edges
                                .push(ProcessEdge::Step(next_node));
                            work_queue.push_back(DriveTask::ProcessNode {
                                node_id: next_node,
                                depth: depth + 1,
                            });
                            return;
                        }
                        RecurrenceResult::UnsolvableBranchingBody => {
                            // Loop contains internal branches and cannot be collapsed to a scalar closed form.
                            // Tie knot immediately with MSG generalization to prevent wasteful partial unrolling.
                            for &a_id in ancestor_stack.iter().rev() {
                                if self.is_instance_of_memo(a_id, &next_state) {
                                    self.stats.knots_tied += 1;
                                    self.nodes[from_id.0].edges.push(ProcessEdge::Knot(a_id));
                                    self.witness.firings.push(WhistleFiring {
                                        from_id,
                                        ancestor_id: a_id,
                                        kind: WhistleKind::HeaderVisitCutoff,
                                    });
                                    return;
                                }
                            }
                            let mut gen_state = anc_state.clone();
                            let mut next_var_id = self.interner.len();
                            for place in &self.active_places {
                                if let (Some(t_anc), Some(t_curr)) =
                                    (anc_state.get_value(place), next_state.get_value(place))
                                {
                                    if t_anc != t_curr {
                                        let gen_res = crate::mir::supercompiler::generalize::most_specific_generalization(
                                            t_anc,
                                            t_curr,
                                            &mut self.interner,
                                            &mut next_var_id,
                                        );
                                        gen_state.set_value(place.clone(), gen_res.common_term);
                                    }
                                }
                            }
                            let gen_node_id = self.alloc_child_node(from_id, gen_state);
                            self.nodes[gen_node_id.0]
                                .edges
                                .push(ProcessEdge::Step(first_anc_id));
                            self.stats.knots_tied += 1;
                            self.nodes[from_id.0]
                                .edges
                                .push(ProcessEdge::Knot(gen_node_id));
                            self.witness.firings.push(WhistleFiring {
                                from_id,
                                ancestor_id: gen_node_id,
                                kind: WhistleKind::HeaderVisitCutoff,
                            });
                            return;
                        }
                        RecurrenceResult::UnsolvableNoPattern => {
                            if header_visits >= 48 {
                                // Repeated visits but recurrence solver failed: tie knot without partial unrolling
                                for &a_id in ancestor_stack.iter().rev() {
                                    if self.is_instance_of_memo(a_id, &next_state) {
                                        self.stats.knots_tied += 1;
                                        self.nodes[from_id.0].edges.push(ProcessEdge::Knot(a_id));
                                        self.witness.firings.push(WhistleFiring {
                                            from_id,
                                            ancestor_id: a_id,
                                            kind: WhistleKind::HeaderVisitCutoff,
                                        });
                                        return;
                                    }
                                }
                                let mut gen_state = anc_state.clone();
                                let mut next_var_id = self.interner.len();
                                for place in &self.active_places {
                                    if let (Some(t_anc), Some(t_curr)) =
                                        (anc_state.get_value(place), next_state.get_value(place))
                                    {
                                        if t_anc != t_curr {
                                            let gen_res = crate::mir::supercompiler::generalize::most_specific_generalization(
                                                t_anc,
                                                t_curr,
                                                &mut self.interner,
                                                &mut next_var_id,
                                            );
                                            gen_state.set_value(place.clone(), gen_res.common_term);
                                        }
                                    }
                                }
                                let gen_node_id = self.alloc_child_node(from_id, gen_state);
                                self.nodes[gen_node_id.0]
                                    .edges
                                    .push(ProcessEdge::Step(first_anc_id));
                                self.stats.knots_tied += 1;
                                self.nodes[from_id.0]
                                    .edges
                                    .push(ProcessEdge::Knot(gen_node_id));
                                self.witness.firings.push(WhistleFiring {
                                    from_id,
                                    ancestor_id: gen_node_id,
                                    kind: WhistleKind::HeaderVisitCutoff,
                                });
                                return;
                            }
                        }
                    }
                }
            }

            for &anc_id in ancestor_stack.iter().rev() {
                // `state_embeds` only needs a shared view of the ancestor. Cloning
                // every ancestor state here made each ordinary transition pay for
                // the whole env/refinement/constraint table even when the whistle
                // never fired. Clone just the firing ancestor below, where the
                // generalization paths need an owned state.
                let embeds = self.state_embeds_memo(anc_id, &next_state);
                if embeds {
                    let anc_state = self.nodes[anc_id.0].state.clone();
                    // Whistle blew! Growth detected across iterations.
                    // Try recurrence solver on mutating induction places:
                    let first_header_anc = ancestor_stack
                        .iter()
                        .find(|&&a| self.nodes[a.0].state.block == next_state.block)
                        .copied()
                        .unwrap_or(anc_id);
                    let first_header_state = self.nodes[first_header_anc.0].state.clone();
                    // Respect the runtime-input guard here too: the whistle can
                    // fire for fully concrete loops, and solving them here would
                    // evaluate the whole computation at compile time.
                    let recurrence_result = if self.config.solve_recurrences {
                        solve_recurrence(self, &first_header_state, &next_state, &ancestor_stack)
                    } else {
                        RecurrenceResult::UnsolvableNoPattern
                    };
                    match recurrence_result {
                        RecurrenceResult::Solved(solved_state) => {
                            self.stats.loops_collapsed += 1;
                            let next_node = self.alloc_child_node(from_id, *solved_state);
                            self.nodes[from_id.0]
                                .edges
                                .push(ProcessEdge::Step(next_node));
                            work_queue.push_back(DriveTask::ProcessNode {
                                node_id: next_node,
                                depth: depth + 1,
                            });
                            return;
                        }
                        RecurrenceResult::UnsolvableBranchingBody => {
                            for &a_id in ancestor_stack.iter().rev() {
                                if self.is_instance_of_memo(a_id, &next_state) {
                                    self.stats.knots_tied += 1;
                                    self.nodes[from_id.0].edges.push(ProcessEdge::Knot(a_id));
                                    self.witness.firings.push(WhistleFiring {
                                        from_id,
                                        ancestor_id: a_id,
                                        kind: WhistleKind::HomeomorphicEmbedding,
                                    });
                                    return;
                                }
                            }
                            let mut gen_state = anc_state.clone();
                            let mut next_var_id = self.interner.len();
                            for place in &self.active_places {
                                if let (Some(t_anc), Some(t_curr)) =
                                    (anc_state.get_value(place), next_state.get_value(place))
                                {
                                    if t_anc != t_curr {
                                        let gen_res = crate::mir::supercompiler::generalize::most_specific_generalization(
                                            t_anc,
                                            t_curr,
                                            &mut self.interner,
                                            &mut next_var_id,
                                        );
                                        gen_state.set_value(place.clone(), gen_res.common_term);
                                    }
                                }
                            }
                            let gen_node_id = self.alloc_child_node(from_id, gen_state);
                            self.nodes[gen_node_id.0]
                                .edges
                                .push(ProcessEdge::Step(anc_id));
                            self.stats.knots_tied += 1;
                            self.nodes[from_id.0]
                                .edges
                                .push(ProcessEdge::Knot(gen_node_id));
                            self.witness.firings.push(WhistleFiring {
                                from_id,
                                ancestor_id: gen_node_id,
                                kind: WhistleKind::HomeomorphicEmbedding,
                            });
                            return;
                        }
                        RecurrenceResult::UnsolvableNoPattern => {
                            // Homeomorphic embedding fired before the recurrence solver
                            // had enough header-visit samples (needs >=3).  Do not knot
                            // yet — let driving continue so the next header visit can
                            // collect a longer history.  The header-visit guard and the
                            // global depth/node budget prevent unbounded unrolling.
                            let header_visits = ancestor_stack
                                .iter()
                                .filter(|&&a| self.nodes[a.0].state.block == next_state.block)
                                .count();
                            if header_visits >= 48 {
                                for &a_id in ancestor_stack.iter().rev() {
                                    if self.is_instance_of_memo(a_id, &next_state) {
                                        self.stats.knots_tied += 1;
                                        self.nodes[from_id.0].edges.push(ProcessEdge::Knot(a_id));
                                        self.witness.firings.push(WhistleFiring {
                                            from_id,
                                            ancestor_id: a_id,
                                            kind: WhistleKind::HomeomorphicEmbedding,
                                        });
                                        return;
                                    }
                                }
                                let mut gen_state = anc_state.clone();
                                let mut next_var_id = self.interner.len();
                                for place in &self.active_places {
                                    if let (Some(t_anc), Some(t_curr)) =
                                        (anc_state.get_value(place), next_state.get_value(place))
                                    {
                                        if t_anc != t_curr {
                                            let gen_res = crate::mir::supercompiler::generalize::most_specific_generalization(
                                                t_anc,
                                                t_curr,
                                                &mut self.interner,
                                                &mut next_var_id,
                                            );
                                            gen_state.set_value(place.clone(), gen_res.common_term);
                                        }
                                    }
                                }
                                let gen_node_id = self.alloc_child_node(from_id, gen_state);
                                self.nodes[gen_node_id.0]
                                    .edges
                                    .push(ProcessEdge::Step(anc_id));
                                self.stats.knots_tied += 1;
                                self.nodes[from_id.0]
                                    .edges
                                    .push(ProcessEdge::Knot(gen_node_id));
                                self.witness.firings.push(WhistleFiring {
                                    from_id,
                                    ancestor_id: gen_node_id,
                                    kind: WhistleKind::HomeomorphicEmbedding,
                                });
                                return;
                            }
                            // else: fall through to normal step to collect more samples
                        }
                    }
                }
            }
        }

        // 3. Normal transition
        let next_node = self.alloc_child_node(from_id, next_state);
        self.nodes[from_id.0]
            .edges
            .push(ProcessEdge::Step(next_node));
        work_queue.push_back(DriveTask::ProcessNode {
            node_id: next_node,
            depth: depth + 1,
        });
    }

    fn try_solve_loop_recurrence(
        &mut self,
        anc: &SymbolicState,
        curr: &SymbolicState,
        ancestor_stack: &[ProcessNodeId],
    ) -> RecurrenceResult {
        // If the loop contains array writes, we cannot collapse it to a scalar closed form
        let mut loop_has_mod = false;
        // Locals whose value is reduced modulo `loop_modulus` in the loop, when
        // every modular reduction in the loop uses the same positive constant.
        let mut modded_locals: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut loop_modulus: Option<i64> = None;
        if let Some(blocks) = self.natural_loops.get(&curr.block) {
            let loop_has_array_writes = blocks.iter().any(|b_id| {
                if let Some(b) = self.block_map.get(b_id) {
                    b.statements.iter().any(|stmt| {
                        let Statement::Assign(dest, _) = stmt;
                        dest.projections
                            .iter()
                            .any(|p| matches!(p, Projection::Index(_)))
                    })
                } else {
                    false
                }
            });
            if loop_has_array_writes {
                return RecurrenceResult::UnsolvableNoPattern;
            }

            // A division/remainder in the loop body can trap.  Collapsing the
            // loop to a closed form would discard the trap, so refuse unless
            // every such divisor is a single-assignment strictly positive
            // constant (which can neither be zero nor -1).
            let mut defs: HashMap<String, (usize, Option<i64>)> = HashMap::new();
            for b_id in blocks {
                if let Some(b) = self.block_map.get(b_id) {
                    for stmt in &b.statements {
                        let Statement::Assign(dest, rv) = stmt;
                        if !dest.projections.is_empty() {
                            continue;
                        }
                        let entry = defs.entry(dest.local.clone()).or_insert((0, None));
                        entry.0 += 1;
                        if let Rvalue::Constant(crate::typecheck::typed_ast::TypedLiteral::Int(
                            v,
                            _,
                        )) = rv
                        {
                            entry.1 = Some(*v);
                        } else {
                            entry.1 = None;
                        }
                    }
                }
            }
            let loop_has_unsafe_div = blocks.iter().any(|b_id| {
                self.block_map.get(b_id).is_some_and(|b| {
                    b.statements.iter().any(|stmt| match stmt {
                        Statement::Assign(
                            _,
                            Rvalue::BinaryOp(BinaryOp::Div | BinaryOp::Mod, _, rhs),
                        ) => !matches!(defs.get(&rhs.local), Some((1, Some(v))) if *v > 0),
                        _ => false,
                    })
                })
            });
            if loop_has_unsafe_div {
                return RecurrenceResult::UnsolvableNoPattern;
            }
            loop_has_mod = blocks.iter().any(|b_id| {
                if let Some(b) = self.block_map.get(b_id) {
                    b.statements.iter().any(|stmt| {
                        matches!(
                            stmt,
                            Statement::Assign(_, Rvalue::BinaryOp(BinaryOp::Mod, _, _))
                        )
                    })
                } else {
                    false
                }
            });
            // When every reduction in the loop uses one positive constant, a
            // solved value can be reduced with it.  The n-way solver fits an
            // exact integer recurrence whose result is congruent to the true
            // residue modulo that constant, so reducing the result is sound
            // (and omitting it is not).
            let mut moduli: std::collections::HashSet<i64> = std::collections::HashSet::new();
            for b_id in blocks {
                if let Some(b) = self.block_map.get(b_id) {
                    for stmt in &b.statements {
                        if let Statement::Assign(dest, Rvalue::BinaryOp(BinaryOp::Mod, _, rhs)) =
                            stmt
                        {
                            if let Some((1, Some(m))) = defs.get(&rhs.local) {
                                if *m > 0 {
                                    moduli.insert(*m);
                                    modded_locals.insert(dest.local.clone());
                                }
                            }
                        }
                    }
                }
            }
            if moduli.len() == 1 {
                loop_modulus = moduli.iter().next().copied();
            }
        }

        let mut solved_state = curr.clone();
        let mut any_solved = false;

        let mut bound_term = None;
        let mut exit_target = None;
        if let Some(block) = self.block_map.get(&curr.block) {
            if let Terminator::BranchIf {
                condition,
                else_target,
                ..
            } = &block.terminator
            {
                exit_target = Some(else_target.clone());
                // First look for the statement defining condition in this block
                for stmt in &block.statements {
                    if let Statement::Assign(dest, Rvalue::BinaryOp(op, l, r)) = stmt {
                        if dest == condition && (*op == BinaryOp::Lt || *op == BinaryOp::Le) {
                            let mut real_l = l.clone();
                            for s in &block.statements {
                                if let Statement::Assign(d, Rvalue::Use(src)) = s {
                                    if d.local == l.local && src.projections.is_empty() {
                                        real_l = src.clone();
                                        break;
                                    }
                                }
                            }
                            let mut real_r = r.clone();
                            for s in &block.statements {
                                if let Statement::Assign(d, Rvalue::Use(src)) = s {
                                    if d.local == r.local && src.projections.is_empty() {
                                        real_r = src.clone();
                                        break;
                                    }
                                }
                            }

                            let mut const_val = None;
                            if let Some(concrete_t) =
                                curr.get_value(&real_r).or_else(|| curr.get_value(r))
                            {
                                if let SymTerm::ConstInt(v, _) = self.interner.get(concrete_t) {
                                    const_val = Some(*v);
                                }
                            }
                            if const_val.is_none() {
                                for stmt2 in &block.statements {
                                    if let Statement::Assign(
                                        d,
                                        Rvalue::Constant(
                                            crate::typecheck::typed_ast::TypedLiteral::Int(v, _),
                                        ),
                                    ) = stmt2
                                    {
                                        if d.local == r.local || d.local == real_r.local {
                                            const_val = Some(*v);
                                            break;
                                        }
                                    }
                                }
                            }
                            if const_val.is_none() {
                                for b in self.block_map.values() {
                                    for stmt2 in &b.statements {
                                        if let Statement::Assign(
                                            d,
                                            Rvalue::Constant(
                                                crate::typecheck::typed_ast::TypedLiteral::Int(
                                                    v,
                                                    _,
                                                ),
                                            ),
                                        ) = stmt2
                                        {
                                            if d.local == r.local || d.local == real_r.local {
                                                const_val = Some(*v);
                                                break;
                                            }
                                        }
                                    }
                                    if const_val.is_some() {
                                        break;
                                    }
                                }
                            }

                            let iv_initial = anc
                                .get_value(&real_l)
                                .or_else(|| anc.get_value(l))
                                .and_then(|t| {
                                    if let SymTerm::ConstInt(v, _) = self.interner.get(t) {
                                        Some(*v)
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);

                            if let Some(mut v) = const_val {
                                if *op == BinaryOp::Le {
                                    v += 1;
                                }
                                let iters = v - iv_initial;
                                bound_term = Some(self.interner.intern_int(iters));
                            } else {
                                let mut r_term = curr
                                    .get_value(&real_r)
                                    .or_else(|| curr.get_value(r))
                                    .unwrap_or_else(|| {
                                        self.interner.intern_var(real_r.clone(), Type::I64)
                                    });
                                let offset = if *op == BinaryOp::Le { 1 } else { 0 } - iv_initial;
                                if offset > 0 {
                                    let off_term = self.interner.intern_int(offset);
                                    r_term = self.interner.intern_binary(
                                        BinaryOp::Add,
                                        r_term,
                                        off_term,
                                        Type::I64,
                                    );
                                } else if offset < 0 {
                                    let off_term = self.interner.intern_int(-offset);
                                    r_term = self.interner.intern_binary(
                                        BinaryOp::Sub,
                                        r_term,
                                        off_term,
                                        Type::I64,
                                    );
                                }
                                bound_term = Some(r_term);
                            }
                            break;
                        }
                    }
                }
            }
        }
        let n_term = match bound_term {
            Some(t) => t,
            None => return RecurrenceResult::UnsolvableNoPattern,
        };

        let mut solved_places = std::collections::HashSet::new();
        match self.try_solve_accumulator_loop(anc, curr, n_term) {
            AccumulatorLoopResult::Solved(solved_accs, iv_place) => {
                for (acc_place, closed_form) in &solved_accs {
                    solved_state.set_value(acc_place.clone(), *closed_form);
                    solved_places.insert(acc_place.local.clone());
                }
                let iv_exit = if let Some(init_t) = anc.get_value(&iv_place) {
                    if let SymTerm::ConstInt(iv_init_val, _) = self.interner.get(init_t) {
                        if *iv_init_val != 0 {
                            let init_term = self.interner.intern_int(*iv_init_val);
                            self.interner
                                .intern_binary(BinaryOp::Add, init_term, n_term, Type::I64)
                        } else {
                            n_term
                        }
                    } else {
                        n_term
                    }
                } else {
                    n_term
                };
                solved_state.set_value(iv_place.clone(), iv_exit);
                solved_places.insert(iv_place.local.clone());
                any_solved = true;
            }
            AccumulatorLoopResult::BranchingBody => {
                return RecurrenceResult::UnsolvableBranchingBody;
            }
            AccumulatorLoopResult::NotApplicable => {}
        }

        // Snapshot the (immutable) active places so the loop body can take
        // `&mut self` for the memoized lookups.
        let active_places_snapshot = self.active_places.clone();
        let mut unsolved_places = Vec::new();
        for (place_idx, place) in active_places_snapshot.iter().enumerate() {
            if solved_places.contains(&place.local) {
                continue;
            }

            // Collect historical values of this place from loop header ancestors
            let mut history = Vec::new();
            for &anc_id in ancestor_stack {
                if self.nodes[anc_id.0].state.block == curr.block {
                    if let Some(t) = self.node_value(anc_id, place_idx) {
                        if let SymTerm::ConstInt(val, _) = self.interner.get(t) {
                            history.push(*val);
                        }
                    }
                }
            }
            if let Some(t_curr) = self.scratch_value(place_idx, curr) {
                if let SymTerm::ConstInt(val, _) = self.interner.get(t_curr) {
                    history.push(*val);
                }
            }

            let mut this_solved = false;
            let bound_val = match self.interner.get(n_term) {
                SymTerm::ConstInt(v, _) => Some(*v),
                _ => None,
            };
            let min_samples = if loop_has_mod {
                match bound_val {
                    Some(b) if b >= 0 => ((b as usize) + 1).clamp(12, 32),
                    _ => 12,
                }
            } else {
                3
            };
            // Same trap as in the accumulator path: under a modular reduction a
            // short wrap-free history looks purely linear, and solving it would
            // emit an unbounded `s0 + n*C` that drops the modulus.  Defer to the
            // modular passes instead.
            let looks_purely_linear = loop_has_mod
                && history.len() >= 2
                && history
                    .windows(2)
                    .all(|w| w[1].wrapping_sub(w[0]) == history[1].wrapping_sub(history[0]));
            if !looks_purely_linear && history.len() >= min_samples {
                // Under a modular reduction the history values are residues;
                // only forms that carry their own modulus are safe to derive.
                let solved = if loop_has_mod {
                    solve_recurrence_modular(&history, n_term, &mut self.interner)
                } else {
                    solve_recurrence(&history, n_term, &mut self.interner)
                };
                if let Some(closed_form) = solved {
                    solved_state.set_value(place.clone(), closed_form);
                    any_solved = true;
                    this_solved = true;
                    solved_places.insert(place.local.clone());
                }
            }

            if !this_solved && history.len() >= min_samples.max(4) {
                unsolved_places.push((place.clone(), history));
            }
        }

        let mut nway_solved = false;
        // Sample-fitted system solvers assume exact integer arithmetic.  In a
        // modular loop their result is only usable when it is reduced by the
        // loop's modulus afterwards (applied below); otherwise skip them.  The
        // reduction is Euclidean, which matches the loop's C-style remainder
        // only for non-negative histories.
        let histories_nonneg = unsolved_places
            .iter()
            .all(|(_, h)| h.iter().all(|&v| v >= 0));
        let nway_allowed = !loop_has_mod || (loop_modulus.is_some() && histories_nonneg);
        if nway_allowed && unsolved_places.len() >= 3 {
            let trajectories: Vec<Vec<i64>> =
                unsolved_places.iter().map(|(_, h)| h.clone()).collect();
            if let Some(sys) =
                crate::mir::supercompiler::recurrence::detect_nway_linear_system(&trajectories)
            {
                let terms = crate::mir::supercompiler::recurrence::solve_nway_recurrence(
                    &sys,
                    n_term,
                    &mut self.interner,
                );
                for (idx, (ref p, _)) in unsolved_places.iter().enumerate() {
                    let solved =
                        self.reduce_solved_mod(terms[idx], &p.local, loop_modulus, &modded_locals);
                    solved_state.set_value(p.clone(), solved);
                    solved_places.insert(p.local.clone());
                }
                any_solved = true;
                nway_solved = true;
            } else if unsolved_places.len() <= 8 {
                'subset_search: for sz in (3..unsolved_places.len()).rev() {
                    for combo in get_combinations(unsolved_places.len(), sz) {
                        let sub_trajectories: Vec<Vec<i64>> = combo
                            .iter()
                            .map(|&idx| unsolved_places[idx].1.clone())
                            .collect();
                        if let Some(sys) =
                            crate::mir::supercompiler::recurrence::detect_nway_linear_system(
                                &sub_trajectories,
                            )
                        {
                            let terms =
                                crate::mir::supercompiler::recurrence::solve_nway_recurrence(
                                    &sys,
                                    n_term,
                                    &mut self.interner,
                                );
                            for (t_idx, &u_idx) in combo.iter().enumerate() {
                                let (ref p, _) = unsolved_places[u_idx];
                                let solved = self.reduce_solved_mod(
                                    terms[t_idx],
                                    &p.local,
                                    loop_modulus,
                                    &modded_locals,
                                );
                                solved_state.set_value(p.clone(), solved);
                                solved_places.insert(p.local.clone());
                            }
                            any_solved = true;
                            nway_solved = true;
                            break 'subset_search;
                        }
                    }
                }
            }
        }

        if nway_allowed && !nway_solved && unsolved_places.len() >= 2 {
            let n = unsolved_places.len();
            for i in 0..n {
                for j in (i + 1)..n {
                    let (ref p_a, ref hist_a) = unsolved_places[i];
                    let (ref p_b, ref hist_b) = unsolved_places[j];
                    if let Some((term_a, term_b)) =
                        solve_coupled_2var_recurrence(hist_a, hist_b, n_term, &mut self.interner)
                    {
                        solved_state.set_value(
                            p_a.clone(),
                            self.reduce_solved_mod(
                                term_a,
                                &p_a.local,
                                loop_modulus,
                                &modded_locals,
                            ),
                        );
                        solved_state.set_value(
                            p_b.clone(),
                            self.reduce_solved_mod(
                                term_b,
                                &p_b.local,
                                loop_modulus,
                                &modded_locals,
                            ),
                        );
                        solved_places.insert(p_a.local.clone());
                        solved_places.insert(p_b.local.clone());
                        any_solved = true;
                        break;
                    } else if let Some(sys) =
                        crate::mir::supercompiler::recurrence::detect_nway_linear_system(&[
                            hist_a.clone(),
                            hist_b.clone(),
                        ])
                    {
                        let terms = crate::mir::supercompiler::recurrence::solve_nway_recurrence(
                            &sys,
                            n_term,
                            &mut self.interner,
                        );
                        solved_state.set_value(
                            p_a.clone(),
                            self.reduce_solved_mod(
                                terms[0],
                                &p_a.local,
                                loop_modulus,
                                &modded_locals,
                            ),
                        );
                        solved_state.set_value(
                            p_b.clone(),
                            self.reduce_solved_mod(
                                terms[1],
                                &p_b.local,
                                loop_modulus,
                                &modded_locals,
                            ),
                        );
                        solved_places.insert(p_a.local.clone());
                        solved_places.insert(p_b.local.clone());
                        any_solved = true;
                        break;
                    }
                }
            }
        }

        let mut mutating_places = Vec::new();
        for place in &self.active_places {
            if place.local.starts_with("_t") || place.local.starts_with("_sc") {
                continue;
            }
            if let (Some(t_anc), Some(t_curr)) = (anc.get_value(place), curr.get_value(place)) {
                if t_anc != t_curr {
                    mutating_places.push(&place.local);
                }
            }
        }

        let all_mutating_solved = mutating_places
            .iter()
            .all(|local| solved_places.contains(*local));

        if any_solved && all_mutating_solved {
            if let Some(exit_bb) = exit_target {
                solved_state.block = exit_bb;
            }
            RecurrenceResult::Solved(Box::new(solved_state))
        } else {
            RecurrenceResult::UnsolvableNoPattern
        }
    }

    fn try_solve_accumulator_loop(
        &mut self,
        base_state: &SymbolicState,
        curr: &SymbolicState,
        n_term: SymTermId,
    ) -> AccumulatorLoopResult {
        let blocks = match self.natural_loops.get(&curr.block) {
            Some(b) => b,
            None => return AccumulatorLoopResult::NotApplicable,
        };
        let header_block = match self.block_map.get(&curr.block) {
            Some(b) => b,
            None => return AccumulatorLoopResult::NotApplicable,
        };

        // A modular accumulator (e.g. `sum = (sum + f) % M`) cannot be solved from
        // the fixed 8-step simulation below: if the first wrap happens after those
        // samples the sequence looks purely linear and `solve_recurrence` emits an
        // unbounded `s0 + n*C` closed form that is wrong for large/opaque bounds.
        let loop_has_mod = blocks.iter().any(|b_id| {
            self.block_map.get(b_id).is_some_and(|b| {
                b.statements.iter().any(|stmt| {
                    matches!(
                        stmt,
                        Statement::Assign(_, Rvalue::BinaryOp(BinaryOp::Mod, _, _))
                    )
                })
            })
        });

        // If the loop contains internal branches (e.g. if-statements where all branch targets remain in loop),
        // body execution cannot be simulated as a linear sequence of statements.
        for b_id in blocks {
            if *b_id != curr.block {
                if let Some(b) = self.block_map.get(b_id) {
                    match &b.terminator {
                        Terminator::BranchIf {
                            then_target,
                            else_target,
                            ..
                        } if blocks.contains(then_target) && blocks.contains(else_target) => {
                            return AccumulatorLoopResult::BranchingBody;
                        }
                        Terminator::Switch {
                            targets, default, ..
                        } if targets.iter().all(|(_, t)| blocks.contains(t))
                            && blocks.contains(default) =>
                        {
                            return AccumulatorLoopResult::BranchingBody;
                        }
                        _ => {}
                    }
                }
            }
        }

        // Find loop condition: iv < bound or iv <= bound
        let iv = match &header_block.terminator {
            Terminator::BranchIf { condition, .. } => {
                let mut iv_found = None;
                for stmt in &header_block.statements {
                    if let Statement::Assign(dest, Rvalue::BinaryOp(op, l, _r)) = stmt {
                        if dest == condition && (*op == BinaryOp::Lt || *op == BinaryOp::Le) {
                            let mut base_l = l.clone();
                            for s in &header_block.statements {
                                if let Statement::Assign(d, Rvalue::Use(src)) = s {
                                    if d.local == l.local && src.projections.is_empty() {
                                        base_l = src.clone();
                                        break;
                                    }
                                }
                            }
                            iv_found = Some(base_l);
                            break;
                        }
                    }
                }
                match iv_found {
                    Some(iv) => iv,
                    None => return AccumulatorLoopResult::NotApplicable,
                }
            }
            _ => return AccumulatorLoopResult::NotApplicable,
        };

        let mut env: HashMap<String, i64> = HashMap::new();
        for p in &self.active_places {
            if let Some(t) = base_state.get_value(p) {
                if let SymTerm::ConstInt(v, _) = self.interner.get(t) {
                    env.insert(p.local.clone(), *v);
                }
            }
        }

        // Identify all mutating places across the loop body blocks (excluding header)
        let mut mutating_candidates = Vec::new();
        for place in &self.active_places {
            if place.local == iv.local {
                continue;
            }
            if !env.contains_key(&place.local) {
                continue;
            }
            let mut is_mutated = false;
            for b_id in blocks {
                if *b_id == curr.block {
                    continue;
                }
                if let Some(b) = self.block_map.get(b_id) {
                    for stmt in &b.statements {
                        let Statement::Assign(dest, _) = stmt;
                        if dest.local == place.local {
                            is_mutated = true;
                            break;
                        }
                    }
                }
                if is_mutated {
                    break;
                }
            }
            if is_mutated {
                mutating_candidates.push(place.clone());
            }
        }

        if mutating_candidates.is_empty() {
            return AccumulatorLoopResult::NotApplicable;
        }

        // Determine loop body block execution order from header successor to latch
        let mut body_order = Vec::new();
        let mut curr_b_opt = None;
        for succ in header_block.terminator.successors() {
            if blocks.contains(&succ) && succ != curr.block {
                curr_b_opt = Some(succ);
                break;
            }
        }
        let mut visited_body = std::collections::HashSet::new();
        while let Some(b_id) = curr_b_opt {
            if !visited_body.insert(b_id.clone()) {
                break;
            }
            let b = match self.block_map.get(&b_id) {
                Some(b) => b,
                None => break,
            };
            body_order.push(b_id);
            let mut next_b = None;
            for succ in b.terminator.successors() {
                if succ == curr.block {
                    next_b = None;
                    break;
                } else if blocks.contains(&succ) {
                    next_b = Some(succ);
                    break;
                }
            }
            curr_b_opt = next_b;
        }
        if body_order.is_empty() {
            body_order = blocks
                .iter()
                .filter(|b| **b != curr.block)
                .cloned()
                .collect();
        }

        let initial_iv = if let Some(t) = base_state.get_value(&iv) {
            if let SymTerm::ConstInt(val, _) = self.interner.get(t) {
                *val
            } else {
                0
            }
        } else {
            0
        };

        let iv_step = 1i64;

        let sim_steps = 8usize;

        let mut histories: HashMap<String, Vec<i64>> = HashMap::new();
        for cand in &mutating_candidates {
            histories.insert(cand.local.clone(), Vec::with_capacity(sim_steps + 1));
            if let Some(&init_val) = env.get(&cand.local) {
                if let Some(h) = histories.get_mut(&cand.local) {
                    h.push(init_val);
                }
            }
        }

        let mut sim_success = true;
        for k in 0..sim_steps {
            env.insert(iv.local.clone(), initial_iv + (k as i64) * iv_step);

            for b_id in &body_order {
                if let Some(b) = self.block_map.get(b_id) {
                    for stmt in &b.statements {
                        let Statement::Assign(dest, rval) = stmt;
                        let val_opt = match rval {
                            Rvalue::Constant(crate::typecheck::typed_ast::TypedLiteral::Int(
                                v,
                                _,
                            )) => Some(*v),
                            Rvalue::Use(p) => env.get(&p.local).copied(),
                            Rvalue::BinaryOp(op, l, r) => {
                                if let (Some(&lv), Some(&rv)) =
                                    (env.get(&l.local), env.get(&r.local))
                                {
                                    match op {
                                        BinaryOp::Add => Some(lv.wrapping_add(rv)),
                                        BinaryOp::Sub => Some(lv.wrapping_sub(rv)),
                                        BinaryOp::Mul => Some(lv.wrapping_mul(rv)),
                                        BinaryOp::Div => {
                                            if rv != 0 {
                                                Some(lv / rv)
                                            } else {
                                                None
                                            }
                                        }
                                        BinaryOp::Mod => {
                                            if rv != 0 {
                                                Some(lv % rv)
                                            } else {
                                                sim_success = false;
                                                break;
                                            }
                                        }
                                        BinaryOp::BitAnd => Some(lv & rv),
                                        BinaryOp::BitOr => Some(lv | rv),
                                        BinaryOp::BitXor => Some(lv ^ rv),
                                        BinaryOp::Shl => Some(lv << (rv as u32 % 64)),
                                        BinaryOp::Shr => Some(lv >> (rv as u32 % 64)),
                                        BinaryOp::Pow => {
                                            if (0..=62).contains(&rv) {
                                                let mut res: i64 = 1;
                                                let mut cur = lv;
                                                let mut e = rv;
                                                while e > 0 {
                                                    if e & 1 == 1 {
                                                        res = res.wrapping_mul(cur);
                                                    }
                                                    if e > 1 {
                                                        cur = cur.wrapping_mul(cur);
                                                    }
                                                    e >>= 1;
                                                }
                                                Some(res)
                                            } else {
                                                None
                                            }
                                        }
                                        _ => None,
                                    }
                                } else {
                                    None
                                }
                            }
                            Rvalue::UnaryOp(crate::ast::UnaryOp::Neg, p) => {
                                env.get(&p.local).map(|v| -v)
                            }
                            _ => None,
                        };
                        if let Some(v) = val_opt {
                            env.insert(dest.local.clone(), v);
                        } else if mutating_candidates.iter().any(|c| c.local == dest.local) {
                            sim_success = false;
                            break;
                        }
                    }
                }
                if !sim_success {
                    break;
                }
            }
            if !sim_success {
                break;
            }

            for cand in &mutating_candidates {
                if let Some(&val) = env.get(&cand.local) {
                    if let Some(h) = histories.get_mut(&cand.local) {
                        h.push(val);
                    }
                } else {
                    sim_success = false;
                    break;
                }
            }
            if !sim_success {
                break;
            }
        }

        if !sim_success {
            return AccumulatorLoopResult::NotApplicable;
        }

        let mut solved_accs = Vec::new();
        for cand in &mutating_candidates {
            if let Some(samples) = histories.get(&cand.local) {
                if samples.len() >= 4 {
                    // A modular accumulator whose short simulated history shows a
                    // pure linear progression is a trap: the first wrap may happen
                    // after the 8 simulated steps (e.g. `sum = (sum + 102334155) %
                    // 1_000_000_007` wraps at k=10). `solve_recurrence` would then
                    // emit an unbounded `s0 + n*C` closed form that drops the modulus
                    // entirely. Defer such candidates to the history-based solver,
                    // which samples enough iterations to observe wraps and uses the
                    // verified linear-mod closed form.
                    let looks_purely_linear = loop_has_mod
                        && samples.windows(2).all(|w| {
                            w[1].wrapping_sub(w[0]) == samples[1].wrapping_sub(samples[0])
                        });
                    if looks_purely_linear {
                        continue;
                    }
                    let solved = if loop_has_mod {
                        solve_recurrence_modular(samples, n_term, &mut self.interner)
                    } else {
                        solve_recurrence(samples, n_term, &mut self.interner)
                    };
                    if let Some(closed_form) = solved {
                        solved_accs.push((cand.clone(), closed_form));
                    }
                }
            }
        }

        if !solved_accs.is_empty() {
            AccumulatorLoopResult::Solved(solved_accs, iv)
        } else {
            AccumulatorLoopResult::NotApplicable
        }
    }

    fn all_args_loop_invariant(&self, arg_terms: &[SymTermId], block: &BasicBlockId) -> bool {
        let mut loop_blocks = std::collections::HashSet::new();
        for blocks in self.natural_loops.values() {
            if blocks.contains(block) {
                loop_blocks.extend(blocks.iter().cloned());
            }
        }

        if loop_blocks.is_empty() {
            return true;
        }

        let mut assigned_places = std::collections::HashSet::new();
        for b_id in &loop_blocks {
            if let Some(b) = self.block_map.get(b_id) {
                for stmt in &b.statements {
                    match stmt {
                        Statement::Assign(dest, _) => {
                            assigned_places.insert(dest.local.clone());
                        }
                    }
                }
            }
        }

        for &arg in arg_terms {
            if self.term_references_locals(arg, &assigned_places) {
                return false;
            }
        }

        true
    }

    fn term_references_locals(
        &self,
        term_id: SymTermId,
        locals: &std::collections::HashSet<String>,
    ) -> bool {
        match self.interner.get(term_id) {
            SymTerm::Var(p, _) => locals.contains(&p.local),
            SymTerm::Binary(_, l, r, _) => {
                self.term_references_locals(*l, locals) || self.term_references_locals(*r, locals)
            }
            SymTerm::Unary(_, inner, _) => self.term_references_locals(*inner, locals),
            SymTerm::Constructor(_, _, fields, _) => fields
                .iter()
                .any(|&f| self.term_references_locals(f, locals)),
            SymTerm::Select(c, t, e, _) => {
                self.term_references_locals(*c, locals)
                    || self.term_references_locals(*t, locals)
                    || self.term_references_locals(*e, locals)
            }
            SymTerm::Phi(incoming, _) => incoming
                .iter()
                .any(|(_, t)| self.term_references_locals(*t, locals)),
            SymTerm::Call(_, args, _) => {
                args.iter().any(|&a| self.term_references_locals(a, locals))
            }
            SymTerm::Ref(inner, _) => self.term_references_locals(*inner, locals),
            SymTerm::Deref(ptr, _) => self.term_references_locals(*ptr, locals),
            SymTerm::Discriminant(inner, _) => self.term_references_locals(*inner, locals),
            SymTerm::ClosureVal(_, captured, _) | SymTerm::Thunk(_, captured, _) => captured
                .iter()
                .any(|&c| self.term_references_locals(c, locals)),
            _ => false,
        }
    }

    fn is_argument_strictly_decreasing(&self, prev: SymTermId, curr: SymTermId) -> bool {
        if prev == curr {
            return false;
        }
        let prev_term = self.interner.get(prev);
        let curr_term = self.interner.get(curr);

        match (prev_term, curr_term) {
            (SymTerm::ConstInt(p_val, _), SymTerm::ConstInt(c_val, _)) => {
                (*p_val > 0 && *c_val >= 0 && *c_val < *p_val) || (c_val.abs() < p_val.abs())
            }
            (SymTerm::ConstFloat(p_bits, _), SymTerm::ConstFloat(c_bits, _)) => {
                let p_f = f64::from_bits(*p_bits);
                let c_f = f64::from_bits(*c_bits);
                c_f.abs() < p_f.abs()
            }
            _ => {
                let p_sz = self.interner.size(prev);
                let c_sz = self.interner.size(curr);
                c_sz < p_sz && is_embedded(curr, prev, &self.interner)
            }
        }
    }

    fn try_drive_interprocedural_call(
        &mut self,
        callee: &'a MirFunction,
        args: &[SymTermId],
        caller_state: &SymbolicState,
    ) -> Option<SymTermId> {
        if callee.blocks.is_empty() || callee.params.len() != args.len() {
            return None;
        }
        // Check if an inter-procedural call cycle exceeds inductive recursion threshold
        let recursion_depth = self
            .call_stack
            .iter()
            .filter(|(name, _)| name == &callee.name)
            .count();
        if recursion_depth >= 16 {
            if let Some(pos) = self
                .call_stack
                .iter()
                .position(|(name, _)| name == &callee.name)
            {
                let cycle: Vec<String> = self.call_stack[pos..]
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect();
                let has_distinct_funcs =
                    cycle.iter().collect::<std::collections::HashSet<_>>().len() >= 2;
                if has_distinct_funcs {
                    if let Some(closed_term) = self.try_solve_call_cycle(&cycle, &callee.name, args)
                    {
                        self.stats.loops_collapsed += 1;
                        return Some(closed_term);
                    }
                }
                return None;
            }
        }

        let is_recursive = self.call_stack.iter().any(|(name, _)| name == &callee.name);
        if is_recursive {
            if let Some((_, prev_args)) = self
                .call_stack
                .iter()
                .rev()
                .find(|(name, _)| name == &callee.name)
            {
                if prev_args.len() != args.len()
                    || !args
                        .iter()
                        .zip(prev_args.iter())
                        .any(|(&curr, &prev)| self.is_argument_strictly_decreasing(prev, curr))
                {
                    return None;
                }
            } else {
                return None;
            }
        }

        let remaining_budget = self
            .config
            .max_inline_nodes
            .saturating_sub(self.nodes.len());
        if remaining_budget == 0 {
            return None;
        }

        let entry_id = callee.blocks[0].id.clone();
        let mut initial_state = SymbolicState::new(entry_id, MemoryVersionId::LIVE_ON_ENTRY);

        // Bind parameters to argument terms and propagate caller's refinements
        for ((param_name, _), &arg_term) in callee.params.iter().zip(args.iter()) {
            let p = Place {
                local: param_name.clone(),
                projections: vec![],
            };
            initial_state.set_value(p, arg_term);
            let arg_iv = self.get_term_interval(arg_term, caller_state);
            if arg_iv != Interval::FULL {
                initial_state.refine(arg_term, arg_iv);
            }
        }

        let mut child_call_stack = self.call_stack.clone();
        child_call_stack.push((callee.name.clone(), args.to_vec()));

        let mut child_config = self.config;
        child_config.max_inline_nodes = remaining_budget;

        let mut child_driver = SupercompilerDriver::new(callee)
            .with_config(child_config)
            .with_program_functions_map(self.program_funcs.clone())
            .with_call_stack(child_call_stack);

        // Seed child interner with current terms
        child_driver.interner = self.interner.clone();

        let child_tree = child_driver.run_with_initial_state(initial_state);

        self.config.max_inline_nodes = self
            .config
            .max_inline_nodes
            .saturating_sub(child_tree.nodes.len());
        self.stats.nodes_explored += child_tree.nodes.len();
        self.stats.branches_pruned += child_tree.stats.branches_pruned;
        self.stats.sc_bce_eliminated += child_tree.stats.sc_bce_eliminated;

        let mut return_terms = Vec::new();
        for node in &child_tree.nodes {
            if let Some(ret) = node.return_term {
                return_terms.push(ret);
            }
        }

        if let Some(composite_ret) = self.extract_tree_return_term(&child_tree, child_tree.root) {
            Some(composite_ret)
        } else if return_terms.len() == 1 {
            let child_ret = return_terms[0];
            Some(self.interner.import_from(&child_tree.interner, child_ret))
        } else if !return_terms.is_empty() {
            let first = return_terms[0];
            let all_same = return_terms
                .iter()
                .all(|&t| child_tree.interner.get(t) == child_tree.interner.get(first));
            if all_same {
                Some(self.interner.import_from(&child_tree.interner, first))
            } else {
                None
            }
        } else {
            None
        }
    }

    fn try_solve_call_cycle(
        &mut self,
        cycle: &[String],
        callee: &str,
        arg_terms: &[SymTermId],
    ) -> Option<SymTermId> {
        let callee_func = self.program_funcs.get(callee).copied()?;
        let param_terms: Vec<SymTermId> = callee_func
            .params
            .iter()
            .map(|(p, ty)| {
                self.interner.intern_var(
                    Place {
                        local: p.clone(),
                        projections: vec![],
                    },
                    ty.clone(),
                )
            })
            .collect();

        crate::mir::supercompiler::recurrence::solve_cross_function_cycle(
            cycle,
            callee,
            arg_terms,
            &param_terms,
            &self.program_funcs,
            &mut self.interner,
        )
    }

    /// Reduces a solved accumulator modulo the loop's modulus, when that
    /// accumulator is the destination of the loop's modular reduction.
    ///
    /// The n-way solver fits an exact integer recurrence; its result is
    /// congruent to the true loop value modulo the loop's constant, so the
    /// residue must be taken before it replaces the accumulator.
    fn reduce_solved_mod(
        &mut self,
        term: SymTermId,
        local: &str,
        loop_modulus: Option<i64>,
        modded_locals: &std::collections::HashSet<String>,
    ) -> SymTermId {
        let Some(m) = loop_modulus else {
            return term;
        };
        if !modded_locals.contains(local) {
            return term;
        }
        let m_term = self.interner.intern_int(m);
        let rem = self
            .interner
            .intern_binary(BinaryOp::Mod, term, m_term, Type::I64);
        let plus = self
            .interner
            .intern_binary(BinaryOp::Add, rem, m_term, Type::I64);
        self.interner
            .intern_binary(BinaryOp::Mod, plus, m_term, Type::I64)
    }

    /// Memoized [`TermInterner::is_safe_to_speculate`] for this drive.
    fn speculate_cached(&mut self, term: SymTermId) -> bool {
        if let Some(&cached) = self.speculate_cache.get(&term) {
            return cached;
        }
        let safe = self.interner.is_safe_to_speculate(term);
        self.speculate_cache.insert(term, safe);
        safe
    }

    fn extract_tree_return_term(
        &mut self,
        tree: &ProcessTree,
        node_id: ProcessNodeId,
    ) -> Option<SymTermId> {
        let node = tree.nodes.get(node_id.0)?;
        if let Some(ret) = node.return_term {
            return Some(self.interner.import_from(&tree.interner, ret));
        }
        let mut true_branch = None;
        let mut false_branch = None;
        for edge in &node.edges {
            match edge {
                ProcessEdge::Step(next_id) => {
                    return self.extract_tree_return_term(tree, *next_id);
                }
                ProcessEdge::BranchTrue(target, cond) => {
                    true_branch = Some((*target, *cond));
                }
                ProcessEdge::BranchFalse(target, _) => {
                    false_branch = Some(*target);
                }
                _ => {}
            }
        }
        if let (Some((then_target, cond)), Some(else_target)) = (true_branch, false_branch) {
            let cond_imported = self.interner.import_from(&tree.interner, cond);
            let t_then = self.extract_tree_return_term(tree, then_target)?;
            let t_else = self.extract_tree_return_term(tree, else_target)?;
            if t_then == t_else {
                return Some(t_then);
            }
            // Only speculate a branchless select when both arms are free of
            // effects and cannot trap; otherwise keep the call un-specialised.
            if !self.speculate_cached(t_then) || !self.speculate_cached(t_else) {
                return None;
            }
            let sel = self
                .interner
                .intern_select(cond_imported, t_then, t_else, Type::I64);
            return Some(sel);
        }
        None
    }

    fn resolve_closure_function(
        &self,
        fn_name: &str,
        n_captured: usize,
        n_args: usize,
    ) -> Option<&'a MirFunction> {
        let expected_arity = n_captured + n_args;
        if let Some(f) = self.program_funcs.get(fn_name) {
            if f.params.len() == expected_arity {
                return Some(f);
            }
        }
        let candidates: Vec<_> = self
            .program_funcs
            .values()
            .filter(|f| f.params.len() == expected_arity && f.name.contains("closure"))
            .collect();
        if candidates.len() == 1 {
            Some(candidates[0])
        } else {
            None
        }
    }

    fn try_drive_closure_call(
        &mut self,
        callee: &'a MirFunction,
        captured_terms: &[SymTermId],
        args: &[SymTermId],
        caller_state: &SymbolicState,
    ) -> Option<SymTermId> {
        let n_captured = captured_terms.len();
        let n_args = args.len();
        if callee.blocks.is_empty() || callee.params.len() != n_captured + n_args {
            return None;
        }

        let entry_id = callee.blocks[0].id.clone();
        let mut initial_state = SymbolicState::new(entry_id, MemoryVersionId::LIVE_ON_ENTRY);

        // Bind captured vars (first n_captured params)
        for ((param_name, _), &cap_term) in callee.params[..n_captured]
            .iter()
            .zip(captured_terms.iter())
        {
            let p = Place {
                local: param_name.clone(),
                projections: vec![],
            };
            initial_state.set_value(p, cap_term);
            let iv = self.get_term_interval(cap_term, caller_state);
            if iv != Interval::FULL {
                initial_state.refine(cap_term, iv);
            }
        }

        // Bind call-time args (remaining params)
        for ((param_name, _), &arg_term) in callee.params[n_captured..].iter().zip(args.iter()) {
            let p = Place {
                local: param_name.clone(),
                projections: vec![],
            };
            initial_state.set_value(p, arg_term);
            let iv = self.get_term_interval(arg_term, caller_state);
            if iv != Interval::FULL {
                initial_state.refine(arg_term, iv);
            }
        }

        let mut all_callee_args = Vec::with_capacity(n_captured + n_args);
        all_callee_args.extend_from_slice(captured_terms);
        all_callee_args.extend_from_slice(args);

        let is_recursive = self.call_stack.iter().any(|(name, _)| name == &callee.name);
        if is_recursive {
            if let Some((_, prev_args)) = self
                .call_stack
                .iter()
                .rev()
                .find(|(name, _)| name == &callee.name)
            {
                if prev_args.len() != all_callee_args.len()
                    || !all_callee_args
                        .iter()
                        .zip(prev_args.iter())
                        .any(|(&curr, &prev)| self.is_argument_strictly_decreasing(prev, curr))
                {
                    return None;
                }
            } else {
                return None;
            }
        }

        let remaining_budget = self
            .config
            .max_inline_nodes
            .saturating_sub(self.nodes.len());
        if remaining_budget == 0 {
            return None;
        }

        let mut child_call_stack = self.call_stack.clone();
        child_call_stack.push((callee.name.clone(), all_callee_args));

        let mut child_config = self.config;
        child_config.max_inline_nodes = remaining_budget;

        let mut child_driver = SupercompilerDriver::new(callee)
            .with_config(child_config)
            .with_program_functions_map(self.program_funcs.clone())
            .with_call_stack(child_call_stack);
        child_driver.interner = self.interner.clone();

        let child_tree = child_driver.run_with_initial_state(initial_state);

        self.config.max_inline_nodes = self
            .config
            .max_inline_nodes
            .saturating_sub(child_tree.nodes.len());
        self.stats.nodes_explored += child_tree.nodes.len();
        self.stats.branches_pruned += child_tree.stats.branches_pruned;
        self.stats.sc_bce_eliminated += child_tree.stats.sc_bce_eliminated;
        self.stats.calls_inlined += 1;

        let mut return_terms = Vec::new();
        for node in &child_tree.nodes {
            if let Some(ret) = node.return_term {
                return_terms.push(ret);
            }
        }

        if return_terms.len() == 1 {
            Some(
                self.interner
                    .import_from(&child_tree.interner, return_terms[0]),
            )
        } else if !return_terms.is_empty() {
            let first = return_terms[0];
            let all_same = return_terms
                .iter()
                .all(|&t| child_tree.interner.get(t) == child_tree.interner.get(first));
            if all_same {
                Some(self.interner.import_from(&child_tree.interner, first))
            } else {
                None
            }
        } else {
            None
        }
    }
}

pub fn evaluate_comparison_intervals(
    op: BinaryOp,
    l_iv: &Interval,
    r_iv: &Interval,
) -> Option<bool> {
    match op {
        BinaryOp::Lt => {
            // l < r
            if let (Some(l_hi), Some(r_lo)) = (l_iv.hi, r_iv.lo) {
                if l_hi < r_lo {
                    return Some(true);
                }
            }
            if let (Some(l_lo), Some(r_hi)) = (l_iv.lo, r_iv.hi) {
                if l_lo >= r_hi {
                    return Some(false);
                }
            }
            None
        }
        BinaryOp::Le => {
            if let (Some(l_hi), Some(r_lo)) = (l_iv.hi, r_iv.lo) {
                if l_hi <= r_lo {
                    return Some(true);
                }
            }
            if let (Some(l_lo), Some(r_hi)) = (l_iv.lo, r_iv.hi) {
                if l_lo > r_hi {
                    return Some(false);
                }
            }
            None
        }
        BinaryOp::Gt => evaluate_comparison_intervals(BinaryOp::Lt, r_iv, l_iv),
        BinaryOp::Ge => evaluate_comparison_intervals(BinaryOp::Le, r_iv, l_iv),
        BinaryOp::Eq => {
            if let (Some(l_lo), Some(l_hi), Some(r_lo), Some(r_hi)) =
                (l_iv.lo, l_iv.hi, r_iv.lo, r_iv.hi)
            {
                if l_lo == l_hi && r_lo == r_hi && l_lo == r_lo {
                    return Some(true);
                }
                if l_hi < r_lo || l_lo > r_hi {
                    return Some(false);
                }
            } else {
                if let (Some(l_hi), Some(r_lo)) = (l_iv.hi, r_iv.lo) {
                    if l_hi < r_lo {
                        return Some(false);
                    }
                }
                if let (Some(l_lo), Some(r_hi)) = (l_iv.lo, r_iv.hi) {
                    if l_lo > r_hi {
                        return Some(false);
                    }
                }
            }
            None
        }
        BinaryOp::Ne => evaluate_comparison_intervals(BinaryOp::Eq, l_iv, r_iv).map(|eq| !eq),
        _ => None,
    }
}

pub fn narrow_condition_intervals(
    cond: SymTermId,
    is_true: bool,
    state: &mut SymbolicState,
    interner: &TermInterner,
) {
    let cond_root = state.path_constraints.find_leader(cond);
    if let SymTerm::Binary(op, left, right, _) = interner.get(cond_root) {
        let l = state.path_constraints.find_leader(*left);
        let r = state.path_constraints.find_leader(*right);

        let l_const = match interner.get(l) {
            SymTerm::ConstInt(v, _) => Some(*v),
            _ => None,
        };
        let r_const = match interner.get(r) {
            SymTerm::ConstInt(v, _) => Some(*v),
            _ => None,
        };

        if let Some(k) = r_const {
            narrow_single_var(l, *op, k, is_true, state);
        } else if let Some(k) = l_const {
            if let Some(flipped) = flip_relational_op(*op) {
                narrow_single_var(r, flipped, k, is_true, state);
            }
        } else {
            narrow_two_vars(l, r, *op, is_true, state);
        }
    }
}

fn flip_relational_op(op: BinaryOp) -> Option<BinaryOp> {
    match op {
        BinaryOp::Lt => Some(BinaryOp::Gt),
        BinaryOp::Le => Some(BinaryOp::Ge),
        BinaryOp::Gt => Some(BinaryOp::Lt),
        BinaryOp::Ge => Some(BinaryOp::Le),
        BinaryOp::Eq => Some(BinaryOp::Eq),
        BinaryOp::Ne => Some(BinaryOp::Ne),
        _ => None,
    }
}

fn invert_relational_op(op: BinaryOp) -> Option<BinaryOp> {
    match op {
        BinaryOp::Lt => Some(BinaryOp::Ge),
        BinaryOp::Le => Some(BinaryOp::Gt),
        BinaryOp::Gt => Some(BinaryOp::Le),
        BinaryOp::Ge => Some(BinaryOp::Lt),
        BinaryOp::Eq => Some(BinaryOp::Ne),
        BinaryOp::Ne => Some(BinaryOp::Eq),
        _ => None,
    }
}

fn narrow_single_var(x: SymTermId, op: BinaryOp, k: i64, is_true: bool, state: &mut SymbolicState) {
    let eff_op = if is_true {
        op
    } else if let Some(inv) = invert_relational_op(op) {
        inv
    } else {
        return;
    };

    match eff_op {
        BinaryOp::Lt => {
            state.refine(
                x,
                Interval {
                    lo: None,
                    hi: Some(k.saturating_sub(1)),
                },
            );
        }
        BinaryOp::Le => {
            state.refine(
                x,
                Interval {
                    lo: None,
                    hi: Some(k),
                },
            );
        }
        BinaryOp::Gt => {
            state.refine(
                x,
                Interval {
                    lo: Some(k.saturating_add(1)),
                    hi: None,
                },
            );
        }
        BinaryOp::Ge => {
            state.refine(
                x,
                Interval {
                    lo: Some(k),
                    hi: None,
                },
            );
        }
        BinaryOp::Eq => {
            state.refine(x, Interval::exact(k));
        }
        BinaryOp::Ne => {
            let cur = state.get_refinement(x);
            if cur.lo == Some(k) {
                state.refine(
                    x,
                    Interval {
                        lo: Some(k.saturating_add(1)),
                        hi: cur.hi,
                    },
                );
            } else if cur.hi == Some(k) {
                state.refine(
                    x,
                    Interval {
                        lo: cur.lo,
                        hi: Some(k.saturating_sub(1)),
                    },
                );
            }
        }
        _ => {}
    }
}

fn narrow_two_vars(
    l: SymTermId,
    r: SymTermId,
    op: BinaryOp,
    is_true: bool,
    state: &mut SymbolicState,
) {
    let eff_op = if is_true {
        op
    } else if let Some(inv) = invert_relational_op(op) {
        inv
    } else {
        return;
    };

    let l_iv = state.get_refinement(l);
    let r_iv = state.get_refinement(r);

    match eff_op {
        BinaryOp::Lt => {
            if let Some(r_hi) = r_iv.hi {
                state.refine(
                    l,
                    Interval {
                        lo: None,
                        hi: Some(r_hi.saturating_sub(1)),
                    },
                );
            }
            if let Some(l_lo) = l_iv.lo {
                state.refine(
                    r,
                    Interval {
                        lo: Some(l_lo.saturating_add(1)),
                        hi: None,
                    },
                );
            }
        }
        BinaryOp::Le => {
            if let Some(r_hi) = r_iv.hi {
                state.refine(
                    l,
                    Interval {
                        lo: None,
                        hi: Some(r_hi),
                    },
                );
            }
            if let Some(l_lo) = l_iv.lo {
                state.refine(
                    r,
                    Interval {
                        lo: Some(l_lo),
                        hi: None,
                    },
                );
            }
        }
        BinaryOp::Gt => {
            narrow_two_vars(r, l, BinaryOp::Lt, true, state);
        }
        BinaryOp::Ge => {
            narrow_two_vars(r, l, BinaryOp::Le, true, state);
        }
        BinaryOp::Eq => {
            let meet = l_iv.meet(&r_iv);
            state.refine(l, meet.clone());
            state.refine(r, meet);
        }
        _ => {}
    }
}

fn get_combinations(n: usize, k: usize) -> Vec<Vec<usize>> {
    let mut result = Vec::new();
    let mut current = Vec::new();
    fn backtrack(
        start: usize,
        n: usize,
        k: usize,
        current: &mut Vec<usize>,
        result: &mut Vec<Vec<usize>>,
    ) {
        if current.len() == k {
            result.push(current.clone());
            return;
        }
        for i in start..n {
            current.push(i);
            backtrack(i + 1, n, k, current, result);
            current.pop();
        }
    }
    backtrack(0, n, k, &mut current, &mut result);
    result
}
