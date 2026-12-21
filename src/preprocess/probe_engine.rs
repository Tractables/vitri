//! Unified probing engine — ONE CaDiCaL session shared between
//! backbone detection and literal-equivalence detection.
//!
//! Backbone detection and equivalence detection are both **partition refinement
//! over literals by their value-vector across every model seen**:
//!
//! - Two literals are equivalence candidates iff they have agreed in every model
//!   so far — i.e. they sit in the same class.
//! - A literal is a backbone candidate iff it has been TRUE in every model so far
//!   — i.e. it sits in the distinguished class whose value-vector is all-ones
//!   (the **⊤-class**).
//!
//! A single shared partition and a single solver session make each backbone/
//! equivalence pass reinforce the other:
//!   1. Backbone counter-models refine equivalence classes (free).
//!   2. `flippable(lit)` splits `lit` from its class — a free equivalence
//!      refutation (a literal individually flippable in the current model cannot
//!      be equivalent to any class member that stays put).
//!   3. `fixed()` harvests and pinned backbone units strengthen the shared solver
//!      for every subsequent probe of both kinds.
//!   4. The substitutions of the post-backbone Tarjan pass are ingested as
//!      class merges.
//!
//! **Variable space.** The engine is loaded once, with the output of
//! [`Pass::Tarjan`](super::pipelines::Pass), and never rebuilt. It works on
//! the variables that occur in a clause of that formula only, renumbered
//! `1..=K` in their original order: a variable no clause mentions is neither a
//! backbone nor equivalent to anything, and loading it would leave the solver
//! deciding it on every probe and every model read visiting it. Everything the
//! engine reports is named back in the formula's own variables. The
//! post-backbone Tarjan pass runs on a formula the engine never sees, so its
//! substitutions are fed in via [`ProbeEngine::ingest_tarjan_equivs`] (the
//! eliminated vars are dropped from the partition so the engine neither probes
//! nor emits them). On emit, confirmed equivalences are mapped through that
//! pass's `EquivMapping` and any pair whose two members collapse to the same
//! representative is dropped (already known — no tautology is injected).
//!
//! **Soundness**: confirmed facts come ONLY from UNSAT probes and `fixed()`;
//! models only ever REFUTE candidates. A missed refinement is a wasted probe,
//! never a wrong fact. Backbone units and equivalences are consequences of the
//! formula; the downstream injection/stripping machinery is untouched.
//!
//! The two passes return the [`crate::preprocess::backbone::BackboneResult`] /
//! [`crate::preprocess::backbone::EquivResult`] shapes the pipeline's stats
//! lines and `BackboneStats` consume — both live in
//! [`crate::preprocess::backbone`].

use std::time::{Duration, Instant};

use super::cadical_ffi::{Bounded, CaDiCal, Status};

use crate::cnf::{CnfFormula, Literal, VarId};

use super::backbone::{BackboneResult, EquivResult, read_model, refine_candidates, refresh_model};
use super::cadical::WallClockTerminator;
use super::equivalence::EquivMapping;
use super::renumber::Renumber;
use crate::bundle::PreprocessPhase;
use crate::cnf::occ;

/// One solver session with a real terminator in wall mode and no terminator in
/// deterministic mode. Deref keeps the probing algorithm singular.
enum ProbeSolver<'a> {
    Direct(&'a mut CaDiCal),
    Wall(Bounded<'a, WallClockTerminator>),
}

impl<'a> ProbeSolver<'a> {
    /// The solver a probing phase runs on, wrapped in a wall-clock terminator
    /// at the meter's stop for the phase ([`super::meter::PreprocessMeter::phase_stop`]).
    /// Bare when there is no wall stop.
    /// The guard owns the terminator and disconnects it when it drops, so a
    /// phase's early returns need no cleanup of their own.
    fn for_phase(
        solver: &'a mut CaDiCal,
        meter: &super::meter::PreprocessMeter,
        budget: Duration,
    ) -> Self {
        // A zero allowance is no wall cap under the deterministic clock: its
        // phase still makes the one seed solve it makes on any machine.
        let stop = if meter.deterministic() && budget.is_zero() {
            meter.wall_stop(None)
        } else {
            meter.phase_stop(Instant::now(), budget)
        };
        match stop {
            Some(stop) => ProbeSolver::Wall(Bounded::new(
                solver,
                WallClockTerminator::new(stop.saturating_duration_since(Instant::now())),
            )),
            None => ProbeSolver::Direct(solver),
        }
    }
}

impl std::ops::Deref for ProbeSolver<'_> {
    type Target = CaDiCal;

    fn deref(&self) -> &CaDiCal {
        match self {
            ProbeSolver::Direct(solver) => solver,
            ProbeSolver::Wall(solver) => solver,
        }
    }
}

impl std::ops::DerefMut for ProbeSolver<'_> {
    fn deref_mut(&mut self) -> &mut CaDiCal {
        match self {
            ProbeSolver::Direct(solver) => solver,
            ProbeSolver::Wall(solver) => solver,
        }
    }
}

/// Per-probe conflict budget for single-var backbone probes. A single
/// individual probe can drive CaDiCaL's CDCL into a long conflict grind;
/// capping it lets a hard probe return UNKNOWN after a bounded first look.
/// An UNKNOWN single is not set aside at once: the next probe asks about the
/// same literal again, together with the candidates after it, as a chunk of
/// [`ESCALATED_CHUNK`] under [`RUN_TO_ANSWER_CONFLICTS`] (see `probe_loop`).
/// The solver keeps the clauses it learnt in the capped attempt, so the
/// escalated probe continues that search rather than starting over. Setting
/// the literal aside instead spends a full cap on every hard single that
/// follows it, though once some probe lands an UNSAT and pins a unit,
/// propagation typically decides those literals for free. A literal is
/// escalated once (see [`Escalation`]).
///
/// Do NOT replace the flat cap with low-cap deepening/rotation: on the
/// probe-grind instances the first decidable var needs just-under-the-cap
/// conflicts (so low caps decide nothing), and rotating past it in queue
/// order delays the first unit-pin catastrophically — measured across
/// benchmark CNFs as turning a healthy run into a budget length one.
const MAX_CONFLICTS: i32 = 64_000;

/// How many candidates the probe after an UNKNOWN single asks about: that
/// literal and the ones after it. One chunk step of the adaptive chunking, so
/// an UNSAT answer confirms them all and lets the next chunk grow from there.
const ESCALATED_CHUNK: usize = 8;

/// Per-probe conflict cap for equivalence probes, under both clocks. An
/// equivalence probe the solver decides at all it usually decides far inside
/// this; one that reaches it is a refutation the solver is not about to
/// finish, and without the cap that single probe holds the solver for the
/// rest of the phase budget while every class behind it waits. A capped probe
/// answers UNKNOWN, and an UNKNOWN pair is skipped, never injected, so the cap
/// can cost an equivalence but never changes the count.
const EQUIVALENCE_PROBE_CONFLICTS: i32 = 16_000;

/// The equivalence phase ends at its second UNKNOWN probe. Probes that reach
/// [`EQUIVALENCE_PROBE_CONFLICTS`] come in runs — what is left behind one hard
/// pair is usually hard the same way — so the second ends the phase instead of
/// letting it spend the rest of its budget one cap at a time. The pairs
/// confirmed before it are kept. Under the wall clock the phase deadline also
/// answers UNKNOWN; that probe ends the phase either way.
const EQUIVALENCE_UNKNOWN_PROBES: usize = 2;

/// The conflict bound on a solve that is meant to run to an answer: the whole-
/// formula seed solve and the chunked probe that asks about many candidates at
/// once. High enough that no ordinary formula reaches it, and there so an
/// adversarial one cannot drive `solve()` into an unbounded conflict loop before
/// the next budget check. Not a tuning knob: a solve that hits it has already
/// gone wrong.
const RUN_TO_ANSWER_CONFLICTS: i32 = 1_000_000;

/// True iff signed DIMACS literal `lit` is TRUE under `model`. `model[var-1]` is
/// the signed value (0 = unassigned, treated as "not true" — matching
/// `backbone::refine_candidates`). An unassigned var pushing a literal out of the
/// ⊤-class only costs a missed backbone (sound), never a wrong fact.
#[inline]
pub(super) fn lit_true_in_model(lit: i32, model: &[i32]) -> bool {
    let mv = model[VarId::from_dimacs(lit).idx()];
    (lit > 0 && mv > 0) || (lit < 0 && mv < 0)
}

/// One equivalence probe: assume both literals, cap the search at
/// [`EQUIVALENCE_PROBE_CONFLICTS`], and solve. The two directions of a probe
/// differ in what they assume and in what an UNSAT answer proves, not in how
/// the question is asked.
fn probe_pair(
    solver: &mut ProbeSolver<'_>,
    meter: &mut super::meter::PreprocessMeter,
    a: i32,
    b: i32,
) -> Status {
    solver.assume(a);
    solver.assume(b);
    solver.limit(c"conflicts", EQUIVALENCE_PROBE_CONFLICTS);
    meter.solve(PreprocessPhase::Equivalence, solver)
}

/// A probe came back satisfiable, so the class being probed is not one class:
/// split it against the model. The candidates from `i` on that still agree with
/// the representative stay in `remaining`, the rest leave as a class of their
/// own. `rep_true` is how the model assigned the representative, which is what
/// agreement is judged against. The class being probed is out of the partition,
/// so its candidates are read from the model alongside the partition's.
fn refine_against_model(
    partition: &mut Partition,
    solver: &mut ProbeSolver<'_>,
    model: &mut [i32],
    remaining: &mut Vec<i32>,
    i: usize,
    rep_true: bool,
) {
    let held = partition.classes.iter().flatten().chain(&remaining[i..]);
    refresh_model(solver, held.copied(), model);
    partition.observe_model(model);
    let (stay, split) = refine_candidates(&remaining[i..], model, rep_true);
    remaining.truncate(i);
    remaining.extend(stay);
    if split.len() >= 2 {
        partition.classes.push(split);
    }
}

/// Map a literal of the loaded formula through the post-backbone Tarjan pass's
/// `EquivMapping` to its representative literal. `None` mapping = identity.
fn map_lit(lit: Literal, mapping: &Option<EquivMapping>) -> Literal {
    mapping.as_ref().map_or(lit, |m| m.map_lit(lit))
}

/// One CaDiCaL session + one literal partition shared across the backbone and
/// equivalence passes.
pub(super) struct ProbeEngine {
    /// The single solver: formula loaded once, seed-solved once.
    solver: CaDiCal,
    /// The loaded formula's occurring variables, renumbered to the compact
    /// space the solver and the partition work in.
    vars: Renumber,
    /// Variable count of the compact space.
    num_vars: usize,
    /// Clause frequency per compact variable, for the backbone candidate
    /// ordering.
    freq: Vec<u32>,
    /// The latest model, indexed by compact variable. The seed fills it whole;
    /// each counter-model after that refreshes only the variables the
    /// partition still holds, which are the only ones read from it.
    model: Vec<i32>,
    /// The partition and everything probing has confirmed about it.
    pub(super) partition: Partition,
}

/// The literal partition and the facts probing has established over it.
///
/// Refining it is pure bookkeeping — no solver, no `unsafe` — so it is separate
/// from the session that produces the models: the refinement rules are testable
/// on their own, and a probing loop can rewrite the partition while the solver
/// is bounded by a terminator guard that borrows the session. Every literal in
/// it is in the engine's compact space.
pub(super) struct Partition {
    /// Partition of DIMACS "true literals" by value-vector across all models seen.
    /// Each class holds signed DIMACS literals that have agreed in every model.
    pub(super) classes: Vec<Vec<i32>>,
    /// Index of the ⊤-class (the all-ones class = current backbone candidates).
    /// `usize::MAX` once backbone probing is done (no distinguished class).
    pub(super) top: usize,
    /// Whether the seed solve succeeded (a model exists and classes are seeded).
    seeded: bool,
    /// Confirmed backbone literals (from UNSAT probes and `fixed()`).
    pub(super) confirmed_backbone: Vec<Literal>,
    /// Confirmed equivalences as raw DIMACS pairs (`a ≡ b`).
    confirmed_equiv: Vec<(i32, i32)>,
    /// Per variable: its literal has left the partition for good — confirmed
    /// backbone, flippable in the seed, or substituted away by the
    /// post-backbone Tarjan pass. A removal filters a class by one lookup per
    /// literal here.
    retired: Vec<bool>,
}

impl Partition {
    /// An empty partition over `num_vars` variables: nothing seeded, no
    /// distinguished ⊤-class.
    pub(super) fn new(num_vars: usize) -> Self {
        Partition {
            classes: Vec::new(),
            top: usize::MAX,
            seeded: false,
            confirmed_backbone: Vec::new(),
            confirmed_equiv: Vec::new(),
            retired: vec![false; num_vars],
        }
    }

    /// Refine every class by `model`'s bit: split each into (true-in-model,
    /// false-in-model). The ⊤-class's true-half stays the ⊤-class (its all-ones
    /// value-vector continues); its false-half becomes a new class. Non-⊤ classes
    /// keep only halves of size ≥ 2 (singletons can no longer yield equivalences).
    /// The true half stays in its class's own buffer. Reads `model` only at the
    /// partition's literals; O(partition), no SAT.
    pub(super) fn observe_model(&mut self, model: &[i32]) {
        let top = self.top;
        let old = std::mem::take(&mut self.classes);
        self.classes.reserve(old.len());
        let mut new_top = usize::MAX;
        for (ci, mut t_half) in old.into_iter().enumerate() {
            let mut f_half = Vec::new();
            t_half.retain(|&lit| {
                let stays = lit_true_in_model(lit, model);
                if !stays {
                    f_half.push(lit);
                }
                stays
            });
            if ci == top {
                // The ⊤-class true-half is the anchor: keep it even when small so
                // its index stays trackable; the false-half is an ordinary class.
                new_top = self.classes.len();
                self.classes.push(t_half);
                if f_half.len() >= 2 {
                    self.classes.push(f_half);
                }
            } else {
                if t_half.len() >= 2 {
                    self.classes.push(t_half);
                }
                if f_half.len() >= 2 {
                    self.classes.push(f_half);
                }
            }
        }
        self.top = new_top;
    }

    /// Retire `lits` and drop them from the ⊤-class in place, preserving class
    /// indices. Every literal retired this way is a ⊤-class member: the seed
    /// harvest retires literals of the seed model, whose one class is the
    /// ⊤-class, and a confirmed backbone literal is true in every model, so no
    /// counter-model has split it out. One pass over the ⊤-class, none over the
    /// rest of the partition.
    fn retire_from_top(&mut self, lits: &[i32]) {
        for &lit in lits {
            self.retired[VarId::from_dimacs(lit).idx()] = true;
        }
        let retired = &self.retired;
        let top = &mut self.classes[self.top];
        let before = top.len();
        top.retain(|&l| !retired[VarId::from_dimacs(l).idx()]);
        debug_assert_eq!(
            before - top.len(),
            lits.len(),
            "a retired literal was not a member of the ⊤-class"
        );
    }

    /// Retire `vars` and drop their literals from whichever classes hold them,
    /// in place, preserving class indices.
    fn retire_vars(&mut self, vars: &[VarId]) {
        for var in vars {
            self.retired[var.idx()] = true;
        }
        let retired = &self.retired;
        for class in &mut self.classes {
            class.retain(|&l| !retired[VarId::from_dimacs(l).idx()]);
        }
    }
}

impl ProbeEngine {
    /// Load `formula` into a fresh CaDiCaL session. No solve yet — the seed
    /// solve happens in [`ProbeEngine::run_backbone_with_meter`] so seed +
    /// probing share one budget window.
    ///
    /// `None` when no solver could be allocated: there is no session to probe
    /// in, and the caller's stage has nothing to report.
    pub(super) fn new(formula: &CnfFormula) -> Option<Self> {
        let mut solver = CaDiCal::new()?;
        // Do NOT configure("sat") here even though the seed solve is
        // expected-SAT: measured on the backbone-dominated slow solves, the
        // preset shifts the whole search trajectory chaotically (one seed 60s
        // → 2s, another 3s → 21s, probe phases swinging ±40s) and flipped a
        // solving instance to a timeout.
        let declared_freq = occ::frequency(formula.clauses(), formula.num_vars() as usize);
        let vars = Renumber::keeping(declared_freq.len(), |v| declared_freq[v.idx()] > 0);
        for clause in formula.clauses() {
            for &lit in &clause.literals {
                let lit = vars
                    .apply_lit(lit)
                    .expect("a variable a clause mentions occurs in the formula");
                solver.add(lit.to_dimacs());
            }
            solver.add(0);
        }
        solver.limit(c"conflicts", RUN_TO_ANSWER_CONFLICTS);
        let freq: Vec<u32> = vars.kept().iter().map(|v| declared_freq[v.idx()]).collect();
        Some(ProbeEngine {
            solver,
            num_vars: freq.len(),
            vars,
            model: Vec::new(),
            partition: Partition::new(freq.len()),
            freq,
        })
    }

    /// Phase-2: seed solve + backbone probing on the ⊤-class. Returns the
    /// [`BackboneResult`] shape the pipeline's shared stats code prints. Every
    /// SAT counter-model is routed through `Partition::observe_model`, refining
    /// the equivalence classes for free (win #1). Confirmed literals are pinned
    /// as units in the shared solver.
    pub(super) fn run_backbone_with_meter(
        &mut self,
        budget: Duration,
        meter: &mut super::meter::PreprocessMeter,
    ) -> BackboneResult {
        let start = Instant::now();
        let mark = meter.begin(PreprocessPhase::Backbone, budget);
        let nv = self.num_vars;
        // A formula over no variables is not solved at all. One whose variables
        // all go unmentioned still is: an empty clause refutes it.
        if self.vars.num_old_vars() == 0 {
            let result = empty_backbone_result(0, false, start);
            meter.finish_phase(mark);
            return result;
        }

        // Seed solve, bounded by the phase's own terminator.
        let mut solver = ProbeSolver::for_phase(&mut self.solver, meter, budget);
        let status = meter.solve(PreprocessPhase::Backbone, &mut solver);
        let solve_ms = start.elapsed().as_millis() as u64;
        if status != Status::Satisfiable {
            let result = empty_backbone_result(solve_ms, status == Status::Unsatisfiable, start);
            meter.finish_phase(mark);
            return result;
        }

        let (fixed_found, flippable_eliminated, mut candidates) = seed_backbone_candidates(
            &mut self.model,
            &mut self.partition,
            &self.vars,
            &self.freq,
            &mut solver,
            nv,
        );

        let mut session = ProbeSession {
            partition: &mut self.partition,
            solver: &mut solver,
            model: &mut self.model,
            mark,
            budget,
            meter,
        };
        let probed = session.probe_loop(&mut candidates);
        let recovered = session.recover_deferred(&probed.deferred);
        drop(solver);

        let result = self.build_backbone_result(
            &probed,
            recovered,
            fixed_found,
            flippable_eliminated,
            solve_ms,
            start,
        );
        meter.finish_phase(mark);
        result
    }

    fn build_backbone_result(
        &self,
        probed: &ProbeRun,
        recovered: usize,
        fixed_found: usize,
        flippable_eliminated: usize,
        solve_ms: u64,
        start: Instant,
    ) -> BackboneResult {
        BackboneResult {
            forced: self
                .partition
                .confirmed_backbone
                .iter()
                .map(|&lit| self.vars.apply_inverse_lit(lit))
                .collect(),
            probes_completed: probed.probes_completed + recovered,
            solve_ms,
            unsat: false,
            fixed_found,
            flippable_eliminated,
            model_eliminated: probed.model_eliminated,
            elapsed_ms: start.elapsed().as_millis() as u64,
        }
    }

    /// Ingest the post-backbone Tarjan pass's substitutions as class merges
    /// (win #4): the
    /// eliminated variables no longer appear in the pipeline formula `f`, so their
    /// literals are dropped from the partition — the engine must neither probe nor
    /// emit them (they are already substituted into `f`).
    pub(super) fn ingest_tarjan_equivs(&mut self, mapping: &EquivMapping) {
        // A variable the engine was never loaded with has nothing to drop.
        let eliminated: Vec<VarId> = mapping
            .var_to_rep
            .iter()
            .enumerate()
            .filter(|&(v, rep)| rep.var.idx() != v)
            .filter_map(|(v, _)| self.vars.new_id(VarId::from_idx(v)))
            .collect();
        if !eliminated.is_empty() {
            self.partition.retire_vars(&eliminated);
        }
    }

    /// Phase-5: equivalence probing on the ALREADY-REFINED classes (pre-refined by
    /// the backbone pass's counter-models — this is where the probe-heavy
    /// instances should collapse). Largest-class-first, two-direction probes,
    /// rep-relative refinement — on the engine's shared partition, routing every
    /// counter-model through `observe_model` so it refines the OTHER classes too.
    /// Confirmed equivalences are mapped through that pass's `EquivMapping`
    /// (`mapping2`); same-representative pairs are dropped (already known — no
    /// tautology injected). Each probe stops at [`EQUIVALENCE_PROBE_CONFLICTS`],
    /// and the phase ends at its second UNKNOWN probe
    /// ([`EQUIVALENCE_UNKNOWN_PROBES`]) or at `budget`, whichever comes first.
    /// Returns the [`EquivResult`] the stage's stats are read from.
    pub(super) fn run_equiv_with_meter(
        &mut self,
        budget: Duration,
        mapping2: &Option<EquivMapping>,
        meter: &mut super::meter::PreprocessMeter,
    ) -> EquivResult {
        let start = Instant::now();
        let mark = meter.begin(PreprocessPhase::Equivalence, budget);
        if !self.partition.seeded {
            // No seed model (seed solve timed out / no backbone pass) — nothing to
            // probe. The engine deliberately spends exactly ONE seed solve (in
            // run_backbone) and never re-seeds here.
            let result = EquivResult {
                equivalences: Vec::new(),
                probes_completed: 0,
                elapsed_ms: start.elapsed().as_millis() as u64,
            };
            meter.finish_phase(mark);
            return result;
        }
        // The ⊤-class is no longer distinguished; all classes are treated
        // uniformly for equivalence probing.
        self.partition.top = usize::MAX;

        let mut solver = ProbeSolver::for_phase(&mut self.solver, meter, budget);
        freeze_classes(&self.partition, &mut solver);
        let mut session = ProbeSession {
            partition: &mut self.partition,
            solver: &mut solver,
            model: &mut self.model,
            mark,
            budget,
            meter,
        };
        let probes_completed = session.probe_all_equiv_classes();
        drop(solver);

        let equivalences =
            mapped_equivalences(&self.partition.confirmed_equiv, &self.vars, mapping2);
        let result = EquivResult {
            equivalences,
            probes_completed,
            elapsed_ms: start.elapsed().as_millis() as u64,
        };
        meter.finish_phase(mark);
        result
    }
}

fn pop_next_equiv_class(classes: &mut Vec<Vec<i32>>) -> Option<Vec<i32>> {
    classes.sort_unstable_by_key(|c| std::cmp::Reverse(c.len()));
    while classes.last().is_some_and(|p| p.len() < 2) {
        classes.pop();
    }
    if classes.is_empty() || classes[0].len() < 2 {
        None
    } else {
        Some(classes.remove(0))
    }
}

fn seed_backbone_candidates(
    model: &mut Vec<i32>,
    partition: &mut Partition,
    vars: &Renumber,
    freq: &[u32],
    solver: &mut ProbeSolver<'_>,
    nv: usize,
) -> (usize, usize, Vec<i32>) {
    *model = read_model(solver, nv);

    // Seed the partition: one class of every assigned true-literal — this is
    // the initial ⊤-class (all-ones so far). Vars unassigned in the seed
    // (val == 0, e.g. eliminated by inprocessing) are excluded (an unassigned
    // var can't be a backbone or equivalence candidate).
    let top_class: Vec<i32> = model.iter().copied().filter(|&lit| lit != 0).collect();
    partition.classes = vec![top_class];
    partition.top = 0;
    partition.seeded = true;

    let (fixed_found, flippable_eliminated) =
        harvest_fixed_and_flippable(partition, solver, model, nv);
    // A variable no clause mentions flips in every model; it is counted with
    // the flippable ones without being put to the solver.
    let unmentioned = vars.num_old_vars() - nv;
    let flippable_eliminated = flippable_eliminated + unmentioned;

    // Frequency-sorted backbone candidate list = the ⊤-class, high-frequency
    // first (high-frequency vars are more likely backbone / more impactful).
    let mut candidates: Vec<i32> = partition.classes[partition.top].clone();
    candidates.sort_unstable_by(|&a, &b| {
        let fa = freq[VarId::from_dimacs(a).idx()];
        let fb = freq[VarId::from_dimacs(b).idx()];
        fb.cmp(&fa)
    });
    (fixed_found, flippable_eliminated, candidates)
}

/// Freeze the variables of every class an equivalence probe can take. Each
/// probe assumes two of their literals, and CaDiCaL scans its whole extension
/// stack before each solve that names a literal elimination took out, which on
/// some formulas costs more than the probes' search. The backbone phase is
/// left unfrozen: its solves search harder and run faster on the eliminated
/// formula than the scans they save. `probe_equiv_class` melts a literal once
/// no probe names it again (a confirmed member, and the representative when
/// its class ends): while frozen, CaDiCaL cannot substitute a proven
/// equivalence away, and every later probe searches the larger formula.
///
/// Most class variables may already be eliminated when the phase starts.
/// CaDiCaL restores an eliminated variable's clauses one polarity at a time,
/// when a call first names that literal, each time with a scan of the whole
/// extension stack. Naming both polarities here (the freeze names `lit`, the
/// melt of the second freeze names `-lit`) restores all of them in the next
/// solve's single scan.
fn freeze_classes(partition: &Partition, solver: &mut ProbeSolver<'_>) {
    for class in partition.classes.iter().filter(|c| c.len() >= 2) {
        for &lit in class {
            solver.freeze(lit);
            solver.freeze(-lit);
            solver.melt(-lit);
        }
    }
}

/// Name confirmed equivalences in the loaded formula's variables, then map
/// them through the post-backbone Tarjan mapping; drop any pair whose two
/// literals collapse to the same representative — a tautology if same
/// polarity, a contradiction if opposite, either way not a new fact to
/// inject.
fn mapped_equivalences(
    confirmed_equiv: &[(i32, i32)],
    vars: &Renumber,
    mapping2: &Option<EquivMapping>,
) -> Vec<(Literal, Literal)> {
    let mut equivalences = Vec::new();
    for &(a, b) in confirmed_equiv {
        let la = map_lit(vars.apply_inverse_lit(Literal::from(a)), mapping2);
        let lb = map_lit(vars.apply_inverse_lit(Literal::from(b)), mapping2);
        if la.var != lb.var {
            equivalences.push((la, lb));
        }
    }
    equivalences
}

fn record_equiv_class_outcome(
    partition: &mut Partition,
    rep: i32,
    confirmed: &[i32],
    remaining: Vec<i32>,
) {
    if confirmed.len() >= 2 {
        for &other in &confirmed[1..] {
            partition.confirmed_equiv.push((rep, other));
        }
    }
    if remaining.len() >= 2 {
        partition.classes.push(remaining);
    }
}

/// Confirm `lits` as backbone literals: record each one, pin it as a unit in
/// the shared solver so every later probe is strengthened by it, and drop it
/// from the partition — a confirmed literal is a constant, not a member of an
/// equivalence class. The three steps are one soundness contract, so both probe
/// loops discharge it here rather than each spelling it out.
fn confirm_backbone(partition: &mut Partition, solver: &mut ProbeSolver<'_>, lits: &[i32]) {
    for &lit in lits {
        partition.confirmed_backbone.push(Literal::from(lit));
        solver.add(lit);
        solver.add(0);
    }
    partition.retire_from_top(lits);
}

/// The two backbone harvests that cost no solve: the literals CaDiCaL has
/// already fixed, then the ones it reports individually flippable in `model`.
/// Returns `(fixed_found, flippable_eliminated)`.
fn harvest_fixed_and_flippable(
    partition: &mut Partition,
    solver: &mut ProbeSolver<'_>,
    model: &[i32],
    nv: usize,
) -> (usize, usize) {
    let mut fixed_found = 0;
    let mut flippable_eliminated = 0;

    // Harvest the backbone literals CaDiCaL already knows (free). Each
    // variable lands in `remove` at most once.
    let mut remove: Vec<i32> = Vec::new();
    for i in 0..nv {
        let dimacs = VarId::from_idx(i).to_dimacs();
        let f = solver.fixed(dimacs);
        if f != 0 {
            let lit = if f > 0 { dimacs } else { -dimacs };
            partition.confirmed_backbone.push(Literal::from(lit));
            fixed_found += 1;
            remove.push(lit);
        }
    }

    // `flippable()` harvest — a literal individually flippable in the
    // current model is not backbone AND is not equivalent to anything still in
    // the ⊤-class (flipping it alone yields a model where it disagrees). So it
    // splits out of the partition entirely (win #2).
    for (i, &val) in model.iter().enumerate() {
        if val == 0 {
            continue;
        }
        if solver.fixed(VarId::from_idx(i).to_dimacs()) != 0 {
            continue; // already fixed above
        }
        if solver.flippable(-val) {
            flippable_eliminated += 1;
            remove.push(val);
        }
    }
    if !remove.is_empty() {
        partition.retire_from_top(&remove);
    }

    (fixed_found, flippable_eliminated)
}

/// The escalation bookkeeping of [`ProbeSession::probe_loop`]: a capped single
/// that stops undecided makes the next probe, and only that one, run to an
/// answer, and a literal is escalated once. The escalated probe is a chunk of
/// [`ESCALATED_CHUNK`] when that many candidates are left, and its
/// counter-model can leave the hard literal a candidate; the single on it that
/// follows is capped again, and a second undecided answer sets it aside, since
/// a run-to-answer probe on it alone can take the whole budget.
#[derive(Debug, Default)]
pub(super) struct Escalation {
    /// The next probe runs to an answer.
    next: bool,
    /// The literal escalation was last spent on. It stays at the loop's position
    /// until a probe confirms, refutes or sets it aside, so one is all that is
    /// remembered.
    spent_on: Option<i32>,
}

impl Escalation {
    /// Whether the probe about to run over `chunk_size` candidates is a capped
    /// single. Spends a pending escalation whatever the size.
    pub(super) fn capped_single(&mut self, chunk_size: usize) -> bool {
        let escalating = std::mem::take(&mut self.next);
        chunk_size == 1 && !escalating
    }

    /// After a capped single on `lit` stopped undecided: escalate it (`true`)
    /// unless it was escalated before (`false`: set it aside).
    pub(super) fn escalate(&mut self, lit: i32) -> bool {
        if self.spent_on == Some(lit) {
            return false;
        }
        self.spent_on = Some(lit);
        self.next = true;
        true
    }
}

/// What the probing loop leaves for the caller: the two counters the stats line
/// reports, and the candidates it could not decide inside the conflict cap.
struct ProbeRun {
    probes_completed: usize,
    model_eliminated: usize,
    /// Vars whose run-to-answer probe still returned UNKNOWN (see
    /// `RUN_TO_ANSWER_CONFLICTS`), or whose capped single stopped undecided
    /// after their one escalation, for [`ProbeSession::recover_deferred`] to
    /// retry once at a tiny cap.
    deferred: Vec<i32>,
}

/// Mutable state shared across the main backbone probing loop and its deferred
/// recovery pass.
struct ProbeSession<'a, 's> {
    partition: &'a mut Partition,
    solver: &'a mut ProbeSolver<'s>,
    model: &'a mut [i32],
    mark: super::meter::PhaseMark,
    budget: Duration,
    meter: &'a mut super::meter::PreprocessMeter,
}

fn empty_backbone_result(solve_ms: u64, unsat: bool, start: Instant) -> BackboneResult {
    BackboneResult {
        forced: Vec::new(),
        probes_completed: 0,
        solve_ms,
        unsat,
        fixed_found: 0,
        flippable_eliminated: 0,
        model_eliminated: 0,
        elapsed_ms: start.elapsed().as_millis() as u64,
    }
}

fn run_chunk_probe(
    solver: &mut ProbeSolver<'_>,
    meter: &mut super::meter::PreprocessMeter,
    chunk: &[i32],
    capped_single: bool,
) -> Status {
    if capped_single {
        solver.limit(c"conflicts", MAX_CONFLICTS);
        solver.assume(-chunk[0]);
        meter.solve(PreprocessPhase::Backbone, solver)
    } else {
        solver.limit(c"conflicts", RUN_TO_ANSWER_CONFLICTS);
        for &cand in chunk {
            solver.constrain(-cand);
        }
        solver.constrain(0);
        meter.solve(PreprocessPhase::Backbone, solver)
    }
}

/// UNKNOWN short of the budget is conflict-cap exhaustion: a capped single
/// escalates in place once per literal, while a second undecided single or a
/// run-to-answer probe that exhausted its 1M cap sets its literals aside for
/// the recovery pass.
fn defer_or_escalate(
    escalation: &mut Escalation,
    candidates: &mut Vec<i32>,
    pos: usize,
    chunk_size: usize,
    capped_single: bool,
    deferred: &mut Vec<i32>,
) -> usize {
    if capped_single && escalation.escalate(candidates[pos]) {
        ESCALATED_CHUNK
    } else {
        deferred.extend(candidates.drain(pos..pos + chunk_size));
        1
    }
}

impl ProbeSession<'_, '_> {
    fn probe_equiv_class(
        &mut self,
        class: Vec<i32>,
        probes_completed: &mut usize,
        unknown_probes: &mut usize,
    ) {
        let rep = class[0];
        let mut confirmed = vec![rep];
        let mut remaining: Vec<i32> = class[1..].to_vec();

        let mut i = 0;
        while i < remaining.len() {
            if *unknown_probes >= EQUIVALENCE_UNKNOWN_PROBES
                || self.meter.elapsed(self.mark) >= self.budget
            {
                break;
            }
            let candidate = remaining[i];
            *probes_completed += 1;

            // Direction 1: rep ∧ ¬candidate → UNSAT?
            match probe_pair(self.solver, self.meter, rep, -candidate) {
                Status::Satisfiable => {
                    // rep is TRUE in this model (we assumed `rep`).
                    self.refine_against_model(&mut remaining, i, true);
                    continue; // remaining restructured — don't advance i
                }
                Status::Unsatisfiable => {} // fall through to direction 2
                Status::Unknown => {
                    *unknown_probes += 1;
                    i += 1;
                    continue;
                }
            }

            // Direction 2: ¬rep ∧ candidate → UNSAT?
            *probes_completed += 1;
            match probe_pair(self.solver, self.meter, -rep, candidate) {
                Status::Unsatisfiable => {
                    // Confirmed: rep ↔ candidate.
                    confirmed.push(candidate);
                    remaining.remove(i);
                    self.solver.melt(candidate);
                }
                Status::Satisfiable => {
                    // rep is FALSE in this model (we assumed `-rep`); refine
                    // with the rep-false criterion (guarantees progress, no
                    // livelock).
                    self.refine_against_model(&mut remaining, i, false);
                    continue; // remaining restructured — don't advance i
                }
                Status::Unknown => {
                    *unknown_probes += 1;
                    i += 1;
                }
            }
        }

        record_equiv_class_outcome(self.partition, rep, &confirmed, remaining);
        self.solver.melt(rep);
    }

    fn refine_against_model(&mut self, remaining: &mut Vec<i32>, i: usize, rep_true: bool) {
        refine_against_model(
            self.partition,
            self.solver,
            self.model,
            remaining,
            i,
            rep_true,
        );
    }

    /// Process classes largest-first (more equivalences per probe; a failed
    /// probe refines the whole partition at once).
    fn probe_all_equiv_classes(&mut self) -> usize {
        let mut probes_completed = 0;
        let mut unknown_probes = 0;
        loop {
            if unknown_probes >= EQUIVALENCE_UNKNOWN_PROBES
                || self.meter.elapsed(self.mark) >= self.budget
            {
                break;
            }
            // Take the largest class OUT to probe it; its refinement is handled
            // locally, while observe_model refines the classes that remain.
            let Some(class) = pop_next_equiv_class(&mut self.partition.classes) else {
                break;
            };
            self.probe_equiv_class(class, &mut probes_completed, &mut unknown_probes);
        }
        probes_completed
    }

    /// SAT probing with CadiBack-style adaptive chunking (chunk_limit
    /// starts at 1, grows 8× after each UNSAT burst, resets to 1 after a SAT
    /// counter-model). Every counter-model refines ALL classes, not just the
    /// backbone candidates, and recompacts `candidates` to those still in the
    /// ⊤-class. A single probe that reaches [`MAX_CONFLICTS`] escalates in place:
    /// the next probe is a run-to-answer chunk of [`ESCALATED_CHUNK`] starting at
    /// the same literal. A literal escalates once; its second undecided single sets
    /// it aside.
    fn probe_loop(&mut self, candidates: &mut Vec<i32>) -> ProbeRun {
        let mut probes_completed = 0;
        let mut model_eliminated = 0;
        let mut chunk_limit: usize = 1;
        let mut pos = 0;
        let mut deferred: Vec<i32> = Vec::new();
        let mut escalation = Escalation::default();

        while pos < candidates.len() {
            if self.meter.elapsed(self.mark) >= self.budget {
                break;
            }
            let chunk_size = chunk_limit.min(candidates.len() - pos);
            probes_completed += 1;
            let capped_single = escalation.capped_single(chunk_size);
            let chunk = &candidates[pos..pos + chunk_size];

            match run_chunk_probe(self.solver, self.meter, chunk, capped_single) {
                Status::Unsatisfiable => {
                    confirm_backbone(self.partition, self.solver, chunk);
                    pos += chunk_size;
                    chunk_limit = chunk_limit.saturating_mul(8).max(1);
                }
                Status::Satisfiable => {
                    model_eliminated += self.observe_counter_model(candidates, pos);
                    chunk_limit = 1;
                }
                _ => {
                    if self.meter.elapsed(self.mark) >= self.budget {
                        break;
                    }
                    chunk_limit = defer_or_escalate(
                        &mut escalation,
                        candidates,
                        pos,
                        chunk_size,
                        capped_single,
                        &mut deferred,
                    );
                }
            }
        }

        ProbeRun {
            probes_completed,
            model_eliminated,
            deferred,
        }
    }

    fn observe_counter_model(&mut self, candidates: &mut Vec<i32>, pos: usize) -> usize {
        refresh_model(
            self.solver,
            self.partition.classes.iter().flatten().copied(),
            self.model,
        );
        self.partition.observe_model(self.model);
        compact_candidates_against_model(candidates, pos, self.model)
    }

    /// Recovery pass: retry each deferred var once at a tiny conflict cap (see
    /// `MAX_CONFLICTS` for why this recovers backbones cheaply). A still-hard var
    /// burns at most `RECOVERY_CAP` conflicts (~milliseconds) and stays undecided.
    /// Returns how many probes it ran.
    fn recover_deferred(&mut self, deferred: &[i32]) -> usize {
        let Self {
            partition,
            solver,
            model,
            mark,
            budget,
            meter,
        } = self;
        let (mark, budget) = (*mark, *budget);
        const RECOVERY_CAP: i32 = 1_000;
        let mut probes_completed = 0;
        for &lit in deferred {
            if meter.elapsed(mark) >= budget {
                break;
            }
            probes_completed += 1;
            solver.limit(c"conflicts", RECOVERY_CAP);
            solver.assume(-lit);
            match meter.solve(PreprocessPhase::Backbone, solver) {
                Status::Unsatisfiable => confirm_backbone(partition, solver, &[lit]),
                Status::Satisfiable => {
                    refresh_model(solver, partition.classes.iter().flatten().copied(), model);
                    partition.observe_model(model);
                }
                _ => {}
            }
        }
        probes_completed
    }
}

fn compact_candidates_against_model(candidates: &mut Vec<i32>, pos: usize, model: &[i32]) -> usize {
    let mut eliminated = 0;
    let mut write = pos;
    for read in pos..candidates.len() {
        if lit_true_in_model(candidates[read], model) {
            candidates[write] = candidates[read];
            write += 1;
        } else {
            eliminated += 1;
        }
    }
    candidates.truncate(write);
    eliminated
}

// ── Tests ──────────────────────────────────────────────────────────────────
