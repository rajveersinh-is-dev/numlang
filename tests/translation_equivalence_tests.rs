//! Equivalence (both simulation directions) tests for `TranslationValidator`.
//!
//! The validator used to prove only `res ⊆ orig` (refinement), which certified
//! a residual that *deleted* behaviours. These tests pin the two-directional
//! contract: identity certifies, added/changed behaviour is rejected by the
//! forward direction, deleted behaviour is rejected by the reverse direction,
//! and a truncated original enumeration fails closed instead of certifying.

use numlang::mir::lower::{lower_program, MirFunction, MirProgram};
use numlang::mir::supercompiler::validate::{
    SimulationDirection, TranslationValidator, ValidationError,
};
use numlang::mir::Terminator;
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

fn function<'a>(program: &'a MirProgram, name: &str) -> &'a MirFunction {
    program
        .functions
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("function `{}` not found", name))
}

/// An identity residual must certify: both directions are trivially valid.
#[test]
fn identity_residual_certifies_equivalence() {
    let source = r#"
    fn classify(x: i64) -> i64 {
        if x < 0 {
            return 0 - x;
        } else {
            return x + 1;
        }
    }
    "#;

    let mir = get_mir(source);
    let func = function(&mir, "classify");

    let cert = TranslationValidator::new(func, func)
        .verify()
        .expect("identity residual must certify equivalence");

    assert!(cert.is_certified);
    assert_eq!(cert.function_name, "classify");
    assert!(!cert.original_paths_truncated);
    assert!(
        cert.smt_queries_proved >= 2,
        "both simulation directions must be discharged, got {} query(ies)",
        cert.smt_queries_proved
    );
    assert_eq!(
        cert.paths_verified, cert.smt_queries_proved,
        "every enumerated path obligation is discharged on an identity residual"
    );
}

/// A residual that keeps only one of two original branches DELETES a
/// behaviour. The forward direction cannot see this; the reverse direction
/// must reject it.
#[test]
fn deleted_behavior_is_rejected_by_reverse_direction() {
    let source = r#"
    fn classify(x: i64) -> i64 {
        if x < 0 {
            return 7;
        } else {
            return 9;
        }
    }
    "#;

    let orig_mir = get_mir(source);
    let orig_func = function(&orig_mir, "classify");

    let mut res_mir = orig_mir.clone();
    {
        let res_func = res_mir
            .functions
            .iter_mut()
            .find(|f| f.name == "classify")
            .unwrap();
        let mut deleted = false;
        for block in &mut res_func.blocks {
            if matches!(block.terminator, Terminator::Return { .. }) {
                // Drop one return behaviour: the branch still jumps here, but
                // the block no longer produces a return path.
                block.terminator = Terminator::Unreachable;
                deleted = true;
                break;
            }
        }
        assert!(deleted, "expected at least one return block to delete");
    }
    let res_func = function(&res_mir, "classify");

    let err = TranslationValidator::new(orig_func, res_func)
        .verify()
        .expect_err("a residual that deletes a behaviour must not certify");

    assert!(
        matches!(
            err,
            ValidationError::OutputMismatch {
                direction: SimulationDirection::OriginalRefinesResidual,
                ..
            }
        ),
        "expected reverse-direction OutputMismatch, got {:?}",
        err
    );
}

/// A residual with an ADDED behaviour (it returns 9 where the original
/// returns 7) is caught by the forward direction.
#[test]
fn added_behavior_is_rejected_by_forward_direction() {
    let orig_mir = get_mir(
        r#"
        fn classify(x: i64) -> i64 {
            if x < 0 {
                return 7;
            } else {
                return 9;
            }
        }
        "#,
    );
    let res_mir = get_mir(
        r#"
        fn classify(x: i64) -> i64 {
            return 9;
        }
        "#,
    );

    let orig_func = function(&orig_mir, "classify");
    let res_func = function(&res_mir, "classify");

    let err = TranslationValidator::new(orig_func, res_func)
        .verify()
        .expect_err("a residual with an added behaviour must not certify");

    assert!(
        matches!(
            err,
            ValidationError::OutputMismatch {
                direction: SimulationDirection::ResidualRefinesOriginal,
                ..
            }
        ),
        "expected forward-direction OutputMismatch, got {:?}",
        err
    );
}

/// A residual with a CHANGED return value is caught by the forward direction.
#[test]
fn changed_return_value_is_rejected() {
    let orig_mir = get_mir(
        r#"
        fn bump(x: i64) -> i64 {
            return x + 1;
        }
        "#,
    );
    let res_mir = get_mir(
        r#"
        fn bump(x: i64) -> i64 {
            return x + 2;
        }
        "#,
    );

    let orig_func = function(&orig_mir, "bump");
    let res_func = function(&res_mir, "bump");

    let err = TranslationValidator::new(orig_func, res_func)
        .verify()
        .expect_err("a residual that changes a return value must not certify");

    assert!(
        matches!(
            err,
            ValidationError::OutputMismatch {
                direction: SimulationDirection::ResidualRefinesOriginal,
                ..
            }
        ),
        "expected forward-direction OutputMismatch, got {:?}",
        err
    );
}

/// If the ORIGINAL enumeration is truncated, the reverse direction ranges over
/// an under-approximation of the original behaviours. The validator must fail
/// closed with `IncompleteAnalysis`, never certify.
#[test]
fn truncated_original_enumeration_fails_closed() {
    let loop_source = r#"
    fn spin(x: i64) -> i64 {
        let mut y: i64 = x;
        while y > 0 {
            y = y - 1;
        }
        return y;
    }
    "#;

    let orig_mir = get_mir(loop_source);

    // Residual never returns, so the forward direction is vacuous and the
    // truncation of the original is the only reason a certificate is denied.
    let mut res_mir = orig_mir.clone();
    res_mir.functions[0].blocks[0].terminator = Terminator::Unreachable;

    let orig_func = function(&orig_mir, "spin");
    let res_func = function(&res_mir, "spin");

    let err = TranslationValidator::new(orig_func, res_func)
        .verify()
        .expect_err("a truncated original enumeration must not certify equivalence");

    match err {
        ValidationError::IncompleteAnalysis { func, message } => {
            assert_eq!(func, "spin");
            assert!(
                message.contains("original"),
                "error must name the truncated original side, got: {}",
                message
            );
        }
        other => panic!("expected IncompleteAnalysis, got {:?}", other),
    }
}
