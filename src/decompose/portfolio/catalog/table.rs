//! The catalog itself: the entries every portfolio build walks, in the order
//! that breaks ties, and the order a given formula walks them in.

use crate::cnf::CnfFormula;
use crate::decompose::GraphKind;

use super::entry::{CatalogEntry, build_flowcutter, build_force, build_goatd, build_minfill};

/// The ordered catalog every portfolio build walks.
///
/// THE ORDER DECIDES TIES: every [`Selection`](super::super::select::Selection) takes the first of equals.
///
/// Each entry spells the `--vtree` spec that builds it alone — the name a
/// win publishes plus the parameter it was built with — so every name this
/// crate can publish as a winner is one the same crate can be asked for.
/// `every_catalog_candidate_names_a_spec_that_rebuilds_it` holds that.
pub(crate) const CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        name: "flowcutter-incidence",
        view: Some(GraphKind::Incidence),
        build: build_flowcutter,
    },
    CatalogEntry {
        name: "flowcutter-primal",
        view: Some(GraphKind::Primal),
        build: build_flowcutter,
    },
    CatalogEntry {
        name: "goatd-incidence",
        view: Some(GraphKind::Incidence),
        build: build_goatd,
    },
    // Not a decomposition: a FORCE embedding tree-ified by MST. It is here
    // because it reaches trees the conversions do not, and wins on formulas
    // where they are all poor.
    CatalogEntry {
        name: "force",
        view: None,
        build: build_force,
    },
];

/// What a build gets when its budget is spent before any entry has built a
/// tree: FlowCutter declines a graph whose setup alone costs more than its
/// budget, and min-fill does not. It runs past a deterministic build's wall
/// backstop too, because a construction that answers with no tree fails the
/// run, and a tree built late does not. Outside the catalog, so no walk
/// reaches it any other way.
pub(crate) const LAST_RESORT: CatalogEntry = CatalogEntry {
    name: crate::decompose::MINFILL_SPEC,
    view: Some(GraphKind::Primal),
    build: build_minfill,
};

/// The built-in catalog minus the entries `skip` names
/// (`VITRI_PORTFOLIO_SKIP`, [`super::PortfolioKnobs::skip`]).
pub(crate) fn catalog_with_knobs(skip: &[&'static str]) -> Vec<&'static CatalogEntry> {
    CATALOG
        .iter()
        .filter(|entry| !skip.contains(&entry.name))
        .collect()
}

/// The fewest clauses per variable at which a build walks `flowcutter-primal`
/// ahead of `flowcutter-incidence` ([`walk_order`]).
///
/// Calibrated under `--mode compile` at a two-minute run, on the reductions
/// of the 2020-2026 Model Counting Competition track-1 instances: the 36 whose
/// portfolio build took ten seconds or more, and 125 whose build took three
/// to ten. Six of those formulas have this many clauses per variable or more.
/// On each the incidence decomposition took many times as long as the primal
/// one, over ten seconds on the three densest, and walked primal first every
/// one of the six kept its pick. Below it the gap between the views is a few
/// seconds at most, and the order there was left alone.
pub(crate) const PRIMAL_FIRST_MIN_CLAUSES_PER_VAR: f64 = 20.0;

/// The catalog in the order this build walks it: catalog order, except that on
/// a formula with at least [`PRIMAL_FIRST_MIN_CLAUSES_PER_VAR`] clauses per
/// variable `flowcutter-primal` goes ahead of `flowcutter-incidence`.
///
/// The incidence graph has a vertex per clause as well as per variable, so on
/// such a formula it is many times the size of the primal graph, and so is the
/// cost of decomposing it. Walking the cheap view first lets the bound on a
/// later FlowCutter build ([`RunState::fc_time_cap_ms`](super::run::RunState::fc_time_cap_ms)) stop the expensive one
/// at the cheap one's time. The walk order is also the order that breaks ties,
/// so on these formulas a tie between the two views goes to the primal one.
pub(crate) fn walk_order(
    mut catalog: Vec<&'static CatalogEntry>,
    formula: &CnfFormula,
) -> Vec<&'static CatalogEntry> {
    let dense = formula.clauses().len() as f64
        >= PRIMAL_FIRST_MIN_CLAUSES_PER_VAR * f64::from(formula.num_vars());
    let at = |name: &str| catalog.iter().position(|entry| entry.name == name);
    if dense
        && let (Some(incidence), Some(primal)) =
            (at("flowcutter-incidence"), at("flowcutter-primal"))
        && primal > incidence
    {
        let entry = catalog.remove(primal);
        catalog.insert(incidence, entry);
    }
    catalog
}
