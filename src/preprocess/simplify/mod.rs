//! Unified simplification: preprocessing + equivalence reduction + optional DVE.
//!
//! Reduces a CNF formula through progressive stages:
//!
//! ```text
//!   original ──→ preprocessed ──→ stripped ──→ equiv_reduced ──→ dve_reduced
//!                (CaDiCaL)        (backbone)   (SCC equivs)      (SAT-based, mc only)
//! ```
//!
//! `reduced_formula()` returns the most reduced stage available; that is what both
//! vtree construction and the output bundle use.
//! - **Expansion**: `equiv_reduced.mapping` for equivalences, `stripped` for backbone/dead vars.
//!   DVE-eliminated variables are NOT re-introduced — model count is adjusted by `2^dve_free`.

use crate::cnf::VarId;
use crate::cnf::{Clause, CnfFormula, Literal};
use crate::diagnostics::diag;

use super::equivalence::EquivMapping;
use super::gates;
use super::renumber::Renumber;

mod config;
mod record;
mod strip;
pub(crate) use config::*;
pub(crate) use record::*;
// Every item in `strip` is `pub(super)`, reached from this module and its own
// tests and nowhere else, so this import carries no re-export.
use strip::*;

/// Every layer a preprocessing run produces before DVE.
///
/// The two runs below return what they produced instead of filling in a
/// half-built [`SimplifiedFormula`], so the struct is assembled once, from
/// values — no field of it exists in a state a later stage still has to
/// repair.
#[derive(Default)]
struct Layers {
    /// The last stage's output; `None` when no prefix ran.
    formula: Option<CnfFormula>,
    stripped: Option<VariableStripping>,
    equiv_reduced: Option<EquivReduction>,
    telemetry: SimplifyTelemetry,
}

fn preprocess_and_reduce(
    formula: &CnfFormula,
    config: &SimplifyConfig,
    meter: &mut super::meter::PreprocessMeter,
) -> Layers {
    let Some((pipeline, strip_backbone, telemetry)) = run_prefix_pipeline(formula, config, meter)
    else {
        return Layers::default();
    };

    diag!(
        "[simplify] {} clauses removed, {} literals shortened, {} forced vars",
        pipeline.stats.eliminated_clauses,
        pipeline.stats.shortened_literals,
        pipeline.stats.forced_vars,
    );

    let mut formula = pipeline.formula;
    let mut layers = Layers {
        telemetry,
        ..Layers::default()
    };

    let mut mapping = pipeline.mapping;
    if strip_backbone && let Some((stripped, bb_reduction)) = strip_backbone_vars(&formula) {
        // Removing forced vars keeps them out of the primal graph used for tree
        // decomposition. This belongs only to the prefix that actually proved
        // a backbone.
        diag!(
            "[backbone-stripping] {} → {} vars ({} forced removed)",
            formula.num_vars(),
            stripped.num_vars(),
            bb_reduction.backbone.len(),
        );
        mapping = mapping.and_then(|m| m.remap_for_stripped(&bb_reduction));
        formula = stripped;
        layers.stripped = Some(bb_reduction);
    }

    // Everything after the selected prefix converges here: one equivalence
    // reduction, then the shared gate/DVE tail below. Past the run's deadline
    // the reduction is skipped like the passes before it: the formula is
    // equivalent without it.
    if let Some((reduced, equiv)) = apply_equiv_reduction(
        &formula,
        mapping,
        config.stages.reduce_equivalences && !meter.past_backstop(),
    ) {
        formula = reduced;
        layers.equiv_reduced = Some(equiv);
    }

    layers.formula = Some(formula);
    layers
}

fn run_prefix_pipeline(
    formula: &CnfFormula,
    config: &SimplifyConfig,
    meter: &mut super::meter::PreprocessMeter,
) -> Option<(super::PipelineOutput, bool, SimplifyTelemetry)> {
    use std::time::Duration;

    match config.prefix {
        SimplifyPrefix::Disabled => None,
        SimplifyPrefix::EqIter => Some((
            super::pipelines::preprocess_eq_iter_with_mapping_and_meter(
                formula,
                config.deadline,
                meter,
            ),
            false,
            SimplifyTelemetry::default(),
        )),
        SimplifyPrefix::Backbone {
            budget_ms,
            equivalence_budget_ms,
        } => {
            let pipeline = super::backbone_pipeline::preprocess_backbone_eq_iter_with_meter(
                formula,
                Duration::from_millis(budget_ms),
                equivalence_budget_ms.map(Duration::from_millis),
                config.deadline,
                meter,
            );
            let measured = pipeline.backbone.unwrap_or_default();
            Some((
                pipeline,
                true,
                SimplifyTelemetry {
                    backbone_ms: measured.backbone_ms,
                    equivalence_ms: measured.equivalence_ms,
                    backbone_found: measured.backbone_found,
                    backbone_probes: measured.backbone_probes,
                    ..SimplifyTelemetry::default()
                },
            ))
        }
    }
}

pub(crate) fn simplify(formula: &CnfFormula, config: &SimplifyConfig) -> SimplifiedFormula {
    let started = std::time::Instant::now();
    let mut meter = super::meter::PreprocessMeter::new(config.clock).with_backstop(config.deadline);
    let layers = preprocess_and_reduce(formula, config, &mut meter);

    let mut result = SimplifiedFormula {
        original_num_vars: formula.num_vars(),
        reduced: layers.formula.unwrap_or_else(|| formula.clone()),
        equiv_reduced: layers.equiv_reduced,
        dve_reduced: None,
        stripped: layers.stripped,
        telemetry: layers.telemetry,
        decision_trace: None,
    };

    // DVE reduces `reduced_formula()`, so unlike the layers above it is stated
    // over the assembled result rather than over the input formula.
    if let Some(dve_budget) = config.stages.dve
        && !result.reduced_formula().is_refuted()
        && result.reduced_formula().num_vars() > 0
    {
        let dve = run_dve(config, dve_budget, &result, &mut meter);
        result.telemetry.dve_ms = Some(dve.elapsed_ms);
        if let Some((formula, mut reduction)) = dve.reduction {
            let pre_dve = std::mem::replace(&mut result.reduced, formula);
            reduction.pre_dve = config.revertible_dve.then_some(pre_dve);
            result.dve_reduced = Some(reduction);
        }
    }

    result.telemetry.total_ms = started.elapsed().as_millis() as u64;
    result.decision_trace = meter.into_trace();
    result
}

/// One attempted DVE phase: its kept reduction and the formula it left, if
/// any, and its elapsed time whether or not the keep gate retained it.
struct DveAttempt {
    reduction: Option<(CnfFormula, DveReduction)>,
    elapsed_ms: u64,
}

/// When a DVE pass has eliminated enough to be worth the renumber and the
/// recompile it forces downstream: either this many variables outright, or this
/// fraction of the ones it was given. The two together are what keeps the guard
/// from rejecting a good pass over a small formula and from accepting a
/// handful of eliminations out of a million variables.
const DVE_KEEP_MIN_VARS: usize = 3;
const DVE_KEEP_MIN_FRACTION: f64 = 0.05;

/// The DVE layer over the current `reduced_formula()`, or `None` when the pass
/// eliminated too little to be worth the renumber and recompile.
///
/// When gates are enabled, syntactic gate detection runs first (on the unmodified
/// CNF) and the set of gate output variables is fed into DVE as "known defined".
/// DVE then bypasses the expensive SAT definability probe for those vars and
/// eliminates them via resolution directly. The clause structure is preserved
/// (no gate pre-resolution), which helps DVE find further
/// defined vars that depend on the original structural cues.
///
/// Whether the pass eliminated enough to keep is [`DVE_KEEP_MIN_VARS`] and
/// [`DVE_KEEP_MIN_FRACTION`].
fn run_dve(
    config: &SimplifyConfig,
    budget: DveBudget,
    result: &SimplifiedFormula,
    meter: &mut super::meter::PreprocessMeter,
) -> DveAttempt {
    let dve_input = result.reduced_formula();
    let known_defined = detect_dve_known_defined(dve_input, config.stages.gates);

    // FREEZE-AND-KEEP (weighted DVE): `config.frozen_vars` holds ORIGINAL
    // VarId indices that must not be eliminated (unequal-weight vars whose
    // contribution is gate-value-dependent and thus non-scalar).
    let frozen_local = result.frozen_in_dve_space(&config.frozen_vars, dve_input.num_vars());

    let mut dve = super::dve::preprocess_dve_with_meter(
        dve_input,
        super::dve::DveConfig {
            max_rounds: budget.rounds,
            time_limit_ms: budget.budget_ms,
            keep_original_vars: false,
            known_defined: &known_defined,
            frozen: &frozen_local,
            frozen_equiv: super::dve::FrozenEquiv::Ignore,
        },
        meter,
    );
    super::dve::post_dve_strengthen_with_meter(
        &mut dve,
        &frozen_local,
        config.stages.gates.then_some(&known_defined),
        meter,
    );
    let elapsed_ms = dve.elapsed_ms;
    let total_elim = dve.total_eliminated();
    let meaningful = dve.formula.is_refuted()
        || total_elim >= DVE_KEEP_MIN_VARS
        || total_elim as f64 / dve_input.num_vars().max(1) as f64 >= DVE_KEEP_MIN_FRACTION;

    if !meaningful {
        return DveAttempt {
            reduction: None,
            elapsed_ms,
        };
    }

    // `None` means the pass renumbered nothing, hence eliminated nothing —
    // which contradicts `meaningful` and so cannot occur here — but the
    // identity is what that case MEANS, making it the correct fallback.
    let renumbering = dve
        .renumbering
        .unwrap_or_else(|| Renumber::keeping(dve_input.num_vars() as usize, |_| true));
    debug_assert_eq!(
        renumbering.num_old_vars(),
        dve_input.num_vars() as usize,
        "the DVE renumbering must be stated over the space DVE was given",
    );
    DveAttempt {
        reduction: Some((
            dve.formula.into_owned(),
            DveReduction {
                pre_dve: None,
                renumbering,
                fates: dve.fates,
            },
        )),
        elapsed_ms,
    }
}

fn detect_dve_known_defined(
    dve_input: &CnfFormula,
    gates_enabled: bool,
) -> rustc_hash::FxHashSet<VarId> {
    if !gates_enabled {
        return rustc_hash::FxHashSet::default();
    }
    let mapping = gates::detect_gates(dve_input.clauses(), dve_input.num_vars());
    if mapping.is_empty() {
        return rustc_hash::FxHashSet::default();
    }
    let by_type: Vec<String> = gates::GateType::ALL
        .iter()
        .map(|(kind, name)| {
            let n = mapping
                .gates
                .iter()
                .filter(|g| g.gate_type == *kind)
                .count();
            format!("{n} {name}")
        })
        .collect();
    diag!(
        "[gate-detection] {} defined outputs ({}) — fed as DVE short-circuits",
        mapping.num_eliminated(),
        by_type.join(", "),
    );
    mapping.eliminated
}

#[cfg(test)]
mod tests;
