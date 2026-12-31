//! Backbone-enhanced iterative equivalence preprocessing pipeline.
//!
//! Parity elimination + Tarjan pass + unified `Probe` pass + the eq_iter
//! pipeline, composed on the shared pipeline driver; this file owns the
//! `Probe` pass body ([`probe_pass`]) and the backbone-level wrapper
//! ([`preprocess_backbone_eq_iter_with_meter`]) that names the
//! `[Tarjan, Probe]` list and chains the eq_iter wrapper. The pipeline the
//! wrapper expresses:
//! 0. Elimination over GF(2), if the formula is made of XORs (free) — [`parity`]
//! 1. Tarjan SCC on original formula (free) — the shared [`Pass::Tarjan`]
//! 2. SAT-based backbone probing on Tarjan-reduced formula (budgeted) — Probe
//! 3. Inject backbone units + unit propagation (free) — Probe
//! 4. Tarjan SCC again (free) — catch equivs from new binary clauses — Probe
//! 5. SAT-based equivalence probing for leftovers (remaining budget) — Probe
//! 6. CaDiCaL simplify + final Tarjan (existing eq_iter wrapper)

use super::PipelineOutput;
use super::cadical_ffi::note_solver_unavailable;
use super::equivalence;
use super::parity;
use super::pipelines::{ClauseCounts, Pass, PassResult, diff_stats, unsat_stats};
use super::probe_engine::ProbeEngine;
use super::unit_propagation;
use crate::cnf::{Clause, CnfFormula};
use crate::diagnostics::diag;

/// Statistics from backbone + equivalence detection phase.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BackboneStats {
    pub backbone_found: usize,
    pub backbone_probes: usize,
    pub backbone_ms: Option<u64>,
    pub equivalence_ms: Option<u64>,
}

/// `Pass::Probe` body, run as ONE pass on the shared pipeline driver: the
/// pass input `formula` is the Tarjan-reduced formula. Holds ONE CaDiCaL
/// session ([`ProbeEngine`]) across the internal formula rewrite (backbone →
/// unit-prop → post-backbone Tarjan → equiv probing), which is why these four
/// sub-phases stay internal rather than becoming separate pipeline-pass
/// entries.
///
/// **Budgets:** `backbone_budget` and `equiv_budget` are two SEQUENTIAL
/// internal budgets; each is clamped to the budget remaining at ITS OWN phase
/// start (a single entry-time clamp would widen the second). `None` deadline =
/// no clamp.
pub(super) fn probe_pass(
    formula: &CnfFormula,
    backbone_budget: std::time::Duration,
    equiv_budget: Option<std::time::Duration>,
    deadline: Option<std::time::Instant>,
    meter: &mut super::meter::PreprocessMeter,
) -> PassResult {
    let input = ClauseCounts::of(formula.clauses());
    let num_vars = formula.num_vars();

    // Owned so later phases can rewrite it — the engine copies its own state,
    // not a borrow of `f`.
    let mut f = formula.clone();

    let Some(mut engine) = ProbeEngine::new(&f) else {
        note_solver_unavailable("probe", "the pass is skipped");
        return PassResult {
            formula: f,
            stats: diff_stats(input, input, 0),
            unsat: false,
            mapping: None,
            backbone: Some(BackboneStats {
                backbone_found: 0,
                backbone_probes: 0,
                backbone_ms: None,
                equivalence_ms: None,
            }),
        };
    };

    let mut backbone_stats =
        match run_backbone_phase(&mut engine, &mut f, backbone_budget, deadline, meter) {
            Ok(stats) => stats,
            Err((stats, forced)) => {
                return refuted_probe_outcome(num_vars, input, stats, forced);
            }
        };

    // Tarjan SCC again, now over the propagated formula.
    let Ok(mapping2) = extract_post_backbone_tarjan(&mut f, &mut engine) else {
        return refuted_probe_outcome(
            num_vars,
            input,
            backbone_stats,
            backbone_stats.backbone_found,
        );
    };

    // SAT equivalence probing for what is left.
    backbone_stats.equivalence_ms = run_sat_equiv_probing(
        &mut engine,
        &mut f,
        equiv_budget,
        deadline,
        &mapping2,
        meter,
    );

    // Success: the probe can ADD clauses (backbone units + biconditionals), so
    // `diff_stats`'s saturating_sub keeps eliminated/shortened at 0 when the
    // formula grew. Stats are diffed against the PASS INPUT (post-Tarjan); the
    // wrapper re-derives the whole-pipeline numbers against the original formula.
    let stats = diff_stats(
        input,
        ClauseCounts::of(f.clauses()),
        backbone_stats.backbone_found,
    );
    PassResult {
        formula: f,
        stats,
        unsat: false,
        mapping: mapping2,
        backbone: Some(backbone_stats),
    }
}

fn run_backbone_phase(
    engine: &mut ProbeEngine,
    f: &mut CnfFormula,
    backbone_budget: std::time::Duration,
    deadline: Option<std::time::Instant>,
    meter: &mut super::meter::PreprocessMeter,
) -> Result<BackboneStats, (BackboneStats, usize)> {
    // Backbone probing: clamp the phase ceiling to the budget remaining now.
    let backbone_budget = meter.clock.limit(backbone_budget, deadline);
    let bb = engine.run_backbone_with_meter(backbone_budget, meter);

    if bb.unsat {
        let stats = BackboneStats {
            backbone_found: 0,
            backbone_probes: bb.probes_completed,
            backbone_ms: Some(bb.elapsed_ms),
            equivalence_ms: None,
        };
        return Err((stats, 0));
    }

    let bb_count = bb.forced.len();
    let bb_probes = bb.probes_completed;
    let stats = BackboneStats {
        backbone_found: bb_count,
        backbone_probes: bb_probes,
        backbone_ms: Some(bb.elapsed_ms),
        equivalence_ms: None,
    };

    if bb_count > 0 || bb.flippable_eliminated > 0 {
        diag!(
            "[backbone] {} forced vars ({}/{} probed, {} fixed, {} flippable-eliminated, {} model-eliminated, SAT solve {}ms)",
            bb_count,
            bb_probes,
            f.num_vars(),
            bb.fixed_found,
            bb.flippable_eliminated,
            bb.model_eliminated,
            bb.solve_ms
        );
    }

    // Inject the backbone units and propagate them.
    if bb_count > 0
        && let Err(total_forced) = propagate_backbone_units(f, &bb.forced)
    {
        return Err((stats, total_forced));
    }

    Ok(stats)
}

/// Every way [`probe_pass`] refutes reports the same thing: the contradiction
/// over the input's variables, the whole input counted as removed, and the
/// backbone work done before the refutation. Equivalence probing never reaches
/// a refutation, so its time is always absent here.
fn refuted_probe_outcome(
    num_vars: u32,
    input: ClauseCounts,
    backbone: BackboneStats,
    forced: usize,
) -> PassResult {
    PassResult::refuted(
        CnfFormula::contradiction(num_vars),
        unsat_stats(input, forced),
    )
    .with_backbone(backbone)
}

fn extract_post_backbone_tarjan(
    f: &mut CnfFormula,
    engine: &mut ProbeEngine,
) -> Result<Option<equivalence::EquivMapping>, ()> {
    let (eq2, mapping2) = equivalence::extract_equivalences_with_mapping(f);
    if eq2.is_unsat {
        return Err(());
    }
    if eq2.num_equivalences > 0 {
        diag!(
            "[post-backbone-tarjan] {} new equiv classes, {} → {} clauses",
            eq2.num_equivalences,
            f.clauses().len(),
            eq2.formula.clauses().len()
        );
    }
    *f = eq2.formula;
    // Feed that pass's substitutions to the engine as class merges — the
    // eliminated vars are gone from `f`, so the engine must neither probe nor
    // emit them.
    if let Some(m) = mapping2.as_ref() {
        engine.ingest_tarjan_equivs(m);
    }
    Ok(mapping2)
}

fn propagate_backbone_units(
    f: &mut CnfFormula,
    forced: &[crate::cnf::Literal],
) -> Result<(), usize> {
    for lit in forced {
        f.clauses_mut().push(Clause::new(vec![*lit]));
    }
    let (propagated_clauses, propagated_forced) =
        unit_propagation::propagate(f.clauses(), f.num_vars());

    // Re-pinning the forced literals as units can neither create nor remove
    // an empty clause, so the refutation test reads the same either side of
    // it — and this way it reads a formula rather than a loose clause list.
    let mut clauses = propagated_clauses;
    for &lit in &propagated_forced {
        clauses.push(Clause::new(vec![lit]));
    }
    let propagated = CnfFormula::from_parts(f.num_vars(), clauses);

    if propagated.is_refuted() {
        return Err(forced.len() + propagated_forced.len());
    }

    *f = propagated;
    Ok(())
}

fn run_sat_equiv_probing(
    engine: &mut ProbeEngine,
    f: &mut CnfFormula,
    equiv_budget: Option<std::time::Duration>,
    deadline: Option<std::time::Instant>,
    mapping2: &Option<equivalence::EquivMapping>,
    meter: &mut super::meter::PreprocessMeter,
) -> Option<u64> {
    let equiv_budget = meter.clock.limit(equiv_budget?, deadline);
    // The engine probes its already-refined classes, in the space it was
    // loaded with, and maps confirmed equivalences through the second
    // Tarjan pass's mapping on emit.
    let eq_result = engine.run_equiv_with_meter(equiv_budget, mapping2, meter);
    if !eq_result.equivalences.is_empty() {
        diag!(
            "[sat-equiv-probing] {} equivalences ({} probes)",
            eq_result.equivalences.len(),
            eq_result.probes_completed
        );
        // Inject equivalence clauses: l1 ↔ l2 as (¬l1 ∨ l2) ∧ (l1 ∨ ¬l2)
        for &(l1, l2) in &eq_result.equivalences {
            f.clauses_mut().push(Clause::new(vec![l1.negated(), l2]));
            f.clauses_mut().push(Clause::new(vec![l1, l2.negated()]));
        }
    }
    Some(eq_result.elapsed_ms)
}

/// Backbone-enhanced iterative equivalence preprocessing.
///
/// Thin wrapper over the shared pipeline driver: [`parity::add_implied`], then
/// `[Pass::Tarjan, Pass::Probe]` followed by `preprocess_eq_iter_with_mapping`.
///
/// `deadline` is the whole-run wall-clock deadline derived from the caller's
/// budget. Each SAT-bounded phase's ceiling must never outlive it — the
/// backbone/equiv budgets clamp inside `probe_pass`, and the trailing CaDiCaL
/// passes clamp inside the eq_iter wrapper. `None` = no clamp.
///
/// **Stats law:** the returned stats diff against the ORIGINAL (pre-Tarjan)
/// formula — NOT the pipeline driver's pass-merge — so the backbone level always
/// reports relative to its input; `forced_vars` = backbone found + eq_iter's
/// forced. On UNSAT, the whole-formula counts are all eliminated with
/// `forced_vars` sourced from the Probe pass's merged stats.
pub(crate) fn preprocess_backbone_eq_iter_with_meter(
    formula: &CnfFormula,
    backbone_budget: std::time::Duration,
    equiv_budget: Option<std::time::Duration>,
    deadline: Option<std::time::Instant>,
    meter: &mut super::meter::PreprocessMeter,
) -> PipelineOutput {
    let original = ClauseCounts::of(formula.clauses());

    // Outside the pass list, so that a formula it leaves alone is not copied.
    let with_implied = parity::add_implied(formula);

    // Phases 1-5: Tarjan (the shared pass) then the unified Probe pass.
    let p = super::pipelines::run_pipeline_with_meter(
        with_implied.as_ref().unwrap_or(formula),
        &[
            Pass::Tarjan,
            Pass::Probe {
                backbone: backbone_budget,
                equiv: equiv_budget,
            },
        ],
        deadline,
        meter,
    );
    let bb_stats = p.backbone.unwrap_or_default();

    if p.formula.is_refuted() {
        // UNSAT: whole-diff stats against the ORIGINAL formula; forced_vars
        // comes through the pass stats merge (Tarjan contributes 0; Probe
        // emits the per-exit-point value).
        return PipelineOutput {
            formula: CnfFormula::contradiction(formula.num_vars()),
            stats: unsat_stats(original, p.stats.forced_vars),
            mapping: None,
            backbone: Some(bb_stats),
        };
    }

    // Past the run's deadline the probe's own output is the result: on a large
    // formula the passes below take seconds even with no budget left.
    if meter.past_backstop() {
        return PipelineOutput {
            stats: diff_stats(
                original,
                ClauseCounts::of(p.formula.clauses()),
                bb_stats.backbone_found,
            ),
            backbone: Some(bb_stats),
            ..p
        };
    }

    // After the two passes: CaDiCaL simplify + iterative Tarjan; the deadline threads
    // through to its passes.
    let eq_iter =
        super::pipelines::preprocess_eq_iter_with_mapping_and_meter(&p.formula, deadline, meter);

    let combined = diff_stats(
        original,
        ClauseCounts::of(eq_iter.formula.clauses()),
        bb_stats.backbone_found + eq_iter.stats.forced_vars,
    );
    PipelineOutput {
        stats: combined,
        backbone: Some(bb_stats),
        ..eq_iter
    }
}
