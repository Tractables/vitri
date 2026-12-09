//! The portfolio driver: run the catalog, select a winner, publish the result.
//!
//! A construction budget that leaves nothing built is a hard error. A budget
//! already spent when the walk starts is not that case: min-fill builds a tree
//! in place of the catalog, and only a budget under which that also produces
//! nothing reaches `Err(VitriError::construction(..))`.
//!
//! **Determinism:** under a
//! [`ConstructionBudget::Deterministic`](crate::config::ConstructionBudget)
//! budget every gate here reads the clock that construction work drives
//! ([`crate::decompose::meter`]) rather than the wall: which entries are
//! attempted, what each is scheduled, and whether one overran. The same
//! formula at the same unit budget therefore considers the same candidates in
//! the same order and
//! selects the same vtree on every machine.
//!
//! Under a wall-clock budget (`BuildLimits::deadline`) those same gates read
//! the wall, and a build that overruns skips what is left and tightens the
//! FlowCutter searches behind it. Every entry is additionally bounded at the
//! time left when it starts, as a
//! [`WallCapMode::BoundOnly`](crate::decompose::WallCapMode) bound, so a build
//! that finishes construction inside its budget still selects the same vtree.

use crate::cnf::CnfFormula;
use crate::decompose::{BuildLimits, SelectionCtx, SelectionObjective, TraceLevel};
use crate::error::VitriError;
use crate::spec::{Part, VtreeArtifacts};

use super::catalog::{Inputs, RunState, catalog_with_knobs, walk_order};
use super::report::finish_portfolio_run;
use super::select::{Selection, ranker_field, ranker_for, score_ranked_candidates, select};
use super::walk::{flowcutter_effort, walk_catalog};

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
    part: Part,
) -> Result<VtreeArtifacts, VitriError> {
    let num_vars = formula.num_vars();
    if num_vars == 0 {
        return Err(VitriError::construction(
            "portfolio",
            crate::decompose::EMPTY_FORMULA,
        ));
    }

    let effort_scale = crate::budget::vtree_effort_scale(limits.budget_ms);
    let (reduced_steps, iters) = flowcutter_effort(effort_scale);

    // A MEASUREMENT: it backs the wall this build reports when it is done.
    let t_build_real = std::time::Instant::now();
    let peak_mode = ctx.objective.is_peak();

    let (loaded_agg, agg_margin) = ranker_for(ctx, peak_mode, part)?;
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

    // The ranker scores once every sibling is built, because the boosted kind
    // scores candidates against each other, and only when the cost margin
    // leaves it two or more to choose from.
    if let Some(model) = score_agg
        && let Selection::Ranked { margin } = rule
        && ranker_field(&cands, margin).is_some_and(|(_, f)| f.iter().filter(|&&e| e).count() > 1)
    {
        score_ranked_candidates(model, &inp, &mut cands);
    }
    let winner = select(&cands, rule, part);

    finish_portfolio_run(
        cands,
        winner,
        rule,
        &skipped,
        &inp,
        entry_budget_ms,
        t_build_real.elapsed(),
    )
}

fn build_portfolio_inputs<'a>(
    formula: &'a CnfFormula,
    reading: crate::decompose::Reading,
    ctx: &'a SelectionCtx,
    limits: &BuildLimits,
    effort_scale: f64,
    memo: &'a crate::decompose::ConversionMemo,
) -> Inputs<'a> {
    Inputs {
        formula,
        seed: ctx.portfolio.seed,
        show_mask: ctx.objective.show_mask(),
        trace: ctx.portfolio.trace != TraceLevel::Off,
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
