//! Main DVE preprocessing pipeline.

use std::borrow::Cow;
use std::ops::ControlFlow;

use crate::cnf::{Clause, CnfFormula, VarId};
use crate::diagnostics::diag;

use crate::preprocess::renumber::{Renumber, renumber_clauses};

use super::definability::pick_def_vars_with_meter;
use crate::cnf::occ;

use super::elim::{
    RoundStats, apply_elimination, count_active_vars, dve_round, round1_too_few,
    should_terminate_dve,
};
use super::strengthen::{FrozenEquiv, merge_equivalences, strengthen_clauses_with_meter};
use super::types::{DveFate, DveResult};

/// The longest one DVE round may run, whatever is left of the pass's budget.
/// A round that has not converged in this long is grinding, and the rounds
/// after it want their share of the clock.
const ROUND_MAX_MS: u64 = 60_000;

/// The one wording of the budget-exhausted line. Both elimination loops stop on
/// the same clock, so they say so the same way.
fn budget_hit(time_limit_ms: u64, start: std::time::Instant) {
    diag!(
        "[dve-budget] HIT time_limit_ms={time_limit_ms}, elapsed_ms={}",
        start.elapsed().as_millis()
    );
}

/// Policy and variable-set context for one DVE pass.
pub(crate) struct DveConfig<'a> {
    pub max_rounds: usize,
    pub time_limit_ms: u64,
    pub keep_original_vars: bool,
    pub known_defined: &'a rustc_hash::FxHashSet<VarId>,
    pub frozen: &'a rustc_hash::FxHashSet<VarId>,
    pub frozen_equiv: FrozenEquiv,
}

/// Entry point for the pipeline described in the module doc, for a caller with
/// no meter of its own: the pass is metered on a fresh wall clock and the
/// readings are dropped with it.
pub(crate) fn preprocess_dve<'f>(formula: &'f CnfFormula, config: DveConfig<'_>) -> DveResult<'f> {
    let mut meter =
        crate::preprocess::meter::PreprocessMeter::new(crate::config::PreprocessClock::WallClock);
    preprocess_dve_with_meter(formula, config, &mut meter)
}

/// [`preprocess_dve`] charging its work to the caller's meter.
pub(crate) fn preprocess_dve_with_meter<'f>(
    formula: &'f CnfFormula,
    config: DveConfig<'_>,
    meter: &mut crate::preprocess::meter::PreprocessMeter,
) -> DveResult<'f> {
    preprocess_dve_equivalence_free(formula, config, false, meter)
}

/// [`preprocess_dve_with_meter`] told whether `formula` is already known to
/// have no two equivalent literals through its binary clauses (see
/// [`DveResult::equivalence_free`]), so its first round need not look.
pub(super) fn preprocess_dve_equivalence_free<'f>(
    formula: &'f CnfFormula,
    config: DveConfig<'_>,
    equivalence_free: bool,
    meter: &mut crate::preprocess::meter::PreprocessMeter,
) -> DveResult<'f> {
    let DveConfig {
        max_rounds,
        time_limit_ms,
        keep_original_vars,
        known_defined,
        frozen,
        frozen_equiv,
    } = config;
    // Resolution here reads a clause with both polarities of its pivot as a
    // real constraint, so a tautology or a repeated literal changes the count.
    debug_assert!(
        formula.clauses().iter().all(|clause| {
            crate::cnf::normalize_literals(clause.literals.clone())
                .is_some_and(|literals| literals.len() == clause.literals.len())
        }),
        "DVE needs every clause to name each variable at most once"
    );
    let num_vars = formula.num_vars() as usize;
    let time_limit_ms = meter
        .clock
        .limit(std::time::Duration::from_millis(time_limit_ms), None)
        .as_millis()
        .min(u64::MAX as u128) as u64;
    let mark = meter.begin(
        crate::bundle::PreprocessPhase::Dve,
        std::time::Duration::from_millis(time_limit_ms),
    );

    let mut run = DveRun::new(formula, time_limit_ms, frozen, mark, meter);
    run.input_equivalence_free = equivalence_free;
    if !formula.clauses().is_empty() && num_vars > 0 {
        run.rounds(max_rounds, known_defined, frozen_equiv);
        if !crate::cnf::contains_empty_clause(&run.clauses) {
            run.aggressive_cascade();
        }
    }
    run.finish(formula, keep_original_vars)
}

/// What the pass's two elimination loops build up between them: the clause set
/// as it stands, what each variable's fate is so far, and the definitions and
/// counts accumulated over every round of both. [`DveRun::finish`] turns it
/// into the [`DveResult`] the caller sees.
struct DveRun<'a> {
    num_vars: usize,
    /// The input's clauses until a step changes them.
    clauses: Cow<'a, [Clause]>,
    fates: Vec<DveFate>,
    total_dve_eliminated: usize,
    total_equiv_eliminated: usize,
    /// The variables no phase may eliminate, whatever the caller froze them for.
    /// Owned so equivalence merging can propagate freeze onto a chosen SCC
    /// representative when an SCC absorbs a frozen variable.
    frozen: rustc_hash::FxHashSet<VarId>,
    /// The one clock both loops stop on.
    start: std::time::Instant,
    time_limit_ms: u64,
    mark: crate::preprocess::meter::PhaseMark,
    meter: &'a mut crate::preprocess::meter::PreprocessMeter,
    decisions: crate::preprocess::meter::DvePassDecisions,
    /// Whether the probe runs beside refused gates (see `run_one_round`).
    probe_beside_gates: bool,
    /// How many clauses the pass was given.
    input_clauses: usize,
    /// Whether the input has no two equivalent literals through its binary
    /// clauses: the caller said so, or the first round's merge found none.
    input_equivalence_free: bool,
}

impl<'a> DveRun<'a> {
    fn new(
        formula: &'a CnfFormula,
        time_limit_ms: u64,
        frozen: &'a rustc_hash::FxHashSet<VarId>,
        mark: crate::preprocess::meter::PhaseMark,
        meter: &'a mut crate::preprocess::meter::PreprocessMeter,
    ) -> Self {
        let num_vars = formula.num_vars() as usize;
        DveRun {
            num_vars,
            clauses: Cow::Borrowed(formula.clauses()),
            fates: vec![DveFate::Kept; num_vars],
            total_dve_eliminated: 0,
            total_equiv_eliminated: 0,
            frozen: frozen.clone(),
            start: std::time::Instant::now(),
            time_limit_ms,
            mark,
            meter,
            decisions: crate::preprocess::meter::DvePassDecisions::default(),
            probe_beside_gates: false,
            input_clauses: formula.clauses().len(),
            input_equivalence_free: false,
        }
    }

    /// What is left of the budget, zero once it is spent.
    fn remaining_ms(&self) -> u64 {
        self.time_limit_ms
            .saturating_sub(self.meter.elapsed_ms(self.mark))
    }

    /// The same budget as an absolute instant, and the one derivation of it.
    ///
    /// [`Self::remaining_ms`] gates whether the next round starts. A step that
    /// polls no clock of its own — the CaDiCaL vivification round in
    /// `strengthen_clauses_with_meter` — has to be handed this instead, so it
    /// can be cut part-way through.
    fn stage_deadline(&self) -> Option<std::time::Instant> {
        self.meter.phase_stop(
            self.start,
            std::time::Duration::from_millis(self.time_limit_ms),
        )
    }

    fn note_budget_hit(&mut self) {
        budget_hit(self.time_limit_ms, self.start);
        self.decisions.budget_hit = true;
    }

    fn charge_clause_scan(&mut self) {
        let clauses = &self.clauses;
        self.meter
            .charge_scan(|| clauses.iter().map(|clause| clause.literals.len()).sum());
    }

    /// The main loop: equivalence merging, one DVE round, then clause
    /// strengthening, until `max_rounds`, the budget or the termination rule
    /// ends it.
    fn rounds(
        &mut self,
        max_rounds: usize,
        known_defined: &rustc_hash::FxHashSet<VarId>,
        frozen_equiv: FrozenEquiv,
    ) {
        let mut round1_dve_elim = 0usize;

        // SOUNDNESS: caller-supplied `known_defined` reflects gates detected on the
        // *original* formula. Equivalence merging in any round can substitute input
        // vars of those gates and turn gate-defining clauses into tautologies (then
        // dropped), so the gate output is no longer functionally defined in the
        // current `clauses` even though it's still listed as "preknown defined".
        // Eliminating it via Boolean resolution would corrupt the model count.
        // See regression test `dve_equiv_followed_by_gate_elim_preserves_mc`.
        let mut current_known_defined: rustc_hash::FxHashSet<VarId> = known_defined.clone();
        current_known_defined.retain(|v| !self.frozen.contains(v));

        // Nothing changes the clauses between two rounds, so one round's count
        // after is the next one's count before.
        let mut active_vars = None;
        for round in 0..max_rounds {
            let remaining_ms = self.remaining_ms();
            if remaining_ms == 0 {
                self.note_budget_hit();
                break;
            }
            match self.run_one_round(
                round,
                remaining_ms,
                &mut round1_dve_elim,
                &mut current_known_defined,
                frozen_equiv,
                active_vars,
            ) {
                ControlFlow::Break(()) => break,
                ControlFlow::Continue(vars_after) => active_vars = Some(vars_after),
            }
        }
    }

    /// One round. It breaks when the pass should end, and otherwise continues
    /// with the number of variables the clauses mention after it.
    /// `active_vars` is that number before it, if known.
    fn run_one_round(
        &mut self,
        round: usize,
        remaining_ms: u64,
        round1_dve_elim: &mut usize,
        current_known_defined: &mut rustc_hash::FxHashSet<VarId>,
        frozen_equiv: FrozenEquiv,
        active_vars: Option<usize>,
    ) -> ControlFlow<(), usize> {
        self.decisions.rounds += 1;

        let vars_before =
            active_vars.unwrap_or_else(|| count_active_vars(&self.clauses, self.num_vars));
        let clauses_before = self.clauses.len();
        self.charge_clause_scan();

        // --- Step 1: Equivalence merging (GPMC: MergeAdjEquivs) ---
        // The first round reads the input, so a merge known to find nothing
        // there is skipped.
        let equiv_elim = if round == 0 && self.input_equivalence_free {
            0
        } else {
            let merged = merge_equivalences(
                &mut self.clauses,
                self.num_vars,
                &mut self.fates,
                &mut self.frozen,
                frozen_equiv,
            );
            if round == 0 {
                self.input_equivalence_free = merged.is_none();
            }
            merged.unwrap_or(0)
        };
        if crate::cnf::contains_empty_clause(&self.clauses) {
            return ControlFlow::Break(());
        }
        self.total_equiv_eliminated += equiv_elim;
        if equiv_elim > 0 {
            *current_known_defined =
                super::super::gates::detect_gates(&self.clauses, self.num_vars as u32).eliminated;
            current_known_defined.retain(|v| !self.frozen.contains(v));
        }

        // --- Step 2: DVE round (GPMC: VariableEliminate with dve=true) ---
        let round_limit = remaining_ms.min(ROUND_MAX_MS);
        let outcome = dve_round(
            &mut self.clauses,
            &mut self.fates,
            round_limit,
            current_known_defined,
            &self.frozen,
            self.probe_beside_gates,
            self.meter,
        );
        let mut dve_elim = outcome.eliminated;
        // Refused gates keep the probe out of every round, and on some formulas
        // that ends the pass after round 1 with few eliminations. Only then
        // does the probe run beside the gates, from here to the end of the
        // pass, and only if that lifts round 1 over the bar; otherwise the
        // round is undone and the pass ends as before.
        if round == 0
            && outcome.probe_blocked
            && equiv_elim == 0
            && round1_too_few(dve_elim, vars_before)
        {
            let before = (self.clauses.clone(), self.fates.clone());
            let beside_limit = self.remaining_ms().min(ROUND_MAX_MS);
            let beside = dve_round(
                &mut self.clauses,
                &mut self.fates,
                beside_limit,
                current_known_defined,
                &self.frozen,
                true,
                self.meter,
            );
            let kept = !round1_too_few(dve_elim + beside.eliminated, vars_before);
            diag!(
                "[dve-beside-gates] round 1: {} + {} of {} vars, {}",
                dve_elim,
                beside.eliminated,
                vars_before,
                if kept { "kept" } else { "undone" }
            );
            if !kept {
                (self.clauses, self.fates) = before;
            } else {
                dve_elim += beside.eliminated;
                self.probe_beside_gates = true;
            }
        }
        self.total_dve_eliminated += dve_elim;
        if crate::cnf::contains_empty_clause(&self.clauses) {
            return ControlFlow::Break(());
        }

        // --- Step 3: Clause strengthening (GPMC: Strengthen / vivification) ---
        // Skip when nothing was eliminated this round or the formula is too
        // small (under 50 clauses) for CaDiCaL's overhead to be worth it.
        let strengthened = if (dve_elim >= 1 || equiv_elim >= 1) && self.clauses.len() >= 50 {
            let stage_deadline = self.stage_deadline();
            strengthen_clauses_with_meter(
                self.clauses.to_mut(),
                self.num_vars,
                stage_deadline,
                self.meter,
            )
        } else {
            false
        };
        if crate::cnf::contains_empty_clause(&self.clauses) {
            return ControlFlow::Break(());
        }

        if equiv_elim > 0 || dve_elim > 0 {
            diag!(
                "[dve-round {}] {} equiv + {} dve eliminated, {} clauses{}",
                round + 1,
                equiv_elim,
                dve_elim,
                self.clauses.len(),
                if strengthened { " (strengthened)" } else { "" },
            );
        }

        if round == 0 {
            *round1_dve_elim = dve_elim;
        }

        // A round without progress ends the pass whatever the count after it,
        // so it is not counted.
        let progress = equiv_elim > 0 || dve_elim > 0 || strengthened;
        let vars_after = if progress {
            count_active_vars(&self.clauses, self.num_vars)
        } else {
            vars_before
        };
        let stop = should_terminate_dve(&RoundStats {
            round,
            dve_elim,
            equiv_elim,
            round1_dve_elim: *round1_dve_elim,
            vars_before,
            vars_after,
            clauses_before,
            clauses_after: self.clauses.len(),
            orig_clause_count: self.input_clauses,
            progress,
        });
        if stop {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(vars_after)
        }
    }

    fn active_unfrozen_candidates(&self) -> Vec<u32> {
        let appears = occ::appearance_mask(&self.clauses, self.num_vars);
        (0..self.num_vars)
            .filter(|&v| {
                !self.fates[v].eliminated()
                    && appears[v]
                    && !self.frozen.contains(&VarId::from_idx(v))
            })
            .map(|v| v as u32)
            .collect()
    }

    /// Aggressive cascade: the main DVE loop's `is_ve_candidate` filter misses
    /// defined vars that pass the definability test but aren't resolvent-bounded
    /// (pos*neg greater than pos+neg). This phase drops that filter, running
    /// `pick_def_vars_with_meter` on every remaining var and eliminating the
    /// resolvent-bounded subset.
    ///
    /// Only fires on small residual formulas — for larger ones the extra SAT
    /// calls and strengthen overhead outweigh the marginal elimination gained.
    fn aggressive_cascade(&mut self) {
        loop {
            let remaining_ms = self.remaining_ms();
            if remaining_ms <= 500 {
                self.note_budget_hit();
                break;
            }
            if !self.run_aggressive_pass(remaining_ms) {
                break;
            }
        }
    }

    fn run_aggressive_pass(&mut self, remaining_ms: u64) -> bool {
        const AGGRESSIVE_MAX_VARS: usize = 700;
        const AGGRESSIVE_MAX_CLAUSES: usize = 5000;

        self.decisions.aggressive_passes += 1;
        self.charge_clause_scan();

        if self.clauses.len() > AGGRESSIVE_MAX_CLAUSES {
            return false;
        }
        let all_candidates = self.active_unfrozen_candidates();
        if all_candidates.is_empty() || all_candidates.len() > AGGRESSIVE_MAX_VARS {
            return false;
        }

        let defined = pick_def_vars_with_meter(
            &self.clauses,
            self.num_vars,
            &all_candidates,
            remaining_ms,
            self.meter,
        );
        if defined.is_empty() {
            return false;
        }

        let n_defined = defined.len();
        let max_clauses = self.clauses.len();
        let elim_count = apply_elimination(
            self.clauses.to_mut(),
            &defined,
            &mut self.fates,
            max_clauses,
            &self.frozen,
        );
        self.total_dve_eliminated += elim_count;
        diag!(
            "[dve-aggressive] {} vars eliminated (of {} defined found), {} clauses",
            elim_count,
            n_defined,
            self.clauses.len(),
        );
        if elim_count == 0 {
            // No resolvent-bounded defined vars remain — true fixpoint.
            return false;
        }

        // Only strengthen when some defined vars weren't resolvent-bounded — it
        // may lower frequencies enough to unlock them next iteration. Skipping
        // it when everything was already eliminated avoids reshaping the
        // residual formula in ways that hurt vtree quality for no gain.
        if elim_count < n_defined {
            let stage_deadline = self.stage_deadline();
            strengthen_clauses_with_meter(
                self.clauses.to_mut(),
                self.num_vars,
                stage_deadline,
                self.meter,
            );
        }
        true
    }

    /// Name the variables no surviving clause mentions as free, renumber the
    /// residual as the caller asked, and report. `formula` is the pass's own
    /// input, handed back untouched when nothing was eliminated.
    fn finish<'f>(self, formula: &'f CnfFormula, keep_original_vars: bool) -> DveResult<'f> {
        let DveRun {
            num_vars,
            clauses,
            mut fates,
            total_dve_eliminated,
            total_equiv_eliminated,
            start,
            mark,
            meter,
            mut decisions,
            input_equivalence_free,
            ..
        } = self;

        let total_eliminated = total_dve_eliminated + total_equiv_eliminated;
        decisions.defined_eliminated = total_dve_eliminated;
        decisions.equivalence_eliminated = total_equiv_eliminated;
        if crate::cnf::contains_empty_clause(&clauses) {
            let result = DveResult {
                formula: Cow::Owned(CnfFormula::contradiction(num_vars as u32)),
                renumbering: None,
                fates: vec![DveFate::Kept; num_vars],
                elapsed_ms: start.elapsed().as_millis() as u64,
                equivalence_free: false,
            };
            result.debug_validate();
            meter.record_dve(decisions);
            meter.finish_phase(mark);
            return result;
        }
        if total_eliminated == 0 {
            let mut result =
                DveResult::unchanged(formula, fates, start.elapsed().as_millis() as u64);
            result.equivalence_free = input_equivalence_free;
            meter.record_dve(decisions);
            meter.finish_phase(mark);
            return result;
        }

        let clauses = clauses.into_owned();
        let appears = occ::appearance_mask(&clauses, num_vars);
        let mut num_free = 0;
        for v in 0..num_vars {
            if !fates[v].eliminated() && !appears[v] {
                fates[v] = DveFate::Free;
                num_free += 1;
            }
        }

        let (result_formula, renumbering) = if keep_original_vars {
            (CnfFormula::from_parts(num_vars as u32, clauses), None)
        } else {
            let (formula, renumbering) = renumber_formula(&fates, num_vars, clauses);
            (formula, Some(renumbering))
        };

        // Keeping the original ids leaves one variable count to report rather
        // than two, and calls what resolution removed by the name the caller's
        // own space still knows it under.
        diag!(
            "[dve-total] {} {} + {} equiv + {} free eliminated, {}, {} clauses",
            total_dve_eliminated,
            if keep_original_vars { "dve" } else { "defined" },
            total_equiv_eliminated,
            num_free,
            if keep_original_vars {
                format!("{num_vars} vars (original IDs)")
            } else {
                format!("{} → {} vars", num_vars, result_formula.num_vars())
            },
            result_formula.clauses().len(),
        );

        let result = DveResult {
            formula: Cow::Owned(result_formula),
            renumbering,
            fates,
            elapsed_ms: start.elapsed().as_millis() as u64,
            equivalence_free: false,
        };
        result.debug_validate();
        meter.record_dve(decisions);
        meter.finish_phase(mark);
        result
    }
}

/// The keep predicate the DVE pipeline reads off a variable's fate; callers
/// don't each write it out.
pub(super) fn renumber_formula(
    fates: &[DveFate],
    num_vars: usize,
    clauses: Vec<Clause>,
) -> (CnfFormula, Renumber) {
    renumber_clauses(num_vars, clauses, |v| !fates[v.idx()].eliminated())
}
