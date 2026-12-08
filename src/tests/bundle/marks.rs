//! Plain counts through marked gates: the bundle's count, every stage on or
//! some off, against a brute-force count of the input.

use super::*;
use crate::config::PreprocessStages;
use crate::decompose::SelectionCtx;

/// Inputs 1 to 4, every pair in some clause; gates 5 = 1 & 2, -6 = -3 & -4
/// (6 = 3 | 4) and 7 = 1 & -4; two readers over the gates.
const TWO_LEVEL: &str = "p cnf 7 15
1 2 3 0
-1 2 4 0
1 -3 -4 0
-2 3 -4 0
5 -1 -2 0
-5 1 0
-5 2 0
-6 3 4 0
6 -3 0
6 -4 0
7 -1 4 0
-7 1 0
-7 -4 0
5 6 -7 0
-5 7 2 0
";

/// [`TWO_LEVEL`] with two more gates over its inputs, 8 = 2 & 3 and
/// 9 = -1 & 3, and two readers: five marked gates over four held inputs.
const DEEPER: &str = "p cnf 9 23
1 2 3 0
-1 2 4 0
1 -3 -4 0
-2 3 -4 0
5 -1 -2 0
-5 1 0
-5 2 0
-6 3 4 0
6 -3 0
6 -4 0
7 -1 4 0
-7 1 0
-7 -4 0
5 6 -7 0
-5 7 2 0
8 -2 -3 0
-8 2 0
-8 3 0
9 1 -3 0
-9 -1 0
-9 3 0
8 5 -6 0
9 -8 7 0
";

/// [`DEEPER`] and a clausal part over variables 10 to 14 beside its gates and
/// their inputs.
fn with_clausal_part() -> String {
    let extra = "10 -11 -12 0
-10 11 0
-10 12 0
11 12 1 0
-11 -12 3 0
10 4 -12 0
14 -1 -13 0
-14 1 0
-14 13 0
14 -1 0
1 -3 11 0
1 -3 -11 0
-1 3 11 0
-1 3 -11 0
2 12 0
2 -12 0
";
    DEEPER.replace("p cnf 9 23", "p cnf 14 39") + extra
}

/// [`DEEPER`] and constraints over its inputs alone: held inputs 1 and 3
/// equal only through four ternary clauses, and held input 2 forced only
/// through two.
fn with_input_constraints() -> String {
    let extra = "1 -3 4 0
1 -3 -4 0
-1 3 4 0
-1 3 -4 0
2 4 0
2 -4 0
";
    DEEPER.replace("p cnf 9 23", "p cnf 9 29") + extra
}

fn counting(stages: PreprocessStages) -> RunConfig {
    RunConfig {
        mode: Some(Mode::Mc),
        stages,
        ..RunConfig::default()
    }
}

/// The count `bundle` gives the formula it was built from.
fn bundle_count(bundle: &PreprocessBundle) -> BigUint {
    if bundle.record.unsat {
        return BigUint::ZERO;
    }
    brute_force_mc(&bundle.reduced) << bundle.count_lift.total_pow2()
}

fn check(dimacs: &str) {
    let (formula, meta) = parse(dimacs);
    let expected = brute_force_mc(&formula);
    for (simplify, arjun) in [(true, true), (false, true), (true, false), (false, false)] {
        let config = counting(PreprocessStages { simplify, arjun });
        let bundle = preprocess(&formula, &meta, &config).expect("preprocessing runs");
        let marks = bundle.gate_marks.as_ref().expect("the gates are marked");
        assert!(marks.unmarked < bundle.reduced.num_vars());
        assert_eq!(
            bundle_count(&bundle),
            expected,
            "simplify {simplify}, arjun {arjun}: {:?}",
            bundle.stages
        );
        let run = run(&formula, &meta, &config, &SelectionCtx::plain()).expect("the run builds");
        let built = run.built().expect("a tree over the reduced formula");
        assert_eq!(built.vtree.num_vars(), run.preprocessed.reduced.num_vars());
    }
}

#[test]
fn a_circuit_counts_through_its_marked_gates() {
    check(DEEPER);
}

/// Three gates over four inputs: setting them apart would hold more
/// variables than it removes.
#[test]
fn gates_that_do_not_outnumber_their_inputs_stay_in_the_formula() {
    let (formula, meta) = parse(TWO_LEVEL);
    let bundle = preprocess(&formula, &meta, &counting(PreprocessStages::default()))
        .expect("preprocessing runs");
    assert!(bundle.gate_marks.is_none());
    assert_eq!(bundle_count(&bundle), brute_force_mc(&formula));
}

#[test]
fn constraints_over_the_inputs_count_through_the_marks() {
    check(&with_input_constraints());
}

/// Arjun could eliminate around the gates' inputs, so they are not set apart.
#[test]
fn a_clausal_part_beside_the_gates_keeps_them_in_the_formula() {
    let (formula, meta) = parse(&with_clausal_part());
    let bundle = preprocess(&formula, &meta, &counting(PreprocessStages::default()))
        .expect("preprocessing runs");
    assert!(bundle.gate_marks.is_none());
    assert_eq!(bundle_count(&bundle), brute_force_mc(&formula));
}

#[test]
fn a_formula_without_marks_has_none() {
    let (formula, meta) = parse("p cnf 3 2\n1 2 0\n-2 3 0\n");
    let bundle = preprocess(&formula, &meta, &counting(PreprocessStages::default()))
        .expect("preprocessing runs");
    assert!(bundle.gate_marks.is_none());
}

#[test]
fn definition_clauses_are_recognized() {
    let marks = crate::preprocess::GateMarks {
        unmarked: 3,
        definitions: vec![crate::preprocess::GateDefinition {
            out: -4,
            ins: vec![1, -2],
        }],
    };
    assert!(marks.is_definition_clause(&[4, 1]));
    assert!(marks.is_definition_clause(&[4, -2]));
    assert!(marks.is_definition_clause(&[-4, -1, 2]));
    assert!(!marks.is_definition_clause(&[4, 3]));
    assert!(!marks.is_definition_clause(&[-4, 3]));
    assert_eq!(marks.supports(), vec![vec![1, 2]]);
}
