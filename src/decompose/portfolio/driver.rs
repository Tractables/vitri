//! The portfolio driver: run the catalog, select a winner, publish the result.
//!
//! A construction budget that leaves nothing built is a hard error. A budget
//! already spent when the walk starts is not that case: the entry the walk
//! stops at gets one attempt under a fixed short wall, and only a budget under
//! which that attempt also produces nothing reaches
//! `Err(VitriError::construction(..))`.
//!
//! **Determinism:** under a
//! [`ConstructionBudget::Deterministic`](crate::config::ConstructionBudget)
//! budget every gate here reads the clock that construction work drives
//! ([`crate::decompose::meter`]) rather than the wall: which entries are
//! attempted, what each is scheduled, whether one overran, and whether the
//! projected FlowCutter cap has been spent. The same formula at the same
//! unit budget therefore considers the same candidates in the same order and
//! selects the same vtree on every machine.
//!
//! Under a wall-clock budget (`BuildLimits::deadline`) those same gates read
//! the wall, and a build that overruns skips what is left and tightens the
//! FlowCutter searches behind it. Every entry is additionally bounded at the
//! time left when it starts, as a
//! [`WallCapMode::BoundOnly`](crate::decompose::WallCapMode) bound, so a build
//! that finishes construction inside its budget still selects the same vtree.

use crate::candidates::CandidateSet;
use crate::cnf::CnfFormula;
use crate::decompose::best::{Rule, choose};
use crate::decompose::{
    BuildLimits, GraphKind, MAX_GOATD_CANDIDATES, SelectionCtx, SelectionObjective, TraceLevel,
};
use crate::diagnostics::diag;
use crate::error::VitriError;
use crate::score::VtreeScores;
use crate::score::agg::component_label;
use crate::spec::{SelectionRecord, VtreeArtifacts};
use std::sync::Arc;

use super::catalog::{
    CatalogEntry, Gate, Inputs, PORTFOLIO_HEAVY_MAX_VARS, RunState, ScoredCandidate,
    build_flowcutter, build_force, build_goatd, build_minfill, candidate_spec, gate_force,
    gate_goatd, work_ms_since,
};

/// FlowCutter's step budget for each decomposition entry, before the effort
/// scale.
pub(super) const PORTFOLIO_STEPS: i64 = 150_000;
/// FlowCutter iterations for each decomposition entry, before the effort scale.
pub(super) const PORTFOLIO_ITERS: i32 = 15;

/// The wall one catalog entry gets when the construction deadline is already
/// spent and nothing has been built: [`crate::budget::LAST_ATTEMPT_MS`], which
/// every construction under a spent deadline reads, long enough for the first
/// entry, an anytime cutter under a timed budget, to return a decomposition.
const LAST_ATTEMPT_MS: i64 = crate::budget::LAST_ATTEMPT_MS as i64;

/// One build's wall report: a build that left candidates unstarted is the
/// truncated one, and a build that walked the whole catalog is the complete
/// one. Stated here rather than at the call site so the rule can be asked
/// without a clock.
pub(super) fn limits_report(
    skipped: &[&'static str],
    spent: std::time::Duration,
) -> crate::decompose::BuildLimitsReport {
    crate::decompose::BuildLimitsReport {
        truncated_builds: u32::from(!skipped.is_empty()),
        complete_builds: u32::from(skipped.is_empty()),
        spent_ms: spent.as_millis() as u64,
        skipped: skipped.iter().map(|n| (*n).to_string()).collect(),
        backstop_reached: false,
    }
}

/// Refuse a candidate name no catalog entry answers to, listing the ones that
/// do — a caller that mistyped one gets the alternatives rather than a build
/// that silently ignored the request.
fn check_candidate_name(name: &str) -> Result<(), VitriError> {
    let names = super::PortfolioKnobs::candidate_names();
    if CATALOG.iter().any(|c| c.name == name) || names.iter().any(|n| n == name) {
        return Ok(());
    }
    Err(VitriError::config(format!(
        "no portfolio candidate is named {name:?}; the catalog builds {}",
        names.join(", "),
    )))
}

/// Records the build's wall on every exit, including an unwind: a build that
/// died partway still measured what a build here costs.
struct MeasureBuild<'a> {
    started: std::time::Instant,
    history: &'a super::PortfolioBuildHistory,
}

impl<'a> MeasureBuild<'a> {
    fn new(history: &'a super::PortfolioBuildHistory) -> Self {
        Self {
            started: std::time::Instant::now(),
            history,
        }
    }
}

impl Drop for MeasureBuild<'_> {
    fn drop(&mut self) {
        self.history
            .record(self.started.elapsed().as_millis() as u64);
    }
}

/// How one build compares its candidates, fixed before anything is built.
/// Every rule takes the first of equals, so the walk order breaks ties.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Selection {
    /// The lowest structural cost.
    Cost,
    /// The ranker's lowest score among the candidates within `margin` of the
    /// cost's pick; `None` is no narrowing ([`select_agg`]).
    Ranked { margin: Option<f64> },
    /// Projected selection: the lowest clause-load spread among the
    /// candidates whose peak width is within the relative `tolerance` of the
    /// lowest ([`select_peak_band`]).
    PeakBand { tolerance: f64 },
}

impl Selection {
    /// What the selection minimizes, as the selection line names it.
    fn metric(self) -> &'static str {
        match self {
            Selection::Cost => "cost",
            Selection::Ranked { .. } => "agg",
            Selection::PeakBand { .. } => "peak-width",
        }
    }
}

/// The position of the candidate `rule` selects, `None` when there is none.
pub(super) fn select(cands: &[ScoredCandidate], rule: Selection) -> Option<usize> {
    match rule {
        Selection::Cost => greedy_index(cands.iter().map(|c| c.stats.cost)),
        Selection::Ranked { margin } => select_agg(cands, margin),
        Selection::PeakBand { tolerance } => select_peak_band(cands, tolerance),
    }
}

/// Peak ∃-forget-frontier width is the primary cost, but candidates whose peak
/// is within a relative tolerance band of the minimum are a frontier tie,
/// decided by clause-load stddev.
pub(super) fn select_peak_band(cands: &[ScoredCandidate], rel_tol: f64) -> Option<usize> {
    let min_peak = cands.iter().map(|c| c.sel_metric).fold(f64::MAX, f64::min);
    let band = min_peak * (1.0 + rel_tol);
    let in_band = cands
        .iter()
        .enumerate()
        .filter(|(_, c)| c.sel_metric <= band)
        .map(|(i, c)| (i, c.stats.clause_load_stddev));
    choose(in_band, Rule::Lowest).map(|(i, _)| i)
}

/// The position of the first lowest value under [`Rule::Lowest`], or `None`
/// over an empty sequence. A NaN is picked only when no value compares.
pub(super) fn greedy_index(values: impl IntoIterator<Item = f64>) -> Option<usize> {
    choose(values.into_iter().enumerate(), Rule::Lowest).map(|(i, _)| i)
}

/// The cost pick, and for each candidate whether it is in the ranker's field:
/// within `margin` of the cost pick's cost. A margin leaves the cost pick in
/// the field whatever it does to the rest, so the field is never empty and the
/// ranker can only move the pick to a tree the cost already rates close.
/// `None` as the margin is the field unnarrowed; `None` returned means no
/// candidates.
fn ranker_field(cands: &[ScoredCandidate], margin: Option<f64>) -> Option<(usize, Vec<bool>)> {
    let at_cost = greedy_index(cands.iter().map(|c| c.stats.cost))?;
    let floor = cands[at_cost].stats.cost;
    let field = cands
        .iter()
        .enumerate()
        .map(|(i, c)| match margin {
            None => true,
            Some(m) => i == at_cost || c.stats.cost <= floor + m,
        })
        .collect();
    Some((at_cost, field))
}

/// The ranker's pick, and the diagnostics line that reports it against the
/// cost's, so a run under a trace is readable for moved picks. A field of one
/// is the cost pick, and the ranker has scored nothing.
pub(super) fn select_agg(cands: &[ScoredCandidate], margin: Option<f64>) -> Option<usize> {
    let agg_of = |c: &ScoredCandidate| c.agg.as_ref().and_then(crate::score::agg::AggScore::scalar);
    let (at_cost, field) = ranker_field(cands, margin)?;
    let k = field.iter().filter(|&&e| e).count();
    let at = if k == 1 {
        at_cost
    } else {
        // Outside the field a candidate scores NaN, which the greedy never
        // picks: the same tie rule as an unnarrowed field, over a shorter list.
        greedy_index(cands.iter().zip(&field).map(|(c, &e)| {
            if e {
                agg_of(c).expect("the ranker scores every candidate when the field holds two")
            } else {
                f64::NAN
            }
        }))?
    };
    let shown =
        |c: &ScoredCandidate| agg_of(c).map_or_else(|| "-".to_string(), |a| format!("{a:.6}"));
    let picked = &cands[at];
    let by_cost = &cands[at_cost];
    crate::diagnostics::diag!(
        "[agg-pick] {component} picked {pspec} agg={pagg} cost={pcost:.6} \
         margin={margin} eligible={k}/{n} ; cost pick {cspec} agg={cagg} cost={ccost:.6}",
        component = component_label(),
        pspec = candidate_spec(picked.name, picked.param),
        pagg = shown(picked),
        pcost = picked.stats.cost,
        margin = margin.map_or_else(|| "-".to_string(), |m| format!("{m:.6}")),
        n = cands.len(),
        cspec = candidate_spec(by_cost.name, by_cost.param),
        cagg = shown(by_cost),
        ccost = by_cost.stats.cost,
    );
    Some(at)
}

/// The ordered catalog every portfolio build walks.
///
/// THE ORDER DECIDES TIES: every [`Selection`] takes the first of equals.
///
/// Each entry spells the `--vtree` spec that builds it alone — the name a
/// win publishes plus the parameter it was built with — so every name this
/// crate can publish as a winner is one the same crate can be asked for. An
/// entry that can offer several trees spells the specs of the rest through
/// `offers`. `every_catalog_candidate_names_a_spec_that_rebuilds_it` holds
/// that.
pub(super) const CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        name: "flowcutter-incidence",
        view: Some(GraphKind::Incidence),
        offers: 1,
        gate: Gate::Always,
        build: build_flowcutter,
    },
    CatalogEntry {
        name: "flowcutter-primal",
        view: Some(GraphKind::Primal),
        offers: 1,
        gate: Gate::Always,
        build: build_flowcutter,
    },
    CatalogEntry {
        name: "goatd-incidence",
        view: Some(GraphKind::Incidence),
        offers: MAX_GOATD_CANDIDATES,
        gate: Gate::FromInputs(gate_goatd),
        build: build_goatd,
    },
    // Not a decomposition: a FORCE embedding tree-ified by MST. It is here
    // because it reaches trees the conversions do not, and wins on formulas
    // where they are all poor.
    CatalogEntry {
        name: "force",
        view: None,
        offers: 1,
        gate: Gate::FromInputs(gate_force),
        build: build_force,
    },
];

/// What a deterministic build gets when its work budget is spent, the run's
/// wall deadline is not, and the one attempt that allows ([`LAST_ATTEMPT_MS`])
/// built nothing: FlowCutter declines a graph whose setup alone costs more
/// than its budget, and min-fill does not. Past the wall deadline nothing
/// stands in, since building and scoring min-fill on a large formula takes
/// longer than any run has left. Outside the catalog, so no walk reaches it
/// any other way.
pub(super) const LAST_RESORT: CatalogEntry = CatalogEntry {
    name: crate::decompose::MINFILL_SPEC,
    view: Some(GraphKind::Primal),
    offers: 1,
    gate: Gate::Always,
    build: build_minfill,
};

/// The built-in catalog minus the entries `skip` names
/// (`VITRI_PORTFOLIO_SKIP`, [`super::PortfolioKnobs::skip`]).
pub(super) fn catalog_with_knobs(skip: &[&'static str]) -> Vec<&'static CatalogEntry> {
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
pub(super) const PRIMAL_FIRST_MIN_CLAUSES_PER_VAR: f64 = 20.0;

/// The catalog in the order this build walks it: catalog order, except that on
/// a formula with at least [`PRIMAL_FIRST_MIN_CLAUSES_PER_VAR`] clauses per
/// variable `flowcutter-primal` goes ahead of `flowcutter-incidence`.
///
/// The incidence graph has a vertex per clause as well as per variable, so on
/// such a formula it is many times the size of the primal graph, and so is the
/// cost of decomposing it. Walking the cheap view first lets the bound on a
/// later FlowCutter build ([`RunState::fc_time_cap_ms`]) stop the expensive one
/// at the cheap one's time. The walk order is also the order that breaks ties,
/// so on these formulas a tie between the two views goes to the primal one.
pub(super) fn walk_order(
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

/// The FlowCutter search this build runs its decomposition entries at: the
/// steps and the iterations over them, both scaled by `effort_scale`.
///
/// Each scales by the square root of the multiplier, so the work the pair
/// stands for grows with it rather than with its square.
fn flowcutter_effort(effort_scale: f64) -> (i64, i32) {
    let root = effort_scale.sqrt();
    (
        (PORTFOLIO_STEPS as f64 * root) as i64,
        (f64::from(PORTFOLIO_ITERS) * root).round().max(1.0) as i32,
    )
}

/// The ranker this build selects with, and the cost margin that bounds the
/// field it selects from.
///
/// Read before anything is built: a model the caller asked for and this crate
/// cannot load stops the run here, rather than after a whole catalog has been
/// spent. [`Ranker::Off`](crate::score::Ranker) leaves both unread and selects
/// on the cost. Projected selection minimizes a different quantity, so it
/// leaves a loaded ranker unused rather than pay its pass on every candidate
/// for nothing, and says so. See [`crate::score::agg`].
fn ranker_for(
    ctx: &SelectionCtx,
    peak_mode: bool,
) -> Result<(Option<Arc<crate::score::agg::AggModel>>, Option<f64>), VitriError> {
    let loaded = crate::score::agg::load(&ctx.portfolio.ranker)?;
    let margin = if loaded.is_some() {
        ctx.portfolio.margin
    } else {
        None
    };
    if peak_mode && loaded.is_some() {
        diag!(
            "[agg-pick] {} projected selection; the ranker does not decide this component",
            component_label(),
        );
    }
    Ok((loaded, margin))
}

/// The catalog minus the entries the knobs skip, built in order and scored.
/// Plain mode selects with the ranker, or on the structural cost alone under
/// `VITRI_SCORE_AGG=cost`; projected mode uses the peak-width selector and
/// leaves the ranker unused.
///
/// A "separator" candidate was removed deliberately: every apparent win it
/// scored came with a much larger realized diagram. Do not restore it.
pub(crate) fn vtree_from_portfolio(
    formula: &CnfFormula,
    reading: crate::decompose::Reading,
    ctx: &SelectionCtx,
    limits: &BuildLimits,
) -> Result<VtreeArtifacts, VitriError> {
    let history = &ctx.portfolio.build_history;
    let _measured = MeasureBuild::new(history);
    let num_vars = validate_portfolio_entry(formula, ctx)?;

    let effort_scale = crate::budget::vtree_effort_scale(limits.budget_ms);
    let (reduced_steps, iters) = flowcutter_effort(effort_scale);

    // Two readings of one moment. The real one is a MEASUREMENT, and backs the
    // wall this build reports when it is done. The construction clock's is what
    // the projected FlowCutter cap is measured against, because that cap
    // decides which entries are attempted at all — and a decision about which
    // tree comes out has to be reproducible.
    let t_build_real = std::time::Instant::now();
    let peak_mode = ctx.objective.is_peak();

    let (loaded_agg, agg_margin) = ranker_for(ctx, peak_mode)?;
    let score_agg = (!peak_mode).then_some(loaded_agg.as_deref()).flatten();
    let rule = if peak_mode {
        Selection::PeakBand {
            tolerance: ctx.portfolio.peak_tolerance,
        }
    } else if score_agg.is_some() {
        Selection::Ranked { margin: agg_margin }
    } else {
        Selection::Cost
    };

    // Every candidate converts a decomposition of this one formula, and their
    // readings meet many of the same trees and bags.
    let memo = crate::decompose::ConversionMemo::new(formula);
    let inp = build_portfolio_inputs(formula, reading, ctx, limits, effort_scale, &memo);

    let mut run = RunState::new(reduced_steps, iters);

    // The construction budget this call was admitted under, read once before
    // anything is built, from the same source the loop below reads. `None` = no
    // deadline. The wall report at the end compares the spent wall against it.
    let entry_budget_ms = inp.remaining_ms();
    let catalog = walk_order(catalog_with_knobs(&ctx.portfolio.skip), formula);
    let skipped = walk_catalog(&inp, &mut run, &catalog);
    let mut cands = run.cands;

    if ctx.portfolio.trace == TraceLevel::All && num_vars <= PORTFOLIO_HEAVY_MAX_VARS {
        trace_hg_bisect_family(formula, effort_scale, limits.deadline)?;
    }

    // The ranker scores once every sibling is built, because the boosted kind
    // scores candidates against each other, and only when the cost margin
    // leaves it two or more to choose from.
    if let Some(model) = score_agg
        && let Selection::Ranked { margin } = rule
        && ranker_field(&cands, margin).is_some_and(|(_, f)| f.iter().filter(|&&e| e).count() > 1)
    {
        score_ranked_candidates(model, &inp, &mut cands, ctx.portfolio.pairwise_weighting);
    }
    let winner = with_preference(&cands, select(&cands, rule), ctx.portfolio.prefer.as_ref())?;

    let built = finish_portfolio_run(
        cands,
        winner,
        rule,
        &skipped,
        &inp,
        entry_budget_ms,
        t_build_real.elapsed(),
    )?;
    if let (Some(spec), Some(scores)) = (&built.selection.winning_spec, built.selection.scores) {
        history.record_winner(spec, scores);
    }
    Ok(built)
}

fn validate_portfolio_entry(formula: &CnfFormula, ctx: &SelectionCtx) -> Result<u32, VitriError> {
    let num_vars = formula.num_vars();
    if num_vars == 0 {
        return Err(VitriError::construction(
            "portfolio",
            crate::decompose::EMPTY_FORMULA,
        ));
    }
    // Checked before anything is built: a preference naming a candidate this
    // catalog does not have would otherwise spend the whole construction budget
    // and then quietly select on score, which is the failure the caller asked
    // for the preference to avoid.
    if let Some(prefer) = &ctx.portfolio.prefer {
        check_candidate_name(prefer.name())?;
    }
    Ok(num_vars)
}

fn build_portfolio_inputs<'a>(
    formula: &'a CnfFormula,
    reading: crate::decompose::Reading,
    ctx: &'a SelectionCtx,
    limits: &BuildLimits,
    effort_scale: f64,
    memo: &'a crate::decompose::ConversionMemo,
) -> Inputs<'a> {
    let t_build = crate::decompose::meter::now();
    let peak_mode = ctx.objective.is_peak();
    // Bounds `flowcutter-primal` (see `RunState::fc_time_cap_ms`) only under
    // projected selection; uncapped everywhere else.
    let flowcutter_cap_ms = if peak_mode {
        ctx.portfolio.flowcutter_cap_ms
    } else {
        None
    };
    Inputs {
        formula,
        seed: ctx.portfolio.seed,
        show_mask: ctx.objective.show_mask(),
        trace: ctx.portfolio.trace != TraceLevel::Off,
        flowcutter_cap_ms,
        t_build,
        deadline: limits.deadline,
        candidate_capacity: limits.candidates,
        goatd: ctx.goatd,
        effort_scale,
        rank_metric: rank_metric_for(&ctx.objective),
        reading,
        conversion_trace: ctx.conversion.trace,
        memo: Some(memo),
    }
}

fn rank_metric_for(objective: &SelectionObjective) -> crate::candidates::CandidateRankMetric {
    match objective {
        SelectionObjective::ClauseBalance => crate::candidates::CandidateRankMetric::Cost,
        SelectionObjective::PeakWidthShow(_) => {
            crate::candidates::CandidateRankMetric::PeakContextWidthShow
        }
        SelectionObjective::PeakWidthAll => {
            crate::candidates::CandidateRankMetric::PeakContextWidthAll
        }
    }
}

/// Report the candidates and the build, and publish the selected candidate.
fn finish_portfolio_run(
    mut cands: Vec<ScoredCandidate>,
    winner: Option<usize>,
    rule: Selection,
    skipped: &[&'static str],
    inp: &Inputs<'_>,
    entry_budget_ms: Option<i64>,
    elapsed: std::time::Duration,
) -> Result<VtreeArtifacts, VitriError> {
    if inp.trace {
        for (i, c) in cands.iter().enumerate() {
            let adopted = if Some(i) == winner { "1" } else { "0" };
            report_candidate(&candidate_spec(c.name, c.param), &c.stats, adopted);
        }
    }
    let num_vars = inp.formula.num_vars();
    // One line per build, whatever happened, with the skipped entries recorded in `skip`.
    diag!(
        "[portfolio] wall_ms={wall} vars={num_vars} budget_ms={budget} skip={skip}",
        wall = elapsed.as_millis(),
        budget = entry_budget_ms
            .map(|b| b.to_string())
            .unwrap_or_else(|| "-".to_string()),
        skip = if skipped.is_empty() {
            "-".to_string()
        } else {
            skipped.join(",")
        },
    );

    // The same two numbers the line above prints, as data: a caller reading a
    // result file rather than a console needs the truncation to be a field.
    let report = limits_report(skipped, elapsed);

    let Some(at) = winner else {
        return Err(VitriError::construction(
            "portfolio",
            "every candidate failed",
        ));
    };
    let candidate_set = candidate_set_for(&cands, at, inp.rank_metric, inp.candidate_capacity);
    let adopted = cands.swap_remove(at);
    // Assembled once: what the run announces as its winner is the same string
    // it publishes, so a reader of either can ask for that construction back.
    let winner = candidate_spec(adopted.name, adopted.param);
    let scores = adopted.stats;
    diag!(
        "[portfolio] selected: {winner} (metric={metric}, stddev={stddev:.2}, cost={cost:.2})",
        metric = rule.metric(),
        stddev = scores.clause_load_stddev,
        cost = scores.cost,
    );
    // The winner is named, not the `portfolio` spec that ran it — which
    // construction won is what a consumer cannot otherwise recover.
    Ok(VtreeArtifacts {
        vtree: adopted.vtree,
        selection: SelectionRecord {
            winning_spec: Some(winner),
            scores: Some(scores),
            td_meta: adopted.meta,
        },
        candidate_set,
        limits: report,
    })
}

/// The most edges, repeats included, the primal graph of a portfolio build may
/// list ([`primal_edge_count`](crate::decompose::td_parse::primal_edge_count)).
/// The edge list takes 8 bytes an edge and the graph built from it copies it,
/// so this bounds the primal view near 1.5 GiB. A clause of `k` literals lists
/// `k(k-1)/2` edges, so a few clauses of thousands of literals list more than
/// fit in memory; the incidence view lists `k` for the same clause.
pub(super) const PRIMAL_VIEW_MAX_EDGES: u64 = 1 << 26;

/// Whether entry `c`'s graph fits: false for an entry of the primal view when
/// the primal graph lists more than [`PRIMAL_VIEW_MAX_EDGES`] edges, which
/// `primal_edges` counts.
pub(super) fn view_fits(c: &CatalogEntry, primal_edges: u64) -> bool {
    let fits = c.view != Some(GraphKind::Primal) || primal_edges <= PRIMAL_VIEW_MAX_EDGES;
    if !fits {
        diag!(
            "[portfolio] {}: the primal graph lists {primal_edges} edges, over {PRIMAL_VIEW_MAX_EDGES} \u{2192} skip",
            c.name,
        );
    }
    fits
}

/// Walk the catalog in order: gate each entry, build what opens, add what it
/// offered to `run`. Returns the entries never started, in catalog order.
///
/// A deadline already passed on entry — common once a multi-component build has
/// spent its budget on earlier components — would skip the whole catalog on the
/// first iteration and fail the construction outright. A candidate that could
/// have been built is worth more than the deadline it misses, so the entry the
/// walk stopped at gets one attempt under a fixed short wall when nothing has
/// been built yet, and [`LAST_RESORT`] when that attempt builds nothing; the
/// rest are skipped either way.
fn walk_catalog(
    inp: &Inputs<'_>,
    run: &mut RunState,
    catalog: &[&'static CatalogEntry],
) -> Vec<&'static str> {
    let mut skipped: Vec<&'static str> = Vec::new();
    let mut last_attempt = false;
    let primal_edges = crate::decompose::td_parse::primal_edge_count(inp.formula);
    for (i, c) in catalog.iter().enumerate() {
        if inp.out_of_time() {
            if !run.holds_a_candidate() {
                diag!(
                    "[portfolio] deadline spent with nothing built; {} gets {LAST_ATTEMPT_MS}ms",
                    c.name,
                );
                last_attempt = true;
            } else {
                skipped.extend(catalog[i..].iter().map(|c| c.name));
                break;
            }
        }
        set_candidate_slice_bounds(inp, run, catalog.len() - i, last_attempt);
        // Where this entry's slice starts, on the construction clock: what the
        // latch below decides — whether the entries behind this one search less
        // patiently — is a decision about which tree comes out, so it is
        // measured in the work the entry does rather than in the time it took.
        let slice_start = crate::decompose::meter::now();
        let open = view_fits(c, primal_edges)
            && match c.gate {
                Gate::Always => true,
                Gate::FromInputs(gate) => gate(inp),
            };
        if open {
            let wall_start = std::time::Instant::now();
            for (index, built) in c.offer(inp, run).into_iter().enumerate() {
                // Scoring a candidate takes seconds on a large formula, so once
                // the run's wall deadline has stopped a deterministic build, one
                // is scored only while nothing is held.
                if crate::decompose::meter::past_backstop() && run.holds_a_candidate() {
                    break;
                }
                run.add(inp, c, index, built);
            }
            diag!(
                "[portfolio] entry {name} wall_ms={wall} work_ms={work}",
                name = c.name,
                wall = wall_start.elapsed().as_millis(),
                work = work_ms_since(slice_start),
            );
        }
        // One attempt is all a spent deadline buys: the entries behind it are
        // skipped, and when it built nothing while wall is left, min-fill
        // stands in.
        if last_attempt {
            skipped.extend(catalog[i + 1..].iter().map(|c| c.name));
            if !run.holds_a_candidate()
                && crate::decompose::meter::is_armed()
                && !crate::decompose::meter::past_backstop()
            {
                diag!(
                    "[portfolio] {} built nothing; falling back to {}",
                    c.name,
                    LAST_RESORT.name,
                );
                for (index, built) in LAST_RESORT.offer(inp, run).into_iter().enumerate() {
                    run.add(inp, &LAST_RESORT, index, built);
                }
            }
            break;
        }
        if run
            .cand_cap_ms
            .is_some_and(|cap| (work_ms_since(slice_start) as i64) > cap)
        {
            run.behind_schedule = true;
        }
    }
    skipped
}

fn set_candidate_slice_bounds(
    inp: &Inputs<'_>,
    run: &mut RunState,
    remaining_entries: usize,
    last_attempt: bool,
) {
    if last_attempt {
        run.cand_cap_ms = Some(LAST_ATTEMPT_MS);
        run.cand_wall_ms = Some(LAST_ATTEMPT_MS);
        // The regime where finishing beats searching, which is what this
        // attempt is: the wall is the whole budget it has.
        run.behind_schedule = true;
    } else {
        run.cand_cap_ms = inp.fair_share_ms(remaining_entries);
        // The hard bound: whatever is still left of the whole construction
        // budget. `out_of_time` above has already ruled out a non-positive
        // one.
        run.cand_wall_ms = inp.remaining_ms().map(|r| r.max(1));
    }
}

/// The caller's preference over the `selected` candidate: the first candidate
/// whose published spec the preference names, which for the first tree an
/// entry offers is the bare family name. A preference that did not build
/// leaves `selected`, unless it was required.
fn with_preference(
    cands: &[ScoredCandidate],
    selected: Option<usize>,
    prefer: Option<&super::CandidatePreference>,
) -> Result<Option<usize>, VitriError> {
    let Some(prefer) = prefer else {
        return Ok(selected);
    };
    if let Some(at) = cands
        .iter()
        .position(|c| prefer.name() == candidate_spec(c.name, c.param))
    {
        return Ok(Some(at));
    }
    if prefer.is_required() {
        return Err(VitriError::construction(
            "portfolio",
            format!(
                "the required candidate {} did not build over this formula",
                prefer.name()
            ),
        ));
    }
    diag!(
        "[portfolio] preferred candidate {} did not build; selecting on score",
        prefer.name(),
    );
    Ok(selected)
}

/// Every candidate's ranker score: the linear kind's own, or the boosted
/// kind's mean over a round robin against every other built candidate.
fn score_ranked_candidates(
    model: &crate::score::agg::AggModel,
    inp: &Inputs<'_>,
    cands: &mut [ScoredCandidate],
    weighting: super::PairwiseWeighting,
) {
    use crate::score::agg::AggScore;
    let scores: Vec<AggScore> = cands
        .iter()
        .map(|c| {
            crate::score::agg::agg_score(&c.vtree, inp.formula, model, inp.show_mask)
                .expect(crate::score::BUILT_FROM_THIS_FORMULA)
                .1
        })
        .collect();
    if !model.is_pairwise() {
        for (c, s) in cands.iter_mut().zip(scores) {
            c.agg = Some(s);
        }
        return;
    }
    let inputs: Vec<&[f64]> = scores
        .iter()
        .map(|s| match s {
            AggScore::Inputs(v) => v.as_slice(),
            AggScore::Scalar(_) => unreachable!("the boosted ranker returns its inputs"),
        })
        .collect();
    let families = match weighting {
        super::PairwiseWeighting::Candidate => None,
        super::PairwiseWeighting::Family => Some(cands.iter().map(|c| c.name).collect::<Vec<_>>()),
    };
    let scores = crate::score::agg::round_robin(model, &inputs, families.as_deref());
    for (c, s) in cands.iter_mut().zip(scores) {
        c.agg = Some(AggScore::Scalar(s));
    }
}

/// The candidates this run publishes beside its winner, deduplicated and
/// ranked by `rank_metric`, or an empty set when the caller asked for one
/// candidate or nothing was built.
///
/// Every number here was already computed by [`RunState::add`], so this is one
/// pass over vtrees the run already holds: nothing is rebuilt or rescored.
fn candidate_set_for(
    cands: &[ScoredCandidate],
    winner: usize,
    rank_metric: crate::candidates::CandidateRankMetric,
    candidate_capacity: usize,
) -> CandidateSet {
    let winner = &cands[winner].vtree;
    if candidate_capacity <= 1 {
        return CandidateSet::default();
    }
    let scored: Vec<crate::candidates::ScoredVtree> = cands
        .iter()
        .map(|c| crate::candidates::ScoredVtree {
            built_by: candidate_spec(c.name, c.param),
            vtree: Arc::clone(&c.vtree),
            scores: c.stats,
        })
        .collect();
    crate::candidates::from_scored(scored, winner, rank_metric, candidate_capacity)
}

/// Build and score the hypergraph-bisect family at five imbalance points, for
/// the trace alone: these lines report what a recursive bisection would have
/// scored beside the catalog's candidates, and nothing here can reach the
/// selection.
fn trace_hg_bisect_family(
    formula: &CnfFormula,
    effort_scale: f64,
    deadline: Option<std::time::Instant>,
) -> Result<(), VitriError> {
    for &imb in &[0.03_f64, 0.10, 0.20, 0.30, 0.40] {
        let dials = crate::decompose::BisectDials {
            imbalance: imb,
            base_seed: 0,
            deadline,
        };
        if let Ok(v) = crate::decompose::multilevel_hg_bisect::vtree_from_hg_bisect(
            formula,
            dials,
            effort_scale,
        ) {
            // Scored exactly as a realized candidate is, through the one owner:
            // a trace line that disagreed with the selector would be reporting
            // a different run than the one that happened. No show mask.
            let scores = VtreeScores::compute(&v, formula, None)?;
            let param = format!("imbalance={imb:.2}");
            report_candidate(
                &candidate_spec("hypergraph-bisect", Some(&param)),
                &scores,
                "-",
            );
        }
    }
    Ok(())
}

/// The trace's one line per candidate. `adopted` is `1` for the selected
/// candidate, `0` for the rest, and `-` for a tree built for the trace alone.
fn report_candidate(spec: &str, s: &VtreeScores, adopted: &str) {
    diag!(
        "[portfolio] cand {spec:18} stddev={:8.2} peak_ctx={:5} peak_context_width_show={:>5} cost={:.2} mcl={} adopted={adopted}",
        s.clause_load_stddev,
        s.peak_context_width_all,
        s.peak_context_width_show
            .map_or_else(|| "-".to_string(), |w| w.to_string()),
        s.cost,
        s.max_clause_load,
    );
}
