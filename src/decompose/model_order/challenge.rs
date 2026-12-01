//! The learned tree of one formula against the tree it would replace, within a
//! share of the run's allowance.

use std::time::Duration;

use super::{Prior, Verdict, allowance, may_fit, pick, prior};
use crate::cnf::CnfFormula;
use crate::config::{PreprocessClock, RunConfig};
use crate::decompose::meter;
use crate::diagnostics::diag;
use crate::preprocess::allowance::Allowance;
use crate::vtree::Vtree;

/// The pick's verdict on the learned tree of `formula` against `incumbent`,
/// built within `share` cut by [`allowance`], or `None` when none was built.
/// What it spends goes on `config`'s [`RunConfig::model_order_spent`].
///
/// Under a deterministic construction budget the build is measured in charged
/// work, solver work and readings, and charged to the construction meter like
/// the portfolio's entries.
pub(crate) fn challenge(
    what: &str,
    formula: &CnfFormula,
    incumbent: &Vtree,
    share: Duration,
    config: &RunConfig,
) -> Option<Verdict> {
    if !may_fit(formula, share) {
        diag!(
            "[model-order] {what}: {} variables, {} clauses: not built, too large for its share",
            formula.num_vars(),
            formula.clauses().len(),
        );
        return None;
    }
    let prior = prior(formula, incumbent);
    let Some(plan) = allowance(formula, &prior, share) else {
        diag!(
            "[model-order] {what}: {}: not built",
            described(formula, &prior)
        );
        return None;
    };
    let metered = meter::is_armed();
    let clock = if metered {
        PreprocessClock::Deterministic {
            configured_wall_ms: None,
        }
    } else {
        config.preprocess_clock
    };
    let verdict = pick(
        formula,
        incumbent,
        plan.draw,
        plan.repairs,
        &Allowance::of_run(clock, plan.nominal, plan.nominal, config.deadline),
    );
    config.model_order_spent.add(verdict.spent);
    if metered {
        let ms = verdict.spent.as_secs_f64() * 1000.0;
        meter::charge((ms * meter::UNITS_PER_MS as f64) as u64);
    }
    report(
        what,
        &format!("{}, draws of {}", described(formula, &prior), plan.draw),
        &verdict,
    );
    Some(verdict)
}

/// The formula's size and its portfolio tree's [`Prior`], as the report lines
/// give them.
fn described(formula: &CnfFormula, prior: &Prior) -> String {
    format!(
        "{} variables, {} clauses, portfolio s0 {:.3} W {}",
        formula.num_vars(),
        formula.clauses().len(),
        prior.s_bound,
        prior.width,
    )
}

/// One line per formula the pick built for: the verdict, what it spent, and
/// where the build's time and work went ([`Stages`](super::Stages)).
fn report(what: &str, described: &str, verdict: &Verdict) {
    let spent = verdict.spent.as_millis();
    let stages = &verdict.stages;
    match verdict.figures {
        None => diag!(
            "[model-order] {what}: {described}, {} ({spent} ms); stages {stages}",
            if stages.stopped {
                "stopped: the blend tree is too far behind"
            } else {
                "no learned tree within its allowance"
            },
        ),
        Some((mine, theirs)) => diag!(
            "[model-order] {what}: {described}, learned s {:.3} Omega {}, portfolio s {:.3} \
             Omega {}: {} ({spent} ms); stages {stages}",
            mine.s,
            mine.omega,
            theirs.s,
            theirs.omega,
            if verdict.tree.is_some() {
                "learned"
            } else {
                "portfolio"
            },
        ),
    }
}
