//! `--mode mc` and `--mode wmc`: the count-preserving chain.

use num_traits::{One, Zero};

use rustc_hash::FxHashMap;

use super::stage::{ArjunOutcome, arjun_stage, simplify_outcome, zero_weight_refutation};
use super::*;
use crate::preprocess::GateMarks;
use crate::preprocess::marks::{GateSplit, Held, split_marked};
use crate::preprocess::simplify::HeldFate;

/// `mc` / `wmc`: this crate's own simplify chain, then Arjun on what it
/// produced.
///
/// The weighted variant differs in four places: DVE is frozen on the
/// unequal-weight variables, the DVE stage is kept or reverted by
/// [`weighted_lift::dve_verdict`], each eliminated variable's factor is an
/// exact rational rather than a power of two, and the Arjun stage is a call of
/// its own ([`weighted_arjun_stage`]) with a keep-gate the plain stage does not
/// have.
///
/// Returns the bundle and the simplify checkpoint it was finished from. A
/// frontend session keeps the checkpoint when its retry policy can use it;
/// standalone preprocessing drops it, which changes nothing about the run.
pub(super) fn count_preserving_bundle_with_stage1(
    formula: &CnfFormula,
    meta: &CnfMeta,
    config: &RunConfig,
    mode: Mode,
) -> Result<(PreprocessBundle, CountStage1), VitriError> {
    let stage1 = count_stage1(formula, meta, config, mode);
    let bundle = finish_count_preserving_attempt(&stage1, config)?;
    Ok((bundle, stage1))
}

/// The count-preserving chain after simplify and before Arjun.
///
/// This is the one owned checkpoint an embedding frontend may keep while it
/// makes more than one Arjun attempt. It deliberately is not `Clone`: retries
/// borrow the same simplified formula and only copy the small per-attempt
/// report and telemetry values before Arjun updates them.
pub(super) struct CountStage1 {
    simplified: SimplifiedFormula,
    /// The marked gates' clauses, set apart before simplify (plain `mc` only).
    split: Option<GateSplit>,
    stage1_weights: Weights<Reduced>,
    stage1_lift: BigRational,
    stages: StageReport,
    telemetry: PreprocessTelemetry,
    mode: Mode,
}

impl CountStage1 {
    /// The wall this checkpoint took, which a retry starting from it inherits
    /// rather than spending again.
    pub(super) fn elapsed_ms(&self) -> u64 {
        self.telemetry.total_ms
    }
}

/// Run the count-preserving chain's simplify stage exactly once.
pub(super) fn count_stage1(
    formula: &CnfFormula,
    meta: &CnfMeta,
    config: &RunConfig,
    mode: Mode,
) -> CountStage1 {
    let started = std::time::Instant::now();
    let weighted = mode.is_weighted();
    let orig_nv = formula.num_vars() as usize;
    let orig_w = original_weights(meta, orig_nv, mode);
    let stages = StageReport {
        simplify: Some(simplify_outcome(config)),
        ..StageReport::default()
    };

    // ── Stage 1: the crate's own simplify chain ──────────────────────────────
    let purpose = if weighted {
        SimplifyPurpose::WeightedCount
    } else {
        SimplifyPurpose::Count
    };
    // Plain `mc` sets the marked gates apart first when simplify will strip
    // their dummy backbone units: simplify runs on the rest with every held
    // variable frozen.
    let split = (mode == Mode::Mc
        && config.stages.simplify
        && config.simplify.backbone_budget_ms.is_some())
    .then(|| split_marked(formula))
    .flatten();
    let mut simplify_config = preprocess_config(config, purpose, &orig_w);
    let input = match &split {
        Some((f, s)) => {
            diag!(
                "[marks] {} gates marked, {} clauses set apart, {} held variables",
                s.marked.len(),
                s.clauses.len(),
                s.held.len()
            );
            simplify_config.frozen_vars.extend(s.held.iter().copied());
            f
        }
        None => formula,
    };
    let mut simplified = simplify(input, &simplify_config);
    let split = split.map(|(_, s)| s);
    if let Some(s) = &split {
        let f = simplified.reduced_formula();
        let mut occurs = vec![false; f.num_vars() as usize];
        for c in f.clauses() {
            for l in &c.literals {
                occurs[l.var.idx()] = true;
            }
        }
        diag!(
            "[marks] stage 1 in {:.2} s: {} clauses, {} variables occur, of {} held",
            started.elapsed().as_secs_f64(),
            f.clauses().len(),
            occurs.iter().filter(|&&o| o).count(),
            s.held.len()
        );
    }
    let mut telemetry = PreprocessTelemetry::from_simplified(&simplified, config.stages.simplify);

    let mut folded = weighted_lift::folded_weights(&simplified, &orig_w);

    // Weighted DVE is only sound under restrictions: an elimination no scalar
    // can express (an unequal-weight DEFINED variable, or an equivalence chain
    // ending at an eliminated variable) costs the whole stage, which falls back
    // to the exact pre-DVE formula. `freeze = true` is safe here because the
    // unequal-weight vars are frozen out of DVE below, so any residual
    // elimination is one a scalar can express.
    if weighted {
        let revert = match weighted_lift::dve_verdict(&simplified, &folded, /*freeze=*/ true) {
            DveVerdict::Revert(why) => {
                diag!("c note: reverting dve ({why})");
                true
            }
            DveVerdict::Keep { .. } => false,
        };
        simplified.settle_dve(revert);
        if revert {
            folded = weighted_lift::folded_weights(&simplified, &orig_w);
        }
    }

    // Vtree construction needs at least one variable. When stripping removed
    // every one, the crate's own promotion puts a single backbone variable back
    // into the live set (as a unit clause, so it still contributes ×1 and the
    // lift is unchanged), so there is always something to build a vtree over.
    // Skip when `split` is active: `finish_marked` handles `next == 0` on its
    // own, and promoting `backbone[0]` here could resurrect a marked gate.
    if split.is_none()
        && !crate::cnf::contains_empty_clause(simplified.reduced_formula().clauses())
        && simplified.reduced_formula().num_vars() == 0
    {
        simplified.promote_all_backbone_to_live();
    }

    // The weight vector the count over stage 1's output must be taken under, and
    // the scalar stage 1 owes. `folded` already reflects the settled stages
    // (`equiv_reduced` and, when kept, `dve_reduced`), and backbone promotion
    // only fires when zero variables survived (so `equiv_reduced` folded nothing).
    // Stage 1's own renumbering, read as the correspondence it is: reduced
    // index `i` carries the folded weight of the original variable it stands for.
    let stage1_weights = simplified.composed_var_map().carry_weights(&folded);
    let stage1_lift = if weighted {
        weighted_lift::weighted_lift(&simplified, &orig_w, &folded)
    } else {
        BigRational::one()
    };

    telemetry.total_ms = started.elapsed().as_millis() as u64;
    CountStage1 {
        simplified,
        split,
        stage1_weights,
        stage1_lift,
        stages,
        telemetry,
        mode,
    }
}

/// Finish one Arjun attempt over an already-owned simplify checkpoint.
///
/// Kept separate from [`count_preserving_bundle_with_stage1`] so a frontend session
/// can retry Arjun without replaying simplify or cloning its formula.
///
/// The bundle comes back unfinished: `total_ms` and the deterministic clock's
/// decision trace are [`finish_bundle`](super::finish_bundle)'s, which every
/// route into preprocessing calls.
pub(super) fn finish_count_preserving_attempt(
    stage1: &CountStage1,
    config: &RunConfig,
) -> Result<PreprocessBundle, VitriError> {
    if let Some(split) = &stage1.split {
        return Ok(finish_marked(stage1, split));
    }
    let weighted = stage1.mode.is_weighted();
    finish_count_preserving_attempt_using(stage1, config, |formula, weights, report, telemetry| {
        if weighted {
            weighted_arjun_stage(formula, weights, config, report, telemetry)
        } else {
            plain_arjun_stage(formula, config, report, telemetry)
        }
    })
}

/// The single finish path, with the Arjun invocation supplied by its caller.
/// The seam keeps the production composition singular and lets private tests
/// exercise reuse with deterministic Arjun outcomes.
fn finish_count_preserving_attempt_using(
    stage1: &CountStage1,
    config: &RunConfig,
    run_arjun: impl FnOnce(
        &CnfFormula,
        &Weights<Reduced>,
        &mut StageReport,
        &mut PreprocessTelemetry,
    ) -> Result<CountArjun, VitriError>,
) -> Result<PreprocessBundle, VitriError> {
    let simplified = &stage1.simplified;
    let mut stages = stage1.stages.clone();
    let mut telemetry = stage1.telemetry;

    // Preprocessing derived the empty clause: the instance is UNSAT.
    if let Some(bundle) = count_refuted(
        simplified.reduced_formula().clauses(),
        stage1,
        &stages,
        telemetry,
    ) {
        return Ok(bundle);
    }

    // ── Stage 2: Arjun, on what stage 1 produced ──────────────────────────────
    let arjun = run_arjun(
        simplified.reduced_formula(),
        &stage1.stage1_weights,
        &mut stages,
        &mut telemetry,
    )?;
    // Arjun refuted the instance.
    if let Some(f) = arjun.reduced_formula()
        && let Some(bundle) = count_refuted(f.clauses(), stage1, &stages, telemetry)
    {
        return Ok(bundle);
    }
    // The formula the stage was given, because that is what a caller
    // re-reducing a derived formula starts from: only when asked, since it is a
    // second whole formula held in memory, and only beside a kept reduction,
    // since otherwise the bundle exports that very formula.
    let arjun_input = (config.retain_arjun_input && arjun.kept().is_some())
        .then(|| simplified.reduced_formula().clone());

    // Attributed rather than fused: the simplify chain's share belongs to the
    // whole run and is applied once, while a caller re-reducing a formula
    // derived from `arjun_input` reconciles against the Arjun share alone.
    // Weighted, neither half is a power of two and both stay zero — the lift is
    // `PreprocessRecord::weight_lift` there.
    let count_lift = if stage1.mode.is_weighted() {
        CountLift::default()
    } else {
        CountLift {
            simplify_pow2: simplified.count_lift_pow2(0),
            arjun_pow2: arjun_multiplier_exp(&arjun),
        }
    };
    let record = count_preserving_record(stage1, &arjun, count_lift);
    let (reduced, learnt_clauses_reduced_dimacs, independent_support_reduced) =
        unpack_count_arjun(arjun, simplified, config.arjun.export_learned_clauses);
    Ok(PreprocessBundle {
        reduced,
        record,
        learnt_clauses_reduced_dimacs,
        stages,
        count_lift,
        telemetry,
        decision_trace: simplified.decision_trace.clone(),
        arjun_input,
        independent_support_reduced,
        gate_marks: None,
    })
}

/// The finish of a plain count whose marked gates were set apart.
///
/// Stage 1's formula gets back every held variable stripping took as
/// unconstrained (their factor of two comes out of the lift). Arjun is not
/// called: the split is taken only when every variable is a function of the
/// held ones, which Arjun would have to keep. Then the set-apart clauses are
/// written over stage 1's formula, the marked gates numbered last.
fn finish_marked(stage1: &CountStage1, split: &GateSplit) -> PreprocessBundle {
    let simplified = &stage1.simplified;
    let mut stages = stage1.stages.clone();
    let telemetry = stage1.telemetry;
    if let Some(bundle) = count_refuted(
        simplified.reduced_formula().clauses(),
        stage1,
        &stages,
        telemetry,
    ) {
        return bundle;
    }
    let fates = simplified
        .held_fates(&split.held)
        .unwrap_or_else(|v| panic!("DVE eliminated the held variable {}", v.to_dimacs()));
    let base = simplified.reduced_formula();
    let ns = base.num_vars();
    let mut next = ns;
    // A held variable stripped as unconstrained, or left free by DVE, comes
    // back as a variable of its own (one per DVE variable).
    let mut held: FxHashMap<VarId, Held> = FxHashMap::default();
    let mut dve_free: FxHashMap<VarId, VarId> = FxHashMap::default();
    let fresh = |next: &mut u32| {
        *next += 1;
        VarId::from_idx(*next as usize - 1)
    };
    for (&o, fate) in split.held.iter().zip(fates) {
        let h = match fate {
            HeldFate::At(h) => h,
            HeldFate::Dead => Held::Lit(Literal::pos(fresh(&mut next))),
            HeldFate::DveFree(l) => {
                let v = *dve_free.entry(l.var).or_insert_with(|| fresh(&mut next));
                Held::Lit(Literal::new(v, l.positive))
            }
        };
        held.insert(o, h);
    }
    let resurrected = next - ns;
    stages.arjun = Some(StageOutcome::Skipped(SkipReason::NothingToDo));
    // A formula needs a variable to build a tree over; a unit adds none to the
    // count.
    let final_base = if next == 0 {
        CnfFormula::from_parts(1, vec![Clause::new(vec![Literal::pos(VarId::from_idx(0))])])
    } else {
        CnfFormula::from_parts(next, base.clauses().to_vec())
    };
    let (reduced, gate_marks) = split.attach(&final_base, &held);
    diag!(
        "[marks] {} variables and {} clauses, {} of them marked gates",
        reduced.num_vars(),
        reduced.clauses().len(),
        gate_marks.definitions.len()
    );
    let count_lift = CountLift {
        simplify_pow2: simplified.count_lift_pow2(0) - resurrected,
        arjun_pow2: 0,
    };
    let mut record = count_preserving_record(stage1, &CountArjun::Skipped, count_lift);
    let resurrected_dve_free_orig: Vec<u32> = dve_free
        .keys()
        .map(|&v| VarId::from_idx(simplified.pre_dve_var_to_original(v.idx())).get())
        .collect();
    reattach_in_record(
        &mut record,
        split,
        &held,
        ns,
        &resurrected_dve_free_orig,
        &gate_marks,
    );
    PreprocessBundle {
        reduced,
        record,
        learnt_clauses_reduced_dimacs: Vec::new(),
        stages,
        count_lift,
        telemetry,
        decision_trace: simplified.decision_trace.clone(),
        arjun_input: None,
        independent_support_reduced: None,
        gate_marks: Some(gate_marks),
    }
}

fn count_refuted(
    clauses: &[crate::cnf::Clause],
    stage1: &CountStage1,
    stages: &StageReport,
    telemetry: PreprocessTelemetry,
) -> Option<PreprocessBundle> {
    let simplified = &stage1.simplified;
    refuted(
        clauses,
        simplified.original_num_vars,
        stage1.mode,
        None,
        stages,
        telemetry,
        simplified.decision_trace.as_ref(),
    )
}

/// The harvest is in the space of the formula Arjun produced, which is the
/// one being exported — so it travels only with a reduction that was KEPT.
/// A discarded or absent one leaves the export in stage 1's numbering, where
/// those clause literals would name different variables.
fn unpack_count_arjun(
    arjun: CountArjun,
    simplified: &SimplifiedFormula,
    export_learned_clauses: bool,
) -> (CnfFormula, Vec<Vec<i32>>, Option<ShowSet<Reduced>>) {
    let (reduced, learnt_clauses, independent_support) = match arjun {
        CountArjun::Plain(ar) => (ar.formula, ar.learnt_clauses, Some(ar.independent_support)),
        CountArjun::Weighted(ar) => (ar.formula, Vec::new(), None),
        CountArjun::Skipped => (simplified.reduced_formula().clone(), Vec::new(), None),
    };
    // The harvest leaves no file behind, so this line is how a run that asked
    // for it can tell "Arjun derived none" from "the request went nowhere".
    if export_learned_clauses {
        diag!(
            "c note: exporting {} learnt clauses from arjun",
            learnt_clauses.len(),
        );
    }
    (reduced, learnt_clauses, independent_support)
}

/// The exponent the Arjun stage earned, or zero when it produced nothing to
/// keep. Read off the reduction rather than recomputed, and in one place, so it
/// cannot disagree with the exponent the record composes.
fn arjun_multiplier_exp(arjun: &CountArjun) -> u32 {
    match arjun {
        CountArjun::Plain(ar) => ar.multiplier_exp,
        // A weighted reduction's lift is a rational, not an exponent.
        CountArjun::Weighted(_) | CountArjun::Skipped => 0,
    }
}

/// Outcome of the count-preserving chain's Arjun stage. Its plain reduction is
/// show-blind, which is the whole of what distinguishes it from the projected
/// chain's.
pub(super) type CountArjun = ArjunOutcome<ArjunResult, ArjunWeightedResult>;

/// The clause-blowup gate both count-preserving stages apply: a reduction that
/// GREW the clause count compiles worse despite having fewer variables, so it is
/// discarded rather than exported.
pub(super) fn grew_clause_count(
    baseline_clauses: usize,
    reduced: &CnfFormula,
) -> Option<DiscardReason> {
    (!arjun_keep_reduction(ArjunKeep::ClauseCount {
        raw_clauses: baseline_clauses,
        reduced_clauses: reduced.clauses().len(),
    }))
    .then_some(DiscardReason::NotSmaller)
}

/// Plain (`mc`) Arjun over `formula` (already reduced by stage 1). The one
/// chain whose stage a monotone formula may skip ([`SkipReason::Monotone`]).
pub(super) fn plain_arjun_stage(
    formula: &CnfFormula,
    config: &RunConfig,
    report: &mut StageReport,
    telemetry: &mut PreprocessTelemetry,
) -> Result<CountArjun, VitriError> {
    let ar = arjun_stage(
        formula,
        config,
        Mode::Mc,
        report,
        telemetry,
        |deadline, no_sbva| run_arjun_anytime(formula, deadline, config.arjun, no_sbva),
        |ar| {
            grew_clause_count(
                config
                    .arjun_clause_growth
                    .clause_count_baseline(formula.clauses().len()),
                &ar.formula,
            )
        },
    )?;
    Ok(ar.map_or(CountArjun::Skipped, CountArjun::Plain))
}

/// Weighted (`wmc`) Arjun over stage 1's formula and stage 1's FOLDED weights.
///
/// Two gates, applied in order: the weighted usability gate (`ArjunKeep::Weighted`
/// — a full solve drops weighted mass its multiplier does not carry) and then
/// the shared clause-blowup gate.
pub(super) fn weighted_arjun_stage(
    formula: &CnfFormula,
    weights: &Weights<Reduced>,
    config: &RunConfig,
    report: &mut StageReport,
    telemetry: &mut PreprocessTelemetry,
) -> Result<CountArjun, VitriError> {
    let ar = arjun_stage(
        formula,
        config,
        Mode::Wmc,
        report,
        telemetry,
        |deadline, no_sbva| {
            run_arjun_weighted_anytime(
                formula,
                &weights.to_dimacs_pairs(),
                deadline,
                config.arjun,
                no_sbva,
            )
        },
        |ar| {
            if !arjun_keep_reduction(ArjunKeep::weighted_for(formula.num_vars(), ar)) {
                return Some(DiscardReason::WeightedUnusable);
            }
            // Ahead of the growth gate, which a configuration may overrule.
            let zero_weight = weights
                .as_pairs()
                .iter()
                .any(|(p, n)| p.is_zero() || n.is_zero());
            if let Some(why) = zero_weight_refutation(zero_weight, formula, &ar.formula, config) {
                return Some(why);
            }
            grew_clause_count(
                config
                    .arjun_clause_growth
                    .clause_count_baseline(formula.clauses().len()),
                &ar.formula,
            )
        },
    )?;
    Ok(ar.map_or(CountArjun::Skipped, CountArjun::Weighted))
}

/// Assemble the count-preserving chain's record from its two completed stages.
/// Every number here is read off `stage1` / `arjun` and composed — nothing is
/// recomputed, and nothing is inferred from the shape of the formulas.
pub(super) fn count_preserving_record(
    stage1: &CountStage1,
    arjun: &CountArjun,
    count_lift: CountLift,
) -> PreprocessRecord {
    let simplified = &stage1.simplified;
    let mode = stage1.mode;
    let original_num_vars = simplified.original_num_vars;
    let weighted = mode.is_weighted();
    // Stage 1's map: index in `reduced_formula()` → ORIGINAL variable id, via the
    // ONE composed map on `SimplifiedFormula`. Never sign-flipped: stage 1 only
    // ever substitutes ELIMINATED variables, so a survivor stands for itself.
    let stage1_to_original =
        |j: usize| VarId::from_idx(simplified.reduced_var_to_original(j)).to_dimacs();

    // Compose stage 2 on top. Arjun's map is INPUT(=stage 1 output) var →
    // signed reduced literal; invert it and push each entry through stage 1's
    // map to land in the original space.
    let reduced_to_original_dimacs = match arjun.kept() {
        Some(kept) => kept
            .var_map()
            .invert_composed(kept.reduced_formula().num_vars(), stage1_to_original),
        None => simplified.composed_var_map(),
    };

    let (mut forced_literals_original_dimacs, mut free_vars_original_dimacs) =
        simplified.stripped_forced_and_free();
    // DVE's own free variables. They are already inside `free_var_exp()`, so
    // naming them here is what makes `free_vars_original_dimacs.len()` add up to the
    // crate's share of the exponent instead of under-reporting it. They are named
    // by DVE-INPUT var, which `pre_dve_var_to_original` maps to the original
    // space; disjoint from the stripped `dead` set by construction (stripping
    // runs before DVE, so a stripped variable is not a DVE input).
    if let Some(dve) = simplified.dve_reduced.as_ref() {
        for j in dve.free_vars() {
            free_vars_original_dimacs
                .push(VarId::from_idx(simplified.pre_dve_var_to_original(j)).get());
        }
    }
    if let CountArjun::Plain(ar) = arjun {
        // Arjun's backbone is in the space of the formula it was HANDED (=
        // stage 1's output), so each literal maps back through stage 1's map
        // alone. Kept only for variables Arjun actually removed — a variable
        // still present in `reduced.cnf` is not a "forced literal" of this
        // bundle even if it happens to be forced.
        for l in &ar.backbone {
            let j = l.var.idx();
            if ar.input_to_reduced_lit.get(l.var).is_some() {
                continue;
            }
            let o = stage1_to_original(j);
            forced_literals_original_dimacs.push(if l.positive { o } else { -o });
        }
    }

    // The weights the reduced count is taken under: stage 1's folded weights,
    // pushed through Arjun's own renumbering when it ran (Arjun reports the
    // reduced weight table itself, which already carries whatever it folded).
    // Unweighted, the whole lift is this crate's own free-variable exponent with
    // Arjun's multiplier folded in — the same `count_lift(extra_pow2)`
    // composition a consumer applies. Weighted, each of those variables
    // contributes a rational instead, and stage 1 owes one of its own.
    let (arjun_rational, final_weights) = match arjun {
        CountArjun::Weighted(ar) => (ar.multiplier.clone(), Some(ar.weights.clone())),
        CountArjun::Plain(_) | CountArjun::Skipped => (
            BigRational::one(),
            weighted.then(|| stage1.stage1_weights.clone()),
        ),
    };
    let lift = if weighted {
        RecordLift::Weight(&stage1.stage1_lift * arjun_rational)
    } else {
        RecordLift::Pow2(count_lift.total_pow2())
    };

    PreprocessRecord {
        forced_literals_original_dimacs,
        free_vars_original_dimacs,
        reduced_weights: final_weights.as_ref().map(Weights::to_record_rows),
        // `original_to_reduced_dimacs` stays absent: gate detection, DVE and
        // Arjun each remove a variable whose value a model of `reduced.cnf`
        // does not determine, so no total map over the original variables exists
        // to write. A count does not need one.
        ..PreprocessRecord::new(mode, lift, original_num_vars, reduced_to_original_dimacs)
    }
}

#[cfg(test)]
mod tests;

/// `record` with what stage 1 fixed or freed of the set-apart variables
/// undone: each marked gate and each held variable stands for its original
/// variable again, and none of them is forced or free.
fn reattach_in_record(
    record: &mut PreprocessRecord,
    split: &GateSplit,
    held: &FxHashMap<VarId, Held>,
    ns: u32,
    resurrected_dve_free_orig: &[u32],
    marks: &GateMarks,
) {
    let num_vars = marks.unmarked as usize + marks.definitions.len();
    let mut map: Vec<Option<i32>> = record.reduced_to_original_dimacs.iter().collect();
    map.resize(num_vars, None);
    for &o in &split.held {
        if let Some(&Held::Lit(x)) = held.get(&o)
            && x.var.idx() >= ns as usize
            && map[x.var.idx()].is_none()
        {
            let o = o.to_dimacs();
            map[x.var.idx()] = Some(if x.positive { o } else { -o });
        }
    }
    for (i, g) in split.marked.iter().enumerate() {
        map[marks.unmarked as usize + i] = Some(g.to_dimacs());
    }
    record.reduced_to_original_dimacs = VarMap::from_entries(map);
    let restored = |v: u32| {
        let var = VarId::from_dimacs(v as i32);
        split.marked.binary_search(&var).is_ok()
            || matches!(held.get(&var), Some(Held::Lit(_)))
            || resurrected_dve_free_orig.contains(&v)
    };
    record
        .forced_literals_original_dimacs
        .retain(|l| !restored(l.unsigned_abs()));
    record.free_vars_original_dimacs.retain(|&v| !restored(v));
}
