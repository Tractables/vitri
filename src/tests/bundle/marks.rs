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

/// [`DEEPER`] plus a non-held variable (10) bound by equivalence to held input
/// 1: variable 10 stays out of every gate clause, so marks activate only
/// because equivalence-bound variables do not count as outside variables.
#[test]
fn a_variable_bound_to_a_held_input_still_activates_marks() {
    let dimacs = DEEPER.replace("p cnf 9 23", "p cnf 10 25") + "10 -1 0\n-10 1 0\n";
    check(&dimacs);
}

/// Marked gates are set apart for plain `mc` only: the same circuit under
/// `compile`, `wmc`, `pmc`, and `pwmc` produces no `gate_marks`.
#[test]
fn non_mc_modes_do_not_attach_gate_marks() {
    let with_header = |head: &str, extra: &str| {
        let mut out = String::from(head);
        let (first, rest) = DEEPER.split_once('\n').expect("header line");
        out.push_str(first);
        out.push('\n');
        out.push_str(extra);
        out.push_str(rest);
        out
    };
    let cases = [
        (Mode::Compile, DEEPER.to_string()),
        (
            Mode::Wmc,
            with_header("c t wmc\n", "c p weight 1 2/3 0\nc p weight -1 1/3 0\n"),
        ),
        (Mode::Pmc, with_header("c t pmc\n", "c p show 1 2 3 4 0\n")),
        (
            Mode::Pwmc,
            with_header(
                "c t pwmc\n",
                "c p show 1 2 3 4 0\nc p weight 1 2/3 0\nc p weight -1 1/3 0\n",
            ),
        ),
    ];
    for (mode, dimacs) in cases {
        let (formula, meta) = parse(&dimacs);
        let config = RunConfig {
            mode: Some(mode),
            ..RunConfig::default()
        };
        let bundle = preprocess(&formula, &meta, &config).expect("preprocessing runs");
        assert!(
            bundle.gate_marks.is_none(),
            "mode {mode:?} must not attach gate marks",
        );
    }
}

/// An unsatisfiable formula whose contradiction over held inputs survives unit
/// propagation and binary equivalence extraction: `split_marked` succeeds,
/// stage-1 simplify refutes the kept clauses (hitting `count_refuted` with no
/// marks), and with simplify off the marked bundle still counts zero models.
#[test]
fn an_unsat_formula_with_marked_gates_reports_zero_models() {
    // DEEPER already has `1 2 3 0`; the remaining seven 3-clauses over {1,2,3}
    // make the held-input subformula UNSAT without unit or binary clauses.
    let extra = "1 2 -3 0\n\
                 1 -2 3 0\n\
                 1 -2 -3 0\n\
                 -1 2 3 0\n\
                 -1 2 -3 0\n\
                 -1 -2 3 0\n\
                 -1 -2 -3 0\n";
    let dimacs = DEEPER.replace("p cnf 9 23", "p cnf 9 30") + extra;
    let (formula, meta) = parse(&dimacs);
    assert_eq!(brute_force_mc(&formula), BigUint::ZERO);

    for arjun in [true, false] {
        let simp = preprocess(
            &formula,
            &meta,
            &counting(PreprocessStages {
                simplify: true,
                arjun,
            }),
        )
        .expect("preprocessing runs");
        assert!(simp.record.unsat, "arjun={arjun} should record UNSAT");
        assert!(
            simp.gate_marks.is_none(),
            "refuted bundle must carry no gate marks",
        );
        assert_eq!(bundle_count(&simp), BigUint::ZERO);

        let raw = preprocess(
            &formula,
            &meta,
            &counting(PreprocessStages {
                simplify: false,
                arjun,
            }),
        )
        .expect("preprocessing runs");
        assert!(
            raw.gate_marks.is_some(),
            "unsimplified UNSAT split keeps its gate marks",
        );
        assert_eq!(bundle_count(&raw), BigUint::ZERO);
    }
}

/// A constant-folded gate (`ins.is_empty()`) has one unit definition clause
/// `(out)` and no binary clauses.
#[test]
fn definition_clauses_are_recognized_for_constant_folded_gates() {
    let marks = crate::preprocess::GateMarks {
        unmarked: 3,
        definitions: vec![
            crate::preprocess::GateDefinition {
                out: -4,
                ins: Vec::new(),
            },
            crate::preprocess::GateDefinition {
                out: 5,
                ins: Vec::new(),
            },
        ],
    };
    assert!(marks.is_definition_clause(&[-4]));
    assert!(!marks.is_definition_clause(&[4]));
    assert!(!marks.is_definition_clause(&[-4, 1]));
    assert!(!marks.is_definition_clause(&[4, 1]));
    assert!(marks.is_definition_clause(&[5]));
    assert!(!marks.is_definition_clause(&[-5]));
    assert!(!marks.is_definition_clause(&[5, -1]));
    assert!(!marks.is_definition_clause(&[-5, 1]));
    assert!(!marks.is_definition_clause(&[]));
    assert_eq!(marks.supports(), vec![Vec::<u32>::new(), Vec::<u32>::new()]);

    // End-to-end: forcing held input 1 false via binary clauses constant-folds
    // gates 5 (= 1 & 2) and 7 (= 1 & -4) inside `GateSplit::attach`.
    let dimacs = DEEPER.replace("p cnf 9 23", "p cnf 9 25") + "-1 4 0\n-1 -4 0\n";
    let (formula, meta) = parse(&dimacs);
    let expected = brute_force_mc(&formula);
    assert!(expected > BigUint::ZERO);
    let bundle = preprocess(&formula, &meta, &counting(PreprocessStages::default()))
        .expect("preprocessing runs");
    assert_eq!(bundle_count(&bundle), expected);
    let marks = bundle.gate_marks.as_ref().expect("the gates are marked");
    let folded: Vec<_> = marks
        .definitions
        .iter()
        .filter(|d| d.ins.is_empty())
        .collect();
    assert!(
        !folded.is_empty(),
        "expected at least one constant-folded gate in {:?}",
        marks.definitions,
    );
    for d in folded {
        assert!(marks.is_definition_clause(&[d.out]));
        assert!(!marks.is_definition_clause(&[-d.out]));
    }
}
