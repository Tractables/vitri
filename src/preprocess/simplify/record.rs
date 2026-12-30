//! What a simplification produced: the reduced formula, what happened
//! to each original variable, and the lift that turns a count of the
//! reduced formula back into a count of the original.

use super::*;
use crate::preprocess::dve::types::{self, DveFate};

/// Measurements produced by the simplify chain's existing phase clocks.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SimplifyTelemetry {
    pub total_ms: u64,
    pub backbone_ms: Option<u64>,
    pub equivalence_ms: Option<u64>,
    pub dve_ms: Option<u64>,
    pub backbone_found: usize,
    pub backbone_probes: usize,
}

/// Result of unified simplification: the most reduced formula, and what each
/// stage that produced it did to the variables.
///
/// The formula is held once. Each stage replaces it as it runs and keeps only
/// its own record (a stripping, an equivalence mapping, a renumbering), so a
/// large formula is not carried through vtree construction in one copy per
/// stage.
pub(crate) struct SimplifiedFormula {
    /// Variable count of the formula simplification was given.
    pub original_num_vars: u32,

    /// The output of the last stage that ran, or a copy of the input when none
    /// ran: what [`Self::reduced_formula`] returns.
    pub reduced: CnfFormula,

    /// The equivalence reduction, when it ran: only representative variables
    /// remain in [`Self::reduced`] after it. None if no preprocessing was run,
    /// no equivalences were found, or equiv reduction was skipped (e.g. when
    /// using a loaded vtree).
    pub equiv_reduced: Option<EquivReduction>,

    /// After definite variable elimination (only when the contract's
    /// [`StageSet`] carries a DVE budget — see [`SimplifyPurpose`]).
    /// Defined variables are eliminated permanently — they contribute factor 1,
    /// free variables contribute factor `2^num_free` to the model count.
    pub dve_reduced: Option<DveReduction>,

    /// What variable stripping took out, when it ran.
    pub stripped: Option<VariableStripping>,

    /// Work attempted by this invocation, including a DVE result later rejected
    /// by the meaningful-elimination or weighted-soundness gate.
    pub telemetry: SimplifyTelemetry,

    /// Deterministic control-flow decisions made by this simplify chain.
    pub decision_trace: Option<crate::bundle::PreprocessDecisionTrace>,
}

/// Result of variable stripping before vtree construction.
///
/// Two categories of variables are removed:
/// - **Backbone (forced)**: determined by unit clauses; contribute factor 1 to model count
/// - **Dead (eliminated)**: zero clause occurrences after preprocessing; contribute factor 2
///
/// Both are excluded from the primal graph to improve tree decomposition quality
/// and recorded in the bundle for model count lifting or reconstruction.
pub(crate) struct VariableStripping {
    /// Forced literals: (original var, positive polarity).
    pub backbone: Vec<(VarId, bool)>,
    pub dead: Vec<VarId>,
    /// Original variable space → stripped variable space (only live vars kept).
    pub renumbering: Renumber,
}

/// Result of equivalence-based reduction.
pub(crate) struct EquivReduction {
    /// Equivalence mapping: rep → equivs, var → rep, etc.
    pub mapping: EquivMapping,
    /// Stripped variable space → equiv-reduced space (only representatives kept).
    pub renumbering: Renumber,
}

/// Where simplify took a variable it was asked to hold
/// ([`SimplifiedFormula::held_fates`]).
pub(crate) enum HeldFate {
    /// A literal of the reduced formula, or a constant.
    At(crate::preprocess::marks::Held),
    /// Stripped as unconstrained: it occurs in no clause simplify kept.
    Dead,
    /// This literal of a variable DVE was given and left in no clause.
    DveFree(Literal),
}

/// Result of definite variable elimination.
///
/// DVE-eliminated variables are never re-introduced: they either are uniquely
/// determined by the remaining variables (contribute factor 1) or are free
/// (contribute factor `2^num_free`). Callers that count models on the reduced
/// formula must multiply the model count by `2^num_free` to recover the count
/// over the pre-DVE variable space.
pub(crate) struct DveReduction {
    /// The formula DVE was given, kept only while a weighted run may still
    /// revert the stage ([`SimplifiedFormula::settle_dve`]).
    pub pre_dve: Option<CnfFormula>,
    /// DVE-input variable space → surviving space.
    pub renumbering: Renumber,
    /// What DVE did with each variable it was given, indexed by DVE-input id.
    /// The weighted path reads the [`DveFate::Equiv`] representative to FOLD the
    /// eliminated side's per-literal weights into it instead of reverting.
    pub fates: Vec<DveFate>,
}

impl DveReduction {
    /// Free variables — each contributes a factor of 2 to the model count.
    pub(crate) fn num_free(&self) -> usize {
        self.free_vars().count()
    }

    /// DVE-input ids of the variables DVE left free.
    pub(crate) fn free_vars(&self) -> impl Iterator<Item = usize> + '_ {
        types::free_vars(&self.fates)
    }
}

/// What preprocessing did to one ORIGINAL variable, as
/// [`SimplifiedFormula::original_fates`] reports it.
///
/// The three variants are exhaustive over a function-preserving run: a
/// variable either survives as some literal of a reduced variable, is fixed to a
/// constant, or is constrained by nothing at all. Reading an original assignment
/// off a reduced model is one lookup per original variable, with no chain to
/// follow — an equivalence partner reports the reduced index of its
/// REPRESENTATIVE, already resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OriginalFate {
    /// Equal to a literal of the reduced variable at index `index`
    /// ([`VarId::idx`], in [`SimplifiedFormula::reduced_formula`]): the same
    /// literal when
    /// `same_polarity`, the negated one otherwise. A variable that survived
    /// untouched reports itself with `same_polarity: true`.
    Variable {
        /// Variable index ([`VarId::idx`]) in the reduced formula.
        index: usize,
        /// `true` when the original equals that variable, `false` when it
        /// equals its negation.
        same_polarity: bool,
    },
    /// Fixed to a constant by preprocessing — a backbone literal. Every model of
    /// the original formula gives it this value.
    Forced(bool),
    /// Constrained by nothing: it occurs in no clause preprocessing kept, so
    /// both values extend every reduced model. These are the variables the
    /// `2^k` factor of [`count_lift_pow2`](SimplifiedFormula::count_lift_pow2)
    /// counts.
    Unconstrained,
}

impl SimplifiedFormula {
    /// Most reduced formula available.
    ///
    /// This must be consistent with the vtree: the formula a consumer takes
    /// its count over and the vtree built for it are the same variable space.
    pub(crate) fn reduced_formula(&self) -> &CnfFormula {
        &self.reduced
    }

    /// Settle a DVE stage a weighted run may still revert: `revert` puts back
    /// the formula DVE was given and drops the stage, which restores the exact
    /// pre-DVE result (every later reader composes the stages that are
    /// present); otherwise the kept copy of that formula is released.
    pub(crate) fn settle_dve(&mut self, revert: bool) {
        let Some(dve) = self.dve_reduced.as_mut() else {
            return;
        };
        let pre_dve = dve.pre_dve.take();
        if revert {
            self.reduced = pre_dve.expect("a revertible DVE stage keeps the formula it was given");
            self.dve_reduced = None;
        }
    }

    /// Exponent of the `2^k` count correction owed to *this formula's own*
    /// reductions: DVE free vars plus stripped dead vars. The count-preserving
    /// chain adds its caller-side exponent (Arjun's multiplier) on top via
    /// [`SimplifiedFormula::count_lift_pow2`].
    pub(crate) fn free_var_exp(&self) -> u32 {
        let dve_free = self.dve_reduced.as_ref().map(|d| d.num_free()).unwrap_or(0);
        let dead = self.stripped.as_ref().map(|s| s.dead.len()).unwrap_or(0);
        (dve_free + dead) as u32
    }

    /// The exponent of the `2^k` cardinality lift a chain publishes: this
    /// formula's own free-variable exponent plus `extra_pow2`, which is the
    /// Arjun stage's multiplier.
    ///
    /// Preprocessing removes variables in one count-affecting way: a free or
    /// unconstrained variable — DVE-free, stripped dead, Arjun-eliminated —
    /// doubles the count, and they are collected into this single factor. A
    /// determined variable (backbone, equivalence, DVE-defined) is factor 1 and
    /// does not appear here.
    pub(crate) fn count_lift_pow2(&self, extra_pow2: u32) -> u32 {
        self.free_var_exp() + extra_pow2
    }

    /// Stripped-space variable `sid` → index of the ORIGINAL variable it stands
    /// for. The identity when no stripping ran.
    ///
    /// This is the outer half of
    /// [`pre_dve_var_to_original`](Self::pre_dve_var_to_original) — callers
    /// that already hold a stripped-space id need exactly this half, without
    /// the equivalence peel in front of it.
    pub(crate) fn stripped_var_to_original(&self, sid: VarId) -> usize {
        match self.stripped.as_ref() {
            Some(s) => s.renumbering.old_id(sid).idx(),
            None => sid.idx(),
        }
    }

    /// Pre-DVE variable index `j` (the equiv-reduced / stripped space) → index
    /// of the ORIGINAL variable it stands for.
    ///
    /// THE composition of the two id-renumbering stages, in the order they
    /// run: equivalence reduction renumbers into the *stripped* space, and
    /// stripping renumbers into the *original* space — one composition, not
    /// one per call site.
    pub(crate) fn pre_dve_var_to_original(&self, j: usize) -> usize {
        self.stripped_var_to_original(self.peel_equiv(VarId::from_idx(j)))
    }

    /// DVE-input variable → the stripped-space id it stands for: the first of
    /// the two renumbering stages undone, and only that. With no equivalence
    /// reduction the two spaces are the same one.
    fn peel_equiv(&self, j: VarId) -> VarId {
        match self.equiv_reduced.as_ref() {
            Some(eq) => eq.renumbering.old_id(j),
            None => j,
        }
    }

    /// `frozen` — ORIGINAL variable indices — translated into the DVE-INPUT
    /// space, the equiv-reduced / stripped space DVE is handed.
    ///
    /// A DVE-input variable is frozen when the original variable its
    /// representative stands for is frozen, OR when any equivalence partner
    /// folded onto that representative is. The partner half is what the raw
    /// representative misses: an equal-weight representative that absorbed an
    /// unequal-weight partner carries the partner's weight after the fold, so
    /// eliminating it would be non-scalar all the same.
    pub(crate) fn frozen_in_dve_space(
        &self,
        frozen: &rustc_hash::FxHashSet<VarId>,
        dve_input_num_vars: u32,
    ) -> rustc_hash::FxHashSet<VarId> {
        let mut out = rustc_hash::FxHashSet::default();
        if frozen.is_empty() {
            return out;
        }
        for j in 0..dve_input_num_vars as usize {
            let rep_s = self.peel_equiv(VarId::from_idx(j));
            let mut is_frozen =
                frozen.contains(&VarId::from_idx(self.stripped_var_to_original(rep_s)));
            if !is_frozen
                && let Some(eq) = self.equiv_reduced.as_ref()
                && let Some(partners) = eq.mapping.rep_to_equivs.get(&rep_s)
            {
                is_frozen = partners.iter().any(|&p| {
                    frozen.contains(&VarId::from_idx(self.stripped_var_to_original(p.var)))
                });
            }
            if is_frozen {
                out.insert(VarId::from_idx(j));
            }
        }
        out
    }

    /// [`reduced_formula`](Self::reduced_formula) variable index `i` → index of the
    /// ORIGINAL variable it stands for: peel the DVE layer (survivor → DVE-input
    /// id), then apply [`pre_dve_var_to_original`](Self::pre_dve_var_to_original).
    /// Without DVE the two agree.
    pub(crate) fn reduced_var_to_original(&self, i: usize) -> usize {
        let j = match self.dve_reduced.as_ref() {
            Some(d) => d.renumbering.old_id(VarId::from_idx(i)).idx(),
            None => i,
        };
        self.pre_dve_var_to_original(j)
    }

    /// What STRIPPING removed, in the ORIGINAL space and in the spelling
    /// [`crate::bundle::PreprocessRecord`] publishes: the forced literals as
    /// signed DIMACS, the dead (unconstrained) variables as their numbers. Empty
    /// when no stripping ran.
    pub(crate) fn stripped_forced_and_free(&self) -> (Vec<i32>, Vec<u32>) {
        match self.stripped.as_ref() {
            Some(s) => (
                s.backbone
                    .iter()
                    .map(|&(v, pos)| Literal::new(v, pos).to_dimacs())
                    .collect(),
                s.dead.iter().map(|v| v.get()).collect(),
            ),
            None => (Vec::new(), Vec::new()),
        }
    }

    /// The reduced→original map for a chain that ran NO renumbering stage after
    /// this one: every [`reduced_formula`](Self::reduced_formula) index maps to the
    /// original variable it stands for, and no entry can be missing. A chain
    /// with a later stage composes that stage's map on top of this one instead.
    pub(crate) fn composed_var_map(
        &self,
    ) -> crate::preprocess::VarMap<crate::cnf::Reduced, crate::cnf::Original> {
        (0..self.reduced_formula().num_vars() as usize)
            .map(|j| Some(VarId::from_idx(self.reduced_var_to_original(j)).to_dimacs()))
            .collect()
    }

    /// What became of every ORIGINAL variable, in original-variable order:
    /// `original_fates()[o.idx()]` describes original variable `o`, and the
    /// vector covers the whole original variable space.
    ///
    /// The TOTAL inverse of [`reduced_var_to_original`](Self::reduced_var_to_original),
    /// and the only direction in which a variable preprocessing dropped can still
    /// be named. Composed from the same two renumbering stages, read the other
    /// way: stripping says which variables left and why, and the equivalence
    /// reduction says which representative each survivor folded onto.
    ///
    /// **Totality has a precondition**: no count-only stage may have run. Gate
    /// detection and DVE remove a variable determined by a FUNCTION of the
    /// survivors, and no [`OriginalFate`] can name that, so only the
    /// function-preserving contract ([`SimplifyPurpose::Function`]) asks.
    pub(crate) fn original_fates(&self) -> Vec<OriginalFate> {
        debug_assert!(
            self.dve_reduced.is_none(),
            "a DVE-eliminated variable is determined by a definition, which no OriginalFate names",
        );
        let n = self.original_num_vars as usize;
        // Whatever the two loops below do not name was stripped as dead: it
        // occurs in no clause of the reduced formula and is fixed by nothing.
        let mut fates = vec![OriginalFate::Unconstrained; n];
        // A variable of the STRIPPED space, named in `reduced_formula()`: its
        // equivalence representative when the reduction ran, itself otherwise.
        let in_best = |sid: VarId| match self.equiv_reduced.as_ref() {
            Some(eq) => {
                let rep = eq.mapping.var_to_rep[sid.idx()];
                let index = eq
                    .renumbering
                    .new_id(rep.var)
                    .expect("an equivalence representative survives into the reduced formula")
                    .idx();
                OriginalFate::Variable {
                    index,
                    same_polarity: rep.positive,
                }
            }
            None => OriginalFate::Variable {
                index: sid.idx(),
                same_polarity: true,
            },
        };
        match self.stripped.as_ref() {
            Some(s) => {
                for &(var, positive) in &s.backbone {
                    fates[var.idx()] = OriginalFate::Forced(positive);
                }
                for (sid, &original) in s.renumbering.kept().iter().enumerate() {
                    fates[original.idx()] = in_best(VarId::from_idx(sid));
                }
            }
            // Preprocessing preserves the variable count, so with no stripping
            // the pre-equivalence space IS the original space.
            None => {
                for (o, fate) in fates.iter_mut().enumerate() {
                    *fate = in_best(VarId::from_idx(o));
                }
            }
        }
        fates
    }

    /// Where each of the ORIGINAL variables `vars` went, in order. `Err`
    /// names a variable DVE resolved away as defined, which a variable frozen
    /// in DVE never is.
    pub(crate) fn held_fates(&self, vars: &[VarId]) -> Result<Vec<HeldFate>, VarId> {
        use crate::preprocess::marks::Held;
        let backbone: rustc_hash::FxHashMap<VarId, bool> = self
            .stripped
            .as_ref()
            .map(|s| s.backbone.iter().copied().collect())
            .unwrap_or_default();
        vars.iter()
            .map(|&o| {
                if let Some(&value) = backbone.get(&o) {
                    return Ok(HeldFate::At(Held::Const(value)));
                }
                let sid = match self.stripped.as_ref() {
                    Some(s) => match s.renumbering.new_id(o) {
                        Some(sid) => sid,
                        None => return Ok(HeldFate::Dead),
                    },
                    None => o,
                };
                let (j, positive) = match self.equiv_reduced.as_ref() {
                    Some(eq) => {
                        let rep = eq.mapping.var_to_rep[sid.idx()];
                        let j = eq.renumbering.new_id(rep.var).expect(
                            "an equivalence representative survives into the reduced formula",
                        );
                        (j, rep.positive)
                    }
                    None => (sid, true),
                };
                let Some(d) = self.dve_reduced.as_ref() else {
                    return Ok(HeldFate::At(Held::Lit(Literal::new(j, positive))));
                };
                let mut cur = j.idx();
                let mut acc_positive = positive;
                let mut hops = 0usize;
                while let Some(DveFate::Equiv { rep }) = d.fates.get(cur).copied() {
                    acc_positive = acc_positive == rep.positive;
                    cur = rep.var.idx();
                    hops += 1;
                    if hops >= d.fates.len() {
                        return Err(o);
                    }
                }
                let root = VarId::from_idx(cur);
                match d.fates.get(cur).copied() {
                    Some(DveFate::Free) => Ok(HeldFate::DveFree(Literal::new(root, acc_positive))),
                    Some(DveFate::Kept) => {
                        let i = d.renumbering.new_id(root).ok_or(o)?;
                        Ok(HeldFate::At(Held::Lit(Literal::new(i, acc_positive))))
                    }
                    _ => Err(o),
                }
            })
            .collect()
    }

    /// Promote one backbone variable to live when stripping eliminated every
    /// variable. A record that still has a live variable is left as it is.
    ///
    /// Vtree construction requires ≥1 var; the trivial 1-var unit-clause
    /// formula compiles instantly and the record's forced literals account
    /// for the rest.
    pub(crate) fn promote_all_backbone_to_live(&mut self) {
        let Some(s) = self.stripped.as_mut() else {
            return;
        };
        if s.renumbering.num_new_vars() != 0 {
            return;
        }
        let (live_var, live_polarity) = s.backbone.remove(0);
        s.renumbering = Renumber::of_kept(s.renumbering.num_old_vars(), [live_var]);
        self.reduced = CnfFormula::from_parts(
            1,
            vec![Clause::new(vec![Literal::new(
                VarId::from_dimacs(1),
                live_polarity,
            )])],
        );
        // The new formula is stated in the stripped space, which the 0-var
        // equivalence reduction no longer renumbers.
        self.equiv_reduced = None;
    }
}
