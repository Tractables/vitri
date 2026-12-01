//! The learned tree's allowance ([`RunConfig::model_order_percent`]), shared
//! out among the components.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{VtreeBuild, graft_with_free_vars, local_view};
use crate::cnf::CnfFormula;
use crate::config::RunConfig;
use crate::decompose::{PortfolioBuildHistory, model_order};
use crate::spec::SelectionRecord;

/// What [`SelectionRecord::winning_spec`] says of a learned tree.
pub(crate) const MODEL_ORDER: &str = "model-order";

/// Give each component of `built`, a build over `formula`, the learned tree
/// where [`model_order::challenge`] takes it over the portfolio's, whether
/// that tree was built, cached or forced. The allowance, `percent` of the
/// run's budget less what clones of `config` have spent
/// ([`RunConfig::model_order_spent`]), is shared out in turn: each component
/// the challenge considers gets the share of what is left that its clauses are
/// of those components' clauses left. No share is more than what is left
/// before `deadline`, construction's.
///
/// When a learned tree was built, `history` gets its wall time and, when it
/// replaced a portfolio tree, the learned tree as the winner
/// ([`PortfolioBuildHistory::last_winning_spec`]).
pub(super) fn replace_with_learned(
    formula: &CnfFormula,
    built: &mut VtreeBuild,
    config: &RunConfig,
    percent: u32,
    deadline: Option<Instant>,
    history: &PortfolioBuildHistory,
) {
    // The config is anchored, so a run with a deadline has a budget too.
    let Some(budget_ms) = config.budget_ms else {
        return;
    };
    let started = Instant::now();
    let record = |built_any: bool, took: bool| {
        if built_any {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            history.record_learned(elapsed_ms, took.then_some(MODEL_ORDER));
        }
    };
    let whole = Duration::from_millis(budget_ms.saturating_mul(u64::from(percent)) / 100);
    let mut left = whole.saturating_sub(config.model_order_spent.get());
    let construction_left = || deadline.map_or(Duration::MAX, crate::budget::remaining);
    let Some(comps) = built.components.as_mut() else {
        if formula.num_vars() <= model_order::MIN_VARS {
            return;
        }
        let share = left.min(construction_left());
        let Some(verdict) =
            model_order::challenge("whole formula", formula, &built.vtree, share, config)
        else {
            return;
        };
        let took = verdict.tree.is_some();
        if let Some(tree) = verdict.tree {
            built.vtree = Arc::new(tree);
            built.selections[0] = learned_record();
        }
        record(true, took);
        return;
    };
    let eligible: Vec<bool> = comps
        .iter()
        .map(|cv| cv.local_to_outer.len() > model_order::MIN_VARS as usize)
        .collect();
    let mut clauses_left: usize = comps
        .iter()
        .zip(&eligible)
        .filter(|&(_, &e)| e)
        .map(|(cv, _)| cv.clause_indices.len())
        .sum();
    let mut took = false;
    let mut built_any = false;
    for (index, cv) in comps.iter_mut().enumerate() {
        if !eligible[index] {
            continue;
        }
        let local = local_view(formula, &cv.clause_indices, None).formula;
        let share = left
            .mul_f64(cv.clause_indices.len() as f64 / clauses_left.max(1) as f64)
            .min(construction_left());
        clauses_left -= cv.clause_indices.len();
        let before = config.model_order_spent.get();
        let verdict = model_order::challenge(
            &format!("component {index}"),
            &local,
            &cv.vtree,
            share,
            config,
        );
        left = left.saturating_sub(config.model_order_spent.get().saturating_sub(before));
        built_any |= verdict.is_some();
        if let Some(tree) = verdict.and_then(|v| v.tree) {
            cv.vtree = Arc::new(tree);
            built.selections[index] = learned_record();
            took = true;
        }
    }
    if took {
        let mut in_component = vec![false; formula.num_vars() as usize];
        for cv in comps.iter() {
            for v in &cv.local_to_outer {
                in_component[v.idx()] = true;
            }
        }
        built.vtree = graft_with_free_vars(comps, &in_component, formula.num_vars());
    }
    record(built_any, took);
}

fn learned_record() -> SelectionRecord {
    SelectionRecord {
        winning_spec: Some(MODEL_ORDER.to_string()),
        scores: None,
        td_meta: None,
    }
}
