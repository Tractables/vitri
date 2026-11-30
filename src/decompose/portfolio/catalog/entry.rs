//! What the catalog offers: one row per construction, and the gate and build
//! functions its rows point at.
//!
//! A row names a construction, says when it is worth attempting, and builds it.
//! The table itself is in [`driver`](super::super::driver), which walks it.

use crate::decompose::goatd::candidate_param;
use crate::decompose::{GraphKind, TdConversion, convert_td};
use crate::diagnostics::diag;
use crate::score::VtreeScores;

use super::inputs::Inputs;
use super::run::{RunState, work_ms_since};

/// Above this var count, skip `force` and the trace's bisection family.
pub(crate) const PORTFOLIO_HEAVY_MAX_VARS: u32 = 500_000;

/// One machine-parseable per-candidate trace row (plain-MC tracing only),
/// emitted after selection so `built`/`adopted` reflect the true chain pick.
pub(crate) struct TraceRow {
    pub(crate) family: &'static str,
    pub(crate) param: String,
    pub(crate) stddev: f64,
    pub(crate) mcl: u32,
    pub(crate) peak_context_width_all: u32,
    pub(crate) cost: f64,
    pub(crate) built: bool,
}

impl TraceRow {
    /// The row a scored vtree reports as. `built` separates the candidates the
    /// chain realized from the ones a score-everything trace generated for
    /// comparison only.
    pub(crate) fn from_scores(
        family: &'static str,
        param: String,
        scores: &VtreeScores,
        built: bool,
    ) -> Self {
        Self {
            family,
            param,
            stddev: scores.clause_load_stddev,
            mcl: scores.max_clause_load,
            peak_context_width_all: scores.peak_context_width_all,
            cost: scores.cost,
            built,
        }
    }
}

/// One entry of the portfolio catalog as data. The one driver loop runs
/// `gate → build → fold` over the ordered catalog, so extending the portfolio
/// is one more `CatalogEntry`, never a new inline block.
pub(crate) struct CatalogEntry {
    /// What a run publishes as the candidate that won, and the `--vtree` base
    /// that builds this construction alone.
    pub(crate) name: &'static str,
    /// The parameter that base needs to reproduce THIS build, `None` when the
    /// bare base already does — so `name` and `param` together spell the spec
    /// this run publishes, and the plain-MC trace prints the same parameter in
    /// its own column. An entry whose build returns several trees names the
    /// first with this; the rest carry [`candidate_param`] of their index.
    /// `every_catalog_candidate_names_a_spec_that_rebuilds_it` holds the pair
    /// to the grammar.
    pub(crate) param: Option<&'static str>,
    /// Gates both the bag metadata the fold keeps and the verbose per-entry
    /// trace line: only entries built through the one conversion come back with
    /// metadata describing the tree they returned.
    pub(crate) td_based: bool,
    pub(crate) gate: Gate,
    /// The most trees this entry's build can offer at once. A build may offer
    /// fewer — the goatd entries offer as many as [`GoatdKnobs::candidates`]
    /// asks for — but never more, so this is how many names the entry
    /// contributes to [`PortfolioKnobs::candidate_names`]. An entry above 1
    /// carries no `param` of its own, since a tree past the first is named by
    /// [`candidate_param`] of its index instead.
    ///
    /// [`GoatdKnobs::candidates`]: crate::decompose::GoatdKnobs::candidates
    /// [`PortfolioKnobs::candidate_names`]: super::super::PortfolioKnobs::candidate_names
    pub(crate) offers: u32,
    /// The trees this entry offers, best first by its own reckoning; empty when
    /// it produced none. Most entries offer one.
    pub(crate) build: Build,
}

impl CatalogEntry {
    /// The trees this entry offers for this build, best first by its own
    /// reckoning. The one place either arm of [`Build`] is called.
    pub(crate) fn offer(&self, inp: &Inputs, run: &mut RunState) -> Vec<TdConversion> {
        match self.build {
            Build::Own(build) => build(inp, run, self),
            Build::OfView(build, view) => build(inp, run, self, view),
        }
    }

    /// Every `--vtree` spec this entry can publish as a winner, in the order it
    /// offers them: its own, then one per tree past the first.
    pub(crate) fn published_specs(&self) -> impl Iterator<Item = String> + '_ {
        (0..self.offers as usize)
            .map(|index| candidate_spec(self.name, candidate_param(index).or(self.param)))
    }
}

/// The `--vtree` spec that rebuilds one candidate: its name, plus the
/// parameter the name needs to mean THIS build. The one place a published
/// candidate identity is assembled — `winning_spec` and `built_by` are read
/// back as specs, so a name that dropped the parameter it was built at would
/// send its reader to a different tree.
pub(crate) fn candidate_spec(name: &str, param: Option<&str>) -> String {
    crate::spec::spec_string(name, param)
}

/// When an entry is worth attempting.
pub(crate) enum Gate {
    Always,
    FromInputs(fn(&Inputs) -> bool),
}

/// How an entry builds its trees. Both arms are handed the entry, whose `name`
/// is the spec every tree it offers is published under.
pub(crate) enum Build {
    /// A build of this entry's own.
    Own(fn(&Inputs, &mut RunState, &CatalogEntry) -> Vec<TdConversion>),
    /// A build shared by entries that differ only in the view they build on.
    OfView(
        fn(&Inputs, &mut RunState, &CatalogEntry, GraphKind) -> Vec<TdConversion>,
        GraphKind,
    ),
}

/// Catalog entries 1 and 2, flowcutter-incidence and flowcutter-primal — a
/// FlowCutter decomposition of the entry's view, converted.
///
/// The first of them to find a decomposition records how long that took, which
/// bounds the other ([`RunState::fc_time_cap_ms`]), and both add their time to
/// what bounds the goatd entry ([`RunState::goatd_budget_ms`]).
pub(crate) fn build_flowcutter(
    inp: &Inputs,
    run: &mut RunState,
    entry: &CatalogEntry,
    view: GraphKind,
) -> Vec<TdConversion> {
    let formula = inp.formula;
    let started = crate::decompose::meter::now();
    let td = crate::decompose::flowcutter::flowcutter_td(formula, view, run.fc_budget(inp)).ok();
    if td.is_some() && run.first_flowcutter_ms.is_none() {
        run.first_flowcutter_ms = Some(work_ms_since(started) as i64);
    }
    let vtree = td
        .as_ref()
        .map(|td| convert_td(formula, td, inp.conversion(entry.name)));
    run.flowcutter_ms += work_ms_since(started) as i64;
    vtree.into_iter().collect()
}

/// Gate for the goatd entry: once the cap has tripped there is no time for a
/// scheduled decomposition.
pub(crate) fn gate_goatd(inp: &Inputs) -> bool {
    if !inp.cap_tripped() {
        true
    } else {
        if inp.trace {
            diag!(
                "[portfolio] cap tripped ({}ms) \u{2192} skip goatd",
                work_ms_since(inp.t_build)
            );
        }
        false
    }
}

/// Catalog entry 3, goatd-incidence — goatd's refinement schedule on the
/// entry's view. Offers as many of the schedule's decompositions as
/// [`GoatdKnobs::candidates`] asks for.
///
/// [`GoatdKnobs::candidates`]: crate::decompose::GoatdKnobs::candidates
pub(crate) fn build_goatd(
    inp: &Inputs,
    run: &mut RunState,
    entry: &CatalogEntry,
    view: GraphKind,
) -> Vec<TdConversion> {
    crate::decompose::goatd::vtrees_from_goatd_refined(
        inp.formula,
        view,
        inp.seed,
        run.goatd_budget_ms(),
        inp.goatd,
        inp.trace,
        inp.conversion(entry.name),
    )
    .unwrap_or_default()
}

/// Catalog entry 4, force gate.
///
/// FORCE takes no budget — it runs its embedding to completion — so the only
/// bound on it is the formula size, and it is skipped once the cap has tripped
/// for the same reason the goatd entry is.
pub(crate) fn gate_force(inp: &Inputs) -> bool {
    inp.num_vars() <= PORTFOLIO_HEAVY_MAX_VARS && !inp.cap_tripped()
}

/// Catalog entry 4, force — a 2-D FORCE embedding, tree-ified by MST.
///
/// The one entry that is not a converted decomposition. It lays the variables
/// out by attraction to the clauses they share and builds the tree from that
/// layout, so it can beat the conversions on a formula no decomposition
/// separates well — which is the case the rest of the catalog has no answer
/// for.
pub(crate) fn build_force(
    inp: &Inputs,
    _run: &mut RunState,
    _entry: &CatalogEntry,
) -> Vec<TdConversion> {
    let cfg = crate::decompose::ForceConfig::new(crate::decompose::ForceMode::Mst);
    crate::decompose::vtree_from_force(inp.formula, cfg)
        .ok()
        .map(TdConversion::bare)
        .into_iter()
        .collect()
}

/// Min-fill on the primal graph, the build a spent deadline falls back to when
/// the one attempt it allows built nothing. Its elimination completes at its
/// deadline instead of declining, so it always returns a tree.
pub(crate) fn build_minfill(
    inp: &Inputs,
    _run: &mut RunState,
    entry: &CatalogEntry,
) -> Vec<TdConversion> {
    crate::decompose::vtree_from_minfill(
        inp.formula,
        crate::decompose::INTERNAL_ELIMINATION_SEED,
        inp.conversion(entry.name),
    )
    .ok()
    .into_iter()
    .collect()
}

