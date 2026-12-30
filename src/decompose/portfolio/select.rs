//! Selection: which of the built candidates a build adopts, by the rule
//! fixed before anything was built.

use crate::decompose::SelectionCtx;
use crate::decompose::best::{Rule, choose};
use crate::diagnostics::diag;
use crate::error::VitriError;
use crate::spec::Part;
use std::sync::Arc;

use super::catalog::{Inputs, ScoredCandidate, candidate_spec};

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
    pub(super) fn metric(self) -> &'static str {
        match self {
            Selection::Cost => "cost",
            Selection::Ranked { .. } => "agg",
            Selection::PeakBand { .. } => "peak-width",
        }
    }
}

/// The position of the candidate `rule` selects, `None` when there is none.
/// `part` names the part of the formula in the line the ranker reports.
pub(super) fn select(cands: &[ScoredCandidate], rule: Selection, part: Part) -> Option<usize> {
    match rule {
        Selection::Cost => greedy_index(cands.iter().map(|c| c.stats.cost)),
        Selection::Ranked { margin } => select_agg(cands, margin, part),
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
pub(super) fn ranker_field(
    cands: &[ScoredCandidate],
    margin: Option<f64>,
) -> Option<(usize, Vec<bool>)> {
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
pub(super) fn select_agg(
    cands: &[ScoredCandidate],
    margin: Option<f64>,
    part: Part,
) -> Option<usize> {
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
        "[agg-pick] {part} picked {pspec} agg={pagg} cost={pcost:.6} \
         margin={margin} eligible={k}/{n} ; cost pick {cspec} agg={cagg} cost={ccost:.6}",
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

/// The ranker this build selects with, and the cost margin that bounds the
/// field it selects from.
///
/// Read before anything is built: a model the caller asked for and this crate
/// cannot load stops the run here, rather than after a whole catalog has been
/// spent. [`Ranker::Off`](crate::score::Ranker) leaves both unread and selects
/// on the cost. Projected selection minimizes a different quantity, so it
/// leaves a loaded ranker unused rather than pay its pass on every candidate
/// for nothing, and says so. See [`crate::score::agg`].
pub(super) fn ranker_for(
    ctx: &SelectionCtx,
    peak_mode: bool,
    part: Part,
) -> Result<(Option<Arc<crate::score::agg::AggModel>>, Option<f64>), VitriError> {
    let loaded = crate::score::agg::load(&ctx.portfolio.ranker)?;
    let margin = if loaded.is_some() {
        ctx.portfolio.margin
    } else {
        None
    };
    if peak_mode && loaded.is_some() {
        diag!("[agg-pick] {part} projected selection; the ranker does not decide this component",);
    }
    Ok((loaded, margin))
}

/// Every candidate's ranker score: the linear kind's own, or the boosted
/// kind's mean over a round robin against every other built candidate.
pub(super) fn score_ranked_candidates(
    model: &crate::score::agg::AggModel,
    inp: &Inputs<'_>,
    cands: &mut [ScoredCandidate],
) {
    use crate::score::agg::AggScore;
    let owned_index;
    let index = if let Some(shared) = inp.memo.and_then(|m| m.costs.formula_index(inp.formula)) {
        Some(shared)
    } else if cands.len() > 1 {
        owned_index = crate::score::FormulaIndex::new(inp.formula);
        Some(&owned_index)
    } else {
        None
    };
    let scores: Vec<AggScore> = cands
        .iter()
        .map(|c| {
            crate::score::agg::agg_score(&c.vtree, inp.formula, model, index)
                .expect(crate::score::BUILT_FROM_THIS_FORMULA)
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
    let scores = crate::score::agg::round_robin(model, &inputs);
    for (c, s) in cands.iter_mut().zip(scores) {
        c.agg = Some(AggScore::Scalar(s));
    }
}
