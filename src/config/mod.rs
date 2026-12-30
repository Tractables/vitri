//! [`RunConfig`] — the explicit, call-site-visible configuration for this
//! crate's public entry points.
//!
//! An environment variable can't carry a per-call budget for a library someone
//! else embeds: it's invisible at the call site and can't describe two
//! concurrent runs with different budgets.
//!
//! `budget_ms` is the run-wide budget input on this path. Every site that scales
//! a sub-budget from it is handed [`RunConfig::effective_budget_ms`] as an
//! argument, so a run's budget travels with the run rather than through process
//! state. A caller that has already carved
//! out Arjun's share can name that one stage's duration with
//! [`RunConfig::arjun_budget`] instead of deriving it a second time.
//! [`RunConfig::simplify`] similarly configures vitri's one simplify path;
//! callers tune its work without taking ownership of preprocessing.

use std::time::{Duration, Instant};

use crate::error::VitriError;
use crate::preprocess::ArjunOptions;
use crate::spec::DEFAULT_VTREE_SPEC;

mod budget;
mod policies;

pub use budget::ConstructionBudget;
pub(crate) use policies::Chain;
pub use policies::{
    ArjunBudget, ArjunClauseGrowth, ComponentPolicy, DvePolicy, PreprocessClock, PreprocessStages,
    ProjectionNoGain, ProjectionPolicy, SimplifyPolicy,
};

/// One setting of [`RunConfig::conditional_knobs`]: how a refusal names it,
/// what it needs, and the value that asks for nothing.
struct ConditionalKnob {
    /// The knob and its value, as a refusal opens with it.
    label: String,
    /// What has to be there before the knob changes anything.
    needs: Requirement,
    /// The setting that makes the knob inert on purpose, phrased to follow
    /// "or".
    instead: &'static str,
}

/// What a knob needs before it can change anything.
///
/// Requirements name a stage or a chain whose work the knob configures.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Requirement {
    /// The simplify chain.
    Simplify,
    /// The Arjun stage.
    Arjun,
    /// The count-preserving chain, which is where the clause-growth gate is.
    CountChain,
    /// The projected chain, which is where projected Arjun is.
    ProjectionChain,
    /// The compile chain, which can retain all variables during simplification.
    CompileChain,
}

impl Requirement {
    /// The stage the knob acts inside, which has to be switched on for it to
    /// do anything.
    fn stage(self) -> SwitchableStage {
        match self {
            Requirement::Simplify | Requirement::CompileChain => SwitchableStage::SIMPLIFY,
            Requirement::Arjun | Requirement::CountChain | Requirement::ProjectionChain => {
                SwitchableStage::ARJUN
            }
        }
    }

    /// Whether `mode`'s preprocessing has it.
    fn met_by(self, mode: crate::cnf::Mode) -> bool {
        match self {
            Requirement::Simplify | Requirement::Arjun => {
                self.stage().set_in(&PreprocessStages::read_under(mode))
            }
            Requirement::CountChain => Chain::for_mode(mode) == Chain::Count,
            Requirement::ProjectionChain => Chain::for_mode(mode) == Chain::Projection,
            Requirement::CompileChain => Chain::for_mode(mode) == Chain::Compile,
        }
    }

    /// What a mode that does not meet this is missing, as a refusal says it.
    fn missing(self) -> &'static str {
        match self {
            Requirement::Simplify => "no simplify stage",
            Requirement::Arjun => "no Arjun stage",
            Requirement::CountChain => "no count-preserving chain, and so no clause-growth gate",
            Requirement::ProjectionChain => "no projected chain",
            Requirement::CompileChain => "no compile chain",
        }
    }

    /// The modes that do meet it, as `mc/wmc`, read off the modes themselves
    /// so a refusal cannot name a list the chains have moved on from.
    fn modes(self) -> String {
        crate::cnf::Mode::ALL
            .iter()
            .filter(|&&mode| self.met_by(mode))
            .map(|mode| mode.token())
            .collect::<Vec<_>>()
            .join("/")
    }
}

/// One switchable preprocessing stage, with the two spellings a caller has for
/// it: the command line's flag and the request key.
///
/// The spellings sit beside the stage so each route hands
/// [`refuse_absent_stage`] the one its own caller used.
#[derive(Clone, Copy)]
pub(crate) struct SwitchableStage {
    /// The stage, as a message names it.
    pub(crate) name: &'static str,
    /// The flag that switches it off.
    pub(crate) flag: &'static str,
    /// The [`Request`](crate::request::Request) key that sets it either way.
    pub(crate) key: &'static str,
    /// This stage's field of a [`PreprocessStages`], which is read both as the
    /// caller's switches and as the stages a mode has.
    field: fn(&PreprocessStages) -> bool,
}

impl SwitchableStage {
    pub(crate) const SIMPLIFY: Self = SwitchableStage {
        name: "simplify",
        flag: "--no-simplify",
        key: "simplify",
        field: |stages| stages.simplify,
    };
    pub(crate) const ARJUN: Self = SwitchableStage {
        name: "Arjun",
        flag: "--no-arjun",
        key: "arjun",
        field: |stages| stages.arjun,
    };
    /// Both of them, in the order preprocessing runs them.
    pub(crate) const ALL: [Self; 2] = [Self::SIMPLIFY, Self::ARJUN];

    /// This stage's field of `stages`.
    pub(crate) fn set_in(self, stages: &PreprocessStages) -> bool {
        (self.field)(stages)
    }
}

/// Configuration for a preprocess-and-build-a-vtree run.
///
/// `Default` is the production configuration: no budget limit,
/// [`DEFAULT_VTREE_SPEC`], every conversion dimension searched, every
/// preprocessing stage on, per-component vtrees.
///
/// Comparable, like every other configuration type here: a caller that keeps a
/// baseline configuration beside the one it is about to run can ask whether it
/// changed anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunConfig {
    /// Wall-clock budget for the whole run, in ms, measured from the moment the
    /// entry point is called. `None` = unbounded.
    ///
    /// For the WHOLE run: [`crate::run`] anchors the budget once and both
    /// halves stop at that one instant, so preprocessing spending most of it
    /// leaves construction the rest. Calling a half on its own makes that call
    /// the run.
    ///
    /// This is both the cutoff (preprocessing and vtree construction hand back
    /// what they have when it expires) and the input that derives Arjun's share
    /// ([`ArjunBudget::Derived`]), construction's wall share
    /// ([`ConstructionBudget::Share`]), and the learned-tree allowance
    /// ([`Self::model_order_percent`]). Per-candidate construction effort
    /// (FlowCutter steps and iterations, bisection effort), the simplify
    /// chain's phase budgets ([`Self::simplify`]), and [`Self::implicates_ms`]
    /// stay fixed regardless of `budget_ms`.
    pub budget_ms: Option<u64>,

    /// An absolute deadline, for a caller whose budget started before this call
    /// (e.g. a driver that already spent time parsing). Takes precedence over
    /// `budget_ms` as the cutoff; `budget_ms` still supplies the input for
    /// derived shares when both are set. `None` = derive the deadline from
    /// `budget_ms`.
    pub deadline: Option<Instant>,

    /// The clock that preprocessing and post-construction search budgets read:
    /// the wall clock by default, or [`PreprocessClock::Deterministic`] for a
    /// caller that needs decisions to be a function of the formula and config
    /// rather than machine load. Drives the simplify chain, Arjun in all four
    /// counting modes (`mc`, `wmc`, `pmc`, `pwmc`), [`Self::implicates_ms`],
    /// and [`Self::model_order_percent`]. Only the post-Arjun projection tail
    /// (strengthening and projected BVE) and the zero-weight refutation SAT
    /// check read the wall clock either way.
    pub preprocess_clock: PreprocessClock,

    /// How much wall-clock time the Arjun stage may spend.
    ///
    /// [`ArjunBudget::Derived`] preserves the ordinary run-wide budget policy.
    /// [`ArjunBudget::Exact`] is for a caller that has already divided its own
    /// wall and must not have this stage's share divided, floored or capped
    /// again. Both policies are clamped to [`Self::deadline`].
    pub arjun_budget: ArjunBudget,

    /// Whether a sound Arjun result may be kept when it grew the clause count.
    ///
    /// [`ArjunClauseGrowth::Reject`] is the default and compares a candidate
    /// with the formula handed to Arjun. [`ArjunClauseGrowth::KeepSound`]
    /// bypasses that gate only. [`ArjunClauseGrowth::RejectAgainst`] compares
    /// against an embedding caller's count-preserving formula instead. Neither
    /// policy ever bypasses a correctness discard. Non-default policies require
    /// the enabled count-preserving (`mc`/`wmc`) Arjun stage.
    pub arjun_clause_growth: ArjunClauseGrowth,

    /// How much of the projection-preserving chain runs, and whether its Arjun
    /// stage may keep a sound result that did not minimize the projection.
    ///
    /// [`ProjectionPolicy::Full`] is the default and preserves the complete
    /// projection chain. [`ProjectionPolicy::ArjunOnly`] is for an embedding
    /// caller that needs Arjun's own checkpoint without the projected tail.
    pub projection_policy: ProjectionPolicy,

    /// How much of what the run has left vtree construction may spend, or how
    /// much work it may do.
    ///
    /// [`ConstructionBudget::Share`] by default, which is the behaviour every
    /// caller had before this field existed. Read the result back with
    /// [`Self::construction_deadline`].
    ///
    /// Preprocessing is unaffected whichever policy is set: this bounds
    /// construction alone.
    pub construction_budget: ConstructionBudget,

    /// `--vtree` spec string, e.g. `portfolio`, `flowcutter-primal`,
    /// `minfill-primal`.
    /// Defaults to [`DEFAULT_VTREE_SPEC`].
    pub vtree_spec: String,

    /// How a tree decomposition is read off as a vtree: the dimensions this
    /// names are fixed for every family the run builds with, and the ones it
    /// leaves open are searched.
    ///
    /// `Default` leaves all three open, which is the whole search. A spec
    /// string that names a dimension itself wins over this for that dimension
    /// and that spec, so this is the run-wide default the spec refines rather
    /// than a second place to set the same thing.
    pub reading: crate::decompose::Reading,

    /// Which preprocessing stages run before the vtree is built. All on by default;
    /// turning one off changes the formula the vtree is built over.
    pub stages: PreprocessStages,

    /// Budgets and optional count-only work for the enabled simplify stage.
    ///
    /// This configures the same path selected by [`Self::stages`]; it never
    /// selects a second implementation. A non-default policy is refused when
    /// that mode has no simplify stage or the stage was switched off.
    pub simplify: SimplifyPolicy,

    /// Whether the formula's components each get their own vtree, or one vtree
    /// spans all of them.
    pub components: ComponentPolicy,

    /// How many ranked vtree candidates to retain and export per built vtree —
    /// "the best vtree, or the best set of vtrees".
    ///
    /// `1` (the default): the portfolio scores several candidates, returns the
    /// winner, and drops the rest. `N > 1` keeps up to `N` distinct candidates
    /// with their scores, so a consumer with a different cost model can re-rank
    /// them. See [`crate::candidates`] for the ordering/dedup rules and
    /// [`crate::candidates::MAX_CANDIDATES`] for the ceiling.
    ///
    /// Retention never changes which candidate wins — the emitted vtree is
    /// always the candidate set's rank-0 entry.
    ///
    /// Only a portfolio spec has a candidate set to retain.
    pub candidates: usize,

    /// What preprocessing must preserve.
    ///
    /// `None` (the default) detects it from the CNF's own headers; set
    /// explicitly, it wins over the headers. See [`Self::resolve_mode`].
    pub mode: Option<crate::cnf::Mode>,

    /// Emit a simplified CNF logically equivalent to the input over the same
    /// variables and DIMACS IDs. Requires `compile` mode and enabled simplification.
    ///
    /// Runs the ordinary compile reduction, including backbone propagation and
    /// substitution onto one representative per detected equivalence class.
    /// Renames that reduced clause body back to the original IDs, then adds the
    /// recorded backbone units and binary equivalence clauses. Free variables
    /// remain in the declared variable count. Detection is budgeted, so it need
    /// not find every backbone or equivalence; equivalence of the output holds
    /// regardless. No variable is absent from the output space, so the maps are
    /// identities and the count lift is one. Declared weights and show variables
    /// keep their IDs.
    ///
    /// Off by default: ordinary `compile` output requires its preprocessing
    /// record to reconstruct the original function. The CLI flag is
    /// `--equivalent-cnf`.
    pub equivalent_cnf: bool,

    /// Whether the bundle retains the formula the Arjun stage was given, on
    /// [`PreprocessBundle::arjun_input`](crate::bundle::PreprocessBundle::arjun_input).
    ///
    /// Off by default: it is a second whole formula held in memory, and a
    /// caller that only wants the reduced formula and its lift never reads it.
    /// A caller that re-reduces formulas DERIVED from this run's — cofactors,
    /// components, conditioned branches — starts from that formula rather than
    /// from the input, and turns this on.
    pub retain_arjun_input: bool,

    /// What the Arjun stage is configured with — effort, bounded variable
    /// addition, the oracle ceilings, what to do with an overrun, the seed, and
    /// the learnt-clause harvest.
    ///
    /// Only the count-preserving [`Mc`](crate::cnf::Mode::Mc) chain's Arjun
    /// stage harvests learnt clauses onto
    /// [`PreprocessBundle::learnt_clauses_reduced_dimacs`](crate::bundle::PreprocessBundle::learnt_clauses_reduced_dimacs);
    /// asking for it under another mode, or with the Arjun stage off, is refused
    /// by [`crate::bundle::preprocess`] rather than answered with an empty list.
    pub arjun: ArjunOptions,

    /// Nominal allowance in milliseconds for finding clauses each component
    /// implies over its vtree, once the vtree is built, for the whole run;
    /// `None` (the default) skips the search. The clauses land on
    /// [`VtreeBuild::implied_clauses`](crate::component::VtreeBuild::implied_clauses)
    /// and in each component's `implied` file (`implied.cnf` or
    /// `components/compNNN.implied.cnf`);
    /// [`crate::component::implied_clauses`] runs the search on a build made
    /// without it. The allowance is read through
    /// [`Self::preprocess_clock`]: wall time clamped to the run's deadline, or
    /// charged work under the deterministic clock. The search also ends once a
    /// fifth of the allowance passes with no new clause; under the
    /// deterministic clock a search still finding clauses when the allowance
    /// runs out goes on until that drought passes, up to twice the allowance;
    /// past 2,000 ms it weighs more candidates in proportion. The search runs
    /// in every mode; the clauses it emits leave every count unchanged.
    pub implicates_ms: Option<u64>,

    /// Percent of the run's budget ([`Self::budget_ms`]) a tree learned from
    /// sampled models may spend: 10 by default, and `None` builds none. On
    /// large enough components, the learned tree replaces the portfolio's when
    /// its score on held-out models improves by a clear margin without raising
    /// its worst open-variable count beyond the adoption margin. Draws,
    /// repairs, readings and scores all come out of the allowance, which
    /// components share in proportion to their clauses; a component's share is
    /// cut to what its portfolio tree leaves to gain, a time that grows with
    /// that tree's static widths, its build is skipped when the expected cost
    /// from its variables and clauses does not fit, and a component whose build
    /// runs out keeps the portfolio's tree. A component's learned tree is built
    /// right after its portfolio tree, out of the construction budget later
    /// components share, and a component identical to an earlier one reuses the
    /// tree that one kept. Runs started from clones of one config share one
    /// allowance ([`Self::model_order_spent`]). Read through
    /// [`Self::preprocess_clock`] and clamped to the run's deadline. A learned
    /// tree needs a budget, the `portfolio` spec, one candidate and an
    /// unprojected mode: where one is missing the default builds none and any
    /// other percent is refused. The implied-clause search
    /// ([`Self::implicates_ms`]) runs on whichever tree is kept.
    pub model_order_percent: Option<u32>,

    /// What learned trees have spent of [`Self::model_order_percent`]'s
    /// allowance, shared by every clone of this config: runs started from
    /// clones of one config, such as a compiler's retries on reductions of one
    /// formula, draw on one allowance between them. A fresh config starts at
    /// zero.
    pub model_order_spent: ModelOrderSpent,
}

/// The learned trees' spend, shared by the clones of one [`RunConfig`]
/// ([`RunConfig::model_order_spent`]).
///
/// Bookkeeping rather than a setting, so any two compare equal.
#[derive(Clone, Debug, Default)]
pub struct ModelOrderSpent(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl ModelOrderSpent {
    /// What has been spent so far.
    pub fn get(&self) -> Duration {
        Duration::from_nanos(self.0.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub(crate) fn add(&self, spent: Duration) {
        let nanos = u64::try_from(spent.as_nanos()).unwrap_or(u64::MAX);
        self.0
            .fetch_add(nanos, std::sync::atomic::Ordering::Relaxed);
    }
}

impl PartialEq for ModelOrderSpent {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ModelOrderSpent {}

/// What [`RunConfig::resolve_mode`] settled on, plus what it had to ignore to
/// get there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMode {
    /// The mode preprocessing will actually preserve — the explicit
    /// [`RunConfig::mode`] if there was one, otherwise what the headers declared.
    pub mode: crate::cnf::Mode,

    /// One line per header declaration this mode's preprocessing does not use —
    /// weights under an unweighted mode, a `c p show` set under an unprojected
    /// one. Each is already `c `-prefixed, so a caller can print it straight to
    /// stderr beside DIMACS comment output. Empty unless [`RunConfig::mode`]
    /// was set explicitly.
    pub notices: Vec<String>,
}

impl Default for RunConfig {
    fn default() -> Self {
        RunConfig {
            budget_ms: None,
            deadline: None,
            preprocess_clock: PreprocessClock::default(),
            arjun_budget: ArjunBudget::default(),
            arjun_clause_growth: ArjunClauseGrowth::default(),
            projection_policy: ProjectionPolicy::default(),
            construction_budget: ConstructionBudget::default(),
            vtree_spec: DEFAULT_VTREE_SPEC.to_string(),
            reading: crate::decompose::Reading::default(),
            stages: PreprocessStages::default(),
            simplify: SimplifyPolicy::default(),
            components: ComponentPolicy::Split,
            candidates: 1,
            mode: None,
            equivalent_cnf: false,
            retain_arjun_input: false,
            arjun: ArjunOptions::default(),
            implicates_ms: None,
            model_order_percent: MODEL_ORDER_PERCENT,
            model_order_spent: ModelOrderSpent::default(),
        }
    }
}

impl RunConfig {
    /// [`Default`], with the knobs that have a `VITRI_*` variable filled from
    /// the process environment.
    ///
    /// For this crate's own command-line tool. An embedded caller normally uses
    /// [`Default`] and sets only the fields it cares about, so its behaviour
    /// can't change because of a variable exported in the launching shell.
    ///
    /// The construction-side knobs live on
    /// [`SelectionCtx`](crate::decompose::SelectionCtx), filled by
    /// [`SelectionCtx::with_env_defaults`](crate::decompose::SelectionCtx::with_env_defaults).
    ///
    /// The preprocessing knobs are read inside preprocessing, each beside the
    /// parser that owns its accepted spellings, and handed back here as one
    /// [`ArjunOptions`].
    ///
    /// [`Self::budget_ms`] is filled from `VITRI_BUDGET_MS` — THE one place that
    /// variable is read. It is the only tolerant knob here: a value that is not
    /// a `u64` leaves the run unbounded rather than failing, as `docs/env.md`
    /// records, so a stale export cannot stop a run that never asked for a
    /// budget.
    ///
    /// # Errors
    ///
    /// [`VitriError::Env`] naming the offending variable and the form it
    /// expects.
    pub fn from_env_defaults() -> Result<Self, VitriError> {
        Ok(RunConfig {
            budget_ms: budget_hint_ms(crate::env::env_opt("VITRI_BUDGET_MS").as_deref()),
            arjun: crate::preprocess::env_defaults()?,
            implicates_ms: implicates_ms_from_env()?,
            model_order_percent: model_order_percent_from_env()?,
            ..Self::default()
        })
    }

    /// Reject configurations that cannot do what they say — checked once, here,
    /// so the binary and any embedding caller fail identically on the same input.
    ///
    /// # Errors
    ///
    /// [`VitriError::Config`] for a field that contradicts another one, and
    /// [`VitriError::Spec`] naming [`Self::vtree_spec`] when the spec carries a
    /// token its family cannot honor: an inert token is a mistake in the request,
    /// so it is reported here rather than part-way through a build that has
    /// already spent its budget preprocessing the formula.
    pub fn validate(&self) -> Result<(), VitriError> {
        crate::spec::validate_vtree_spec(&self.vtree_spec)?;
        if let Some(dve) = self.simplify.dve
            && (dve.rounds == 0 || dve.budget_ms == 0)
        {
            return Err(VitriError::config(format!(
                "simplify.dve is armed with rounds={} and budget_ms={}: both must be positive; \
                 use simplify.dve=None to disable DVE",
                dve.rounds, dve.budget_ms,
            )));
        }
        if self.simplify.backbone_budget_ms.is_none()
            && self.simplify.equivalence_budget_ms.is_some()
        {
            return Err(VitriError::config(
                "simplify.equivalence_budget_ms is inert when \
                 simplify.backbone_budget_ms=None because SAT equivalence probing belongs to \
                 the backbone prefix: set simplify.equivalence_budget_ms=None or provide a \
                 backbone budget",
            ));
        }
        for knob in self.conditional_knobs() {
            let stage = knob.needs.stage();
            if !stage.set_in(&self.stages) {
                return Err(VitriError::config(format!(
                    "{} is inert because the {} stage is off: switch the stage on, or {}",
                    knob.label, stage.name, knob.instead,
                )));
            }
        }
        // Only an EXPLICIT mode can be judged here; a detected one is not known
        // until the instance's headers have been read, and
        // `crate::bundle::preprocess` applies the same rule to it there.
        if let Some(mode) = self.mode {
            self.refuse_inert(mode)?;
        }
        if self.construction_budget == (ConstructionBudget::Deterministic { units: 0 }) {
            return Err(VitriError::config(
                "a deterministic construction budget of 0 work units asks construction to do \
                 no work at all — pass the work a construction should be allowed to do, which \
                 ConstructionBudget::for_wall_ms converts from a wall in milliseconds",
            ));
        }
        if self.candidates == 0 {
            return Err(VitriError::config(
                "candidates must be at least 1 (the selected vtree is always kept)",
            ));
        }
        if self.candidates > crate::candidates::MAX_CANDIDATES {
            return Err(VitriError::config(format!(
                "candidates is {} but the ceiling is {} — every retained candidate holds a \
                 live vtree over the formula being built, so the retained set is a peak-memory \
                 decision and is refused rather than silently truncated",
                self.candidates,
                crate::candidates::MAX_CANDIDATES,
            )));
        }
        if crate::candidates::retains_set(self.candidates)
            && !crate::spec::spec_has_candidates(&self.vtree_spec)
        {
            return Err(VitriError::config(format!(
                "candidates is {} but vtree spec {:?} builds a single vtree — only the \
                 portfolio spec ({}) scores several candidates and therefore has a candidate set to \
                 retain",
                self.candidates, self.vtree_spec, DEFAULT_VTREE_SPEC,
            )));
        }
        if let Some(percent) = self.model_order_percent {
            let refuse = |why: String| {
                Err(VitriError::config(format!(
                    "model_order_percent (VITRI_MODEL_ORDER_PERCENT) is {percent}, but {why}"
                )))
            };
            if !(1..=100).contains(&percent) {
                return refuse("it is a percent of the run's budget, from 1 to 100".into());
            }
            if self.model_order_asked()
                && let Some(why) = self.model_order_unmet()
            {
                return refuse(format!("{why}, or leave it at its default"));
            }
        }
        Ok(())
    }

    /// Whether [`Self::model_order_percent`] is set to build a learned tree
    /// at other than its default, which is refused where none can be built.
    pub(crate) fn model_order_asked(&self) -> bool {
        self.model_order_percent.is_some() && self.model_order_percent != MODEL_ORDER_PERCENT
    }

    /// Why this config leaves a learned tree nothing to replace, or `None`
    /// when it does not: a learned tree needs a budget to take its percent
    /// of, the portfolio spec and one candidate. The mode is checked where it
    /// is known ([`Self::refuse_inert`]).
    fn model_order_unmet(&self) -> Option<String> {
        if self.budget_ms.is_none() && self.deadline.is_none() {
            return Some(
                "the run has no budget to take a percent of; set budget_ms (--budget-ms)".into(),
            );
        }
        if !crate::spec::parse_vtree_spec(&self.vtree_spec)
            .is_ok_and(|spec| matches!(spec.family, crate::spec::VtreeBase::Portfolio))
        {
            return Some(format!(
                "vtree spec {:?} builds no portfolio tree for a learned tree to replace; use \
                 the {DEFAULT_VTREE_SPEC} spec",
                self.vtree_spec,
            ));
        }
        if crate::candidates::retains_set(self.candidates) {
            return Some(format!(
                "candidates is {} and a learned tree is in no candidate set; ask for one \
                 candidate",
                self.candidates,
            ));
        }
        None
    }

    /// The percent of the budget a learned tree may spend on a build that
    /// `projected` says is or is not projected: [`Self::model_order_percent`]
    /// where this config leaves a learned tree something to replace, else
    /// `None`. The one place the build reads the knob.
    pub(crate) fn model_order(&self, projected: bool) -> Option<u32> {
        if projected || self.model_order_unmet().is_some() {
            return None;
        }
        self.model_order_percent
    }
    /// Every knob that only does something inside one stage, or on something
    /// only one chain produces: what it is set to, what it needs, and the
    /// setting that asks for nothing.
    ///
    /// One row per knob, read by both routes. [`Self::validate`] refuses a row
    /// whose stage is switched off, which it can judge without an instance;
    /// [`Self::refuse_inert`] refuses a row the mode that will run has nothing
    /// to answer with. A knob that is at its default produces no row, so a
    /// setting nobody asked for is never reported as inert.
    fn conditional_knobs(&self) -> Vec<ConditionalKnob> {
        let mut knobs = Vec::new();
        let mut push = |label: String, needs: Requirement, instead: &'static str| {
            knobs.push(ConditionalKnob {
                label,
                needs,
                instead,
            });
        };
        if self.equivalent_cnf {
            push(
                "equivalent_cnf (--equivalent-cnf)".to_string(),
                Requirement::CompileChain,
                "leave equivalent_cnf off",
            );
        }
        if self.simplify != SimplifyPolicy::default() {
            push(
                "a non-default simplify policy".to_string(),
                Requirement::Simplify,
                "use SimplifyPolicy::default()",
            );
        }
        if self.arjun_clause_growth.requires_count_arjun() {
            push(
                format!("arjun_clause_growth {:?}", self.arjun_clause_growth),
                Requirement::CountChain,
                "use ArjunClauseGrowth::Reject",
            );
        }
        if let ProjectionPolicy::ArjunOnly(no_gain) = self.projection_policy {
            push(
                format!("projection_policy ArjunOnly({no_gain:?})"),
                Requirement::ProjectionChain,
                "use ProjectionPolicy::Full",
            );
        }
        if let ArjunBudget::Exact(duration) = self.arjun_budget {
            push(
                format!("arjun_budget Exact({duration:?})"),
                Requirement::Arjun,
                "use ArjunBudget::Derived",
            );
        }
        knobs
    }

    /// Refuse every request this run makes that `mode` has nothing to answer
    /// with: a knob of [`Self::conditional_knobs`] whose stage or chain the
    /// mode's preprocessing does not have, a stage switched off that it does
    /// not have, and a learnt-clause export no stage of it could fill. Each
    /// names what was asked for, the mode, and, through [`detected_note`], how
    /// the mode was arrived at.
    ///
    /// `mode` is the mode that will actually run ([`Self::resolve_mode`]), which
    /// is the only point at which the declared and the detected route have the
    /// same answer. Asking for something the chain cannot do is a mistake in the
    /// request rather than a no-op, so it is refused before any budget is spent
    /// on the run.
    pub(crate) fn refuse_inert(&self, mode: crate::cnf::Mode) -> Result<(), VitriError> {
        let read = PreprocessStages::read_under(mode);
        let chain = Chain::for_mode(mode);
        let how = detected_note(self.mode.is_some());
        for knob in self.conditional_knobs() {
            if !knob.needs.met_by(mode) {
                return Err(VitriError::config(format!(
                    "{} does nothing under mode {}{how}: that mode's preprocessing has {}. \
                     Run {}, or {}",
                    knob.label,
                    mode.token(),
                    knob.needs.missing(),
                    knob.needs.modes(),
                    knob.instead,
                )));
            }
        }
        if self.model_order_asked() && mode.is_projected() {
            return Err(VitriError::config(format!(
                "model_order_percent (VITRI_MODEL_ORDER_PERCENT) does nothing under mode \
                 {}{how}: the learned tree is built from models of the whole formula and \
                 takes no show set. Run {}, or leave it at its default",
                mode.token(),
                crate::cnf::Mode::ALL
                    .iter()
                    .filter(|m| !m.is_projected())
                    .map(|m| m.token())
                    .collect::<Vec<_>>()
                    .join("/"),
            )));
        }
        if chain == Chain::Compile && self.simplify.customizes_count_only() {
            return Err(VitriError::config(format!(
                "simplify.detect_gates and simplify.dve are count-only; changing either does \
                 nothing under mode {} because compile caps both stages off. Leave both at \
                 SimplifyPolicy::default(), or run mc/wmc",
                mode.token(),
            )));
        }
        for stage in SwitchableStage::ALL {
            if !stage.set_in(&self.stages) && !stage.set_in(&read) {
                return refuse_absent_stage(stage.flag, stage, mode, self.mode.is_some());
            }
        }
        // Three Arjun options act only in the Arjun stage of the unweighted
        // count-preserving chain, which only `mc` runs; anywhere else, or with
        // that stage off, each would do nothing. For the learnt-clause export that matters
        // twice over: an empty list would read as "Arjun derived nothing".
        for (asked, label, why) in [
            (
                self.arjun.export_learned_clauses,
                "arjun.export_learned_clauses (VITRI_ARJUN_EXPORT_LEARNED_CLAUSES)",
                "the clauses come from the Arjun stage of the count-preserving chain, which \
                 only mode mc runs",
            ),
            (
                self.arjun.skip_monotone,
                "arjun.skip_monotone (VITRI_ARJUN_SKIP_MONOTONE)",
                "only mode mc may skip the Arjun stage on a monotone formula",
            ),
            (
                self.arjun.keep_overrun,
                "arjun.keep_overrun (VITRI_ARJUN_KEEP_OVERRUN)",
                "only the Arjun stage of mode mc reads it",
            ),
        ] {
            if !asked {
                continue;
            }
            if mode != crate::cnf::Mode::Mc {
                return Err(VitriError::config(format!(
                    "{label} does nothing under mode {}{how}: {why}. Drop the request, or \
                     preprocess under {}",
                    mode.token(),
                    crate::cnf::Mode::Mc.token(),
                )));
            }
            if !self.stages.arjun {
                return Err(VitriError::config(format!(
                    "{label} does nothing with the Arjun stage off (--no-arjun). Drop the \
                     request, or let the Arjun stage run",
                )));
            }
        }
        Ok(())
    }

    /// The mode this run preprocesses for: [`Self::mode`] when set, otherwise detected
    /// from `meta`.
    ///
    /// Detection reads both the `c t <track>` header and the `c p` lines, so a
    /// file with a show set or weights but no declared track is still handled as
    /// projected/weighted rather than counted plainly.
    ///
    /// An explicit mode wins over the headers, including when it moves to a task
    /// the file's own headers subsume — a weighted instance reduced under `mc`,
    /// or any instance under `compile`. Each header declaration the chosen mode
    /// doesn't use produces one [`ResolvedMode::notices`] line.
    ///
    /// # Errors
    ///
    /// A mode whose preprocessing needs data the file lacks: a projected mode on a
    /// file with no `c p show` line — there is no show set to preserve, so the
    /// mode is inert rather than merely narrower. Checked on the mode that will
    /// actually run, so the detected route is covered too: a `c t pmc` header
    /// asks for a projected count as loudly as an explicit mode does, and
    /// neither can run without a show set. (The converse is fine: a weighted
    /// mode on a file with no weight lines is a legitimate all-weights-1
    /// instance.)
    pub fn resolve_mode(&self, meta: &crate::cnf::CnfMeta) -> Result<ResolvedMode, VitriError> {
        use crate::cnf::Mode;
        let declares_weights = meta.mode().is_weighted() || meta.declared_weights().is_some();
        // Detection asks a wider question than "does the file carry a show set":
        // a `c t pmc` header asks for a projected count even before the
        // `c p show` line that must accompany it is read.
        let declares_show = meta.mode().is_projected() || meta.declared_show_vars().is_some();
        let detected = match (declares_show, declares_weights) {
            (false, false) => Mode::Mc,
            (false, true) => Mode::Wmc,
            (true, false) => Mode::Pmc,
            (true, true) => Mode::Pwmc,
        };
        let Some(asked) = self.mode else {
            require_show_set(detected, meta)?;
            return Ok(ResolvedMode {
                mode: detected,
                notices: Vec::new(),
            });
        };
        require_show_set(asked, meta)?;
        // `compile` re-emits every declaration it was given rather than counting
        // under it, so it ignores nothing and has nothing to report.
        let mut notices = Vec::new();
        if asked != Mode::Compile {
            if declares_weights && !asked.is_weighted() {
                notices.push(format!(
                    "c note: ignoring weight declarations (mode {})",
                    asked.token(),
                ));
            }
            if declares_show && !asked.is_projected() {
                notices.push(format!(
                    "c note: ignoring the projection show set (mode {})",
                    asked.token(),
                ));
            }
        }
        Ok(ResolvedMode {
            mode: asked,
            notices,
        })
    }

    /// The instant this run must stop by: an explicit `deadline` wins, else
    /// `budget_ms` counted from `now`. `None` = no cutoff.
    pub fn resolved_deadline(&self, now: Instant) -> Option<Instant> {
        self.deadline
            .or_else(|| self.budget_ms.map(|ms| now + Duration::from_millis(ms)))
    }

    /// The budget used to derive budget-dependent shares (Arjun's derived
    /// share, construction's wall share, and [`Self::model_order_percent`]).
    /// Derived from `deadline` when `budget_ms` is unset, so a deadline-only
    /// caller does not silently get unbounded derived shares while its hard
    /// cutoff stops phases mid-run.
    pub fn effective_budget_ms(&self, now: Instant) -> Option<u64> {
        self.budget_ms.or_else(|| {
            self.deadline
                .map(|d| d.saturating_duration_since(now).as_millis() as u64)
        })
    }

    /// This configuration with both budget fields resolved against `now`: the
    /// instant the run must stop at, and the millisecond budget from which its
    /// budget-dependent shares are derived.
    ///
    /// A run is several phases, and they share one budget only if the instant
    /// it ends at is decided ONCE. Anchoring here and handing the result to
    /// every phase is what makes [`Self::budget_ms`] a budget for the whole
    /// run: a phase that reads it back gets what is left of the original, not
    /// a fresh copy of it counted from its own start.
    pub(crate) fn anchored(&self, now: Instant) -> RunConfig {
        RunConfig {
            deadline: self.resolved_deadline(now),
            budget_ms: self.effective_budget_ms(now),
            ..self.clone()
        }
    }
}

/// [`RunConfig::implicates_ms`] from `VITRI_IMPLICATES_MS`, the one place it
/// is read: unset or `0` is off.
fn implicates_ms_from_env() -> Result<Option<u64>, VitriError> {
    let ms: u64 = crate::env::parse("VITRI_IMPLICATES_MS", 0, "a number of milliseconds")?;
    Ok((ms > 0).then_some(ms))
}

/// [`RunConfig::model_order_percent`]'s default.
const MODEL_ORDER_PERCENT: Option<u32> = Some(10);

/// [`RunConfig::model_order_percent`] from `VITRI_MODEL_ORDER_PERCENT`, the
/// one place it is read: unset is the default and `0` is off.
fn model_order_percent_from_env() -> Result<Option<u32>, VitriError> {
    let percent: u32 = crate::env::parse(
        "VITRI_MODEL_ORDER_PERCENT",
        MODEL_ORDER_PERCENT.unwrap_or(0),
        "a percent from 0 to 100",
    )?;
    Ok((percent > 0).then_some(percent))
}

/// The pure half of the `VITRI_BUDGET_MS` read, so the values it accepts can be
/// pinned without touching the process environment.
///
/// Anything that is not a `u64` — the empty string included — reads as unset and
/// leaves the run unbounded. This is the one knob that tolerates a value it
/// cannot read instead of refusing the run: it is a DEFAULT for a field the
/// caller usually sets itself, so a stale export must not stop a run that never
/// asked for a budget.
fn budget_hint_ms(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|t| t.parse::<u64>().ok())
}

/// The clause a refusal adds after the mode's name when the mode was detected
/// rather than declared, so a user is not left looking for a `--mode` they
/// never typed.
fn detected_note(declared: bool) -> &'static str {
    if declared {
        ""
    } else {
        " (detected from the instance's own headers — no --mode was given)"
    }
}

/// Refuse `switch`, a stage switch as the caller spelt it — the flag
/// `--no-arjun`, or the request key `arjun=true` — under `mode`, whose
/// preprocessing has no `stage`. `declared` says whether the caller named the
/// mode. The one wording for the command line and the request API.
pub(crate) fn refuse_absent_stage(
    switch: &str,
    stage: SwitchableStage,
    mode: crate::cnf::Mode,
    declared: bool,
) -> Result<(), VitriError> {
    Err(VitriError::config(format!(
        "{switch} does nothing under mode {}{}: that mode's preprocessing has no {} \
         stage. Drop it, or run a mode whose preprocessing has one",
        mode.token(),
        detected_note(declared),
        stage.name,
    )))
}

/// The one precondition a projected mode carries: its preprocessing preserves a
/// projection, so the instance must declare the set to project onto.
///
/// Checked against [`CnfMeta::declared_show_vars`](crate::cnf::CnfMeta::declared_show_vars),
/// the set the chain will actually use, rather than the wider "does this file
/// ask for a projected count" that mode detection reads. The two come
/// apart on exactly one input: a `c t pmc`/`c t pwmc` header with no `c p show`
/// line beneath it, which asks for a projected count while declaring nothing to
/// project onto. That file is refused here, on whichever route chose the mode.
fn require_show_set(mode: crate::cnf::Mode, meta: &crate::cnf::CnfMeta) -> Result<(), VitriError> {
    if mode.is_projected() && meta.declared_show_vars().is_none() {
        return Err(VitriError::config(format!(
            "mode {} is projected, but the instance carries no `c p show` line — there is no \
             show set to preserve, so the mode is inert. Use {} for this file, or add \
             the show set",
            mode.token(),
            if mode.is_weighted() { "wmc" } else { "mc" },
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
