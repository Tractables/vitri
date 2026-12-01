//! The learned tree, offered after each build against the tree that build
//! chose, within the run's allowance ([`RunConfig::model_order_percent`]).

use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::cnf::CnfFormula;
use crate::config::RunConfig;
use crate::decompose::{PortfolioBuildHistory, model_order};
use crate::spec::{SelectionRecord, VtreeArtifacts};

/// What [`SelectionRecord::winning_spec`] says of a learned tree.
pub(crate) const MODEL_ORDER: &str = "model-order";

/// The learned trees' allowance for one construction, and what they did
/// with it.
pub(crate) struct Learned<'a> {
    config: &'a RunConfig,
    /// `percent` of the run's budget; what clones of `config` have spent
    /// ([`RunConfig::model_order_spent`]) comes out of it.
    whole: Duration,
    /// Construction's: no learned tree is built past it.
    deadline: Option<Instant>,
    /// Wall spent on the learned trees built so far, `None` before one is.
    built_ms: Cell<Option<u64>>,
    taken: Cell<bool>,
}

impl<'a> Learned<'a> {
    /// `percent` of `config`'s budget, or `None` when it has none.
    pub(super) fn new(
        config: &'a RunConfig,
        percent: u32,
        deadline: Option<Instant>,
    ) -> Option<Self> {
        // The config is anchored, so a run with a deadline has a budget too.
        let budget_ms = config.budget_ms?;
        Some(Learned {
            config,
            whole: Duration::from_millis(budget_ms.saturating_mul(u64::from(percent)) / 100),
            deadline,
            built_ms: Cell::new(None),
            taken: Cell::new(false),
        })
    }

    /// Offer the learned tree of `formula`, which has `clauses` of the
    /// `clauses_left` clauses still to be built over, against `artifacts`'
    /// tree, and put it there when [`model_order::challenge`] takes it. Its
    /// share is that fraction of what is left of the allowance, the split
    /// construction's deadline gets too, and no more than is left before that
    /// deadline. Formulas of [`model_order::MIN_VARS`] variables or fewer are
    /// not offered one.
    pub(super) fn offer(
        &self,
        what: &str,
        formula: &CnfFormula,
        clauses: usize,
        clauses_left: usize,
        artifacts: &mut VtreeArtifacts,
    ) {
        if formula.num_vars() <= model_order::MIN_VARS {
            return;
        }
        let left = self
            .whole
            .saturating_sub(self.config.model_order_spent.get());
        let share = left
            .mul_f64(clauses as f64 / clauses_left.max(1) as f64)
            .min(
                self.deadline
                    .map_or(Duration::MAX, crate::budget::remaining),
            );
        let started = Instant::now();
        let Some(verdict) =
            model_order::challenge(what, formula, &artifacts.vtree, share, self.config)
        else {
            return;
        };
        let ms = started.elapsed().as_millis() as u64;
        self.built_ms
            .set(Some(self.built_ms.get().unwrap_or(0) + ms));
        if let Some(tree) = verdict.tree {
            artifacts.vtree = Arc::new(tree);
            artifacts.selection = SelectionRecord {
                winning_spec: Some(MODEL_ORDER.to_string()),
                scores: None,
                td_meta: None,
            };
            self.taken.set(true);
        }
    }

    /// Tell `history` what the learned trees took and how long they took,
    /// when any was built. Called once the construction is done, after every
    /// portfolio build has recorded its winner, so a learned tree taken on any
    /// component names the whole build.
    pub(super) fn record(&self, history: &PortfolioBuildHistory) {
        if let Some(ms) = self.built_ms.get() {
            history.record_learned(ms, self.taken.get().then_some(MODEL_ORDER));
        }
    }
}
