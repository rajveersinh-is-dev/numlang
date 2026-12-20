//! Conflict-Driven Clause Learning (CDCL) SAT solver.
//!
//! This is a self-contained, conventional CDCL core used by the translation
//! validator in [`super::validate`].  It is deliberately independent of the
//! historical chronological DPLL implementation kept there for differential
//! testing:
//!
//! * **Two-watched-literal unit propagation** keeps a pair of watched literals
//!   per clause and only revisits clauses whose watch became false.
//! * **First-UIP conflict analysis** learns one asserting clause per conflict
//!   and **non-chronologically backjumps** to the second-highest level in it.
//! * **VSIDS** variable activities (bump on conflict, geometric decay) drive
//!   branching, and **phase saving** remembers the last polarity of a variable.
//! * **Luby restarts** and an optional **learned-clause reduction** keep the
//!   search from getting stuck in one region of the space.
//! * A **node budget** (decisions + conflicts) aborts the search with
//!   [`CdclResult::Unknown`].  `Unknown` is never coerced into `Unsat`.
//!
//! Literals use the validator's external numbering: a non-zero `i32` where
//! `v` and `-v` refer to variable `v` (1-indexed).  Internally a literal is
//! encoded as `2 * (v - 1) + sign` so negation is a single XOR.

/// Outcome of a CDCL query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdclResult {
    /// A satisfying assignment.  Index `v` holds the value of variable `v`
    /// for `1 <= v <= num_vars`; index 0 is unused and always `false`.
    Sat(Vec<bool>),
    /// The clause set is proven unsatisfiable.
    Unsat,
    /// The node budget was exhausted before a sound decision was reached.
    Unknown,
}

impl CdclResult {
    /// Returns the model of a `Sat` result.
    pub fn model(&self) -> Option<&[bool]> {
        match self {
            CdclResult::Sat(model) => Some(model),
            _ => None,
        }
    }
}

/// Search statistics, useful for benchmarks and regression tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CdclStats {
    pub decisions: u64,
    pub propagations: u64,
    pub conflicts: u64,
    pub learned_clauses: u64,
    pub restarts: u64,
    pub deleted_clauses: u64,
    pub max_learnt_len: usize,
}

/// Solves `clauses` over variables `1..=num_vars` with at most `budget`
/// decisions plus conflicts.
pub fn solve(num_vars: usize, clauses: &[Vec<i32>], budget: usize) -> CdclResult {
    solve_with_stats(num_vars, clauses, budget).0
}

/// Like [`solve`] but also returns search statistics.
pub fn solve_with_stats(
    num_vars: usize,
    clauses: &[Vec<i32>],
    budget: usize,
) -> (CdclResult, CdclStats) {
    let mut solver = Solver::new(num_vars);
    for clause in clauses {
        solver.add_external_clause(clause);
    }
    let result = solver.solve(budget);
    (result, solver.stats)
}

// ===========================================================================
// Internal representation
// ===========================================================================

/// Internal literal: `2 * var + sign`, where `var` is 0-based and
/// `sign == 1` means negated.
type ILit = u32;
type ClauseId = usize;
const NO_REASON: ClauseId = usize::MAX;

#[inline]
fn ilit_var(lit: ILit) -> usize {
    (lit >> 1) as usize
}

#[inline]
fn ilit_neg(lit: ILit) -> ILit {
    lit ^ 1
}

#[inline]
fn ilit_is_neg(lit: ILit) -> bool {
    (lit & 1) == 1
}

#[inline]
fn ilit_from_external(lit: i32) -> ILit {
    let var = lit.unsigned_abs() - 1;
    (var << 1) | u32::from(lit < 0)
}

struct Clause {
    lits: Vec<ILit>,
    learnt: bool,
    activity: f64,
    deleted: bool,
}

impl Clause {
    fn new(lits: Vec<ILit>, learnt: bool) -> Self {
        Clause {
            lits,
            learnt,
            activity: 0.0,
            deleted: false,
        }
    }
}

const NOT_IN_HEAP: usize = usize::MAX;

/// Indexed max-heap over variables ordered by VSIDS activity.
struct VarOrder {
    activity: Vec<f64>,
    inc: f64,
    decay: f64,
    heap: Vec<usize>,
    pos: Vec<usize>,
}

impl VarOrder {
    fn new(num_vars: usize) -> Self {
        let mut order = VarOrder {
            activity: vec![0.0; num_vars],
            inc: 1.0,
            decay: 0.95,
            heap: Vec::with_capacity(num_vars),
            pos: vec![NOT_IN_HEAP; num_vars],
        };
        for var in 0..num_vars {
            order.insert(var);
        }
        order
    }

    #[inline]
    fn greater(&self, a: usize, b: usize) -> bool {
        self.activity[a] > self.activity[b]
    }

    fn percolate_up(&mut self, mut index: usize) {
        let var = self.heap[index];
        while index > 0 {
            let parent = (index - 1) / 2;
            if !self.greater(var, self.heap[parent]) {
                break;
            }
            self.heap[index] = self.heap[parent];
            self.pos[self.heap[index]] = index;
            index = parent;
        }
        self.heap[index] = var;
        self.pos[var] = index;
    }

    fn percolate_down(&mut self, mut index: usize) {
        let var = self.heap[index];
        let len = self.heap.len();
        loop {
            let mut child = 2 * index + 1;
            if child >= len {
                break;
            }
            if child + 1 < len && self.greater(self.heap[child + 1], self.heap[child]) {
                child += 1;
            }
            if !self.greater(self.heap[child], var) {
                break;
            }
            self.heap[index] = self.heap[child];
            self.pos[self.heap[index]] = index;
            index = child;
        }
        self.heap[index] = var;
        self.pos[var] = index;
    }

    fn insert(&mut self, var: usize) {
        if self.pos[var] != NOT_IN_HEAP {
            return;
        }
        self.heap.push(var);
        let index = self.heap.len() - 1;
        self.pos[var] = index;
        self.percolate_up(index);
    }

    fn pop_max(&mut self) -> Option<usize> {
        let var = *self.heap.first()?;
        self.pos[var] = NOT_IN_HEAP;
        self.heap.swap_remove(0);
        if !self.heap.is_empty() {
            self.pos[self.heap[0]] = 0;
            self.percolate_down(0);
        }
        Some(var)
    }

    fn bump(&mut self, var: usize) {
        self.activity[var] += self.inc;
        if self.activity[var] > 1e100 {
            for activity in &mut self.activity {
                *activity *= 1e-100;
            }
            self.inc *= 1e-100;
        }
        if self.pos[var] != NOT_IN_HEAP {
            let index = self.pos[var];
            self.percolate_up(index);
        }
    }

    fn decay(&mut self) {
        self.inc /= self.decay;
    }
}

struct Solver {
    num_vars: usize,
    clauses: Vec<Clause>,
    /// `watches[l]` lists clauses currently watching literal `l`.
    watches: Vec<Vec<ClauseId>>,
    /// Per variable: `0` unassigned, `1` true, `-1` false.
    assigns: Vec<i8>,
    level: Vec<usize>,
    reason: Vec<ClauseId>,
    trail: Vec<ILit>,
    trail_lim: Vec<usize>,
    qhead: usize,
    order: VarOrder,
    /// Saved phase per variable (`true` = last assigned true).
    polarity: Vec<bool>,
    learnts: Vec<ClauseId>,
    stats: CdclStats,
    clause_inc: f64,
    clause_decay: f64,
    ok: bool,
}

impl Solver {
    fn new(num_vars: usize) -> Self {
        Solver {
            num_vars,
            clauses: Vec::new(),
            watches: vec![Vec::new(); 2 * num_vars],
            assigns: vec![0; num_vars],
            level: vec![0; num_vars],
            reason: vec![NO_REASON; num_vars],
            trail: Vec::new(),
            trail_lim: Vec::new(),
            qhead: 0,
            order: VarOrder::new(num_vars),
            polarity: vec![false; num_vars],
            learnts: Vec::new(),
            stats: CdclStats::default(),
            clause_inc: 1.0,
            clause_decay: 0.999,
            ok: true,
        }
    }

    #[inline]
    fn decision_level(&self) -> usize {
        self.trail_lim.len()
    }

    #[inline]
    fn value_lit(&self, lit: ILit) -> Option<bool> {
        let assigned = self.assigns[ilit_var(lit)];
        if assigned == 0 {
            None
        } else {
            Some((assigned > 0) != ilit_is_neg(lit))
        }
    }

    /// Adds a clause in external `i32` numbering.  Duplicate literals are
    /// removed and tautologies are dropped; an empty clause makes the whole
    /// formula unsatisfiable.
    fn add_external_clause(&mut self, clause: &[i32]) {
        let mut lits: Vec<ILit> = Vec::with_capacity(clause.len());
        for &external in clause {
            let lit = ilit_from_external(external);
            if lits.contains(&lit) {
                continue;
            }
            if lits.contains(&ilit_neg(lit)) {
                // Tautology: always satisfied.
                return;
            }
            lits.push(lit);
        }
        self.add_clause_internal(lits, false);
    }

    fn add_clause_internal(&mut self, lits: Vec<ILit>, learnt: bool) -> Option<ClauseId> {
        if lits.is_empty() {
            self.ok = false;
            return None;
        }
        if lits.len() == 1 {
            if !self.enqueue(lits[0], NO_REASON) {
                self.ok = false;
            }
            return None;
        }
        let cid = self.clauses.len();
        self.watches[lits[0] as usize].push(cid);
        self.watches[lits[1] as usize].push(cid);
        self.clauses.push(Clause::new(lits, learnt));
        Some(cid)
    }

    fn enqueue(&mut self, lit: ILit, reason: ClauseId) -> bool {
        let var = ilit_var(lit);
        let want: i8 = if ilit_is_neg(lit) { -1 } else { 1 };
        if self.assigns[var] != 0 {
            return self.assigns[var] == want;
        }
        self.assigns[var] = want;
        self.level[var] = self.decision_level();
        self.reason[var] = reason;
        self.polarity[var] = want > 0;
        self.trail.push(lit);
        true
    }

    /// Two-watched-literal boolean constraint propagation.
    /// Returns the conflicting clause, if any.
    fn propagate(&mut self) -> Option<ClauseId> {
        while self.qhead < self.trail.len() {
            let true_lit = self.trail[self.qhead];
            self.qhead += 1;
            self.stats.propagations += 1;
            let false_lit = ilit_neg(true_lit);

            let mut watchers = std::mem::take(&mut self.watches[false_lit as usize]);
            let mut kept = 0;
            let mut index = 0;
            let mut conflict = None;

            while index < watchers.len() {
                let cid = watchers[index];
                index += 1;
                if self.clauses[cid].deleted {
                    continue;
                }

                // Make the false watched literal `lits[1]`.
                {
                    let clause = &mut self.clauses[cid];
                    if clause.lits[0] == false_lit {
                        clause.lits.swap(0, 1);
                    }
                    debug_assert_eq!(clause.lits[1], false_lit);
                }

                let first = self.clauses[cid].lits[0];
                if self.value_lit(first) == Some(true) {
                    watchers[kept] = cid;
                    kept += 1;
                    continue;
                }

                // Look for a replacement watch that is not false.
                let mut replacement = None;
                let len = self.clauses[cid].lits.len();
                for k in 2..len {
                    let candidate = self.clauses[cid].lits[k];
                    if self.value_lit(candidate) != Some(false) {
                        replacement = Some(k);
                        break;
                    }
                }

                match replacement {
                    Some(k) => {
                        let new_watch = self.clauses[cid].lits[k];
                        {
                            let clause = &mut self.clauses[cid];
                            clause.lits[k] = false_lit;
                            clause.lits[1] = new_watch;
                        }
                        self.watches[new_watch as usize].push(cid);
                    }
                    None => {
                        watchers[kept] = cid;
                        kept += 1;
                        if self.value_lit(first) == Some(false) || !self.enqueue(first, cid) {
                            conflict = Some(cid);
                        }
                        if conflict.is_some() {
                            while index < watchers.len() {
                                watchers[kept] = watchers[index];
                                kept += 1;
                                index += 1;
                            }
                            break;
                        }
                    }
                }
            }

            watchers.truncate(kept);
            self.watches[false_lit as usize] = watchers;
            if conflict.is_some() {
                return conflict;
            }
        }
        None
    }

    /// First-UIP conflict analysis.  Returns the learned clause (asserting
    /// literal first, then literals ordered so that index 1 has the highest
    /// level) and the level to backjump to.
    fn analyze(&mut self, mut conflict: ClauseId) -> (Vec<ILit>, usize) {
        let mut learnt: Vec<ILit> = vec![0];
        let mut seen = vec![false; self.num_vars];
        let mut to_clear: Vec<usize> = Vec::new();
        let mut path_count = 0usize;
        let mut resolved: Option<ILit> = None;
        let mut trail_index = self.trail.len();

        loop {
            if self.clauses[conflict].learnt {
                self.bump_clause(conflict);
            }
            let clause_len = self.clauses[conflict].lits.len();
            for k in 0..clause_len {
                let lit = self.clauses[conflict].lits[k];
                if Some(lit) == resolved {
                    continue;
                }
                let var = ilit_var(lit);
                if !seen[var] && self.level[var] > 0 {
                    seen[var] = true;
                    to_clear.push(var);
                    self.order.bump(var);
                    if self.level[var] >= self.decision_level() {
                        path_count += 1;
                    } else {
                        learnt.push(lit);
                    }
                }
            }

            // Walk back along the trail to the next marked literal.
            loop {
                trail_index -= 1;
                if seen[ilit_var(self.trail[trail_index])] {
                    break;
                }
            }
            let pivot = self.trail[trail_index];
            seen[ilit_var(pivot)] = false;
            path_count -= 1;

            if path_count == 0 {
                learnt[0] = ilit_neg(pivot);
                break;
            }
            let reason = self.reason[ilit_var(pivot)];
            if reason == NO_REASON {
                // Unreachable for a correct 1UIP walk (a decision literal is
                // the last pivot, where path_count hits zero).  Treat it as an
                // asserting literal rather than panicking.
                learnt[0] = ilit_neg(pivot);
                break;
            }
            conflict = reason;
            resolved = Some(pivot);
        }

        // Local (one-level) clause minimization: drop a literal whose reason
        // clause contains only literals already in the learned clause or at
        // level 0.  Such a literal is implied by the others, so the shorter
        // clause is equivalent and propagates more strongly.
        let mut kept = 1;
        for i in 1..learnt.len() {
            let var = ilit_var(learnt[i]);
            let reason = self.reason[var];
            let redundant = reason != NO_REASON
                && self.clauses[reason].lits.iter().all(|&q| {
                    let other = ilit_var(q);
                    other == var || self.level[other] == 0 || seen[other]
                });
            if !redundant {
                learnt[kept] = learnt[i];
                kept += 1;
            }
        }
        learnt.truncate(kept);

        for var in to_clear {
            seen[var] = false;
        }

        let mut backtrack_level = 0;
        if learnt.len() > 1 {
            let mut max_index = 1;
            for i in 2..learnt.len() {
                if self.level[ilit_var(learnt[i])] > self.level[ilit_var(learnt[max_index])] {
                    max_index = i;
                }
            }
            learnt.swap(1, max_index);
            backtrack_level = self.level[ilit_var(learnt[1])];
        }
        self.stats.max_learnt_len = self.stats.max_learnt_len.max(learnt.len());
        (learnt, backtrack_level)
    }

    fn cancel_until(&mut self, level: usize) {
        if self.decision_level() <= level {
            return;
        }
        let limit = self.trail_lim[level];
        for i in (limit..self.trail.len()).rev() {
            let var = ilit_var(self.trail[i]);
            self.assigns[var] = 0;
            self.reason[var] = NO_REASON;
            self.level[var] = 0;
            self.order.insert(var);
        }
        self.trail.truncate(limit);
        self.trail_lim.truncate(level);
        self.qhead = self.trail.len();
    }

    fn pick_branch(&mut self) -> Option<usize> {
        while let Some(var) = self.order.pop_max() {
            if self.assigns[var] == 0 {
                return Some(var);
            }
        }
        None
    }

    fn bump_clause(&mut self, cid: ClauseId) {
        let inc = self.clause_inc;
        let clause = &mut self.clauses[cid];
        clause.activity += inc;
        if clause.activity > 1e20 {
            for clause in &mut self.clauses {
                if clause.learnt {
                    clause.activity *= 1e-20;
                }
            }
            self.clause_inc *= 1e-20;
        }
    }

    fn is_locked(&self, cid: ClauseId) -> bool {
        self.clauses[cid].lits.iter().any(|&lit| {
            let var = ilit_var(lit);
            self.assigns[var] != 0 && self.reason[var] == cid
        })
    }

    fn reduce_threshold(&self) -> usize {
        // Keep small formulas untouched; grow the database allowance with the
        // problem size so reduction only kicks in when memory matters.
        4000 + self.clauses.len() / 2
    }

    fn reduce_db(&mut self) {
        let mut candidates: Vec<ClauseId> = self
            .learnts
            .iter()
            .copied()
            .filter(|&cid| {
                let clause = &self.clauses[cid];
                !clause.deleted && clause.lits.len() > 2
            })
            .filter(|&cid| !self.is_locked(cid))
            .collect();
        if candidates.len() < 2 {
            return;
        }
        candidates.sort_by(|&a, &b| {
            self.clauses[a]
                .activity
                .partial_cmp(&self.clauses[b].activity)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let remove = candidates.len() / 2;
        for &cid in candidates.iter().take(remove) {
            let first = self.clauses[cid].lits[0];
            let second = self.clauses[cid].lits[1];
            self.watches[first as usize].retain(|&other| other != cid);
            self.watches[second as usize].retain(|&other| other != cid);
            self.clauses[cid].deleted = true;
            self.stats.deleted_clauses += 1;
        }
        self.learnts.retain(|&cid| !self.clauses[cid].deleted);
    }

    fn model(&self) -> CdclResult {
        let mut values = vec![false; self.num_vars + 1];
        for var in 0..self.num_vars {
            let value = match self.assigns[var] {
                1 => true,
                -1 => false,
                _ => self.polarity[var],
            };
            values[var + 1] = value;
        }
        CdclResult::Sat(values)
    }

    fn solve(&mut self, budget: usize) -> CdclResult {
        if !self.ok {
            return CdclResult::Unsat;
        }
        if self.propagate().is_some() {
            return CdclResult::Unsat;
        }
        if self.pick_branch().is_none() {
            return self.model();
        }

        let mut used = 0usize;
        let mut restart_index = 0usize;
        let mut conflicts_since_restart = 0usize;
        const LUBY_UNIT: usize = 512;

        loop {
            if used >= budget {
                return CdclResult::Unknown;
            }
            if let Some(conflict) = self.propagate() {
                self.stats.conflicts += 1;
                used += 1;
                if self.decision_level() == 0 {
                    return CdclResult::Unsat;
                }
                let (learnt, backtrack_level) = self.analyze(conflict);
                self.cancel_until(backtrack_level);
                self.order.decay();
                self.clause_inc /= self.clause_decay;

                if learnt.len() == 1 {
                    self.enqueue(learnt[0], NO_REASON);
                } else if let Some(cid) = self.add_clause_internal(learnt, true) {
                    self.learnts.push(cid);
                    self.enqueue(self.clauses[cid].lits[0], cid);
                }
                self.stats.learned_clauses += 1;
                conflicts_since_restart += 1;

                if self.learnts.len() >= self.reduce_threshold() {
                    self.reduce_db();
                }

                if conflicts_since_restart >= LUBY_UNIT * luby(restart_index) {
                    self.cancel_until(0);
                    restart_index += 1;
                    conflicts_since_restart = 0;
                    self.stats.restarts += 1;
                }
            } else {
                let Some(var) = self.pick_branch() else {
                    return self.model();
                };
                self.stats.decisions += 1;
                used += 1;
                self.trail_lim.push(self.trail.len());
                let lit = if self.polarity[var] {
                    (var as ILit) << 1
                } else {
                    ((var as ILit) << 1) | 1
                };
                self.enqueue(lit, NO_REASON);
            }
        }
    }
}

/// Luby restart sequence `1, 1, 2, 1, 1, 2, 4, ...` for 0-based `index`.
fn luby(mut index: usize) -> usize {
    let mut size = 1usize;
    let mut seq = 0u32;
    while size < index + 1 {
        seq += 1;
        size = 2 * size + 1;
    }
    while size - 1 != index {
        size = (size - 1) >> 1;
        seq -= 1;
        index %= size;
    }
    1usize << seq
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn luby_sequence_prefix() {
        let expected = [1, 1, 2, 1, 1, 2, 4, 1, 1, 2, 1, 1, 2, 4, 8];
        for (index, &want) in expected.iter().enumerate() {
            assert_eq!(luby(index), want, "luby({index})");
        }
    }

    #[test]
    fn trivial_formulas() {
        assert!(solve(1, &[vec![1]], 100).model().is_some());
        assert_eq!(solve(1, &[vec![1], vec![-1]], 100), CdclResult::Unsat);
        assert_eq!(solve(1, &[vec![]], 100), CdclResult::Unsat);
        let clauses = [vec![1, 2], vec![-1, 2], vec![1, -2]];
        let result = solve(2, &clauses, 100);
        assert!(
            matches!(result, CdclResult::Sat(_)),
            "expected SAT, got {result:?}"
        );
        let CdclResult::Sat(model) = &result else {
            return;
        };
        for clause in &clauses {
            assert!(clause.iter().any(|&lit| {
                let value = model[lit.unsigned_abs() as usize];
                if lit > 0 {
                    value
                } else {
                    !value
                }
            }));
        }
    }

    #[test]
    fn budget_reports_unknown_not_unsat() {
        // A formula with no short refutation, given a zero budget, must not be
        // reported unsatisfiable.
        let clauses = vec![vec![1, 2], vec![-1, 2], vec![1, -2], vec![-1, -2]];
        assert_eq!(solve(2, &clauses, 0), CdclResult::Unknown);
    }
}
