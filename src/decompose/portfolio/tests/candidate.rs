//! What a built tree becomes once the walk has scored it: its tree, its
//! metadata, its name and its scores, together.

use crate::cnf::CnfFormula;
use crate::decompose::portfolio::catalog::{CatalogEntry, Gate, Inputs, RunState};
use crate::decompose::portfolio::driver::{PORTFOLIO_ITERS, PORTFOLIO_STEPS};
use crate::decompose::{
    ConversionRequest, Reading, SelectionCtx, TdConversion, TreeDecomposition, convert_td,
};
use crate::score::VtreeScores;
use crate::tests::common::clause_dimacs;
use std::sync::Arc;

/// Six variables tied together unevenly, so the trees below score apart
/// instead of landing on one number.
fn formula() -> CnfFormula {
    CnfFormula::from_parts(
        6,
        vec![
            clause_dimacs(&[1, 2, 3]),
            clause_dimacs(&[2, -3]),
            clause_dimacs(&[3, 4]),
            clause_dimacs(&[4, 5, 6]),
            clause_dimacs(&[-5, 6]),
            clause_dimacs(&[1, -6]),
        ],
    )
}

/// One decomposition converted the way a candidate's builder converts it:
/// the whole search, unbounded, reporting nothing.
fn convert(formula: &CnfFormula, td: &TreeDecomposition) -> TdConversion {
    convert_td(
        formula,
        td,
        ConversionRequest::open(Reading::default(), None),
    )
}

/// Nothing here builds, so the candidates are scored under the inputs of a
/// plain run under the default limits.
fn inputs(formula: &CnfFormula) -> Inputs<'_> {
    super::inputs(
        formula,
        &SelectionCtx::plain(),
        &crate::decompose::BuildLimits::default(),
        None,
    )
}

/// The walk is handed what was built, so an entry's builder is never reached
/// from here.
fn builder_not_reached(_: &Inputs, _: &mut RunState, _: &CatalogEntry) -> Vec<TdConversion> {
    unreachable!("the walk adds a candidate that is already built")
}

fn entry() -> CatalogEntry {
    CatalogEntry {
        name: "challenger",
        view: None,
        offers: 1,
        gate: Gate::Always,
        build: builder_not_reached,
    }
}

/// A candidate carries its own scores, tree, metadata and name. A field from
/// another tree would describe a tree nobody selected: bag metadata of
/// another tree, or a name that does not rebuild this one.
#[test]
fn a_candidate_carries_its_tree_its_metadata_and_its_name() {
    let formula = formula();
    let td = crate::tests::td_fixture::make_test_td();
    let built = convert(&formula, &td);
    let vtree = Arc::clone(&built.vtree);
    let meta = built
        .td
        .meta
        .clone()
        .expect("a decomposition conversion carries the bag metadata of its tree");
    let scores = VtreeScores::compute(&vtree, &formula, None).expect("the tree covers the formula");

    let mut run = RunState::new(PORTFOLIO_STEPS, PORTFOLIO_ITERS);
    run.add(&inputs(&formula), &entry(), 0, built);

    let [added] = run.cands.as_slice() else {
        panic!("one candidate was added");
    };
    assert_eq!(added.name, "challenger");
    assert_eq!(
        added.param, None,
        "the first tree is named by the entry alone"
    );
    assert_eq!(added.stats, scores);
    assert!(Arc::ptr_eq(&added.vtree, &vtree));
    assert!(Arc::ptr_eq(
        added.meta.as_ref().expect("the metadata was kept"),
        &meta
    ));
}

/// A tree no decomposition describes (force) carries no bag metadata.
#[test]
fn a_candidate_no_decomposition_describes_carries_no_metadata() {
    let formula = formula();
    let td = crate::tests::td_fixture::make_test_td();
    let bare = TdConversion::bare(convert(&formula, &td).vtree);
    let mut run = RunState::new(PORTFOLIO_STEPS, PORTFOLIO_ITERS);
    run.add(&inputs(&formula), &entry(), 0, bare);
    assert!(run.cands[0].meta.is_none());
}

/// A tree past the first an entry offered is published under its index, so no
/// two trees of one entry share a name.
#[test]
fn a_runner_up_is_named_by_its_index() {
    let formula = formula();
    let td = crate::tests::td_fixture::make_test_td();
    let mut run = RunState::new(PORTFOLIO_STEPS, PORTFOLIO_ITERS);
    run.add(&inputs(&formula), &entry(), 2, convert(&formula, &td));
    assert_eq!(run.cands[0].name, "challenger");
    assert_eq!(run.cands[0].param, Some("candidate=2"));
}
