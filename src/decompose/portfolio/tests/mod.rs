//! Beside the module: these reach the portfolio's private run state and its
//! candidate catalog.

mod candidate;
mod driver;
mod ranker;
mod skip;

use crate::candidates::CandidateRankMetric;
use crate::cnf::CnfFormula;
use crate::decompose::portfolio::catalog::Inputs;
use crate::decompose::{BuildLimits, Reading, SelectionCtx};

/// What one portfolio build is handed: the formula, the knobs the run was
/// configured with, and the limits it runs under. `flowcutter_cap_ms` is the
/// one field neither of those carries, so a test gating on the cap passes it.
///
/// The driver assembles the same struct from the same three sources, so a test
/// that built its own would be pinning a build no run performs.
fn inputs<'a>(
    formula: &'a CnfFormula,
    ctx: &SelectionCtx,
    limits: &BuildLimits,
    flowcutter_cap_ms: Option<i64>,
) -> Inputs<'a> {
    Inputs {
        formula,
        seed: ctx.portfolio.seed,
        show_mask: None,
        trace: false,
        flowcutter_cap_ms,
        t_build: std::time::Instant::now(),
        deadline: None,
        candidate_capacity: limits.candidates,
        goatd: ctx.goatd,
        rank_metric: CandidateRankMetric::Cost,
        memo: None,
        effort_scale: crate::budget::vtree_effort_scale(limits.budget_ms),
        reading: Reading::default(),
        conversion_trace: false,
        score_agg: None,
    }
}
