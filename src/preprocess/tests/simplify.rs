//! The record a simplification leaves: which layer answers for the reduced
//! formula, and the `2^k` the count owes back.

use std::collections::HashMap;

use crate::cnf::{Clause, CnfFormula, Literal, VarId};
use crate::preprocess::dve::types::DveFate;
use crate::preprocess::equivalence::EquivMapping;
use crate::preprocess::renumber::Renumber;
use crate::preprocess::simplify::{
    DveReduction, EquivReduction, SimplifiedFormula, SimplifyTelemetry, VariableStripping,
};

/// An equivalence reduction over a variable space that has none left.
fn empty_equiv_reduction() -> EquivReduction {
    EquivReduction {
        mapping: EquivMapping {
            var_to_rep: Vec::new(),
            rep_to_equivs: HashMap::new(),
            representatives: Vec::new(),
        },
        renumbering: Renumber::of_kept(0, []),
    }
}

fn stripped_all_backbone_fixture() -> SimplifiedFormula {
    SimplifiedFormula {
        original_num_vars: 2,
        reduced: CnfFormula::from_parts(0, Vec::new()),
        equiv_reduced: Some(empty_equiv_reduction()),
        dve_reduced: None,
        stripped: Some(VariableStripping {
            backbone: vec![
                (VarId::from_dimacs(1), true),
                (VarId::from_dimacs(2), false),
            ],
            dead: Vec::new(),
            renumbering: Renumber::of_kept(2, []),
        }),
        telemetry: SimplifyTelemetry::default(),
        decision_trace: None,
    }
}

/// Stripping every variable leaves a formula a vtree cannot be built over, so
/// one backbone variable is handed back as a live unit clause. The promotion has
/// to reach the layer that ANSWERS: an equivalence reduction left in place would
/// keep answering with its own zero-variable formula and the promoted variable
/// would never be compiled.
#[test]
fn promoting_the_last_backbone_variable_leaves_one_live_unit_clause() {
    let mut record = stripped_all_backbone_fixture();
    assert_eq!(
        record.reduced_formula().num_vars(),
        0,
        "the fixture must start with nothing left to compile",
    );

    record.promote_all_backbone_to_live();

    let reduced = record.reduced_formula();
    assert_eq!(
        reduced.num_vars(),
        1,
        "the promoted variable must be the one live variable",
    );
    assert_eq!(
        reduced.clauses(),
        vec![Clause::new(vec![Literal::pos(VarId::from_dimacs(1))])],
        "the promoted variable keeps the polarity its backbone entry forced",
    );
    assert!(
        record.equiv_reduced.is_none(),
        "an equivalence reduction over the old space must stop answering",
    );

    let removed = record.stripped.as_ref().expect("the stripping stays");
    assert_eq!(
        removed.backbone,
        vec![(VarId::from_dimacs(2), false)],
        "the promoted variable is no longer accounted for as forced",
    );
    assert_eq!(
        removed.renumbering.kept(),
        &[VarId::from_dimacs(1)],
        "the renumbering must name the promoted original variable",
    );
}

/// The exponent counts the variables NOTHING constrains, once each, across both
/// stages that produce them: the ones stripping found dead and the ones DVE left
/// free. A determined variable — forced, defined, or merged onto another — is a
/// factor of one and must not appear. Whatever a caller's own earlier stage
/// freed is added on top rather than folded in here.
#[test]
fn the_free_variable_exponent_counts_each_dead_and_eliminated_free_variable_once() {
    let record = SimplifiedFormula {
        original_num_vars: 8,
        reduced: CnfFormula::from_parts(
            1,
            vec![Clause::new(vec![Literal::pos(VarId::from_dimacs(1))])],
        ),
        equiv_reduced: None,
        dve_reduced: Some(DveReduction {
            pre_dve: None,
            renumbering: Renumber::of_kept(5, [VarId::from_dimacs(1)]),
            fates: vec![
                DveFate::Kept,
                DveFate::Free,
                DveFate::Defined,
                DveFate::Free,
                DveFate::Equiv {
                    rep: Literal::pos(VarId::from_dimacs(1)),
                },
            ],
        }),
        stripped: Some(VariableStripping {
            backbone: vec![(VarId::from_dimacs(1), true)],
            dead: vec![VarId::from_dimacs(2), VarId::from_dimacs(3)],
            renumbering: Renumber::of_kept(
                8,
                [
                    VarId::from_dimacs(4),
                    VarId::from_dimacs(5),
                    VarId::from_dimacs(6),
                    VarId::from_dimacs(7),
                    VarId::from_dimacs(8),
                ],
            ),
        }),
        telemetry: SimplifyTelemetry::default(),
        decision_trace: None,
    };

    assert_eq!(
        record.free_var_exp(),
        4,
        "two dead variables and two DVE-free ones, and nothing else",
    );
    assert_eq!(record.count_lift_pow2(0), 4);
    assert_eq!(
        record.count_lift_pow2(3),
        7,
        "a caller's own exponent is added to this one, not merged with it",
    );
}

/// Regression: `held_fates` must follow a `DveFate::Equiv` chain ending at
/// `DveFate::Free` to `HeldFate::DveFree` (preserving composed polarity) rather
/// than returning `Err` and making `finish_marked` panic.
#[test]
fn held_fates_follows_dve_equiv_chain_ending_at_free() {
    use crate::preprocess::simplify::HeldFate;

    let record = SimplifiedFormula {
        original_num_vars: 2,
        reduced: CnfFormula::from_parts(0, Vec::new()),
        equiv_reduced: None,
        dve_reduced: Some(DveReduction {
            pre_dve: None,
            renumbering: Renumber::of_kept(2, []),
            fates: vec![
                DveFate::Free,
                DveFate::Equiv {
                    rep: Literal::neg(VarId::from_dimacs(1)),
                },
            ],
        }),
        stripped: None,
        telemetry: SimplifyTelemetry::default(),
        decision_trace: None,
    };
    let fates = record
        .held_fates(&[VarId::from_dimacs(1), VarId::from_dimacs(2)])
        .expect("Equiv -> Free held var must resolve to DveFree, not Err");
    assert_eq!(fates.len(), 2);
    assert!(matches!(
        fates[0],
        HeldFate::DveFree(l) if l == Literal::pos(VarId::from_dimacs(1))
    ));
    assert!(matches!(
        fates[1],
        HeldFate::DveFree(l) if l == Literal::neg(VarId::from_dimacs(1))
    ));
}

/// Regression: `simplify` must preserve a DVE-proved equivalence contradiction
/// as refuted even when `total_eliminated == 0` (below `DVE_KEEP_MIN_VARS`).
#[test]
fn simplify_preserves_dve_equivalence_contradiction() {
    use crate::preprocess::simplify::{
        DveBudget, SimplifyConfig, SimplifyPrefix, SimplifyPurpose, simplify,
    };

    let formula = CnfFormula::from_parts(
        2,
        vec![
            Clause::new(vec![Literal::from(-1), Literal::from(2)]),
            Clause::new(vec![Literal::from(1), Literal::from(-2)]),
            Clause::new(vec![Literal::from(-1), Literal::from(-2)]),
            Clause::new(vec![Literal::from(1), Literal::from(2)]),
        ],
    );
    let mut cfg = SimplifyConfig::for_purpose(SimplifyPurpose::Count, false);
    cfg.prefix = SimplifyPrefix::Disabled;
    cfg.stages.dve = Some(DveBudget {
        rounds: 3,
        budget_ms: 2_000,
    });
    let simplified = simplify(&formula, &cfg);
    assert!(
        simplified.reduced_formula().is_refuted(),
        "simplify must keep a DVE refutation instead of discarding it via !meaningful",
    );
}
