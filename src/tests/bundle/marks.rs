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
        if simplify {
            let marks = bundle.gate_marks.as_ref().expect("the gates are marked");
            assert!(marks.unmarked < bundle.reduced.num_vars());
        } else {
            assert!(
                bundle.gate_marks.is_none(),
                "simplify=false must not split marked gates",
            );
        }
        assert_var_map_injective(&bundle);
        assert_eq!(
            bundle_count(&bundle),
            expected,
            "simplify {simplify}, arjun {arjun}: {:?}",
            bundle.stages
        );
        let run = run(&formula, &meta, &config, &SelectionCtx::plain()).expect("the run builds");
        if simplify {
            let built = run.built().expect("a tree over the reduced formula");
            assert_eq!(built.vtree.num_vars(), run.preprocessed.reduced.num_vars());
        } else if let Some(built) = run.built() {
            assert_eq!(built.vtree.num_vars(), run.preprocessed.reduced.num_vars());
        } else {
            assert!(
                !run.preprocessed.record.unsat && run.preprocessed.reduced.num_vars() == 0,
                "only a fully resolved formula may omit a vtree",
            );
        }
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
/// marks), and with simplify off the bundle does not split marked gates and
/// still counts zero models.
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
            raw.gate_marks.is_none(),
            "simplify=false must not split marked gates",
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

fn assert_var_map_injective(bundle: &PreprocessBundle) {
    let mut seen = std::collections::HashSet::new();
    for entry in bundle.record.reduced_to_original_dimacs.iter() {
        let Some(orig) = entry else { continue };
        let var = orig.unsigned_abs();
        assert!(
            seen.insert(var),
            "reduced_to_original_dimacs mapped two reduced vars to original var {var}: {:?}",
            bundle.record.reduced_to_original_dimacs,
        );
    }
}

/// Regression: `gate_marks` must compute `implied_clauses` over the real
/// `reduced` formula, never over the fake all-positive `marks.structure`
/// hyperedges.
#[test]
fn marked_gate_implicates_are_logically_implied_by_reduced_formula() {
    use crate::sat::{CaDiCal, Status};

    // Inputs 1..=4 with 0000 as a valid model; gates 5..=9 as in DEEPER.
    // Reader `-5 7 2` turns into fake all-positive `(1 2 4)` in `structure`,
    // which together with `-1 2 4` falsely implies `(2 4)` (violated by 0000).
    let dimacs = "p cnf 9 23
-1 2 4 0
1 -3 -4 0
-2 3 -4 0
-1 -2 3 0
5 -1 -2 0
-5 1 0
-5 2 0
-6 3 4 0
6 -3 0
6 -4 0
7 -1 4 0
-7 1 0
-7 -4 0
8 -2 -3 0
-8 2 0
-8 3 0
9 1 -3 0
-9 -1 0
-9 3 0
-5 7 2 0
-8 -9 4 0
-5 -6 1 0
-7 -8 3 0
";
    let (formula, meta) = parse(dimacs);
    let config = RunConfig {
        mode: Some(Mode::Mc),
        implicates_ms: Some(1_000),
        vtree_spec: "linear".to_string(),
        ..RunConfig::default()
    };
    let finished = run(&formula, &meta, &config, &SelectionCtx::plain()).expect("run succeeds");
    assert!(
        finished.preprocessed.gate_marks.is_some(),
        "fixture must activate gate marks",
    );
    let built = finished.built().expect("vtree built");
    let reduced = &finished.preprocessed.reduced;
    let base_count = brute_force_mc(reduced);
    assert!(base_count > BigUint::ZERO);

    let implied = built
        .implied_clauses
        .first()
        .expect("single-component implied_clauses slot");
    for clause in implied {
        let mut solver = CaDiCal::new().expect("solver");
        solver.add_formula(reduced);
        for lit in &clause.literals {
            solver.add(-lit.to_dimacs());
            solver.add(0);
        }
        assert_eq!(
            solver.solve(),
            Status::Unsatisfiable,
            "clause {clause:?} emitted in implied_clauses is NOT implied by reduced.cnf",
        );
    }

    let mut with_implied = reduced.clauses().to_vec();
    with_implied.extend(implied.iter().cloned());
    let augmented = CnfFormula::from_parts(reduced.num_vars(), with_implied);
    assert_eq!(
        brute_force_mc(&augmented),
        base_count,
        "adding implied_clauses must not change the model count of reduced.cnf",
    );
}

/// Regression: `gate_marks` with `--candidates N --dot` must extend runner-up
/// candidate vtrees to `reduced.num_vars()` (when `structure` is connected) and
/// keep `selections`/`candidate_sets` consistent with `components == None`
/// (when `structure` splits), so `to_files` never panics OOB.
#[test]
fn marked_gate_candidates_with_dot_export_valid_runner_up_vtrees() {
    // Part 1: connected structure over 8 unmarked inputs + 10 marked gates
    // (two copies of DEEPER bridged by a single input clause `(4 10 11)`).
    let (single, _) = parse(DEEPER);
    let mut connected_clauses = single.clauses().to_vec();
    for c in single.clauses() {
        connected_clauses.push(Clause::new(
            c.literals
                .iter()
                .map(|l| Literal::new(VarId::from_idx(l.var.idx() + 9), l.positive))
                .collect(),
        ));
    }
    connected_clauses.push(Clause::new(vec![
        Literal::from(4),
        Literal::from(10),
        Literal::from(11),
    ]));
    let formula = CnfFormula::from_parts(18, connected_clauses);
    let meta = CnfMeta::default();
    let config = RunConfig {
        mode: Some(Mode::Mc),
        vtree_spec: "portfolio".to_string(),
        candidates: 4,
        ..RunConfig::default()
    };
    let finished = run(&formula, &meta, &config, &SelectionCtx::plain()).expect("run succeeds");
    assert!(finished.preprocessed.gate_marks.is_some());
    let built = finished.built().expect("vtree built");
    assert_eq!(built.selections.len(), 1);
    assert_eq!(built.candidate_sets.len(), 1);
    let files = finished
        .to_files(crate::bundle::components::ComponentWriteOptions { dot: true })
        .expect("to_files with dot must not panic");
    let expected_vars = finished.preprocessed.reduced.num_vars();
    let mut runner_ups = 0usize;
    for f in &files.files {
        if f.path.starts_with("candidates/") && f.path.ends_with(".vtree") {
            let text = std::str::from_utf8(&f.contents).expect("utf8 vtree");
            let tree = crate::vtree::Vtree::from_vtree_text(text).expect("valid vtree");
            assert_eq!(
                tree.num_leaves(),
                expected_vars,
                "runner-up {} must span all {} reduced vars",
                f.path,
                expected_vars,
            );
            runner_ups += 1;
        }
    }
    assert!(
        runner_ups > 0,
        "connected 8-input fixture should produce at least one runner-up candidate",
    );

    // Part 2: two disjoint copies of DEEPER so `marks.structure` splits into 2 components.
    let mut split_clauses = single.clauses().to_vec();
    for c in single.clauses() {
        split_clauses.push(Clause::new(
            c.literals
                .iter()
                .map(|l| Literal::new(VarId::from_idx(l.var.idx() + 9), l.positive))
                .collect(),
        ));
    }
    let split_formula = CnfFormula::from_parts(18, split_clauses);
    let split_run = run(
        &split_formula,
        &CnfMeta::default(),
        &config,
        &SelectionCtx::plain(),
    )
    .expect("split structure run succeeds");
    assert!(split_run.preprocessed.gate_marks.is_some());
    let split_built = split_run.built().expect("vtree built");
    assert!(split_built.components.is_none());
    assert_eq!(split_built.selections.len(), 1);
    assert_eq!(split_built.candidate_sets.len(), 1);
    split_run
        .to_files(crate::bundle::components::ComponentWriteOptions { dot: true })
        .expect("split-structure marked run exports cleanly with dot");
}

/// Regression: `--no-simplify` must not split marked gates or duplicate gate
/// variables in `reduced.cnf` / `reduced_to_original_dimacs`.
#[test]
fn no_simplify_does_not_split_marked_gates_or_duplicate_vars() {
    let (formula, meta) = parse(DEEPER);
    let bundle = preprocess(
        &formula,
        &meta,
        &counting(PreprocessStages {
            simplify: false,
            arjun: false,
        }),
    )
    .expect("preprocessing runs");
    assert!(bundle.gate_marks.is_none());
    assert_eq!(bundle.reduced, formula);
    assert_var_map_injective(&bundle);
}

/// Regression: `SimplifyPolicy { backbone_budget_ms: None, .. }` uses
/// `SimplifyPrefix::EqIter` (no backbone stripping), so it must not split
/// marked gates and duplicate them.
#[test]
fn eq_iter_without_backbone_stripping_does_not_duplicate_marked_gates() {
    let (formula, meta) = parse(DEEPER);
    let expected = brute_force_mc(&formula);
    let config = RunConfig {
        mode: Some(Mode::Mc),
        stages: PreprocessStages {
            simplify: true,
            arjun: false,
        },
        simplify: crate::config::SimplifyPolicy {
            backbone_budget_ms: None,
            equivalence_budget_ms: None,
            ..Default::default()
        },
        ..RunConfig::default()
    };
    let bundle = preprocess(&formula, &meta, &config).expect("preprocessing runs");
    assert!(bundle.gate_marks.is_none());
    assert_eq!(bundle_count(&bundle), expected);
    assert_var_map_injective(&bundle);
}

/// Regression: when a marked-gate formula's kept clauses simplify to
/// all-backbone and the lowest backbone variable is a marked gate,
/// `count_stage1` must not call `promote_all_backbone_to_live()` (which would
/// resurrect the marked gate as an unmarked var and duplicate it on reattach).
#[test]
fn all_backbone_marked_circuit_does_not_promote_or_duplicate_a_marked_gate() {
    // Renumber DEEPER so gates 5..=9 become vars 1..=5 and inputs 1..=4 become
    // vars 6..=9, then force (6=F, 7=T, 8=T, 9=F) via binary clauses (no unit
    // clauses before simplify, unique satisfying model of DEEPER).
    let (deeper, _) = parse(DEEPER);
    let remap = |v: VarId| {
        let d = v.get();
        VarId::from_dimacs(if d <= 4 {
            (d + 5) as i32
        } else {
            (d - 4) as i32
        })
    };
    let mut clauses: Vec<Clause> = deeper
        .clauses()
        .iter()
        .map(|c| {
            Clause::new(
                c.literals
                    .iter()
                    .map(|l| Literal::new(remap(l.var), l.positive))
                    .collect(),
            )
        })
        .collect();
    // Force (6=F, 7=T, 8=T, 9=F) via ternary clauses only (zero units and zero
    // binary clauses so `split_marked` marks the exact 5 gates 1..=5, then
    // stage-1 simplify forces all 4 inputs and all 5 dummy gate units).
    for (forced, a, b) in [(-6, 7, 8), (7, 8, 9), (8, 6, 9), (-9, 6, 7)] {
        for sa in [a, -a] {
            for sb in [b, -b] {
                clauses.push(Clause::new(vec![
                    Literal::from(forced),
                    Literal::from(sa),
                    Literal::from(sb),
                ]));
            }
        }
    }
    let formula = CnfFormula::from_parts(9, clauses);
    let expected = brute_force_mc(&formula);
    assert_eq!(expected, BigUint::from(1u32));

    let bundle = preprocess(
        &formula,
        &CnfMeta::default(),
        &counting(PreprocessStages::default()),
    )
    .expect("preprocessing runs");
    assert!(bundle.gate_marks.is_some());
    assert_eq!(bundle_count(&bundle), expected);
    assert_var_map_injective(&bundle);
}
