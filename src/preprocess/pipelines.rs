//! Preprocessing pipelines.
//!
//! A pipeline is a `&[Pass]` list run by the single
//! [`run_pipeline_with_meter`] driver, which owns what each composition would
//! otherwise repeat: the UNSAT early-exit, the stats merge, the deadline
//! threading. The simplification algorithms live in the [`Pass`] bodies, never
//! hand-stitched into the wrappers.
//!
//! Two wrappers name lists. [`preprocess_eq_iter_with_mapping_and_meter`] — the
//! one `preprocess_*` function here — runs `[Tarjan, CadicalSimplify]`, then a
//! second CaDiCaL pass when that revealed a new equivalence class, and returns
//! the simplified formula, stats, and an optional [`equivalence::EquivMapping`]
//! for equivalence-aware vtree construction.
//! `backbone_pipeline::preprocess_backbone_eq_iter_with_meter` runs
//! `[Tarjan, Probe]` and chains that wrapper afterwards; its `Probe` pass body
//! lives in `backbone_pipeline.rs` (see that module's doc).

use super::cadical;
use super::equivalence;
use crate::cnf::{Clause, CnfFormula, Literal};
use crate::diagnostics::diag;

/// What one pass, or a whole pipeline, did to the clause set — the counts the
/// run's preprocessing summary is written from.
#[derive(Clone, Debug, Default)]
pub(crate) struct PreprocessStats {
    pub original_clauses: usize,
    pub eliminated_clauses: usize,
    pub shortened_literals: usize,
    pub forced_vars: usize,
}

/// The size of a clause set, in the two units the stats below are written
/// from. They are always measured together, over the same clauses, so they
/// travel as one value.
///
/// `pub(super)` so pass bodies in sibling modules (e.g. `backbone_pipeline`'s
/// `Probe` body) share this ONE definition instead of duplicating it.
#[derive(Clone, Copy, Debug)]
pub(super) struct ClauseCounts {
    pub clauses: usize,
    pub literals: usize,
}

impl ClauseCounts {
    pub(super) fn of(clauses: &[Clause]) -> Self {
        ClauseCounts {
            clauses: clauses.len(),
            literals: clauses.iter().map(|c| c.literals.len()).sum(),
        }
    }
}

/// Build stats by comparing original vs. final clause/literal counts.
pub(super) fn diff_stats(
    before: ClauseCounts,
    after: ClauseCounts,
    forced_vars: usize,
) -> PreprocessStats {
    PreprocessStats {
        original_clauses: before.clauses,
        eliminated_clauses: before.clauses.saturating_sub(after.clauses),
        shortened_literals: before.literals.saturating_sub(after.literals),
        forced_vars,
    }
}

/// Stats for the UNSAT case: all clauses/literals counted as eliminated.
pub(super) fn unsat_stats(before: ClauseCounts, forced_vars: usize) -> PreprocessStats {
    PreprocessStats {
        original_clauses: before.clauses,
        eliminated_clauses: before.clauses,
        shortened_literals: before.literals,
        forced_vars,
    }
}

// ===========================================================================
// The `Pass` enum + the single `run_pipeline` driver.
// ===========================================================================

/// One preprocessing pass: consumes a formula, returns a further-reduced one
/// as a [`PassResult`]. The unit of stats, UNSAT-exit, and deadline handling.
///
/// New behavior = a new variant in this ONE file, exhaustively matched by
/// [`run_pass`] — no forked pipeline copies.
pub(super) enum Pass {
    /// SCC literal-equivalence extraction. Free (no SAT solve), UNSAT when a
    /// variable is equivalent to its own negation. Stats-neutral — see
    /// [`tarjan_pass`] for why.
    Tarjan,
    /// Freeze-only CaDiCaL simplification of every variable, UNSAT on empty
    /// clause. Deadline-only bounding — see [`cadical_simplify_pass`].
    CadicalSimplify,
    /// Unified SAT probing (`ProbeEngine`, ONE CaDiCaL session): backbone probing,
    /// backbone-unit injection + unit propagation, a post-backbone Tarjan pass,
    /// then SAT equivalence probing. The four are internal to this ONE pass
    /// because splitting them into separate list entries would force
    /// solver-session state through the pipeline driver. `backbone`/`equiv` are
    /// the two internal phase budgets — see
    /// [`super::backbone_pipeline::probe_pass`] for the clamping rule. The
    /// pass input is what a preceding [`Pass::Tarjan`] produced.
    /// Body: [`super::backbone_pipeline::probe_pass`].
    Probe {
        backbone: std::time::Duration,
        equiv: Option<std::time::Duration>,
    },
}

/// The result of running one [`Pass`]. Uniform across passes so the pipeline
/// driver can merge/early-exit without knowing which pass produced it.
pub(super) struct PassResult {
    /// The further-reduced formula. Every pass here is count-neutral — the
    /// equivalence reduction rides `mapping`, the free-variable lift rides
    /// `simplify.rs` — so a pass hands back a formula and nothing else about
    /// the count.
    pub formula: CnfFormula,
    /// Per-pass stats; the pipeline driver folds these into one
    /// [`PreprocessStats`].
    pub stats: PreprocessStats,
    /// When set, the formula is UNSAT and the pipeline driver stops executing
    /// passes.
    pub unsat: bool,
    /// Vtree-usable equivalence mapping; the pipeline driver keeps
    /// last-writer-wins.
    /// `None` for passes that emit no mapping (e.g. `CadicalSimplify`).
    pub mapping: Option<equivalence::EquivMapping>,
    /// Backbone/equiv probing stats; last-writer-wins. `None` for passes that do
    /// no probing.
    pub backbone: Option<super::BackboneStats>,
}

impl PassResult {
    /// The outcome of a pass that derived a contradiction: `formula` is the
    /// refutation it reports. No pass runs after one, so there is no mapping
    /// to carry and nothing left to carry it to.
    pub(super) fn refuted(formula: CnfFormula, stats: PreprocessStats) -> Self {
        PassResult {
            formula,
            stats,
            unsat: true,
            mapping: None,
            backbone: None,
        }
    }

    /// Attach the probing counts a pass had already collected when it returned.
    pub(super) fn with_backbone(mut self, backbone: super::BackboneStats) -> Self {
        self.backbone = Some(backbone);
        self
    }
}

/// What a preprocessing pipeline returns: the reduced formula, merged stats,
/// and the carried mapping/backbone.
///
/// The shape of every pipeline in this module and of the backbone wrapper —
/// which re-derives its stats against its own input rather than handing this
/// one on, but reports them in the same four slots.
pub(crate) struct PipelineOutput {
    /// The reduced formula after the last pass that ran.
    pub formula: CnfFormula,
    /// Every pass's stats folded into one, by `merge_stats`:
    /// `original_clauses` from the FIRST pass's input, the rest summed.
    pub stats: PreprocessStats,
    /// The variable renaming to compose back to the input numbering, carried
    /// from the last pass that produced one. `None` if no pass did.
    pub mapping: Option<equivalence::EquivMapping>,
    /// Backbone / equivalence probing counters from the last pass that
    /// probed. `None` if none did.
    pub backbone: Option<super::BackboneStats>,
}

/// Fold one pass's stats into the running total — the ONE cross-pass merge
/// site (the per-pass `diff_stats`/`unsat_stats` build a single pass's
/// numbers; this composes them): `original_clauses` is pinned to the FIRST
/// pass's input, the rest sum.
fn merge_stats(acc: Option<PreprocessStats>, next: PreprocessStats) -> PreprocessStats {
    match acc {
        None => next,
        Some(acc) => PreprocessStats {
            original_clauses: acc.original_clauses,
            eliminated_clauses: acc.eliminated_clauses + next.eliminated_clauses,
            shortened_literals: acc.shortened_literals + next.shortened_literals,
            forced_vars: acc.forced_vars + next.forced_vars,
        },
    }
}

/// Dispatch one [`Pass`] against the current formula. Exhaustive over `Pass`;
/// each new variant lands its body here (or in a helper it calls). `deadline`
/// is threaded to every pass for a final shape — `Tarjan` ignores it.
fn run_pass(
    pass: &Pass,
    formula: &CnfFormula,
    deadline: Option<std::time::Instant>,
    meter: &mut super::meter::PreprocessMeter,
) -> PassResult {
    match pass {
        Pass::Tarjan => tarjan_pass(formula),
        Pass::CadicalSimplify => cadical_simplify_pass(formula, deadline, meter),
        Pass::Probe { backbone, equiv } => {
            super::backbone_pipeline::probe_pass(formula, *backbone, *equiv, deadline, meter)
        }
    }
}

/// `Pass::Tarjan` body — the exact former equivalence-extraction step
/// (`equivalence::extract_equivalences_with_mapping`): substitute each SCC
/// equivalence class by a representative, emit the vtree-usable `mapping`, and
/// UNSAT-exit when a variable is equivalent to its own negation.
///
/// **Neutral stats:** the equivalence reduction never appears in the
/// clause/literal counters — it is carried by `mapping` and applied at
/// vtree/TDD-expansion time — so this pass contributes zero
/// eliminated/shortened/forced and pins `original_clauses` to its OUTPUT clause
/// count, the formula CaDiCaL actually consumes. That makes the merged
/// `original_clauses` CaDiCaL's own baseline. Free (no SAT solve).
fn tarjan_pass(formula: &CnfFormula) -> PassResult {
    let (eq_result, mapping) = equivalence::extract_equivalences_with_mapping(formula);

    if eq_result.is_unsat {
        return PassResult::refuted(
            eq_result.formula,
            unsat_stats(ClauseCounts::of(formula.clauses()), 0),
        );
    }

    if eq_result.num_equivalences > 0 {
        diag!(
            "[tarjan] {} classes, {} → {} clauses",
            eq_result.num_equivalences,
            formula.clauses().len(),
            eq_result.formula.clauses().len()
        );
    }

    let stats = PreprocessStats {
        original_clauses: eq_result.formula.clauses().len(),
        ..Default::default()
    };
    PassResult {
        formula: eq_result.formula,
        stats,
        unsat: false,
        mapping,
        backbone: None,
    }
}

/// `Pass::CadicalSimplify` body: freeze-only CaDiCaL simplification of every
/// variable
/// (`cadical::preprocess_cadical_with_meter(formula, 3, deadline, meter)`),
/// UNSAT-exit on empty
/// clause, diff stats otherwise. Deadline-only bounding: `deadline` is threaded
/// straight into `preprocess_cadical_with_meter`, which clamps to the remaining
/// budget (`None` = unbounded). No own budget.
fn cadical_simplify_pass(
    formula: &CnfFormula,
    deadline: Option<std::time::Instant>,
    meter: &mut super::meter::PreprocessMeter,
) -> PassResult {
    let before = ClauseCounts::of(formula.clauses());

    let (result, forced_count) =
        cadical::preprocess_cadical_with_meter(formula, 3, deadline, meter);

    // Empty clause signals UNSAT (via `traverse_clauses`).
    if result.is_refuted() {
        return PassResult::refuted(
            CnfFormula::contradiction(formula.num_vars()),
            unsat_stats(before, forced_count),
        );
    }

    let stats = diff_stats(before, ClauseCounts::of(result.clauses()), forced_count);
    PassResult {
        formula: result,
        stats,
        unsat: false,
        mapping: None,
        backbone: None,
    }
}

/// The ONE pipeline driver: run `passes` in order against `formula`, owning the
/// cross-pass obligations exactly once.
///
/// - **Per-pass dispatch** via [`run_pass`].
/// - **UNSAT early-exit:** the first `outcome.unsat` stops execution; the unsat
///   formula + stats-merged-so-far are returned (later passes do not run).
/// - **Stats merge:** a single fold through [`merge_stats`].
/// - **Mapping / backbone:** last-writer-wins across passes.
/// - **Deadline threading:** `deadline` is passed to every pass; free passes
///   ignore it.
pub(super) fn run_pipeline_with_meter(
    formula: &CnfFormula,
    passes: &[Pass],
    deadline: Option<std::time::Instant>,
    meter: &mut super::meter::PreprocessMeter,
) -> PipelineOutput {
    // `None` while still pointing at the caller's input (avoids cloning it);
    // becomes `Some(reduced)` after the first pass consumes it.
    let mut current: Option<CnfFormula> = None;
    let mut merged: Option<PreprocessStats> = None;
    let mut mapping: Option<equivalence::EquivMapping> = None;
    let mut backbone: Option<super::BackboneStats> = None;

    for pass in passes {
        let input: &CnfFormula = current.as_ref().unwrap_or(formula);
        let outcome = run_pass(pass, input, deadline, meter);

        merged = Some(merge_stats(merged, outcome.stats));
        if outcome.mapping.is_some() {
            mapping = outcome.mapping;
        }
        if outcome.backbone.is_some() {
            backbone = outcome.backbone;
        }

        let unsat = outcome.unsat;
        current = Some(outcome.formula);
        if unsat {
            break;
        }
    }

    PipelineOutput {
        // Empty `passes` is the only path that never set `current` — return the
        // input unchanged (an honest degenerate case; every caller passes at
        // least one pass).
        formula: current.unwrap_or_else(|| formula.clone()),
        stats: merged.unwrap_or_default(),
        mapping,
        backbone,
    }
}

/// Iterative equivalence: equiv → CaDiCaL → equiv again, returning the combined
/// mapping. CaDiCaL's preprocessing can create new binary implications that
/// reveal new equivalences.
///
/// A composition of driver runs with one pipeline-level branch (the "did pass 2
/// find equivalences" decision stays in the wrapper — it is control flow, not a
/// pass):
/// - Pass 1: `run_pipeline([Tarjan, CadicalSimplify])`; UNSAT short-circuits.
/// - Re-extract equivalences on the pass-1 result (a direct extraction, so the
///   pass-2 log line is preserved). The Tarjan pass keeps every partner bound
///   to its representative by two binary clauses, so this finds pass 1's own
///   classes again; none that pass 1 did not have ([`has_new_class`]) ⇒ the
///   pass-1 result is final.
/// - Pass 2: `run_pipeline([CadicalSimplify])` on the further-simplified formula.
/// - Final mapping: `run_pipeline([Tarjan])` on the pass-2 result — a fresh
///   vtree-usable mapping consistent with the final variable space (the pass-1
///   mapping may be inconsistent after pass 2 merged representatives).
///
/// Combined stats: `merge_stats(pass1, pass2)` pins `original_clauses` to pass 1
/// and sums the rest (the pass-1 result is itself the `[Tarjan, CadicalSimplify]`
/// merge; the final `[Tarjan]` run's stats are discarded). `deadline` bounds each
/// CaDiCaL pass. No pass here probes, so the backbone slot stays empty.
pub(super) fn preprocess_eq_iter_with_mapping_and_meter(
    formula: &CnfFormula,
    deadline: Option<std::time::Instant>,
    meter: &mut super::meter::PreprocessMeter,
) -> PipelineOutput {
    let p1 = run_pipeline_with_meter(
        formula,
        &[Pass::Tarjan, Pass::CadicalSimplify],
        deadline,
        meter,
    );

    if p1.formula.is_refuted() {
        return p1;
    }

    finish_eq_iter_pass2(p1, deadline, meter)
}

/// Pass 2 of [`preprocess_eq_iter_with_mapping_and_meter`]: re-extract
/// equivalences from `p1.formula`, preserving a proved UNSAT contradiction
/// before checking whether any new equivalence class was found.
pub(super) fn finish_eq_iter_pass2(
    p1: PipelineOutput,
    deadline: Option<std::time::Instant>,
    meter: &mut super::meter::PreprocessMeter,
) -> PipelineOutput {
    // Direct extraction, not a `Pass::Tarjan` run, so the eq_iter-specific log
    // line below is preserved.
    let (eq2, m2) = equivalence::extract_equivalences_with_mapping(&p1.formula);
    if eq2.is_unsat {
        return PipelineOutput {
            formula: eq2.formula,
            stats: merge_stats(
                Some(p1.stats),
                unsat_stats(ClauseCounts::of(p1.formula.clauses()), 0),
            ),
            mapping: None,
            backbone: p1.backbone,
        };
    }
    if !m2.is_some_and(|found| has_new_class(&found, p1.mapping.as_ref())) {
        return p1;
    }

    diag!(
        "[iter-equiv-pass-2] {} new classes, {} → {} clauses",
        eq2.num_equivalences,
        p1.formula.clauses().len(),
        eq2.formula.clauses().len()
    );

    let p2 = run_pipeline_with_meter(&eq2.formula, &[Pass::CadicalSimplify], deadline, meter);
    let combined = merge_stats(Some(p1.stats), p2.stats);

    let pf = run_pipeline_with_meter(&p2.formula, &[Pass::Tarjan], deadline, meter);
    PipelineOutput {
        stats: combined,
        ..pf
    }
}

/// Whether `found` puts two variables in one class that `known` keeps apart.
/// Both are over the same variables; `known` is `None` when pass 1 found no
/// class, and then every class `found` has is new.
fn has_new_class(
    found: &equivalence::EquivMapping,
    known: Option<&equivalence::EquivMapping>,
) -> bool {
    let Some(known) = known else {
        return !found.rep_to_equivs.is_empty();
    };
    // Each entry of a class is a literal equivalent to its representative's
    // positive literal; the class is new unless `known` maps all of them to
    // where it maps that literal.
    found.rep_to_equivs.iter().any(|(&rep, equivs)| {
        let target = known.map_lit(Literal::pos(rep));
        equivs.iter().any(|&lit| known.map_lit(lit) != target)
    })
}
