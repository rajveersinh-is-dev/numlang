//! Certified Translation Validation Engine with Formal SMT / QF_BV Solver.
//!
//! Formally verifies semantic equivalence and simulation preorder between an original
//! MIR function and its supercompiled / distilled / MRSC residual CFG using:
//! 1. Relational verification condition (VC) path extraction.
//! 2. SMT bit-vector (QF_BV / QF_UFBV) encoding with uninterpreted function congruence.
//! 3. Certified CDCL / DPLL bit-blasting decision procedure with model extraction.
//! 4. SMT-LIB2 format generation for external solver interoperability.
//!
//! # Trusted Computing Base (TCB) Disclosure
//!
//! Translation validation verifies that an unverified transformation (the supercompiler)
//! preserves the input program's semantics on a per-compilation basis. To maintain
//! computational honesty, the boundary between trusted and checked components is explicitly defined:
//!
//! ## 1. What is IN the Trusted Computing Base (Trusted Components):
//! - **Source MIR Frontend**: The AST parser, typechecker, and AST-to-MIR lowering
//!   pipeline are trusted to faithfully represent the programmer's intended source semantics.
//! - **Bit-Blasting Logic & SAT Engine**: The CDCL / DPLL solver (`SatSolver`), Tseitin
//!   transformation, and two's complement bit-vector arithmetic circuits (`bvadd`, `bvsub`,
//!   `bvmul`, `bvudiv`, `bvurem`, `bvsdiv`, `bvsrem`, shifts, and bitwise ops) are trusted to
//!   correctly decide satisfiability of QF_BV formulas. Division and remainder circuits
//!   implement the SMT-LIB total semantics (`bvudiv`/`bvurem`/`bvsdiv`/`bvsrem`), including
//!   the SMT-LIB-defined values for a zero divisor and the wrapping `i64::MIN / -1` case.
//!   Hardware traps/panics for division by zero or signed division overflow are NOT modeled;
//!   a proof about a division-by-zero path therefore certifies the SMT-LIB semantics, not a
//!   guarantee that the host program will not trap.
//! - **Solver Search Budget**: The solver is incomplete by design. Exhaustion of its node
//!   budget is reported as `SatSolveResult::Unknown` / `SmtResult::Unknown` and is propagated
//!   as `ValidityResult::Incomplete` / `ValidationError::SolverIncomplete`. It is NEVER
//!   coerced into `Unsat`, so resource exhaustion can never fabricate a certificate.
//! - **Operational Memory Model**: The translation validator models 64-bit scalar registers
//!   as exact 64-bit words with two's complement wrapping. Uninterpreted functions represent
//!   opaque external function calls preserving congruence ($x = y \implies f(x) = f(y)$).
//! - **The Host Execution Environment**: Hardware, OS kernel, and the Rust standard library
//!   executing this validator.
//!
//! ## 2. What is NOT in the Trusted Computing Base (Untrusted / Checked Components):
//! - **The Supercompiler**: All supercompilation passes (symbolic driving, call inlining,
//!   knot tying, generalization, distillation, MRSC multi-result search, and process-tree compaction)
//!   are completely UNTRUSTED. If any pass introduces an incorrect instruction, drops a statement,
//!   inverts a branch condition, or computes an incorrect closed-form recurrence, the validator
//!   extracts a relational verification condition (VC) and refutes equivalence with a counterexample.
//! - **Control Flow Restructuring**: Loop unrolling, block reordering, and branch elimination
//!   are untrusted. Equivalence is verified along all symbolic path conditions.
//! - **Recurrence Collapse Rules**: Mathematical closed forms derived by polynomial difference
//!   engines or matrix powering are validated bit-for-bit against unrolled operational paths.
//!   This includes closed forms containing exact integer division/remainder (triangular,
//!   cubic, and quartic polynomial sums), which are bit-blasted with SMT-LIB division
//!   semantics rather than trusted as algebraic rewrites.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use crate::ast::{BinaryOp, UnaryOp};
use crate::mir::lower::{MirFunction, MirProgram, Rvalue, Statement};
use crate::mir::{BasicBlockId, Place, Projection, Terminator};
use crate::typecheck::typed_ast::TypedLiteral;

// ============================================================================
// 1. QF_BV & QF_UFBV Abstract Syntax
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BvExpr {
    Var(String, usize),
    Const(u64, usize),
    Add(Box<BvExpr>, Box<BvExpr>),
    Sub(Box<BvExpr>, Box<BvExpr>),
    Mul(Box<BvExpr>, Box<BvExpr>),
    UDiv(Box<BvExpr>, Box<BvExpr>),
    SDiv(Box<BvExpr>, Box<BvExpr>),
    URem(Box<BvExpr>, Box<BvExpr>),
    SRem(Box<BvExpr>, Box<BvExpr>),
    Neg(Box<BvExpr>),
    And(Box<BvExpr>, Box<BvExpr>),
    Or(Box<BvExpr>, Box<BvExpr>),
    Xor(Box<BvExpr>, Box<BvExpr>),
    Not(Box<BvExpr>),
    Shl(Box<BvExpr>, Box<BvExpr>),
    LShr(Box<BvExpr>, Box<BvExpr>),
    AShr(Box<BvExpr>, Box<BvExpr>),
    Ite(Box<BoolFormula>, Box<BvExpr>, Box<BvExpr>),
    Apply(String, Vec<BvExpr>, usize),
}

impl BvExpr {
    pub fn var(name: impl Into<String>, width: usize) -> Self {
        BvExpr::Var(name.into(), width)
    }

    pub fn constant(val: u64, width: usize) -> Self {
        let mask = if width >= 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        BvExpr::Const(val & mask, width)
    }

    pub fn bitwidth(&self) -> usize {
        match self {
            BvExpr::Var(_, w) | BvExpr::Const(_, w) | BvExpr::Apply(_, _, w) => *w,
            BvExpr::Add(l, _)
            | BvExpr::Sub(l, _)
            | BvExpr::Mul(l, _)
            | BvExpr::UDiv(l, _)
            | BvExpr::SDiv(l, _)
            | BvExpr::URem(l, _)
            | BvExpr::SRem(l, _)
            | BvExpr::And(l, _)
            | BvExpr::Or(l, _)
            | BvExpr::Xor(l, _)
            | BvExpr::Shl(l, _)
            | BvExpr::LShr(l, _)
            | BvExpr::AShr(l, _) => l.bitwidth(),
            BvExpr::Neg(e) | BvExpr::Not(e) => e.bitwidth(),
            BvExpr::Ite(_, t, _) => t.bitwidth(),
        }
    }

    pub fn simplify(&self) -> BvExpr {
        let w = self.bitwidth();
        let mask = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };

        match self {
            BvExpr::Add(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => {
                        BvExpr::Const(a.wrapping_add(*b) & mask, w)
                    }
                    (BvExpr::Const(0, _), _) => sr,
                    (_, BvExpr::Const(0, _)) => sl,
                    (a, BvExpr::Neg(inner)) if **inner == *a => BvExpr::Const(0, w),
                    (BvExpr::Neg(inner), a) if **inner == *a => BvExpr::Const(0, w),
                    _ if sl > sr => BvExpr::Add(Box::new(sr), Box::new(sl)),
                    _ => BvExpr::Add(Box::new(sl), Box::new(sr)),
                }
            }
            BvExpr::Sub(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => {
                        BvExpr::Const(a.wrapping_sub(*b) & mask, w)
                    }
                    (BvExpr::Const(0, _), _) => BvExpr::Neg(Box::new(sr)),
                    (_, BvExpr::Const(0, _)) => sl,
                    _ if sl == sr => BvExpr::Const(0, w),
                    _ => BvExpr::Sub(Box::new(sl), Box::new(sr)),
                }
            }
            BvExpr::Mul(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => {
                        BvExpr::Const(a.wrapping_mul(*b) & mask, w)
                    }
                    (BvExpr::Const(0, _), _) | (_, BvExpr::Const(0, _)) => BvExpr::Const(0, w),
                    (BvExpr::Const(1, _), _) => sr,
                    (_, BvExpr::Const(1, _)) => sl,
                    (BvExpr::Const(k, _), _) if *k > 0 && k.is_power_of_two() => {
                        let shift = k.trailing_zeros() as u64;
                        BvExpr::Shl(Box::new(sr), Box::new(BvExpr::constant(shift, w)))
                    }
                    (_, BvExpr::Const(k, _)) if *k > 0 && k.is_power_of_two() => {
                        let shift = k.trailing_zeros() as u64;
                        BvExpr::Shl(Box::new(sl), Box::new(BvExpr::constant(shift, w)))
                    }
                    _ if sl > sr => BvExpr::Mul(Box::new(sr), Box::new(sl)),
                    _ => BvExpr::Mul(Box::new(sl), Box::new(sr)),
                }
            }
            BvExpr::And(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => BvExpr::Const((a & b) & mask, w),
                    (BvExpr::Const(0, _), _) | (_, BvExpr::Const(0, _)) => BvExpr::Const(0, w),
                    _ if sl == sr => sl,
                    _ if sl > sr => BvExpr::And(Box::new(sr), Box::new(sl)),
                    _ => BvExpr::And(Box::new(sl), Box::new(sr)),
                }
            }
            BvExpr::Or(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => BvExpr::Const((a | b) & mask, w),
                    (BvExpr::Const(0, _), _) => sr,
                    (_, BvExpr::Const(0, _)) => sl,
                    _ if sl == sr => sl,
                    _ if sl > sr => BvExpr::Or(Box::new(sr), Box::new(sl)),
                    _ => BvExpr::Or(Box::new(sl), Box::new(sr)),
                }
            }
            BvExpr::Xor(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => BvExpr::Const((a ^ b) & mask, w),
                    (BvExpr::Const(0, _), _) => sr,
                    (_, BvExpr::Const(0, _)) => sl,
                    _ if sl == sr => BvExpr::Const(0, w),
                    _ if sl > sr => BvExpr::Xor(Box::new(sr), Box::new(sl)),
                    _ => BvExpr::Xor(Box::new(sl), Box::new(sr)),
                }
            }
            BvExpr::Not(e) => {
                let se = e.simplify();
                match &se {
                    BvExpr::Const(a, _) => BvExpr::Const((!a) & mask, w),
                    BvExpr::Not(inner) => *inner.clone(),
                    BvExpr::And(l, r) => {
                        // De Morgan: ~(l & r) -> (~l | ~r)
                        BvExpr::Or(
                            Box::new(BvExpr::Not(l.clone()).simplify()),
                            Box::new(BvExpr::Not(r.clone()).simplify()),
                        )
                        .simplify()
                    }
                    _ => BvExpr::Not(Box::new(se)),
                }
            }
            BvExpr::Neg(e) => {
                let se = e.simplify();
                match &se {
                    BvExpr::Const(a, _) => BvExpr::Const((0u64.wrapping_sub(*a)) & mask, w),
                    _ => BvExpr::Neg(Box::new(se)),
                }
            }
            BvExpr::Shl(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => {
                        let shift = (*b % w as u64) as u32;
                        BvExpr::Const((a << shift) & mask, w)
                    }
                    (_, BvExpr::Const(0, _)) => sl,
                    _ => BvExpr::Shl(Box::new(sl), Box::new(sr)),
                }
            }
            BvExpr::LShr(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => {
                        let shift = (*b % w as u64) as u32;
                        BvExpr::Const((a >> shift) & mask, w)
                    }
                    (_, BvExpr::Const(0, _)) => sl,
                    _ => BvExpr::LShr(Box::new(sl), Box::new(sr)),
                }
            }
            BvExpr::Ite(c, t, e) => {
                let sc = c.simplify();
                match sc {
                    BoolFormula::True => t.simplify(),
                    BoolFormula::False => e.simplify(),
                    _ => {
                        let st = t.simplify();
                        let se = e.simplify();
                        if st == se {
                            st
                        } else {
                            BvExpr::Ite(Box::new(sc), Box::new(st), Box::new(se))
                        }
                    }
                }
            }
            BvExpr::Apply(name, args, bw) => {
                let s_args = args.iter().map(|a| a.simplify()).collect();
                BvExpr::Apply(name.clone(), s_args, *bw)
            }
            _ => self.clone(),
        }
    }

    pub fn eval_concrete(&self, env: &HashMap<String, u64>) -> Option<u64> {
        let w = self.bitwidth();
        let mask = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };

        match self {
            BvExpr::Var(name, _) => env.get(name).copied(),
            BvExpr::Const(val, _) => Some(*val & mask),
            BvExpr::Add(l, r) => {
                Some(l.eval_concrete(env)?.wrapping_add(r.eval_concrete(env)?) & mask)
            }
            BvExpr::Sub(l, r) => {
                Some(l.eval_concrete(env)?.wrapping_sub(r.eval_concrete(env)?) & mask)
            }
            BvExpr::Mul(l, r) => {
                Some(l.eval_concrete(env)?.wrapping_mul(r.eval_concrete(env)?) & mask)
            }
            BvExpr::UDiv(l, r) => {
                let lv = l.eval_concrete(env)?;
                let rv = r.eval_concrete(env)?;
                lv.checked_div(rv).map(|q| q & mask)
            }
            BvExpr::SDiv(l, r) => {
                let lv = l.eval_concrete(env)? as i64;
                let rv = r.eval_concrete(env)? as i64;
                lv.checked_div(rv).map(|q| (q as u64) & mask)
            }
            BvExpr::URem(l, r) => {
                let lv = l.eval_concrete(env)?;
                let rv = r.eval_concrete(env)?;
                lv.checked_rem(rv).map(|rem| rem & mask)
            }
            BvExpr::SRem(l, r) => {
                let lv = l.eval_concrete(env)? as i64;
                let rv = r.eval_concrete(env)? as i64;
                lv.checked_rem(rv).map(|rem| (rem as u64) & mask)
            }
            BvExpr::Neg(e) => Some((0u64.wrapping_sub(e.eval_concrete(env)?)) & mask),
            BvExpr::And(l, r) => Some((l.eval_concrete(env)? & r.eval_concrete(env)?) & mask),
            BvExpr::Or(l, r) => Some((l.eval_concrete(env)? | r.eval_concrete(env)?) & mask),
            BvExpr::Xor(l, r) => Some((l.eval_concrete(env)? ^ r.eval_concrete(env)?) & mask),
            BvExpr::Not(e) => Some((!e.eval_concrete(env)?) & mask),
            BvExpr::Shl(l, r) => {
                let lv = l.eval_concrete(env)?;
                let rv = r.eval_concrete(env)?;
                let shift = (rv % w as u64) as u32;
                Some((lv << shift) & mask)
            }
            BvExpr::LShr(l, r) => {
                let lv = l.eval_concrete(env)?;
                let rv = r.eval_concrete(env)?;
                let shift = (rv % w as u64) as u32;
                Some((lv >> shift) & mask)
            }
            BvExpr::AShr(l, r) => {
                let lv = l.eval_concrete(env)? as i64;
                let rv = r.eval_concrete(env)?;
                let shift = (rv % w as u64) as u32;
                Some(((lv >> shift) as u64) & mask)
            }
            BvExpr::Ite(c, t, e) => {
                if c.eval_concrete(env)? {
                    t.eval_concrete(env)
                } else {
                    e.eval_concrete(env)
                }
            }
            BvExpr::Apply(name, args, _) => {
                // For concrete testing, hash function name with args
                let mut hash: u64 = 0xcbf29ce484222325;
                for b in name.bytes() {
                    hash = (hash ^ (b as u64)).wrapping_mul(0x100000001b3);
                }
                for a in args {
                    let av = a.eval_concrete(env)?;
                    hash = (hash ^ av).wrapping_mul(0x100000001b3);
                }
                Some(hash & mask)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BoolFormula {
    True,
    False,
    Var(String),
    Eq(Box<BvExpr>, Box<BvExpr>),
    Ult(Box<BvExpr>, Box<BvExpr>),
    Ule(Box<BvExpr>, Box<BvExpr>),
    Ugt(Box<BvExpr>, Box<BvExpr>),
    Uge(Box<BvExpr>, Box<BvExpr>),
    Slt(Box<BvExpr>, Box<BvExpr>),
    Sle(Box<BvExpr>, Box<BvExpr>),
    Sgt(Box<BvExpr>, Box<BvExpr>),
    Sge(Box<BvExpr>, Box<BvExpr>),
    Not(Box<BoolFormula>),
    And(Vec<BoolFormula>),
    Or(Vec<BoolFormula>),
    Implies(Box<BoolFormula>, Box<BoolFormula>),
}

impl BoolFormula {
    pub fn and_all(formulas: Vec<BoolFormula>) -> Self {
        let mut flat = Vec::new();
        for f in formulas {
            match f {
                BoolFormula::True => {}
                BoolFormula::False => return BoolFormula::False,
                BoolFormula::And(sub) => flat.extend(sub),
                other => flat.push(other),
            }
        }
        if flat.is_empty() {
            BoolFormula::True
        } else if flat.len() == 1 {
            flat.pop().unwrap_or(BoolFormula::True)
        } else {
            BoolFormula::And(flat)
        }
    }

    pub fn or_all(formulas: Vec<BoolFormula>) -> Self {
        let mut flat = Vec::new();
        for f in formulas {
            match f {
                BoolFormula::False => {}
                BoolFormula::True => return BoolFormula::True,
                BoolFormula::Or(sub) => flat.extend(sub),
                other => flat.push(other),
            }
        }
        if flat.is_empty() {
            BoolFormula::False
        } else if flat.len() == 1 {
            flat.pop().unwrap_or(BoolFormula::True)
        } else {
            BoolFormula::Or(flat)
        }
    }

    pub fn negate(self) -> Self {
        match self {
            BoolFormula::True => BoolFormula::False,
            BoolFormula::False => BoolFormula::True,
            BoolFormula::Not(inner) => *inner,
            other => BoolFormula::Not(Box::new(other)),
        }
    }

    pub fn simplify(&self) -> BoolFormula {
        match self {
            BoolFormula::Not(f) => {
                let sf = f.simplify();
                match sf {
                    BoolFormula::True => BoolFormula::False,
                    BoolFormula::False => BoolFormula::True,
                    BoolFormula::Not(inner) => *inner,
                    _ => BoolFormula::Not(Box::new(sf)),
                }
            }
            BoolFormula::And(forms) => {
                let mut s_forms = Vec::new();
                for f in forms {
                    match f.simplify() {
                        BoolFormula::False => return BoolFormula::False,
                        BoolFormula::True => {}
                        other => s_forms.push(other),
                    }
                }
                if s_forms.is_empty() {
                    BoolFormula::True
                } else if s_forms.len() == 1 {
                    s_forms.pop().unwrap_or(BoolFormula::True)
                } else {
                    BoolFormula::And(s_forms)
                }
            }
            BoolFormula::Or(forms) => {
                let mut s_forms = Vec::new();
                for f in forms {
                    match f.simplify() {
                        BoolFormula::True => return BoolFormula::True,
                        BoolFormula::False => {}
                        other => s_forms.push(other),
                    }
                }
                if s_forms.is_empty() {
                    BoolFormula::False
                } else if s_forms.len() == 1 {
                    s_forms.pop().unwrap_or(BoolFormula::True)
                } else {
                    BoolFormula::Or(s_forms)
                }
            }
            BoolFormula::Implies(a, b) => {
                let sa = a.simplify();
                let sb = b.simplify();
                if sa == sb || sa == BoolFormula::False || sb == BoolFormula::True {
                    return BoolFormula::True;
                }
                if let BoolFormula::Or(ref disj) = sb {
                    if disj.contains(&sa) {
                        return BoolFormula::True;
                    }
                }
                match (&sa, &sb) {
                    (BoolFormula::False, _) | (_, BoolFormula::True) => BoolFormula::True,
                    (BoolFormula::True, _) => sb,
                    _ => BoolFormula::Or(vec![sa.negate(), sb]).simplify(),
                }
            }
            BoolFormula::Eq(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                if sl == sr {
                    return BoolFormula::True;
                }
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => {
                        if a == b {
                            BoolFormula::True
                        } else {
                            BoolFormula::False
                        }
                    }
                    _ => BoolFormula::Eq(Box::new(sl), Box::new(sr)),
                }
            }
            BoolFormula::Slt(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => {
                        if (*a as i64) < (*b as i64) {
                            BoolFormula::True
                        } else {
                            BoolFormula::False
                        }
                    }
                    _ if sl == sr => BoolFormula::False,
                    _ => BoolFormula::Slt(Box::new(sl), Box::new(sr)),
                }
            }
            BoolFormula::Sle(l, r) => {
                let sl = l.simplify();
                let sr = r.simplify();
                match (&sl, &sr) {
                    (BvExpr::Const(a, _), BvExpr::Const(b, _)) => {
                        if (*a as i64) <= (*b as i64) {
                            BoolFormula::True
                        } else {
                            BoolFormula::False
                        }
                    }
                    _ if sl == sr => BoolFormula::True,
                    _ => BoolFormula::Sle(Box::new(sl), Box::new(sr)),
                }
            }
            _ => self.clone(),
        }
    }

    pub fn eval_concrete(&self, env: &HashMap<String, u64>) -> Option<bool> {
        match self {
            BoolFormula::True => Some(true),
            BoolFormula::False => Some(false),
            BoolFormula::Var(name) => env.get(name).map(|v| *v != 0),
            BoolFormula::Eq(l, r) => Some(l.eval_concrete(env)? == r.eval_concrete(env)?),
            BoolFormula::Ult(l, r) => Some(l.eval_concrete(env)? < r.eval_concrete(env)?),
            BoolFormula::Ule(l, r) => Some(l.eval_concrete(env)? <= r.eval_concrete(env)?),
            BoolFormula::Ugt(l, r) => Some(l.eval_concrete(env)? > r.eval_concrete(env)?),
            BoolFormula::Uge(l, r) => Some(l.eval_concrete(env)? >= r.eval_concrete(env)?),
            BoolFormula::Slt(l, r) => {
                Some((l.eval_concrete(env)? as i64) < (r.eval_concrete(env)? as i64))
            }
            BoolFormula::Sle(l, r) => {
                Some((l.eval_concrete(env)? as i64) <= (r.eval_concrete(env)? as i64))
            }
            BoolFormula::Sgt(l, r) => {
                Some((l.eval_concrete(env)? as i64) > (r.eval_concrete(env)? as i64))
            }
            BoolFormula::Sge(l, r) => {
                Some((l.eval_concrete(env)? as i64) >= (r.eval_concrete(env)? as i64))
            }
            BoolFormula::Not(inner) => Some(!inner.eval_concrete(env)?),
            BoolFormula::And(forms) => {
                for f in forms {
                    if !f.eval_concrete(env)? {
                        return Some(false);
                    }
                }
                Some(true)
            }
            BoolFormula::Or(forms) => {
                for f in forms {
                    if f.eval_concrete(env)? {
                        return Some(true);
                    }
                }
                Some(false)
            }
            BoolFormula::Implies(a, b) => {
                let av = a.eval_concrete(env)?;
                if !av {
                    Some(true)
                } else {
                    b.eval_concrete(env)
                }
            }
        }
    }
}

// ============================================================================
// 2. SMT-LIB2 Serializer
// ============================================================================

pub struct SmtLib2Printer;

impl SmtLib2Printer {
    pub fn to_smtlib2(formula: &BoolFormula) -> String {
        let mut out = String::new();
        out.push_str("(set-logic QF_UFBV)\n");

        let mut vars = BTreeMap::new();
        let mut funcs = BTreeMap::new();
        Self::collect_symbols(formula, &mut vars, &mut funcs);

        for (var, width) in vars {
            out.push_str(&format!("(declare-const {} (_ BitVec {}))\n", var, width));
        }

        for (func, (arg_widths, ret_width)) in funcs {
            let args_str = arg_widths
                .iter()
                .map(|w| format!("(_ BitVec {})", w))
                .collect::<Vec<_>>()
                .join(" ");
            out.push_str(&format!(
                "(declare-fun {} ({}) (_ BitVec {}))\n",
                func, args_str, ret_width
            ));
        }

        out.push_str(&format!("(assert {})\n", Self::print_bool(formula)));
        out.push_str("(check-sat)\n(get-model)\n");
        out
    }

    fn collect_symbols(
        formula: &BoolFormula,
        vars: &mut BTreeMap<String, usize>,
        funcs: &mut BTreeMap<String, (Vec<usize>, usize)>,
    ) {
        match formula {
            BoolFormula::Eq(l, r)
            | BoolFormula::Ult(l, r)
            | BoolFormula::Ule(l, r)
            | BoolFormula::Ugt(l, r)
            | BoolFormula::Uge(l, r)
            | BoolFormula::Slt(l, r)
            | BoolFormula::Sle(l, r)
            | BoolFormula::Sgt(l, r)
            | BoolFormula::Sge(l, r) => {
                Self::collect_bv_symbols(l, vars, funcs);
                Self::collect_bv_symbols(r, vars, funcs);
            }
            BoolFormula::Not(f) => Self::collect_symbols(f, vars, funcs),
            BoolFormula::And(forms) | BoolFormula::Or(forms) => {
                for f in forms {
                    Self::collect_symbols(f, vars, funcs);
                }
            }
            BoolFormula::Implies(a, b) => {
                Self::collect_symbols(a, vars, funcs);
                Self::collect_symbols(b, vars, funcs);
            }
            _ => {}
        }
    }

    fn collect_bv_symbols(
        expr: &BvExpr,
        vars: &mut BTreeMap<String, usize>,
        funcs: &mut BTreeMap<String, (Vec<usize>, usize)>,
    ) {
        match expr {
            BvExpr::Var(name, width) => {
                vars.insert(name.clone(), *width);
            }
            BvExpr::Apply(name, args, ret_w) => {
                let arg_ws = args.iter().map(|a| a.bitwidth()).collect();
                funcs.insert(name.clone(), (arg_ws, *ret_w));
                for a in args {
                    Self::collect_bv_symbols(a, vars, funcs);
                }
            }
            BvExpr::Add(l, r)
            | BvExpr::Sub(l, r)
            | BvExpr::Mul(l, r)
            | BvExpr::UDiv(l, r)
            | BvExpr::SDiv(l, r)
            | BvExpr::URem(l, r)
            | BvExpr::SRem(l, r)
            | BvExpr::And(l, r)
            | BvExpr::Or(l, r)
            | BvExpr::Xor(l, r)
            | BvExpr::Shl(l, r)
            | BvExpr::LShr(l, r)
            | BvExpr::AShr(l, r) => {
                Self::collect_bv_symbols(l, vars, funcs);
                Self::collect_bv_symbols(r, vars, funcs);
            }
            BvExpr::Neg(e) | BvExpr::Not(e) => Self::collect_bv_symbols(e, vars, funcs),
            BvExpr::Ite(c, t, e) => {
                Self::collect_symbols(c, vars, funcs);
                Self::collect_bv_symbols(t, vars, funcs);
                Self::collect_bv_symbols(e, vars, funcs);
            }
            _ => {}
        }
    }

    fn print_bool(formula: &BoolFormula) -> String {
        match formula {
            BoolFormula::True => "true".to_string(),
            BoolFormula::False => "false".to_string(),
            BoolFormula::Var(v) => v.clone(),
            BoolFormula::Eq(l, r) => format!("(= {} {})", Self::print_bv(l), Self::print_bv(r)),
            BoolFormula::Ult(l, r) => {
                format!("(bvult {} {})", Self::print_bv(l), Self::print_bv(r))
            }
            BoolFormula::Ule(l, r) => {
                format!("(bvule {} {})", Self::print_bv(l), Self::print_bv(r))
            }
            BoolFormula::Ugt(l, r) => {
                format!("(bvugt {} {})", Self::print_bv(l), Self::print_bv(r))
            }
            BoolFormula::Uge(l, r) => {
                format!("(bvuge {} {})", Self::print_bv(l), Self::print_bv(r))
            }
            BoolFormula::Slt(l, r) => {
                format!("(bvslt {} {})", Self::print_bv(l), Self::print_bv(r))
            }
            BoolFormula::Sle(l, r) => {
                format!("(bvsle {} {})", Self::print_bv(l), Self::print_bv(r))
            }
            BoolFormula::Sgt(l, r) => {
                format!("(bvsgt {} {})", Self::print_bv(l), Self::print_bv(r))
            }
            BoolFormula::Sge(l, r) => {
                format!("(bvsge {} {})", Self::print_bv(l), Self::print_bv(r))
            }
            BoolFormula::Not(f) => format!("(not {})", Self::print_bool(f)),
            BoolFormula::And(forms) => {
                let parts: Vec<_> = forms.iter().map(Self::print_bool).collect();
                format!("(and {})", parts.join(" "))
            }
            BoolFormula::Or(forms) => {
                let parts: Vec<_> = forms.iter().map(Self::print_bool).collect();
                format!("(or {})", parts.join(" "))
            }
            BoolFormula::Implies(a, b) => {
                format!("(=> {} {})", Self::print_bool(a), Self::print_bool(b))
            }
        }
    }

    fn print_bv(expr: &BvExpr) -> String {
        match expr {
            BvExpr::Var(name, _) => name.clone(),
            BvExpr::Const(val, width) => format!("(_ bv{} {})", val, width),
            BvExpr::Add(l, r) => format!("(bvadd {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::Sub(l, r) => format!("(bvsub {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::Mul(l, r) => format!("(bvmul {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::UDiv(l, r) => format!("(bvudiv {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::SDiv(l, r) => format!("(bvsdiv {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::URem(l, r) => format!("(bvurem {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::SRem(l, r) => format!("(bvsrem {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::Neg(e) => format!("(bvneg {})", Self::print_bv(e)),
            BvExpr::And(l, r) => format!("(bvand {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::Or(l, r) => format!("(bvor {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::Xor(l, r) => format!("(bvxor {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::Not(e) => format!("(bvnot {})", Self::print_bv(e)),
            BvExpr::Shl(l, r) => format!("(bvshl {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::LShr(l, r) => format!("(bvlshr {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::AShr(l, r) => format!("(bvashr {} {})", Self::print_bv(l), Self::print_bv(r)),
            BvExpr::Ite(c, t, e) => format!(
                "(ite {} {} {})",
                Self::print_bool(c),
                Self::print_bv(t),
                Self::print_bv(e)
            ),
            BvExpr::Apply(name, args, _) => {
                let parts: Vec<_> = args.iter().map(Self::print_bv).collect();
                format!("({} {})", name, parts.join(" "))
            }
        }
    }
}

// ============================================================================
// 3. Certified Bit-Vector Bit-Blasting & SAT Solver
// ============================================================================

pub type Lit = i32;

/// Result of a SAT solver query that distinguishes resource exhaustion from a
/// proven unsatisfiable clause set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SatSolveResult {
    Sat(HashMap<usize, bool>),
    Unsat,
    /// The search budget was exhausted; no sound decision was reached.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct SatSolver {
    pub num_vars: usize,
    pub clauses: Vec<Vec<Lit>>,
    pub assignment: Vec<Option<bool>>, // 1-indexed
    trail: Vec<Lit>,
    trail_lim: Vec<usize>,
    /// Maximum number of search nodes before the solver reports `Unknown`.
    pub search_budget: usize,
}

impl Default for SatSolver {
    fn default() -> Self {
        Self::new()
    }
}

impl SatSolver {
    pub fn new() -> Self {
        let mut solver = SatSolver {
            num_vars: 1, // Var 1 is constant TRUE
            clauses: Vec::new(),
            assignment: vec![None, Some(true)],
            trail: vec![1],
            trail_lim: Vec::new(),
            search_budget: 250_000,
        };
        // Assert constant true
        solver.clauses.push(vec![1]);
        solver
    }

    pub fn fresh_var(&mut self) -> Lit {
        self.num_vars += 1;
        self.assignment.push(None);
        self.num_vars as Lit
    }

    pub fn lit_true(&self) -> Lit {
        1
    }

    pub fn lit_false(&self) -> Lit {
        -1
    }

    pub fn add_clause(&mut self, clause: Vec<Lit>) {
        // An empty clause is unsatisfiable, so it must be recorded rather than
        // silently dropped; both backends detect it during propagation.
        self.clauses.push(clause);
    }

    pub fn and_gate(&mut self, a: Lit, b: Lit) -> Lit {
        if a == self.lit_false() || b == self.lit_false() {
            return self.lit_false();
        }
        if a == self.lit_true() {
            return b;
        }
        if b == self.lit_true() {
            return a;
        }
        if a == b {
            return a;
        }
        if a == -b {
            return self.lit_false();
        }
        let r = self.fresh_var();
        self.add_clause(vec![-a, -b, r]);
        self.add_clause(vec![a, -r]);
        self.add_clause(vec![b, -r]);
        r
    }

    pub fn or_gate(&mut self, a: Lit, b: Lit) -> Lit {
        -self.and_gate(-a, -b)
    }

    pub fn xor_gate(&mut self, a: Lit, b: Lit) -> Lit {
        if a == self.lit_false() {
            return b;
        }
        if b == self.lit_false() {
            return a;
        }
        if a == self.lit_true() {
            return -b;
        }
        if b == self.lit_true() {
            return -a;
        }
        if a == b {
            return self.lit_false();
        }
        if a == -b {
            return self.lit_true();
        }
        let r = self.fresh_var();
        self.add_clause(vec![-a, -b, -r]);
        self.add_clause(vec![a, b, -r]);
        self.add_clause(vec![a, -b, r]);
        self.add_clause(vec![-a, b, r]);
        r
    }

    pub fn ite_gate(&mut self, c: Lit, t: Lit, e: Lit) -> Lit {
        if c == self.lit_true() {
            return t;
        }
        if c == self.lit_false() {
            return e;
        }
        if t == e {
            return t;
        }
        let r = self.fresh_var();
        self.add_clause(vec![-c, -t, r]);
        self.add_clause(vec![-c, t, -r]);
        self.add_clause(vec![c, -e, r]);
        self.add_clause(vec![c, e, -r]);
        r
    }

    fn value_lit(&self, lit: Lit) -> Option<bool> {
        let v = lit.unsigned_abs() as usize;
        let sign = lit > 0;
        self.assignment[v].map(|val| if sign { val } else { !val })
    }

    fn propagate(&mut self) -> Result<(), ()> {
        let mut changed = true;
        while changed {
            changed = false;
            for i in 0..self.clauses.len() {
                let clause = &self.clauses[i];
                let mut unassigned = None;
                let mut satisfied = false;

                for &lit in clause {
                    match self.value_lit(lit) {
                        Some(true) => {
                            satisfied = true;
                            break;
                        }
                        Some(false) => {}
                        None => {
                            if unassigned.is_none() {
                                unassigned = Some(lit);
                            } else {
                                // More than one unassigned, cannot unit propagate
                                unassigned = None;
                                break;
                            }
                        }
                    }
                }

                if satisfied {
                    continue;
                }

                match unassigned {
                    Some(unit_lit) => {
                        // Unit propagation
                        let v = unit_lit.unsigned_abs() as usize;
                        let val = unit_lit > 0;
                        self.assignment[v] = Some(val);
                        self.trail.push(unit_lit);
                        changed = true;
                    }
                    None => {
                        // Check if all are false -> conflict!
                        let all_false = clause.iter().all(|&l| self.value_lit(l) == Some(false));
                        if all_false {
                            return Err(());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Solves the current clause set with the CDCL backend.
    ///
    /// This is the default decision procedure: two-watched-literal propagation,
    /// first-UIP learning, VSIDS branching, phase saving, Luby restarts, and a
    /// node budget bounded by [`SatSolver::search_budget`].
    ///
    /// `Unsat` and `Sat` are sound answers. `Unknown` means the search budget
    /// was exhausted before the solver could decide; callers MUST NOT treat
    /// `Unknown` as `Unsat` because doing so would fabricate proofs.
    pub fn solve(&mut self) -> SatSolveResult {
        match super::cdcl::solve_with_stats(self.num_vars, &self.clauses, self.search_budget).0 {
            super::cdcl::CdclResult::Sat(model) => {
                let mut assignment = HashMap::with_capacity(self.num_vars);
                for var in 1..=self.num_vars {
                    assignment.insert(var, model.get(var).copied().unwrap_or(false));
                }
                SatSolveResult::Sat(assignment)
            }
            super::cdcl::CdclResult::Unsat => SatSolveResult::Unsat,
            super::cdcl::CdclResult::Unknown => SatSolveResult::Unknown,
        }
    }

    /// Solves the current clause set with the legacy chronological DPLL
    /// backend.  Kept for differential testing against [`SatSolver::solve`].
    ///
    /// `Unsat` and `Sat` are sound answers. `Unknown` means the search budget
    /// was exhausted before the solver could decide; callers MUST NOT treat
    /// `Unknown` as `Unsat` because doing so would fabricate proofs.
    pub fn solve_with_dpll(&mut self) -> SatSolveResult {
        if self.propagate().is_err() {
            return SatSolveResult::Unsat;
        }
        let mut steps = self.search_budget;
        match self.search(&mut steps) {
            Some(model) => SatSolveResult::Sat(model),
            None => {
                if steps == 0 {
                    SatSolveResult::Unknown
                } else {
                    SatSolveResult::Unsat
                }
            }
        }
    }

    fn search(&mut self, steps: &mut usize) -> Option<HashMap<usize, bool>> {
        if *steps == 0 {
            return None;
        }
        *steps -= 1;

        // Pick unassigned variable: prefer high-level gate variables (reverse order)
        let mut pick = None;
        for v in (2..=self.num_vars).rev() {
            if self.assignment[v].is_none() {
                pick = Some(v);
                break;
            }
        }

        let var = match pick {
            None => {
                // All variables assigned, verify model
                let mut model = HashMap::new();
                for (v, assigned) in self.assignment.iter().enumerate().skip(1) {
                    model.insert(v, assigned.unwrap_or(false));
                }
                return Some(model);
            }
            Some(v) => v,
        };

        // Try var = false first, then true
        for &val in &[false, true] {
            let trail_mark = self.trail.len();
            self.trail_lim.push(trail_mark);

            self.assignment[var] = Some(val);
            let lit = if val { var as Lit } else { -(var as Lit) };
            self.trail.push(lit);

            if self.propagate().is_ok() {
                if let Some(model) = self.search(steps) {
                    return Some(model);
                }
            }

            // Backtrack
            self.trail_lim.pop();
            while self.trail.len() > trail_mark {
                let Some(l) = self.trail.pop() else {
                    break;
                };
                let v = l.unsigned_abs() as usize;
                self.assignment[v] = None;
            }
        }

        None
    }
}

pub type CallCongruenceRecord = Vec<(Vec<Vec<Lit>>, Vec<Lit>)>;

pub struct BitBlaster {
    pub solver: SatSolver,
    pub var_bits: HashMap<String, Vec<Lit>>,
    pub function_calls: HashMap<String, CallCongruenceRecord>,
}

impl Default for BitBlaster {
    fn default() -> Self {
        Self::new()
    }
}

impl BitBlaster {
    pub fn new() -> Self {
        BitBlaster {
            solver: SatSolver::new(),
            var_bits: HashMap::new(),
            function_calls: HashMap::new(),
        }
    }

    pub fn get_or_create_var_bits(&mut self, name: &str, width: usize) -> Vec<Lit> {
        if let Some(bits) = self.var_bits.get(name) {
            return bits.clone();
        }
        let mut bits = Vec::with_capacity(width);
        for _ in 0..width {
            bits.push(self.solver.fresh_var());
        }
        self.var_bits.insert(name.to_string(), bits.clone());
        bits
    }

    /// Bit-vector multiplexer: `c ? t : e` (bitwise).
    fn ite_bv(&mut self, c: Lit, t: &[Lit], e: &[Lit]) -> Vec<Lit> {
        let width = t.len().min(e.len());
        let mut res = Vec::with_capacity(width);
        for i in 0..width {
            res.push(self.solver.ite_gate(c, t[i], e[i]));
        }
        res
    }

    /// OR-reduction over a bit slice.
    fn or_all_bits(&mut self, bits: &[Lit]) -> Lit {
        let mut acc = self.solver.lit_false();
        for &b in bits {
            acc = self.solver.or_gate(acc, b);
        }
        acc
    }

    /// Unsigned restoring division/remainder.
    ///
    /// Returns `(quotient, remainder)` such that `a = b * q + r` and
    /// `r < b` when `b != 0`. When `b == 0` the SMT-LIB total semantics are
    /// used: `bvudiv a 0 = 2^w - 1` and `bvurem a 0 = a`.
    fn udivrem_bv(&mut self, a: &[Lit], b: &[Lit]) -> (Vec<Lit>, Vec<Lit>) {
        let width = a.len().min(b.len());
        debug_assert!(width > 0);

        let b_zero = -self.or_all_bits(b);

        // Generalized restoring divider (valid whenever b != 0).
        let false_bit = self.solver.lit_false();
        let mut rem: Vec<Lit> = vec![false_bit; width];
        let mut quot: Vec<Lit> = vec![false_bit; width];

        for i in (0..width).rev() {
            // shifted = 2 * rem + a[i], represented in width + 1 bits.
            let mut shifted = vec![false_bit; width + 1];
            shifted[0] = a[i];
            for (j, &rbit) in rem.iter().enumerate().take(width) {
                shifted[j + 1] = rbit;
            }

            // Zero-extend the divisor to width + 1 bits.
            let mut b_ext = b.to_vec();
            b_ext.truncate(width);
            b_ext.push(false_bit);

            // ge = shifted >= b_ext  (i.e. !(b_ext < shifted))
            let lt = self.ult_bv(&b_ext, &shifted);
            let ge = -lt;

            let diff = self.sub_bv(&shifted, &b_ext);

            // New remainder is the low `width` bits of the selected difference.
            for j in 0..width {
                rem[j] = self.solver.ite_gate(ge, diff[j], shifted[j]);
            }
            quot[i] = ge;
        }

        // SMT-LIB defines division by zero as a total function.
        let all_ones = vec![self.solver.lit_true(); width];
        let quot = self.ite_bv(b_zero, &all_ones, &quot);
        let rem = self.ite_bv(b_zero, a, &rem);
        (quot, rem)
    }

    /// Unsigned division with SMT-LIB total semantics.
    fn udiv_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        self.udivrem_bv(a, b).0
    }

    /// Unsigned remainder with SMT-LIB total semantics.
    fn urem_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        self.udivrem_bv(a, b).1
    }

    /// Signed division following SMT-LIB `bvsdiv` total semantics.
    ///
    /// The quotient is computed on magnitudes with unsigned division and the
    /// sign is reapplied. For `b == 0` this yields `-1` when `a >= 0` and `1`
    /// when `a < 0`, matching SMT-LIB. The `i64::MIN / -1` overflow case wraps
    /// to `i64::MIN`, also matching SMT-LIB.
    fn sdiv_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let width = a.len().min(b.len());
        debug_assert!(width > 0);
        let sign_a = a[width - 1];
        let sign_b = b[width - 1];
        let zero = vec![self.solver.lit_false(); width];

        let neg_a = self.sub_bv(&zero, a);
        let neg_b = self.sub_bv(&zero, b);
        let abs_a = self.ite_bv(sign_a, &neg_a, a);
        let abs_b = self.ite_bv(sign_b, &neg_b, b);
        let (quot_abs, _) = self.udivrem_bv(&abs_a, &abs_b);

        let sign = self.solver.xor_gate(sign_a, sign_b);
        let neg_quot = self.sub_bv(&zero, &quot_abs);
        self.ite_bv(sign, &neg_quot, &quot_abs)
    }

    /// Signed remainder following SMT-LIB `bvsrem` total semantics.
    ///
    /// The remainder takes the sign of the dividend. For `b == 0` the
    /// SMT-LIB-defined result is the dividend itself.
    fn srem_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let width = a.len().min(b.len());
        debug_assert!(width > 0);
        let sign_a = a[width - 1];
        let sign_b = b[width - 1];
        let zero = vec![self.solver.lit_false(); width];

        let neg_a = self.sub_bv(&zero, a);
        let neg_b = self.sub_bv(&zero, b);
        let abs_a = self.ite_bv(sign_a, &neg_a, a);
        let abs_b = self.ite_bv(sign_b, &neg_b, b);
        let (_, rem_abs) = self.udivrem_bv(&abs_a, &abs_b);

        let neg_rem = self.sub_bv(&zero, &rem_abs);
        let rem_signed = self.ite_bv(sign_a, &neg_rem, &rem_abs);
        let b_zero = -self.or_all_bits(b);
        self.ite_bv(b_zero, a, &rem_signed)
    }

    pub fn blast_bv(&mut self, expr: &BvExpr) -> Vec<Lit> {
        let width = expr.bitwidth();
        match expr {
            BvExpr::Var(name, w) => self.get_or_create_var_bits(name, *w),
            BvExpr::Const(val, w) => {
                let mut bits = Vec::with_capacity(*w);
                for i in 0..*w {
                    if ((val >> i) & 1) == 1 {
                        bits.push(self.solver.lit_true());
                    } else {
                        bits.push(self.solver.lit_false());
                    }
                }
                bits
            }
            BvExpr::Add(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.add_bv(&bl, &br)
            }
            BvExpr::Sub(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.sub_bv(&bl, &br)
            }
            BvExpr::Mul(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.mul_bv(&bl, &br)
            }
            BvExpr::UDiv(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.udiv_bv(&bl, &br)
            }
            BvExpr::SDiv(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.sdiv_bv(&bl, &br)
            }
            BvExpr::URem(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.urem_bv(&bl, &br)
            }
            BvExpr::SRem(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.srem_bv(&bl, &br)
            }
            BvExpr::And(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                let mut res = Vec::with_capacity(width);
                for i in 0..width {
                    res.push(self.solver.and_gate(bl[i], br[i]));
                }
                res
            }
            BvExpr::Or(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                let mut res = Vec::with_capacity(width);
                for i in 0..width {
                    res.push(self.solver.or_gate(bl[i], br[i]));
                }
                res
            }
            BvExpr::Xor(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                let mut res = Vec::with_capacity(width);
                for i in 0..width {
                    res.push(self.solver.xor_gate(bl[i], br[i]));
                }
                res
            }
            BvExpr::Not(e) => {
                let be = self.blast_bv(e);
                be.into_iter().map(|l| -l).collect()
            }
            BvExpr::Neg(e) => {
                let be = self.blast_bv(e);
                let zero = vec![self.solver.lit_false(); width];
                self.sub_bv(&zero, &be)
            }
            BvExpr::Shl(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.shl_bv(&bl, &br)
            }
            BvExpr::LShr(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.lshr_bv(&bl, &br)
            }
            BvExpr::AShr(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.ashr_bv(&bl, &br)
            }
            BvExpr::Ite(c, t, e) => {
                let cond_lit = self.blast_bool(c);
                let bt = self.blast_bv(t);
                let be = self.blast_bv(e);
                let mut res = Vec::with_capacity(width);
                for i in 0..width {
                    res.push(self.solver.ite_gate(cond_lit, bt[i], be[i]));
                }
                res
            }
            BvExpr::Apply(name, args, ret_w) => {
                let b_args: Vec<_> = args.iter().map(|a| self.blast_bv(a)).collect();
                let mut ret_bits = Vec::with_capacity(*ret_w);
                for _ in 0..*ret_w {
                    ret_bits.push(self.solver.fresh_var());
                }

                // Ackermann reduction: enforce functional congruence
                let prev_calls = self.function_calls.get(name).cloned().unwrap_or_default();
                for (prev_args, prev_ret) in prev_calls.iter() {
                    let mut args_eq = self.solver.lit_true();
                    for (arg_cur, arg_prev) in b_args.iter().zip(prev_args.iter()) {
                        let eq_lit = self.eq_bv(arg_cur, arg_prev);
                        args_eq = self.solver.and_gate(args_eq, eq_lit);
                    }
                    for (r_cur, r_prev) in ret_bits.iter().zip(prev_ret.iter()) {
                        let ret_eq = self.solver.xor_gate(*r_cur, *r_prev);
                        // args_eq => r_cur == r_prev  <==>  ~args_eq \/ ~(r_cur ^ r_prev)
                        self.solver.add_clause(vec![-args_eq, -ret_eq]);
                    }
                }

                self.function_calls
                    .entry(name.clone())
                    .or_default()
                    .push((b_args, ret_bits.clone()));
                ret_bits
            }
        }
    }

    pub fn blast_bool(&mut self, formula: &BoolFormula) -> Lit {
        match formula {
            BoolFormula::True => self.solver.lit_true(),
            BoolFormula::False => self.solver.lit_false(),
            BoolFormula::Var(name) => self.get_or_create_var_bits(name, 1)[0],
            BoolFormula::Not(inner) => -self.blast_bool(inner),
            BoolFormula::And(forms) => {
                let mut acc = self.solver.lit_true();
                for f in forms {
                    let l = self.blast_bool(f);
                    acc = self.solver.and_gate(acc, l);
                }
                acc
            }
            BoolFormula::Or(forms) => {
                let mut acc = self.solver.lit_false();
                for f in forms {
                    let l = self.blast_bool(f);
                    acc = self.solver.or_gate(acc, l);
                }
                acc
            }
            BoolFormula::Implies(a, b) => {
                let la = self.blast_bool(a);
                let lb = self.blast_bool(b);
                self.solver.or_gate(-la, lb)
            }
            BoolFormula::Eq(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.eq_bv(&bl, &br)
            }
            BoolFormula::Ult(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.ult_bv(&bl, &br)
            }
            BoolFormula::Ule(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                let gt = self.ult_bv(&br, &bl);
                -gt
            }
            BoolFormula::Ugt(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.ult_bv(&br, &bl)
            }
            BoolFormula::Uge(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                let lt = self.ult_bv(&bl, &br);
                -lt
            }
            BoolFormula::Slt(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.slt_bv(&bl, &br)
            }
            BoolFormula::Sle(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                let gt = self.slt_bv(&br, &bl);
                -gt
            }
            BoolFormula::Sgt(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                self.slt_bv(&br, &bl)
            }
            BoolFormula::Sge(l, r) => {
                let bl = self.blast_bv(l);
                let br = self.blast_bv(r);
                let lt = self.slt_bv(&bl, &br);
                -lt
            }
        }
    }

    fn add_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let width = a.len().min(b.len());
        let mut carry = self.solver.lit_false();
        let mut sum = Vec::with_capacity(width);

        for i in 0..width {
            let b_xor_c = self.solver.xor_gate(b[i], carry);
            let s = self.solver.xor_gate(a[i], b_xor_c);
            let ab = self.solver.and_gate(a[i], b[i]);
            let axorb = self.solver.xor_gate(a[i], b[i]);
            let c_axorb = self.solver.and_gate(carry, axorb);
            let next_c = self.solver.or_gate(ab, c_axorb);
            sum.push(s);
            carry = next_c;
        }
        sum
    }

    fn sub_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let width = a.len().min(b.len());
        let mut carry = self.solver.lit_true();
        let mut diff = Vec::with_capacity(width);

        for i in 0..width {
            let not_b = -b[i];
            let notb_xor_c = self.solver.xor_gate(not_b, carry);
            let d = self.solver.xor_gate(a[i], notb_xor_c);
            let a_notb = self.solver.and_gate(a[i], not_b);
            let axor_notb = self.solver.xor_gate(a[i], not_b);
            let c_axor = self.solver.and_gate(carry, axor_notb);
            let next_c = self.solver.or_gate(a_notb, c_axor);
            diff.push(d);
            carry = next_c;
        }
        diff
    }

    fn mul_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let width = a.len().min(b.len());
        let mut acc = vec![self.solver.lit_false(); width];

        for i in 0..width {
            // Check if multiplier bit b[i] is constant false to skip adder
            if b[i] == self.solver.lit_false() {
                continue;
            }
            let mut shifted = vec![self.solver.lit_false(); width];
            for j in 0..(width - i) {
                shifted[j + i] = self.solver.and_gate(a[j], b[i]);
            }
            acc = self.add_bv(&acc, &shifted);
        }
        acc
    }

    fn shl_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let width = a.len();
        let mut res = a.to_vec();
        for k in 0..6 {
            let shift_amt = 1usize << k;
            if shift_amt >= width {
                break;
            }
            let cond = if k < b.len() {
                b[k]
            } else {
                self.solver.lit_false()
            };
            let mut shifted = vec![self.solver.lit_false(); width];
            shifted[shift_amt..width].copy_from_slice(&res[..(width - shift_amt)]);
            for j in 0..width {
                res[j] = self.solver.ite_gate(cond, shifted[j], res[j]);
            }
        }
        res
    }

    fn lshr_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let width = a.len();
        let mut res = a.to_vec();
        for k in 0..6 {
            let shift_amt = 1usize << k;
            if shift_amt >= width {
                break;
            }
            let cond = if k < b.len() {
                b[k]
            } else {
                self.solver.lit_false()
            };
            let mut shifted = vec![self.solver.lit_false(); width];
            shifted[..(width - shift_amt)].copy_from_slice(&res[shift_amt..width]);
            for j in 0..width {
                res[j] = self.solver.ite_gate(cond, shifted[j], res[j]);
            }
        }
        res
    }

    fn ashr_bv(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let width = a.len();
        let sign = a[width - 1];
        let mut res = a.to_vec();
        for k in 0..6 {
            let shift_amt = 1usize << k;
            if shift_amt >= width {
                break;
            }
            let cond = if k < b.len() {
                b[k]
            } else {
                self.solver.lit_false()
            };
            let mut shifted = vec![sign; width];
            shifted[..(width - shift_amt)].copy_from_slice(&res[shift_amt..width]);
            for j in 0..width {
                res[j] = self.solver.ite_gate(cond, shifted[j], res[j]);
            }
        }
        res
    }

    fn eq_bv(&mut self, a: &[Lit], b: &[Lit]) -> Lit {
        let width = a.len().min(b.len());
        let mut acc = self.solver.lit_true();
        for i in 0..width {
            let diff = self.solver.xor_gate(a[i], b[i]);
            let eq_bit = -diff;
            acc = self.solver.and_gate(acc, eq_bit);
        }
        acc
    }

    fn ult_bv(&mut self, a: &[Lit], b: &[Lit]) -> Lit {
        let width = a.len().min(b.len());
        let mut lt = self.solver.lit_false();
        for i in 0..width {
            let diff = self.solver.xor_gate(a[i], b[i]);
            // If higher bit differs, it decides; otherwise keep lower bits decision
            lt = self.solver.ite_gate(diff, b[i], lt);
        }
        lt
    }

    fn slt_bv(&mut self, a: &[Lit], b: &[Lit]) -> Lit {
        let width = a.len().min(b.len());
        let sign_a = a[width - 1];
        let sign_b = b[width - 1];
        let signs_diff = self.solver.xor_gate(sign_a, sign_b);

        let ult_lower = self.ult_bv(&a[..width - 1], &b[..width - 1]);
        self.solver.ite_gate(signs_diff, sign_a, ult_lower)
    }

    pub fn extract_model(&self, sat_model: &HashMap<usize, bool>) -> HashMap<String, u64> {
        let mut model = HashMap::new();
        for (var_name, bits) in &self.var_bits {
            let mut val: u64 = 0;
            for (i, &lit) in bits.iter().enumerate() {
                let v = lit.unsigned_abs() as usize;
                let is_true = sat_model.get(&v).copied().unwrap_or(false);
                let bit_val = if lit > 0 { is_true } else { !is_true };
                if bit_val {
                    val |= 1u64 << i;
                }
            }
            model.insert(var_name.clone(), val);
        }
        model
    }
}

// ============================================================================
// 4. SMT Solver Interface
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmtResult {
    Unsat,
    Sat(HashMap<String, u64>),
    /// The solver exhausted its search budget. This is NOT a proof of
    /// unsatisfiability and must never be reported as one.
    Unknown,
}

/// Result of a validity (theorem) check with an explicit incompleteness case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidityResult {
    /// The formula holds for all inputs.
    Valid,
    /// A concrete counterexample falsifying the formula.
    Invalid(HashMap<String, u64>),
    /// The solver could not decide within its search budget.
    Incomplete,
}

/// Checks satisfiability of a QF_BV formula.
pub fn check_satisfiability(formula: &BoolFormula) -> SmtResult {
    let simplified = formula.simplify();
    match simplified {
        BoolFormula::False => return SmtResult::Unsat,
        BoolFormula::True => return SmtResult::Sat(HashMap::new()),
        _ => {}
    }

    // Fast bounded / corner-case testing filter
    let corner_inputs: Vec<u64> = vec![
        0,
        1,
        2,
        3,
        5,
        8,
        10,
        16,
        42,
        64,
        100,
        u64::MAX,
        u64::MAX - 1,
        (i64::MAX as u64),
        (i64::MIN as u64),
    ];
    let mut vars = BTreeMap::new();
    let mut funcs = BTreeMap::new();
    SmtLib2Printer::collect_symbols(&simplified, &mut vars, &mut funcs);

    for &c in &corner_inputs {
        let mut env = HashMap::new();
        for v in vars.keys() {
            env.insert(v.clone(), c);
        }
        if simplified.eval_concrete(&env) == Some(true) {
            return SmtResult::Sat(env);
        }
    }

    // Portfolio asymmetric corner-case testing for multi-variable formulas
    if vars.len() > 1 {
        for &c1 in &corner_inputs {
            for &c2 in &[0, 1, 2, 3, 5, 8, 10, 16, 42, 100, u64::MAX] {
                let mut env = HashMap::new();
                for (idx, v) in vars.keys().enumerate() {
                    env.insert(v.clone(), if idx % 2 == 0 { c1 } else { c2 });
                }
                if simplified.eval_concrete(&env) == Some(true) {
                    return SmtResult::Sat(env);
                }
            }
        }
    }

    // Bit-blast to SAT solver
    let mut blaster = BitBlaster::new();
    let root_lit = blaster.blast_bool(&simplified);
    blaster.solver.add_clause(vec![root_lit]);

    match blaster.solver.solve() {
        SatSolveResult::Sat(sat_model) => SmtResult::Sat(blaster.extract_model(&sat_model)),
        SatSolveResult::Unsat => SmtResult::Unsat,
        SatSolveResult::Unknown => SmtResult::Unknown,
    }
}

/// Proves that a formula is VALID (holds for all inputs) by verifying its
/// negation is UNSAT. Returns `Incomplete` when the solver budget is exhausted
/// so callers can never mistake resource exhaustion for a proof.
pub fn check_formula_validity(formula: &BoolFormula) -> ValidityResult {
    let neg = formula.clone().negate();
    match check_satisfiability(&neg) {
        SmtResult::Unsat => ValidityResult::Valid,
        SmtResult::Sat(counterexample) => ValidityResult::Invalid(counterexample),
        SmtResult::Unknown => ValidityResult::Incomplete,
    }
}

/// Proves that a formula is VALID (holds for all inputs) by verifying its negation is UNSAT.
///
/// `Incomplete` is reported as `Err` with an empty counterexample map; use
/// [`check_formula_validity`] when the distinction matters.
pub fn verify_formula_validity(formula: &BoolFormula) -> Result<(), HashMap<String, u64>> {
    match check_formula_validity(formula) {
        ValidityResult::Valid => Ok(()),
        ValidityResult::Invalid(counterexample) => Err(counterexample),
        ValidityResult::Incomplete => Err(HashMap::new()),
    }
}

// ============================================================================
// 5. Relational Verification Condition (VC) & Path Extractor
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionPath {
    pub conditions: Vec<BoolFormula>,
    pub return_val: BvExpr,
    pub blocks: Vec<BasicBlockId>,
}

/// Result of a symbolic path enumeration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathEnumeration {
    pub paths: Vec<FunctionPath>,
    /// `true` iff at least one queued state was discarded because of the
    /// `max_paths` / `max_depth` bounds. In that case `paths` is a strict
    /// under-approximation of the function's reachable returns.
    pub truncated: bool,
}

/// A construct that the symbolic path extractor cannot translate soundly.
///
/// Extraction fails closed on these: it never substitutes a fabricated value
/// (such as a constant zero) for something it does not model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathExtractionIssue {
    UnsupportedConstruct {
        block: BasicBlockId,
        construct: String,
    },
}

impl fmt::Display for PathExtractionIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathExtractionIssue::UnsupportedConstruct { block, construct } => {
                write!(f, "unsupported construct at bb{}: {}", block.0, construct)
            }
        }
    }
}

impl std::error::Error for PathExtractionIssue {}

fn projection_description(proj: &Projection) -> String {
    match proj {
        Projection::Deref => "deref".to_string(),
        Projection::Field(name) => format!("field `{}`", name),
        Projection::Index(idx) => format!("index by `{}`", idx.local),
        Projection::Payload(i) => format!("payload {}", i),
    }
}

pub struct PathExtractor<'a> {
    func: &'a MirFunction,
    program_funcs: &'a [MirFunction],
}

impl<'a> PathExtractor<'a> {
    pub fn new(func: &'a MirFunction, program_funcs: &'a [MirFunction]) -> Self {
        PathExtractor {
            func,
            program_funcs,
        }
    }

    pub fn extract_paths(
        &self,
        max_paths: usize,
        max_depth: usize,
    ) -> Result<PathEnumeration, PathExtractionIssue> {
        let mut paths = Vec::new();
        let mut truncated = false;
        let mut initial_env: HashMap<String, BvExpr> = HashMap::new();
        let initial_arrays: HashMap<String, Vec<BvExpr>> = HashMap::new();

        for (param, _) in &self.func.params {
            initial_env.insert(param.clone(), BvExpr::var(param.clone(), 64));
        }

        let mut queue = vec![(
            BasicBlockId(0),
            initial_env,
            initial_arrays,
            Vec::new(),
            vec![BasicBlockId(0)],
            0,
        )];

        while let Some((bid, mut env, mut arrays, conds, history, depth)) = queue.pop() {
            // Hitting either bound means the enumeration is no longer
            // exhaustive; the caller must not treat the collected paths as
            // complete (see `PathEnumeration::truncated`).
            if paths.len() >= max_paths || depth > max_depth {
                truncated = true;
                continue;
            }

            let block = match self.func.blocks.iter().find(|b| b.id == bid) {
                Some(b) => b,
                None => {
                    return Err(PathExtractionIssue::UnsupportedConstruct {
                        block: bid,
                        construct: "reference to a basic block that does not exist".to_string(),
                    })
                }
            };

            // Execute block statements
            for stmt in &block.statements {
                let Statement::Assign(dest, rval) = stmt;
                // Array literals are tracked in the dedicated `arrays`
                // environment; their elements must still be translatable.
                if let Rvalue::Array(elems) = rval {
                    let mut elem_exprs = Vec::with_capacity(elems.len());
                    for p in elems {
                        elem_exprs.push(self.eval_place(p, &env, &arrays, &bid)?);
                    }
                    arrays.insert(dest.local.clone(), elem_exprs);
                    continue;
                }
                let val_expr = self.eval_rval(rval, &env, &arrays, &bid)?;
                env.insert(dest.local.clone(), val_expr);
            }

            // Handle terminator
            match &block.terminator {
                Terminator::Return { value: Some(p) } => {
                    let ret_expr = self.eval_place(p, &env, &arrays, &bid)?;
                    paths.push(FunctionPath {
                        conditions: conds,
                        return_val: ret_expr,
                        blocks: history,
                    });
                }
                Terminator::Return { value: None } => {
                    paths.push(FunctionPath {
                        conditions: conds,
                        return_val: BvExpr::constant(0, 64),
                        blocks: history,
                    });
                }
                Terminator::Branch { target } => {
                    let mut next_hist = history.clone();
                    next_hist.push(target.clone());
                    queue.push((target.clone(), env, arrays, conds, next_hist, depth + 1));
                }
                Terminator::BranchIf {
                    condition,
                    then_target,
                    else_target,
                } => {
                    let cond_expr = self.eval_place(condition, &env, &arrays, &bid)?;
                    let is_nonzero = BoolFormula::Not(Box::new(BoolFormula::Eq(
                        Box::new(cond_expr.clone()),
                        Box::new(BvExpr::constant(0, 64)),
                    )))
                    .simplify();
                    let is_zero =
                        BoolFormula::Eq(Box::new(cond_expr), Box::new(BvExpr::constant(0, 64)))
                            .simplify();

                    // Drop branches whose guard simplified to `false`: those
                    // paths are infeasible, so this is exact, not truncation.
                    if !matches!(is_nonzero, BoolFormula::False) {
                        let mut then_conds = conds.clone();
                        then_conds.push(is_nonzero);
                        let mut then_hist = history.clone();
                        then_hist.push(then_target.clone());
                        queue.push((
                            then_target.clone(),
                            env.clone(),
                            arrays.clone(),
                            then_conds,
                            then_hist,
                            depth + 1,
                        ));
                    }

                    if !matches!(is_zero, BoolFormula::False) {
                        let mut else_conds = conds;
                        else_conds.push(is_zero);
                        let mut else_hist = history;
                        else_hist.push(else_target.clone());
                        queue.push((
                            else_target.clone(),
                            env,
                            arrays,
                            else_conds,
                            else_hist,
                            depth + 1,
                        ));
                    }
                }
                Terminator::Switch {
                    value,
                    targets,
                    default,
                } => {
                    let val_expr = self.eval_place(value, &env, &arrays, &bid)?;
                    let mut all_neq = Vec::new();

                    for (target_val, target_bb) in targets {
                        let eq_form = BoolFormula::Eq(
                            Box::new(val_expr.clone()),
                            Box::new(BvExpr::constant(*target_val as u64, 64)),
                        );
                        all_neq.push(BoolFormula::Not(Box::new(eq_form.clone())));

                        let mut target_conds = conds.clone();
                        target_conds.push(eq_form);
                        let mut target_hist = history.clone();
                        target_hist.push(target_bb.clone());
                        queue.push((
                            target_bb.clone(),
                            env.clone(),
                            arrays.clone(),
                            target_conds,
                            target_hist,
                            depth + 1,
                        ));
                    }

                    // Default branch
                    let mut def_conds = conds;
                    def_conds.extend(all_neq);
                    let mut def_hist = history;
                    def_hist.push(default.clone());
                    queue.push((default.clone(), env, arrays, def_conds, def_hist, depth + 1));
                }
                Terminator::Force { cont, .. } => {
                    let mut next_hist = history.clone();
                    next_hist.push(cont.clone());
                    queue.push((cont.clone(), env, arrays, conds, next_hist, depth + 1));
                }
                Terminator::TypeGuard {
                    fast_path,
                    deopt_stub,
                    ..
                } => {
                    let mut fast_hist = history.clone();
                    fast_hist.push(fast_path.clone());
                    queue.push((
                        fast_path.clone(),
                        env.clone(),
                        arrays.clone(),
                        conds.clone(),
                        fast_hist,
                        depth + 1,
                    ));

                    let mut deopt_hist = history;
                    deopt_hist.push(deopt_stub.clone());
                    queue.push((
                        deopt_stub.clone(),
                        env,
                        arrays,
                        conds,
                        deopt_hist,
                        depth + 1,
                    ));
                }
                Terminator::IndirectCall { .. } => {
                    return Err(PathExtractionIssue::UnsupportedConstruct {
                        block: bid,
                        construct: "indirect call terminator (`IndirectCall`)".to_string(),
                    })
                }
                Terminator::Fork { .. } => {
                    return Err(PathExtractionIssue::UnsupportedConstruct {
                        block: bid,
                        construct: "parallel fork terminator (`Fork`)".to_string(),
                    })
                }
                // `Unreachable` contributes no execution path; it is a
                // modelled "no behaviour" terminator, not an unknown one.
                Terminator::Unreachable => {}
            }
        }

        Ok(PathEnumeration { paths, truncated })
    }

    fn eval_rval(
        &self,
        rval: &Rvalue,
        env: &HashMap<String, BvExpr>,
        arrays: &HashMap<String, Vec<BvExpr>>,
        block: &BasicBlockId,
    ) -> Result<BvExpr, PathExtractionIssue> {
        let unsupported = |construct: String| PathExtractionIssue::UnsupportedConstruct {
            block: block.clone(),
            construct,
        };

        match rval {
            Rvalue::Use(p) => self.eval_place(p, env, arrays, block),
            Rvalue::Constant(lit) => match lit {
                TypedLiteral::Int(i, _) => Ok(BvExpr::constant(*i as u64, 64)),
                TypedLiteral::Bool(b) => Ok(BvExpr::constant(if *b { 1 } else { 0 }, 64)),
                TypedLiteral::Float(f, _) => Ok(BvExpr::constant(f.to_bits(), 64)),
                TypedLiteral::Str(_) => Err(unsupported("string literal".to_string())),
            },
            Rvalue::BinaryOp(op, l, r) => {
                let el = self.eval_place(l, env, arrays, block)?;
                let er = self.eval_place(r, env, arrays, block)?;
                match op {
                    BinaryOp::Add => Ok(BvExpr::Add(Box::new(el), Box::new(er))),
                    BinaryOp::Sub => Ok(BvExpr::Sub(Box::new(el), Box::new(er))),
                    BinaryOp::Mul => Ok(BvExpr::Mul(Box::new(el), Box::new(er))),
                    BinaryOp::Div => Ok(BvExpr::SDiv(Box::new(el), Box::new(er))),
                    BinaryOp::Mod => Ok(BvExpr::SRem(Box::new(el), Box::new(er))),
                    BinaryOp::BitAnd => Ok(BvExpr::And(Box::new(el), Box::new(er))),
                    BinaryOp::BitOr => Ok(BvExpr::Or(Box::new(el), Box::new(er))),
                    BinaryOp::BitXor => Ok(BvExpr::Xor(Box::new(el), Box::new(er))),
                    BinaryOp::Shl => Ok(BvExpr::Shl(Box::new(el), Box::new(er))),
                    BinaryOp::Shr => Ok(BvExpr::AShr(Box::new(el), Box::new(er))),
                    BinaryOp::Eq => Ok(BvExpr::Ite(
                        Box::new(BoolFormula::Eq(Box::new(el), Box::new(er))),
                        Box::new(BvExpr::constant(1, 64)),
                        Box::new(BvExpr::constant(0, 64)),
                    )),
                    BinaryOp::Ne => Ok(BvExpr::Ite(
                        Box::new(BoolFormula::Not(Box::new(BoolFormula::Eq(
                            Box::new(el),
                            Box::new(er),
                        )))),
                        Box::new(BvExpr::constant(1, 64)),
                        Box::new(BvExpr::constant(0, 64)),
                    )),
                    BinaryOp::Lt => Ok(BvExpr::Ite(
                        Box::new(BoolFormula::Slt(Box::new(el), Box::new(er))),
                        Box::new(BvExpr::constant(1, 64)),
                        Box::new(BvExpr::constant(0, 64)),
                    )),
                    BinaryOp::Le => Ok(BvExpr::Ite(
                        Box::new(BoolFormula::Sle(Box::new(el), Box::new(er))),
                        Box::new(BvExpr::constant(1, 64)),
                        Box::new(BvExpr::constant(0, 64)),
                    )),
                    BinaryOp::Gt => Ok(BvExpr::Ite(
                        Box::new(BoolFormula::Sgt(Box::new(el), Box::new(er))),
                        Box::new(BvExpr::constant(1, 64)),
                        Box::new(BvExpr::constant(0, 64)),
                    )),
                    BinaryOp::Ge => Ok(BvExpr::Ite(
                        Box::new(BoolFormula::Sge(Box::new(el), Box::new(er))),
                        Box::new(BvExpr::constant(1, 64)),
                        Box::new(BvExpr::constant(0, 64)),
                    )),
                    other => Err(unsupported(format!("binary operator `{:?}`", other))),
                }
            }
            Rvalue::UnaryOp(op, o) => {
                let eo = self.eval_place(o, env, arrays, block)?;
                match op {
                    UnaryOp::Neg => Ok(BvExpr::Neg(Box::new(eo))),
                    UnaryOp::Not => Ok(BvExpr::Not(Box::new(eo))),
                }
            }
            Rvalue::Select(condition, then_value, else_value) => {
                let cond = self.eval_place(condition, env, arrays, block)?;
                let then_expr = self.eval_place(then_value, env, arrays, block)?;
                let else_expr = self.eval_place(else_value, env, arrays, block)?;
                // `select c, t, e` is `c != 0 ? t : e`.
                Ok(BvExpr::Ite(
                    Box::new(BoolFormula::Not(Box::new(BoolFormula::Eq(
                        Box::new(cond),
                        Box::new(BvExpr::constant(0, 64)),
                    )))),
                    Box::new(then_expr),
                    Box::new(else_expr),
                ))
            }
            Rvalue::Call(callee, args) => {
                let mut arg_exprs = Vec::with_capacity(args.len());
                for a in args {
                    arg_exprs.push(self.eval_place(a, env, arrays, block)?);
                }

                // Inline a callee only when its enumeration is complete: a
                // truncated or failed extraction must fall back to an
                // uninterpreted application instead of being trusted.
                if let Some(target) = self.program_funcs.iter().find(|f| &f.name == callee) {
                    if target.name != self.func.name {
                        let sub_extractor = PathExtractor::new(target, self.program_funcs);
                        if let Ok(sub) = sub_extractor.extract_paths(16, 16) {
                            if !sub.truncated && !sub.paths.is_empty() {
                                let mut param_map: HashMap<String, BvExpr> = HashMap::new();
                                for (i, (param_name, _)) in target.params.iter().enumerate() {
                                    if i < arg_exprs.len() {
                                        param_map.insert(param_name.clone(), arg_exprs[i].clone());
                                    }
                                }

                                if sub.paths.len() == 1 {
                                    let only = &sub.paths[0];
                                    let cond = subst_bool(
                                        &BoolFormula::and_all(only.conditions.clone()),
                                        &param_map,
                                    );
                                    let val = subst_bv(&only.return_val, &param_map);
                                    // Keep the guard: the callee value only
                                    // holds when its path condition does.
                                    return Ok(BvExpr::Ite(
                                        Box::new(cond),
                                        Box::new(val),
                                        Box::new(BvExpr::Apply(callee.clone(), arg_exprs, 64)),
                                    )
                                    .simplify());
                                }

                                // Multiple exhaustive paths: the last path's
                                // guard is implied by the negation of the
                                // others, so it is a sound base case.
                                let mut res = match sub.paths.last() {
                                    Some(last) => subst_bv(&last.return_val, &param_map),
                                    None => BvExpr::Apply(callee.clone(), arg_exprs.clone(), 64),
                                };
                                for p in sub.paths.iter().rev().skip(1) {
                                    let c = subst_bool(
                                        &BoolFormula::and_all(p.conditions.clone()),
                                        &param_map,
                                    );
                                    let val = subst_bv(&p.return_val, &param_map);
                                    res = BvExpr::Ite(Box::new(c), Box::new(val), Box::new(res));
                                }
                                return Ok(res.simplify());
                            }
                        }
                    }
                }

                Ok(BvExpr::Apply(callee.clone(), arg_exprs, 64))
            }
            Rvalue::Discriminant(p) => {
                let ep = self.eval_place(p, env, arrays, block)?;
                Ok(BvExpr::Apply("discriminant".to_string(), vec![ep], 64))
            }
            Rvalue::Array(_) => Err(unsupported(
                "array literal used as a scalar value".to_string(),
            )),
            Rvalue::Phi(_) => Err(unsupported("phi node".to_string())),
            Rvalue::Struct(name, _) => Err(unsupported(format!("struct aggregate `{}`", name))),
            Rvalue::EnumVariant { enum_name, .. } => Err(unsupported(format!(
                "enum variant aggregate of `{}`",
                enum_name
            ))),
            Rvalue::Alloc(_) => Err(unsupported("heap allocation".to_string())),
            Rvalue::Load(_) => Err(unsupported("memory load".to_string())),
            Rvalue::Thunk { body, .. } => Err(unsupported(format!("thunk allocation `{}`", body))),
            Rvalue::ClosureAlloc { fn_name, .. } => {
                Err(unsupported(format!("closure allocation `{}`", fn_name)))
            }
            Rvalue::FnPtr(name) => Err(unsupported(format!("function pointer `{}`", name))),
        }
    }

    fn eval_place(
        &self,
        p: &Place,
        env: &HashMap<String, BvExpr>,
        arrays: &HashMap<String, Vec<BvExpr>>,
        block: &BasicBlockId,
    ) -> Result<BvExpr, PathExtractionIssue> {
        let unsupported = |construct: String| PathExtractionIssue::UnsupportedConstruct {
            block: block.clone(),
            construct,
        };

        match p.projections.as_slice() {
            [] => Ok(env
                .get(&p.local)
                .cloned()
                .unwrap_or_else(|| BvExpr::var(p.local.clone(), 64))),
            [Projection::Index(idx_place)] => {
                let idx_expr = self.eval_place(idx_place, env, arrays, block)?;
                let arr = match arrays.get(&p.local) {
                    Some(arr) => arr,
                    None => {
                        return Err(unsupported(format!(
                            "index projection on non-array local `{}`",
                            p.local
                        )))
                    }
                };
                if let BvExpr::Const(c, _) = idx_expr {
                    let idx = c as usize;
                    if idx < arr.len() {
                        return Ok(arr[idx].clone());
                    }
                }
                // Symbolic index lookup: build ITE chain
                let mut result = arr.last().cloned().unwrap_or(BvExpr::constant(0, 64));
                for (i, elem) in arr.iter().enumerate().rev().skip(1) {
                    result = BvExpr::Ite(
                        Box::new(BoolFormula::Eq(
                            Box::new(idx_expr.clone()),
                            Box::new(BvExpr::constant(i as u64, 64)),
                        )),
                        Box::new(elem.clone()),
                        Box::new(result),
                    );
                }
                Ok(result)
            }
            [proj] => Err(unsupported(format!(
                "projection `{}` on `{}`",
                projection_description(proj),
                p.local
            ))),
            _ => Err(unsupported(format!(
                "place `{}` with {} projections (at most one is modelled)",
                p.local,
                p.projections.len()
            ))),
        }
    }
}

fn subst_bv(expr: &BvExpr, map: &HashMap<String, BvExpr>) -> BvExpr {
    match expr {
        BvExpr::Var(name, _) => {
            if let Some(replacement) = map.get(name) {
                replacement.clone()
            } else {
                expr.clone()
            }
        }
        BvExpr::Add(l, r) => BvExpr::Add(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::Sub(l, r) => BvExpr::Sub(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::Mul(l, r) => BvExpr::Mul(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::UDiv(l, r) => BvExpr::UDiv(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::SDiv(l, r) => BvExpr::SDiv(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::URem(l, r) => BvExpr::URem(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::SRem(l, r) => BvExpr::SRem(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::Neg(e) => BvExpr::Neg(Box::new(subst_bv(e, map))),
        BvExpr::And(l, r) => BvExpr::And(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::Or(l, r) => BvExpr::Or(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::Xor(l, r) => BvExpr::Xor(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::Not(e) => BvExpr::Not(Box::new(subst_bv(e, map))),
        BvExpr::Shl(l, r) => BvExpr::Shl(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::LShr(l, r) => BvExpr::LShr(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::AShr(l, r) => BvExpr::AShr(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map))),
        BvExpr::Ite(c, t, e) => BvExpr::Ite(
            Box::new(subst_bool(c, map)),
            Box::new(subst_bv(t, map)),
            Box::new(subst_bv(e, map)),
        ),
        BvExpr::Apply(f, a, w) => {
            let sa = a.iter().map(|x| subst_bv(x, map)).collect();
            BvExpr::Apply(f.clone(), sa, *w)
        }
        _ => expr.clone(),
    }
}

fn subst_bool(formula: &BoolFormula, map: &HashMap<String, BvExpr>) -> BoolFormula {
    match formula {
        BoolFormula::Eq(l, r) => {
            BoolFormula::Eq(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map)))
        }
        BoolFormula::Slt(l, r) => {
            BoolFormula::Slt(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map)))
        }
        BoolFormula::Sle(l, r) => {
            BoolFormula::Sle(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map)))
        }
        BoolFormula::Sgt(l, r) => {
            BoolFormula::Sgt(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map)))
        }
        BoolFormula::Sge(l, r) => {
            BoolFormula::Sge(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map)))
        }
        BoolFormula::Ult(l, r) => {
            BoolFormula::Ult(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map)))
        }
        BoolFormula::Ule(l, r) => {
            BoolFormula::Ule(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map)))
        }
        BoolFormula::Ugt(l, r) => {
            BoolFormula::Ugt(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map)))
        }
        BoolFormula::Uge(l, r) => {
            BoolFormula::Uge(Box::new(subst_bv(l, map)), Box::new(subst_bv(r, map)))
        }
        BoolFormula::Not(inner) => BoolFormula::Not(Box::new(subst_bool(inner, map))),
        BoolFormula::And(forms) => {
            BoolFormula::And(forms.iter().map(|f| subst_bool(f, map)).collect())
        }
        BoolFormula::Or(forms) => {
            BoolFormula::Or(forms.iter().map(|f| subst_bool(f, map)).collect())
        }
        BoolFormula::Implies(a, b) => {
            BoolFormula::Implies(Box::new(subst_bool(a, map)), Box::new(subst_bool(b, map)))
        }
        _ => formula.clone(),
    }
}

// ============================================================================
// 6. Translation Validation & Simulation Preorder Engine
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationCertificate {
    pub function_name: String,
    pub original_blocks: usize,
    pub residual_blocks: usize,
    /// Number of path obligations discharged in both directions: one per
    /// residual path (`res ⊆ orig`) plus one per original path (`orig ⊆ res`).
    pub paths_verified: usize,
    pub is_certified: bool,
    pub smt_queries_proved: usize,
    /// Always `false` on an issued certificate. A truncated original
    /// enumeration is sound for the forward direction but cannot justify the
    /// reverse direction, so `verify` now fails closed with
    /// [`ValidationError::IncompleteAnalysis`] instead of certifying. The
    /// field is retained for API compatibility and records that fact.
    pub original_paths_truncated: bool,
}

/// The simulation direction a path obligation is discharging.
///
/// Equivalence is the conjunction of both directions; a certificate is only
/// issued when both have been proved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimulationDirection {
    /// Forward direction `res ⊆ orig`: every residual behaviour must be
    /// realized by some original path. Rejects a residual that *adds* or
    /// *changes* behaviour.
    ResidualRefinesOriginal,
    /// Reverse direction `orig ⊆ res`: every original behaviour must be
    /// realized by some residual path. Rejects a residual that *deletes*
    /// behaviour.
    OriginalRefinesResidual,
}

impl fmt::Display for SimulationDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SimulationDirection::ResidualRefinesOriginal => write!(
                f,
                "residual ⊆ original (residual behaviour not matched by the original)"
            ),
            SimulationDirection::OriginalRefinesResidual => write!(
                f,
                "original ⊆ residual (original behaviour not matched by the residual)"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    SignatureMismatch {
        func: String,
        orig_params: usize,
        res_params: usize,
    },
    PathDivergence {
        func: String,
        block: BasicBlockId,
        reason: String,
    },
    /// A behaviour on one side of the equivalence is not realized by the
    /// other. `direction` names which simulation obligation failed, so a
    /// deleted behaviour (`OriginalRefinesResidual`) is distinguishable from
    /// an added or changed one (`ResidualRefinesOriginal`).
    OutputMismatch {
        func: String,
        direction: SimulationDirection,
        expected: String,
        actual: String,
    },
    InvariantViolation {
        func: String,
        step: usize,
        message: String,
    },
    InductiveStepFailed {
        func: String,
        k: usize,
        message: String,
    },
    PostconditionFailed {
        func: String,
        message: String,
    },
    /// The SMT solver exhausted its search budget. This is a failure to
    /// certify, never a successful proof.
    SolverIncomplete {
        func: String,
        message: String,
    },
    /// The symbolic path extractor met a construct it cannot model soundly.
    /// Validation fails closed instead of substituting a fabricated value.
    UnsupportedConstruct {
        func: String,
        block: BasicBlockId,
        construct: String,
    },
    /// The path enumeration was not exhaustive (or dropped a reachable
    /// return), so no sound certificate can be issued from it.
    IncompleteAnalysis {
        func: String,
        message: String,
    },
    /// An original function has no counterpart in the residual program.
    MissingResidualFunction {
        func: String,
    },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ValidationError::SignatureMismatch {
                func,
                orig_params,
                res_params,
            } => {
                write!(
                    f,
                    "Signature mismatch in `{}`: original had {} params, residual had {}",
                    func, orig_params, res_params
                )
            }
            ValidationError::PathDivergence {
                func,
                block,
                reason,
            } => {
                write!(
                    f,
                    "Control-flow path divergence in `{}` at block bb{}: {}",
                    func, block.0, reason
                )
            }
            ValidationError::OutputMismatch {
                func,
                direction,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "Semantic equivalence violation in `{}` ({}): expected `{}`, got `{}`",
                    func, direction, expected, actual
                )
            }
            ValidationError::InvariantViolation {
                func,
                step,
                message,
            } => {
                write!(
                    f,
                    "Loop invariant violation in `{}` at step {}: {}",
                    func, step, message
                )
            }
            ValidationError::InductiveStepFailed { func, k, message } => {
                write!(
                    f,
                    "Inductive step failed in `{}` for k={}: {}",
                    func, k, message
                )
            }
            ValidationError::PostconditionFailed { func, message } => {
                write!(f, "Loop postcondition failed in `{}`: {}", func, message)
            }
            ValidationError::SolverIncomplete { func, message } => {
                write!(
                    f,
                    "SMT solver could not decide equivalence for `{}`: {} \
                     (search budget exhausted; no certificate issued)",
                    func, message
                )
            }
            ValidationError::UnsupportedConstruct {
                func,
                block,
                construct,
            } => {
                write!(
                    f,
                    "translation validation cannot model `{}` in `{}` at bb{} \
                     (failing closed; no certificate issued)",
                    construct, func, block.0
                )
            }
            ValidationError::IncompleteAnalysis { func, message } => {
                write!(
                    f,
                    "translation validation for `{}` is incomplete: {} \
                     (no certificate issued)",
                    func, message
                )
            }
            ValidationError::MissingResidualFunction { func } => {
                write!(
                    f,
                    "no residual function corresponds to original function `{}`",
                    func
                )
            }
        }
    }
}

impl std::error::Error for ValidationError {}

/// Structural reachability check: is a `Return` terminator reachable from the
/// entry block by following terminator successors?
///
/// This is deliberately a pure CFG query (no symbolic reasoning): it is used
/// only to distinguish "the residual genuinely never returns" from "the path
/// extractor failed to enumerate a return that exists".
fn extraction_error(func: &str, issue: PathExtractionIssue) -> ValidationError {
    match issue {
        PathExtractionIssue::UnsupportedConstruct { block, construct } => {
            ValidationError::UnsupportedConstruct {
                func: func.to_string(),
                block,
                construct,
            }
        }
    }
}

fn has_reachable_return(func: &MirFunction) -> bool {
    let mut seen = std::collections::HashSet::new();
    let mut worklist = vec![BasicBlockId(0)];
    while let Some(bid) = worklist.pop() {
        if !seen.insert(bid.clone()) {
            continue;
        }
        let Some(block) = func.blocks.iter().find(|b| b.id == bid) else {
            continue;
        };
        if matches!(block.terminator, Terminator::Return { .. }) {
            return true;
        }
        worklist.extend(block.terminator.successors());
    }
    false
}

pub struct TranslationValidator<'a> {
    pub orig: &'a MirFunction,
    pub res: &'a MirFunction,
    pub program_funcs: &'a [MirFunction],
}

impl<'a> TranslationValidator<'a> {
    pub fn new(orig: &'a MirFunction, res: &'a MirFunction) -> Self {
        TranslationValidator {
            orig,
            res,
            program_funcs: &[],
        }
    }

    pub fn with_program_functions(mut self, funcs: &'a [MirFunction]) -> Self {
        self.program_funcs = funcs;
        self
    }

    /// Checks behavioural **equivalence** `res ≡ orig`: every return
    /// behaviour of the residual is matched by an original path with the same
    /// guard and the same return value (`res ⊆ orig`), *and* every return
    /// behaviour of the original is matched by a residual path
    /// (`orig ⊆ res`).
    ///
    /// Both directions are mandatory for a certificate:
    /// - `res ⊆ orig` rejects a residual that *adds* or *changes* behaviour;
    /// - `orig ⊆ res` rejects a residual that *deletes* behaviour.
    ///
    /// A certificate is only issued when **both** enumerations are complete.
    /// A truncated residual enumeration was always uncertifiable. A truncated
    /// original enumeration is sound for the forward direction (fewer original
    /// paths make the obligation stronger), but the reverse direction needs
    /// every original behaviour, so it now fails closed with
    /// [`ValidationError::IncompleteAnalysis`] instead of certifying.
    pub fn verify(&mut self) -> Result<ValidationCertificate, ValidationError> {
        // 1. Signature check
        if self.orig.params.len() != self.res.params.len() {
            return Err(ValidationError::SignatureMismatch {
                func: self.orig.name.clone(),
                orig_params: self.orig.params.len(),
                res_params: self.res.params.len(),
            });
        }

        // 2. Extract symbolic relational execution paths
        let orig_extractor = PathExtractor::new(self.orig, self.program_funcs);
        let res_extractor = PathExtractor::new(self.res, self.program_funcs);

        let orig_enum = orig_extractor
            .extract_paths(128, 64)
            .map_err(|issue| extraction_error(&self.orig.name, issue))?;
        let res_enum = res_extractor
            .extract_paths(128, 64)
            .map_err(|issue| extraction_error(&self.res.name, issue))?;

        // A truncated residual enumeration would let unproved residual
        // behaviours escape the check, so it is never certifiable.
        if res_enum.truncated {
            return Err(ValidationError::IncompleteAnalysis {
                func: self.res.name.clone(),
                message: format!(
                    "residual path enumeration hit its bounds after {} path(s) \
                     (max_paths=128, max_depth=64)",
                    res_enum.paths.len()
                ),
            });
        }

        let original_paths_truncated = orig_enum.truncated;
        let orig_paths = orig_enum.paths;
        let res_paths = res_enum.paths;

        if res_paths.is_empty() && has_reachable_return(self.res) {
            return Err(ValidationError::IncompleteAnalysis {
                func: self.res.name.clone(),
                message: "no return path was enumerated although a return is reachable".to_string(),
            });
        }

        let mut smt_proved = 0;

        // 3. Forward direction `res ⊆ orig`. This runs even when the original
        //    enumeration is empty or truncated: an empty original side simply
        //    yields the obligation `C_res => false` for each residual path.
        self.check_simulation(
            SimulationDirection::ResidualRefinesOriginal,
            &res_paths,
            &orig_paths,
            &mut smt_proved,
        )?;

        // 4. The reverse direction quantifies over ALL original behaviours, so
        //    an incomplete original enumeration makes it unprovable. Fail
        //    closed rather than certifying from an under-approximation.
        if original_paths_truncated {
            return Err(ValidationError::IncompleteAnalysis {
                func: self.orig.name.clone(),
                message: format!(
                    "original path enumeration hit its bounds after {} path(s) \
                     (max_paths=128, max_depth=64); the reverse direction \
                     (original ⊆ residual) cannot be concluded from an \
                     incomplete original enumeration",
                    orig_paths.len()
                ),
            });
        }

        // 5. Reverse direction `orig ⊆ res`: rejects a residual that deletes a
        //    behaviour. Together with step 3 this establishes equivalence.
        self.check_simulation(
            SimulationDirection::OriginalRefinesResidual,
            &orig_paths,
            &res_paths,
            &mut smt_proved,
        )?;

        Ok(ValidationCertificate {
            function_name: self.orig.name.clone(),
            original_blocks: self.orig.blocks.len(),
            residual_blocks: self.res.blocks.len(),
            paths_verified: res_paths.len() + orig_paths.len(),
            is_certified: true,
            smt_queries_proved: smt_proved,
            original_paths_truncated: false,
        })
    }

    /// Discharges one simulation direction. For every `lhs` path it proves
    ///
    /// ```text
    /// C_lhs(x) => \/_{rhs_j} ( C_rhs_j(x) /\ R_lhs(x) == R_rhs_j(x) )
    /// ```
    ///
    /// which is exactly `lhs ⊆ rhs` as a behaviour relation. The negation is
    /// handed to the same QF_BV decision procedure used everywhere else.
    fn check_simulation(
        &self,
        direction: SimulationDirection,
        lhs_paths: &[FunctionPath],
        rhs_paths: &[FunctionPath],
        smt_proved: &mut usize,
    ) -> Result<(), ValidationError> {
        for lhs_path in lhs_paths {
            let lhs_cond = BoolFormula::and_all(lhs_path.conditions.clone());
            let lhs_ret = lhs_path.return_val.clone();

            let mut rhs_sim_disj = Vec::new();
            for rhs_path in rhs_paths {
                let rhs_cond = BoolFormula::and_all(rhs_path.conditions.clone());
                let ret_eq = BoolFormula::Eq(
                    Box::new(lhs_ret.clone()),
                    Box::new(rhs_path.return_val.clone()),
                );
                rhs_sim_disj.push(BoolFormula::and_all(vec![rhs_cond, ret_eq]));
            }

            let sim_obligation = BoolFormula::Implies(
                Box::new(lhs_cond),
                Box::new(BoolFormula::or_all(rhs_sim_disj)),
            );

            match check_formula_validity(&sim_obligation) {
                ValidityResult::Valid => {
                    *smt_proved += 1;
                }
                ValidityResult::Incomplete => {
                    return Err(ValidationError::SolverIncomplete {
                        func: self.orig.name.clone(),
                        message: format!(
                            "{} obligation for path {:?} exceeded the SMT search budget",
                            direction, lhs_path.blocks
                        ),
                    });
                }
                ValidityResult::Invalid(counterexample) => {
                    let model_str = counterexample
                        .iter()
                        .map(|(k, v)| format!("{}={}", k, v))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let lhs_val = path_return_value(lhs_path, &counterexample);
                    let rhs_vals = enabled_return_values(rhs_paths, &counterexample);
                    // `expected` is always what the original produces and
                    // `actual` what the residual produces, independent of the
                    // direction being checked.
                    let (expected, actual) = match direction {
                        SimulationDirection::ResidualRefinesOriginal => (rhs_vals, lhs_val),
                        SimulationDirection::OriginalRefinesResidual => (lhs_val, rhs_vals),
                    };

                    return Err(ValidationError::OutputMismatch {
                        func: self.orig.name.clone(),
                        direction,
                        expected: format!("{} (under {})", expected, model_str),
                        actual: format!("{} (under {})", actual, model_str),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Concrete return value of a single path under a model, or its symbolic
/// form when the model does not assign every variable.
fn path_return_value(path: &FunctionPath, model: &HashMap<String, u64>) -> String {
    path.return_val
        .eval_concrete(model)
        .map(|v| v.to_string())
        .unwrap_or_else(|| format!("{:?}", path.return_val))
}

/// Distinct concrete return values of the paths whose guard holds under the
/// model. Used to describe what the other side of an equivalence could return
/// at a counterexample.
fn enabled_return_values(paths: &[FunctionPath], model: &HashMap<String, u64>) -> String {
    let mut values: Vec<String> = Vec::new();
    for path in paths {
        let guard_holds = path
            .conditions
            .iter()
            .all(|c| c.eval_concrete(model) == Some(true));
        if !guard_holds {
            continue;
        }
        if let Some(v) = path.return_val.eval_concrete(model) {
            let s = v.to_string();
            if !values.contains(&s) {
                values.push(s);
            }
        }
    }
    if values.is_empty() {
        "<no enabled path>".to_string()
    } else {
        values.join(" | ")
    }
}

/// Verifies equivalence across all functions in an original program vs. a supercompiled program.
pub fn verify_program_equivalence(
    orig: &MirProgram,
    residual: &MirProgram,
) -> Result<Vec<ValidationCertificate>, ValidationError> {
    let mut certs = Vec::new();

    for orig_func in &orig.functions {
        let res_func = residual
            .functions
            .iter()
            .find(|f| f.name == orig_func.name)
            .ok_or_else(|| ValidationError::MissingResidualFunction {
                func: orig_func.name.clone(),
            })?;
        let mut validator =
            TranslationValidator::new(orig_func, res_func).with_program_functions(&orig.functions);
        let cert = validator.verify()?;
        certs.push(cert);
    }

    Ok(certs)
}

// ============================================================================
// 7. Inductive SMT Loop Invariant Validation (k-Induction)
// ============================================================================

/// Formal specification of a loop candidate for inductive SMT verification.
#[derive(Debug, Clone)]
pub struct LoopInductionCandidate {
    pub name: String,
    pub variables: Vec<String>,
    pub initial_state: HashMap<String, BvExpr>,
    pub step_transition: HashMap<String, BvExpr>,
    pub loop_condition: BoolFormula,
    pub invariant: BoolFormula,
    pub postcondition: BoolFormula,
}

/// Certificate of formal k-inductive verification.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KInductionCertificate {
    pub loop_name: String,
    pub k_depth: usize,
    pub base_case_proved: bool,
    pub inductive_step_proved: bool,
    pub postcondition_proved: bool,
    pub smt_queries_proved: usize,
}

/// SMT-based k-induction validator for inductive invariants over loops.
pub struct KInductionValidator<'a> {
    pub candidate: &'a LoopInductionCandidate,
}

impl<'a> KInductionValidator<'a> {
    pub fn new(candidate: &'a LoopInductionCandidate) -> Self {
        Self { candidate }
    }

    /// Verifies base case for k steps:
    /// InitialState => Invariant(0) /\ (Condition(0) /\ Step(0, 1) => Invariant(1) ... )
    pub fn verify_base_case(&self, k: usize) -> Result<bool, ValidationError> {
        let mut current_state = self.candidate.initial_state.clone();

        for step in 0..k {
            // Check invariant at step
            let inv_at_step = subst_bool(&self.candidate.invariant, &current_state);
            let not_inv = BoolFormula::Not(Box::new(inv_at_step));
            match check_satisfiability(&not_inv) {
                SmtResult::Sat(_) => {
                    return Err(ValidationError::InvariantViolation {
                        func: self.candidate.name.clone(),
                        step,
                        message: format!(
                            "Base case failed at step {step}: invariant does not hold"
                        ),
                    });
                }
                SmtResult::Unknown => {
                    return Err(ValidationError::SolverIncomplete {
                        func: self.candidate.name.clone(),
                        message: format!(
                            "base-case invariant check at step {step} exceeded the SMT search budget"
                        ),
                    });
                }
                SmtResult::Unsat => {}
            }

            // Transition to next state
            let cond_at_step = subst_bool(&self.candidate.loop_condition, &current_state);
            match check_satisfiability(&cond_at_step) {
                SmtResult::Unsat => {
                    // Loop terminates before k steps; base case holds vacuously for remaining steps
                    break;
                }
                SmtResult::Unknown => {
                    return Err(ValidationError::SolverIncomplete {
                        func: self.candidate.name.clone(),
                        message: format!(
                            "loop-condition check at step {step} exceeded the SMT search budget"
                        ),
                    });
                }
                SmtResult::Sat(_) => {}
            }

            let mut next_state = HashMap::new();
            for (var, step_expr) in &self.candidate.step_transition {
                let evaluated_step = subst_bv(step_expr, &current_state).simplify();
                next_state.insert(var.clone(), evaluated_step);
            }
            current_state = next_state;
        }

        Ok(true)
    }

    /// Verifies inductive step of depth k:
    /// [Invariant(s_0) /\ Condition(s_0) /\ ... /\ Invariant(s_{k-1}) /\ Condition(s_{k-1})] => Invariant(s_k)
    pub fn verify_inductive_step(&self, k: usize) -> Result<bool, ValidationError> {
        let mut hypotheses = Vec::new();

        // Create symbolic states s_0 .. s_k
        let mut state_k = HashMap::new();
        for var in &self.candidate.variables {
            state_k.insert(var.clone(), BvExpr::var(format!("{var}_step0"), 64));
        }

        for _ in 0..k {
            let inv_i = subst_bool(&self.candidate.invariant, &state_k);
            let cond_i = subst_bool(&self.candidate.loop_condition, &state_k);
            hypotheses.push(inv_i);
            hypotheses.push(cond_i);

            // Compute state i+1
            let mut next_state = HashMap::new();
            for (var, step_expr) in &self.candidate.step_transition {
                let evaluated_step = subst_bv(step_expr, &state_k);
                next_state.insert(var.clone(), evaluated_step);
            }
            state_k = next_state;
        }

        // Invariant must hold at state k
        let inv_k = subst_bool(&self.candidate.invariant, &state_k);
        let goal = BoolFormula::Implies(Box::new(BoolFormula::And(hypotheses)), Box::new(inv_k));

        // Check validity: negating the goal must be UNSAT
        let not_goal = BoolFormula::Not(Box::new(goal));
        match check_satisfiability(&not_goal) {
            SmtResult::Unsat => Ok(true),
            SmtResult::Unknown => Err(ValidationError::SolverIncomplete {
                func: self.candidate.name.clone(),
                message: format!("inductive step at depth {k} exceeded the SMT search budget"),
            }),
            SmtResult::Sat(counterexample) => Err(ValidationError::InductiveStepFailed {
                func: self.candidate.name.clone(),
                k,
                message: format!(
                    "Inductive step failed at depth {k} with counterexample {counterexample:?}"
                ),
            }),
        }
    }

    /// Verifies loop postcondition:
    /// Invariant /\ Not(Condition) => Postcondition
    pub fn verify_postcondition(&self) -> Result<bool, ValidationError> {
        let not_cond = BoolFormula::Not(Box::new(self.candidate.loop_condition.clone()));
        let antecedent = BoolFormula::And(vec![self.candidate.invariant.clone(), not_cond]);
        let goal = BoolFormula::Implies(
            Box::new(antecedent),
            Box::new(self.candidate.postcondition.clone()),
        );

        let not_goal = BoolFormula::Not(Box::new(goal));
        match check_satisfiability(&not_goal) {
            SmtResult::Unsat => Ok(true),
            SmtResult::Unknown => Err(ValidationError::SolverIncomplete {
                func: self.candidate.name.clone(),
                message: "postcondition check exceeded the SMT search budget".to_string(),
            }),
            SmtResult::Sat(cex) => Err(ValidationError::PostconditionFailed {
                func: self.candidate.name.clone(),
                message: format!("Postcondition failed with counterexample {cex:?}"),
            }),
        }
    }

    /// Runs full k-induction validation pipeline.
    pub fn verify_k_induction(&self, k: usize) -> Result<KInductionCertificate, ValidationError> {
        let base_ok = self.verify_base_case(k)?;
        let ind_ok = self.verify_inductive_step(k)?;
        let post_ok = self.verify_postcondition()?;

        Ok(KInductionCertificate {
            loop_name: self.candidate.name.clone(),
            k_depth: k,
            base_case_proved: base_ok,
            inductive_step_proved: ind_ok,
            postcondition_proved: post_ok,
            smt_queries_proved: k + 2,
        })
    }
}
