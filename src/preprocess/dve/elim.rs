//! Variable elimination via resolution, BCP, clause utilities, and the per-round DVE step.

use std::borrow::Cow;

use crate::cnf::VarId;
use crate::cnf::{Clause, Literal};

use crate::cnf::occ;

use super::definability::{
    MAX_DUAL_CNF_CLAUSES, PRIMAL_GRAPH_MAX_VARS, PrimalGraph, is_ve_candidate,
    pick_def_vars_over_with_meter,
};
use super::types::DveFate;

/// The clause set [`elim_vars`] works on: each clause in a slot that its
/// removal empties, and each variable's slots by polarity, so that eliminating
/// a variable reads only the clauses that mention it.
///
/// Slots only grow, so each list is in clause order; a list may hold emptied
/// slots, which [`OccClauses::take_occurrences`] drops.
struct OccClauses {
    slots: Vec<Option<Clause>>,
    pos: Vec<Vec<usize>>,
    neg: Vec<Vec<usize>>,
    live: usize,
}

impl OccClauses {
    fn new(clauses: Vec<Clause>) -> Self {
        let num_vars = clauses
            .iter()
            .flat_map(|c| &c.literals)
            .map(|l| l.var.idx() + 1)
            .max()
            .unwrap_or(0);
        let (pos, neg) = occ::occurrence_lists(&clauses, num_vars);
        OccClauses {
            live: clauses.len(),
            slots: clauses.into_iter().map(Some).collect(),
            pos,
            neg,
        }
    }

    /// Add `clause` after every other. A resolvent or a moved clause names
    /// only variables the set was built with.
    fn push(&mut self, clause: Clause) {
        let slot = self.slots.len();
        for l in &clause.literals {
            let lists = if l.positive {
                &mut self.pos
            } else {
                &mut self.neg
            };
            lists[l.var.idx()].push(slot);
        }
        self.slots.push(Some(clause));
        self.live += 1;
    }

    fn remove(&mut self, slot: usize) -> Clause {
        self.live -= 1;
        self.slots[slot].take().expect("a live slot")
    }

    /// Move the clauses in `slots` after every other, in the order given.
    fn move_to_end(&mut self, slots: &[usize]) {
        for &slot in slots {
            let clause = self.remove(slot);
            self.push(clause);
        }
    }

    /// The live slots of `var`'s positive and negative clauses, in clause
    /// order. Its lists are left empty: the caller removes or moves them all.
    fn take_occurrences(&mut self, var: VarId) -> (Vec<usize>, Vec<usize>) {
        let slots = &self.slots;
        let take = |lists: &mut Vec<Vec<usize>>| {
            let mut list = lists
                .get_mut(var.idx())
                .map(std::mem::take)
                .unwrap_or_default();
            list.retain(|&slot| slots[slot].is_some());
            list
        };
        (take(&mut self.pos), take(&mut self.neg))
    }

    /// The clauses in `slots`, stripped of `pivot`.
    fn stripped(&self, slots: &[usize], pivot: VarId) -> Vec<Clause> {
        slots
            .iter()
            .map(|&slot| {
                let clause = self.slots[slot].as_ref().expect("a live slot");
                Clause::new(
                    clause
                        .literals
                        .iter()
                        .filter(|l| l.var != pivot)
                        .copied()
                        .collect(),
                )
            })
            .collect()
    }

    fn into_clauses(self) -> Vec<Clause> {
        self.slots.into_iter().flatten().collect()
    }
}

/// Eliminate variables via resolution (GPMC's `ElimVars`).
///
/// The blowup guard (`remaining.len() + resolvents.len() > max_clauses`) is
/// weaker than a strict resolvent-bounded check: after prior vars in the batch
/// have reduced the clause count, a nominally non-resolvent-bounded var
/// (pos*neg greater than pos+neg) may still fit under max_clauses and be
/// eliminated.
///
/// Returns `(eliminated_var_ids, forced_unit_literals)`.
pub(super) fn elim_vars(
    clauses: &mut Vec<Clause>,
    vars_to_elim: &[u32],
    max_clauses: usize,
    frozen: &rustc_hash::FxHashSet<VarId>,
) -> (Vec<u32>, Vec<Literal>) {
    let mut eliminated_ids: Vec<u32> = Vec::new();
    let mut forced_lits = Vec::new();
    let mut set = OccClauses::new(std::mem::take(clauses));

    for &v in vars_to_elim {
        if set.live > max_clauses {
            break;
        }
        match elim_single_var(&mut set, v, max_clauses, frozen, &mut forced_lits) {
            Some(true) => eliminated_ids.push(v),
            Some(false) => {}
            None => break,
        }
    }

    *clauses = set.into_clauses();
    (eliminated_ids, forced_lits)
}

/// Eliminate a single variable `v` via resolution. Returns `Some(true)` if
/// eliminated, `Some(false)` if skipped (no occurrences or pure literal), or
/// `None` if resolution exceeded `max_clauses` and the batch should stop.
///
/// A variable with clauses that is not eliminated has them moved after the
/// others, the positive ones first.
fn elim_single_var(
    set: &mut OccClauses,
    v: u32,
    max_clauses: usize,
    frozen: &rustc_hash::FxHashSet<VarId>,
    forced_lits: &mut Vec<Literal>,
) -> Option<bool> {
    let pivot = VarId::from_idx(v as usize);
    let (pos_slots, neg_slots) = set.take_occurrences(pivot);

    // If v has no remaining clauses (earlier resolutions in this batch removed
    // them all — e.g., two defined vars in the same XOR cluster), skip it here
    // so the end-of-round free-var scan credits its ×2 factor.
    if pos_slots.is_empty() && neg_slots.is_empty() {
        return Some(false);
    }

    // Pure literal in residual: only one polarity remains (originally,
    // or after earlier in-batch resolutions tautologized the other).
    // Forcing v is sound for SAT but UNSOUND for #SAT — dropping the
    // (v ∨ ...) clauses loses the models where v=0 satisfies them via
    // the other literals. Keep the v-clauses and skip this var; it
    // remains in the residual formula and contributes correctly.
    // See regression test `dve_pure_literal_on_defined_var_preserves_mc`.
    if pos_slots.is_empty() || neg_slots.is_empty() {
        set.move_to_end(&pos_slots);
        set.move_to_end(&neg_slots);
        return Some(false);
    }

    let Some(resolvents) = resolve_polarity_pairs(
        &set.stripped(&pos_slots, pivot),
        &set.stripped(&neg_slots, pivot),
        pivot,
        set.live - pos_slots.len() - neg_slots.len(),
        max_clauses,
        frozen,
        forced_lits,
    ) else {
        // Clause blowup: keep v's clauses and abort. Remaining vars are
        // retried in the next DVE round or aggressive cascade iteration.
        set.move_to_end(&pos_slots);
        set.move_to_end(&neg_slots);
        return None;
    };

    for &slot in pos_slots.iter().chain(&neg_slots) {
        set.remove(slot);
    }
    for resolvent in resolvents {
        set.push(resolvent);
    }
    Some(true)
}

/// The resolvent is the shared `cnf::resolve_sorted`; this loop is NOT unified
/// with `preprocess::bve_project`'s — DELIBERATELY SEPARATE. The contracts
/// differ on what decides model counts: this loop is COUNT-PRESERVING DVE, so a
/// unit resolvent forcing a FROZEN show/projected var is kept as a clause
/// rather than propagated, a pure-literal defined var is restored rather than
/// dropped, and the forced literals go back to the caller for its ×N
/// bookkeeping. `bve_project` is pure ∃-projection with no count bookkeeping:
/// it freely drops projected vars and never touches show vars.
fn resolve_polarity_pairs(
    pos_clauses: &[Clause],
    neg_clauses: &[Clause],
    pivot: VarId,
    remaining_len: usize,
    max_clauses: usize,
    frozen: &rustc_hash::FxHashSet<VarId>,
    forced_lits: &mut Vec<Literal>,
) -> Option<Vec<Clause>> {
    let mut resolvents: Vec<Clause> = Vec::new();
    for c1 in pos_clauses {
        for c2 in neg_clauses {
            // `elim_single_var` stripped `pivot` from both sides already.
            if let Some(merged) = crate::cnf::resolve_sorted(c1, c2, pivot) {
                // A unit resolvent on an unfrozen variable is also handed back
                // for propagation, which marks the variable as determined
                // (×1). It stays a clause until then, so a later elimination
                // in the same batch resolves against it.
                //
                // SOUNDNESS (projected counting): a unit resolvent forcing a
                // FROZEN (show/projected) variable must NOT be propagated
                // away — propagation deletes every clause mentioning the
                // var, so the show var vanishes from the residual and the
                // driver mis-counts it as free (×2) instead of forced (×1).
                // Kept as a clause it stays constrained, which preserves
                // ∃H.F exactly. See `dve_frozen_unit_resolvent_preserves_pmc`.
                if let [lit] = merged.as_slice()
                    && !frozen.contains(&lit.var)
                {
                    forced_lits.push(*lit);
                }
                resolvents.push(Clause::new(merged));
            }

            if remaining_len + resolvents.len() > max_clauses {
                return None;
            }
        }
    }
    Some(resolvents)
}

/// Snapshot of a single DVE round, used to decide whether to terminate the loop.
pub(super) struct RoundStats {
    pub(super) round: usize,
    pub(super) dve_elim: usize,
    pub(super) equiv_elim: usize,
    /// `dve_elim` count captured on the first round (`s.round == 0`) and
    /// then held fixed as the reference for the diminishing-returns check.
    /// Field name is 1-indexed ("round 1") matching the surrounding docs;
    /// the `s.round` counter itself is 0-indexed.
    pub(super) round1_dve_elim: usize,
    pub(super) vars_before: usize,
    pub(super) vars_after: usize,
    pub(super) clauses_before: usize,
    pub(super) clauses_after: usize,
    pub(super) orig_clause_count: usize,
    pub(super) progress: bool,
}

/// Whether `eliminated` of `vars_before` is too few for a first round to be
/// worth a second: the pass then ends after round 1.
pub(super) fn round1_too_few(eliminated: usize, vars_before: usize) -> bool {
    (eliminated as f64) < 0.02 * vars_before.max(1) as f64
}

pub(super) fn should_terminate_dve(s: &RoundStats) -> bool {
    if s.round == 0
        && s.dve_elim > 0
        && s.equiv_elim == 0
        && round1_too_few(s.dve_elim, s.vars_before)
    {
        return true;
    }
    if !s.progress {
        return true;
    }

    // `dve_round`'s resolution guard already refuses any single elimination
    // that grows the clause count; this only catches drift accumulated across
    // rounds.
    if s.clauses_after > (s.orig_clause_count as f64 * 1.1) as usize {
        return true;
    }

    // Strengthen-only rounds leave the counts unchanged even though progress
    // was made.
    if s.vars_after == s.vars_before && s.clauses_after == s.clauses_before {
        return true;
    }

    // From round 3 (`s.round >= 2`, 0-indexed) on, stop once elimination drops
    // below 5% of round 1's count.
    let dim_threshold = (s.round1_dve_elim / 20).max(3);
    s.dve_elim < dim_threshold && s.equiv_elim == 0 && s.round >= 2
}

pub(super) fn count_active_vars(clauses: &[Clause], num_vars: usize) -> usize {
    crate::cnf::occ::appearance_mask(clauses, num_vars)
        .into_iter()
        .filter(|&b| b)
        .count()
}

/// Prerequisite for `elim_vars`'s merge-based resolution.
pub(super) fn sort_clause_literals(clauses: &mut [Clause]) {
    for clause in clauses.iter_mut() {
        clause.literals.sort_by_key(|l| l.var);
    }
}

/// Length-first sort order is what makes `dedup()` catch every duplicate.
pub(super) fn dedup_clauses(clauses: &mut Vec<Clause>) {
    clauses.retain_mut(|clause| {
        match crate::cnf::normalize_literals(std::mem::take(&mut clause.literals)) {
            Some(literals) => {
                clause.literals = literals;
                true
            }
            None => false,
        }
    });
    clauses.sort_by(|a, b| {
        a.literals.len().cmp(&b.literals.len()).then_with(|| {
            a.literals
                .iter()
                .zip(b.literals.iter())
                .map(|(la, lb)| la.var.cmp(&lb.var).then(la.positive.cmp(&lb.positive)))
                .find(|o| !o.is_eq())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    clauses.dedup();
}

/// NOT unified with `preprocess::unit_propagation::propagate` — DELIBERATELY a
/// SEPARATE BCP flavor. This one is COUNT-PRESERVING: a forced FROZEN
/// (show/projected) literal is never propagated (its unit clause is retained so
/// the show var still counts ×1, not ×2 — see the `frozen` filter). It is
/// seed-driven (takes an already-forced list from resolution), mutates in place,
/// and signals UNSAT by leaving an empty clause and returning early.
/// `propagate` is equivalence-only (no frozen concept), self-discovers units
/// from the formula, returns a fresh clause vec, and signals UNSAT via a
/// canonical single empty clause with explicit assignment-array conflict
/// detection. The count contract differs, so the two are not merged.
///
/// Returns the variables it assigned. Each leaves every clause, so the caller
/// must record it as determined (×1); left unrecorded, it would read as free
/// (×2). Two forced literals of opposite sign leave the empty clause.
pub(super) fn propagate_forced(
    clauses: &mut Vec<Clause>,
    forced: &[Literal],
    frozen: &rustc_hash::FxHashSet<VarId>,
    num_vars: usize,
) -> Vec<VarId> {
    if forced.is_empty() {
        return Vec::new();
    }

    let mut value: Vec<Option<bool>> = vec![None; num_vars];
    let mut assigned: Vec<VarId> = Vec::new();
    let mut queue: Vec<Literal> = forced
        .iter()
        .copied()
        .filter(|l| !frozen.contains(&l.var))
        .collect();

    // Which clauses mention each literal, built once: a propagation touches
    // only the clauses its own literal appears in, rather than every clause in
    // the set per forced literal.
    let (mut pos_occ, mut neg_occ) = occ::occurrence_lists(clauses, num_vars);
    let mut working: Vec<Option<Vec<Literal>>> = clauses
        .iter_mut()
        .map(|clause| Some(std::mem::take(&mut clause.literals)))
        .collect();

    'propagate: while let Some(lit) = queue.pop() {
        let var = lit.var.idx();
        match value[var] {
            Some(v) if v == lit.positive => continue,
            Some(_) => {
                // The empty clause stays in the set: that is how this pass
                // reports UNSAT to its caller.
                working.push(Some(Vec::new()));
                break 'propagate;
            }
            None => {
                value[var] = Some(lit.positive);
                assigned.push(lit.var);
            }
        }
        let (satisfied, shortened) = if lit.positive {
            (
                std::mem::take(&mut pos_occ[var]),
                std::mem::take(&mut neg_occ[var]),
            )
        } else {
            (
                std::mem::take(&mut neg_occ[var]),
                std::mem::take(&mut pos_occ[var]),
            )
        };
        for ci in satisfied {
            working[ci] = None;
        }
        for ci in shortened {
            let Some(literals) = working[ci].as_mut() else {
                continue;
            };
            literals.retain(|l| l.var != lit.var);
            if literals.is_empty() {
                // The empty clause stays in the set: that is how this pass
                // reports UNSAT to its caller.
                break 'propagate;
            }
            if literals.len() == 1 {
                let unit = literals[0];
                // A newly-derived unit on a frozen show var also must not be
                // propagated (same invariant as the initial seed list).
                if !frozen.contains(&unit.var) {
                    queue.push(unit);
                }
            }
        }
    }

    *clauses = working.into_iter().flatten().map(Clause::new).collect();
    assigned
}

/// How many variables went. The count may be less than `defined.len()` if some
/// vars were non-resolvent-bounded and skipped for later retry.
pub(super) fn apply_elimination(
    clauses: &mut Vec<Clause>,
    defined: &[u32],
    fates: &mut [DveFate],
    max_clauses: usize,
    frozen: &rustc_hash::FxHashSet<VarId>,
) -> usize {
    sort_clause_literals(clauses);
    let (elim_ids, forced) = elim_vars(clauses, defined, max_clauses, frozen);
    let mut elim_count = elim_ids.len();

    for v in elim_ids {
        fates[v as usize] = DveFate::Defined;
    }

    // A forced variable is fixed, so it counts ×1 like a defined one.
    for v in propagate_forced(clauses, &forced, frozen, fates.len()) {
        if !fates[v.idx()].eliminated() {
            fates[v.idx()] = DveFate::Defined;
            elim_count += 1;
        }
    }
    dedup_clauses(clauses);

    elim_count
}

/// `known_defined` lists vars structurally known to be defined (e.g. from
/// syntactic gate detection); these bypass the SAT definability probe and go
/// straight to resolution.
///
/// The `max_clauses` ceiling handed to `apply_elimination` is always the
/// current clause count, so no elimination that grows the formula is
/// accepted. High-fanout defined vars are left in place for the downstream
/// compiler to absorb instead.
///
/// Preknown vars that the guard refuses stay in the formula. With
/// `probe_beside_gates` false the probe then skips the round, and the
/// outcome says so; with it true the probe runs beside them.
///
/// `fates` has one entry per variable of the formula.
pub(super) fn dve_round(
    clauses: &mut Cow<'_, [Clause]>,
    fates: &mut [DveFate],
    time_limit_ms: u64,
    known_defined: &rustc_hash::FxHashSet<VarId>,
    frozen: &rustc_hash::FxHashSet<VarId>,
    probe_beside_gates: bool,
    meter: &mut crate::preprocess::meter::PreprocessMeter,
) -> DveRoundOutcome {
    let num_vars = fates.len();
    let mut outcome = DveRoundOutcome::default();
    // Too large for the probe and no gate left to resolve: nothing to do.
    if clauses.len() > MAX_DUAL_CNF_CLAUSES
        && known_defined.iter().all(|v| fates[v.idx()].eliminated())
    {
        return outcome;
    }
    let (preknown, mut sat_candidates) =
        collect_round_candidates(clauses, num_vars, fates, known_defined, frozen);
    if preknown.is_empty() && sat_candidates.is_empty() {
        return outcome;
    }

    // Preknown vars are eliminated first, by resolution, without a probe.
    // Those the profitability guard refuses stay in the formula, and the probe
    // must not share them between the two copies of its dual formula: a
    // candidate defined only through such a gate would be eliminated, the gate
    // later eliminated as preknown although it no longer has a definition, and
    // the model count would be wrong (regression test
    // `dve_preknown_first_preserves_mc`). So the probe either skips the round,
    // or, with `probe_beside_gates`, gives each of them its own copy and leaves
    // it free in both, so a candidate is proven defined by the variables
    // outside the gates and a later elimination of a gate stays sound.
    if !preknown.is_empty() {
        let max_clauses = clauses.len();
        outcome.eliminated +=
            apply_elimination(clauses.to_mut(), &preknown, fates, max_clauses, frozen);
    }

    if !probe_beside_gates && known_defined.iter().any(|v| !fates[v.idx()].eliminated()) {
        outcome.probe_blocked = true;
        return outcome;
    }

    let mut remaining_preknown: Vec<u32> = known_defined
        .iter()
        .filter(|v| !fates[v.idx()].eliminated() && !frozen.contains(v))
        .map(|v| v.idx() as u32)
        .collect();
    remaining_preknown.sort_unstable();

    // Skip the SAT definability probe when the clause set is very large —
    // the dual-CNF encoding duplicates all candidate-touching clauses, which
    // causes OOM or stack overflow on multi-million-clause formulas.
    if !sat_candidates.is_empty() && clauses.len() <= MAX_DUAL_CNF_CLAUSES {
        sat_candidates.retain(|&v| !fates[v as usize].eliminated());
        if !sat_candidates.is_empty() {
            let sat_defined = pick_def_vars_over_with_meter(
                clauses,
                num_vars,
                &sat_candidates,
                &remaining_preknown,
                time_limit_ms,
                meter,
            );
            if !sat_defined.is_empty() {
                let max_clauses = clauses.len();
                outcome.eliminated +=
                    apply_elimination(clauses.to_mut(), &sat_defined, fates, max_clauses, frozen);
            }
        }
    }

    outcome
}

/// What one [`dve_round`] did.
#[derive(Default)]
pub(super) struct DveRoundOutcome {
    pub(super) eliminated: usize,
    /// Refused preknown vars stayed and the probe did not run.
    pub(super) probe_blocked: bool,
}

fn collect_round_candidates(
    clauses: &[Clause],
    num_vars: usize,
    fates: &[DveFate],
    known_defined: &rustc_hash::FxHashSet<VarId>,
    frozen: &rustc_hash::FxHashSet<VarId>,
) -> (Vec<u32>, Vec<u32>) {
    let graph = if num_vars <= PRIMAL_GRAPH_MAX_VARS {
        Some(PrimalGraph::new(num_vars, clauses))
    } else {
        None
    };
    let freq = occ::literal_frequency(clauses, num_vars);

    // Known-defined (gate) vars skip the SAT definability probe but still
    // respect the profitability guard on small formulas. On large formulas
    // (no primal graph), all gate vars bypass the filter — this is essential
    // for circuit encodings where gates have high downstream fanout.
    let mut sat_candidates: Vec<u32> = Vec::new();
    let mut preknown: Vec<u32> = Vec::new();
    let bypass_ve_filter = graph.is_none();
    for v in 0..num_vars {
        if fates[v].eliminated() || frozen.contains(&VarId::from_idx(v)) {
            continue;
        }
        if known_defined.contains(&VarId::from_idx(v)) {
            let pf = freq[v * 2] as u64;
            let nf = freq[v * 2 + 1] as u64;
            if pf == 0 && nf == 0 {
                continue;
            }
            if bypass_ve_filter || is_ve_candidate(graph.as_ref(), &freq, v) {
                preknown.push(v as u32);
            }
            // Gate vars that fail the VE filter are skipped this round —
            // strengthening may reduce their frequency enough to pass next round.
        } else if is_ve_candidate(graph.as_ref(), &freq, v) {
            sat_candidates.push(v as u32);
        }
    }

    // Sort both by total frequency (lowest first): cheaper dual-CNF probes for
    // SAT candidates, cheaper resolution for preknown.
    let freq_key = |&v: &u32| {
        let v = v as usize;
        freq[v * 2] + freq[v * 2 + 1]
    };
    sat_candidates.sort_by_key(freq_key);
    preknown.sort_by_key(freq_key);

    (preknown, sat_candidates)
}
