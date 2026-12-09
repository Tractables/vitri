//! Treewidth-based vtree construction.
//!
//! Builds structure-aware vtrees with treewidth solvers and hypergraph
//! partitioners: the narrower the tree decomposition a construction finds, the
//! narrower the separators of the vtree it converts to, which is what
//! [`crate::score`] ranks one vtree against another on.

use std::sync::Arc;

use crate::vtree::Vtree;

mod best;
mod multilevel_hg_bisect;
pub(crate) use multilevel_hg_bisect::{BisectionMemo, IMBALANCE_BALANCED};
mod force;
mod goatd;
pub(crate) mod meter;
pub(crate) mod model_order;
mod portfolio;
mod sampled_width;

// The individual construction backends: each is one candidate the portfolio
// scores, or one arm of the spec dispatch. A consumer names a backend by spec
// string (through `spec`) or lets `component` select one, so these
// stay crate-internal.
// The config type travels from `spec`'s ONE parse into the constructor, so no
// second place reads the grammar.
pub(crate) use force::{
    ClauseWeight, ForceConfig, ForceMode, InitMode, MAX_DIM as FORCE_MAX_DIM, OrientRule, RootRule,
    WeightRule, vtree_from_force,
};
pub(crate) use goatd::MAX_GOATD_CANDIDATES;
pub(crate) use goatd::vtree_from_goatd;
pub(crate) use goatd::vtrees_from_goatd_refined;
// The single-order elimination family (`minfill`, `mindegree`, …): the name
// table the spec grammar classifies against, and the construction every one
// of those specs builds — one implementation behind all three.
pub(crate) use goatd::{
    INTERNAL_ELIMINATION_SEED, MINFILL_SPEC, VIEW_SUFFIXES, elimination_order_samples,
    elimination_spec, elimination_spec_names, vtree_from_elimination, vtree_from_minfill,
};
pub(crate) use multilevel_hg_bisect::vtree_from_hg_bisect;

pub(crate) use portfolio::vtree_from_portfolio;

pub use goatd::{GoatdKnobs, GoatdLift, GoatdPolishing};
pub use portfolio::{PortfolioKnobs, TraceLevel};

// The force-directed EMBEDDING, which is not a backend: a caller asking where
// the variables sit is asking about the formula, not asking for a vtree, and
// the construction that reads these coordinates is still named by spec string
// like every other one.
pub use force::{Embedding, EmbeddingOptions, MAX_EMBEDDING_DIM, embed};

// What a construction optimizes for and what it may spend: the two halves of
// every build request beside the formula and the spec.
mod limits;
mod selection;
pub use limits::BuildLimitsReport;
pub(crate) use limits::{BuildLimits, CONSTRUCTION_TIMED_OUT};
pub use selection::{ConversionKnobs, SelectionCtx, SelectionObjective};

/// What a construction reports when it is handed a formula with nothing to
/// build over. One condition, one sentence, whichever construction hits it.
pub(crate) const EMPTY_FORMULA: &str = "the formula has no variables";

mod flowcutter;
// The FlowCutter construction and the three things a spec varies about it. One
// entry for the whole family: `spec` maps a parsed spec onto a graph view, a
// budget and a conversion, and this is what it calls. The decomposition-only and
// separator entries are reached inside `decompose` through their own module
// path, so they are not re-exported here.
// The five effort defaults travel with the budget: what a spec may SAY is the
// grammar's, how hard the search works when a spec says nothing is the
// decomposer's, and the grammar reads them from here.
pub(crate) use flowcutter::{
    FC_BARE_TIMEOUT_MS, FC_DEFAULT_ITERS, FC_DEFAULT_STEPS_ITERS, FC_PATIENCE_MS_BARE,
    FC_PATIENCE_MS_PARAMETRIZED, FcBudget, WallCapMode, flowcutter_vtree,
};

mod td_to_vtree;
// The TD→vtree conversion: a caller holding its OWN tree decomposition (from a
// PACE file, or from a solver this crate does not wrap) converts it here, so the
// entry points and the reading vocabulary are public — including the formula
// argument the search scores against, which is what makes the public conversion
// the same one this crate's own constructions use.
pub use td_to_vtree::{Binarization, Place, Reading, Root, td_to_vtree, td_to_vtree_reading};
// The one conversion every construction in this crate reaches, and what it is
// asked for. The spelling tables behind the three dimensions are the grammar's
// single source for them.
pub(crate) use td_to_vtree::{
    BINARIZATIONS, ConversionMemo, ConversionRequest, PLACES, ROOTS, convert_td,
};
// What a TD→vtree conversion produced beside the tree: the winning reading's
// bag metadata.
pub(crate) use td_to_vtree::TdConversionMeta;

/// A constructed vtree together with what its construction learned about the
/// decomposition behind it.
///
/// The backends the `spec` module dispatches to return this
/// instead of a bare tree so the metadata cannot be paired with the wrong vtree:
/// `td.meta` is `Some` only when it describes exactly `vtree`. A backend that
/// converts no decomposition (balanced, linear, bisection) — or one that scored
/// several readings and returns a recombination of them rather than any one of
/// them — leaves `td` at its default (no metadata).
pub(crate) struct TdConversion {
    /// The tree the construction selected.
    pub vtree: Arc<Vtree>,
    /// By-products of the TD → vtree conversion that produced `vtree`.
    pub td: TdConversionMeta,
}

impl TdConversion {
    /// A vtree with no decomposition behind it (or none that describes it).
    pub(crate) fn bare(vtree: Arc<Vtree>) -> Self {
        TdConversion {
            vtree,
            td: TdConversionMeta::default(),
        }
    }
}
/// TD bag metadata surviving the TD→vtree conversion. Public: a caller reads
/// the metadata of the vtree it was just handed and learns whether
/// bag-guided clause ordering is available for it.
pub use td_to_vtree::BagMetadata;

mod td_parse;
// The tree-decomposition interchange surface, public alongside the conversion
// above: the two graph projections a caller feeds an external decomposer — also
// the argument every backend that decomposes one takes — and the PACE `.gr`/
// `.td` writer and reader.
pub use td_parse::{GraphKind, PaceGraph, TdBag, TreeDecomposition, parse_pace_td};

// The `subset[i] -> i` renumbering shared by every construction that works on
// a variable subset.
pub(crate) use td_parse::local_index;

mod bisect;
pub(crate) use bisect::{BisectDials, Bisection, BisectionSolver, run_bisection};
