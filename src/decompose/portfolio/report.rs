//! What a build reports: the trace's candidate lines, the build's own lines,
//! and the artifacts it publishes for its winner.

use crate::candidates::CandidateSet;
use crate::diagnostics::diag;
use crate::error::VitriError;
use crate::score::VtreeScores;
use crate::spec::{SelectionRecord, VtreeArtifacts};
use std::sync::Arc;

use super::catalog::{Inputs, ScoredCandidate, candidate_spec};
use super::select::Selection;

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

/// Report the candidates and the build, and publish the selected candidate.
pub(super) fn finish_portfolio_run(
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
