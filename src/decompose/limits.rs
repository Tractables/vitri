//! What a construction may spend ([`BuildLimits`]), and what its wall bounds
//! did ([`BuildLimitsReport`]).

/// What a construction may SPEND, as opposed to what it should optimize for
/// ([`SelectionCtx`](super::SelectionCtx)). Crate-internal and assembled once, in
/// [`crate::component::build_vtree`], from the
/// [`RunConfig`](crate::config::RunConfig) fields that state each of these: a
/// public context carrying them too would be a second place to set the same
/// knob, and the two would eventually disagree.
#[derive(Clone, Debug, Default)]
pub(crate) struct BuildLimits {
    /// ABSOLUTE wall-clock deadline for this whole vtree construction (all
    /// portfolio candidates, all components). `None` = unbounded ⇒ construction
    /// behaves exactly as it always has. `Some(t)` arms the safety net in
    /// `portfolio`: candidates still to be built are skipped once `t` passes,
    /// and each candidate gets a fair share of what is left.
    ///
    /// Derived from the run's deadline by the ONE resolver,
    /// [`RunConfig::construction_deadline`](crate::config::RunConfig::construction_deadline),
    /// which is also where the caller says how much of the run construction may
    /// have. Absolute (not a duration) so it survives being split across
    /// components: the component loop hands each component a share of the SAME
    /// budget.
    pub deadline: Option<std::time::Instant>,
    /// The whole run's wall-clock budget in milliseconds, the hint every
    /// construction-effort dial scales from through
    /// [`crate::budget::vtree_effort_scale`]. `None` is the calibration
    /// baseline: every dial keeps the count it was tuned at.
    ///
    /// Distinct from `deadline`, which cuts construction off at an absolute
    /// instant: this says how long the WHOLE run has, so a build under an
    /// hour-long budget can afford more restarts than the same build under a
    /// two-minute one.
    pub budget_ms: Option<u64>,
    /// How many scored candidates the portfolio should RETAIN for export
    /// ([`crate::candidates`]) —
    /// [`RunConfig::candidates`](crate::config::RunConfig::candidates), where
    /// `1` (the default) retains nothing beyond the winner: no candidate is
    /// cloned, no losing vtree is kept alive, and no ranking runs.
    ///
    /// Retention never changes which candidate WINS — the candidate set is
    /// extra output off the one selection path, not a second selector.
    pub candidates: usize,
}

/// What the construction's wall bounds did during one vtree build.
///
/// A report, not a decision record: nothing in this crate reads it back. It
/// exists because a caller whose only channel is a result file — a benchmark
/// harness keeping one record per run and no console output — otherwise cannot
/// tell a build that finished from one the clock cut short, and those two
/// produce trees of very different quality.
///
/// A build over a formula that split into components reports the SUM over the
/// components that were actually built: a component whose vtree was reused from
/// an identical earlier one spent no construction time and contributes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct BuildLimitsReport {
    /// Builds that ran out of construction budget and returned what they had.
    pub truncated_builds: u32,
    /// Builds that walked their whole catalog.
    pub complete_builds: u32,
    /// Real milliseconds spent in construction, summed over the builds above.
    /// A measurement, so it stays elapsed time whatever
    /// [`ConstructionBudget`](crate::config::ConstructionBudget) the builds ran
    /// under.
    pub spent_ms: u64,
    /// Candidates never started, because no budget was left when their turn
    /// came. Named, and in the order the catalog would have built them.
    pub skipped: Vec<String>,
    /// Whether the run's [`deadline`](crate::RunConfig::deadline) passed
    /// before a construction under a
    /// [`ConstructionBudget::Deterministic`](crate::config::ConstructionBudget::Deterministic)
    /// budget finished. The deadline stops such a build even with work left,
    /// so only a report without it names a tree that is the same on every run
    /// of the same input and configuration.
    pub backstop_reached: bool,
}

impl BuildLimitsReport {
    /// Fold one build's report into the report for the whole construction.
    pub(crate) fn absorb(&mut self, other: BuildLimitsReport) {
        self.truncated_builds += other.truncated_builds;
        self.complete_builds += other.complete_builds;
        self.spent_ms += other.spent_ms;
        self.skipped.extend(other.skipped);
        self.backstop_reached |= other.backstop_reached;
    }
}

/// What a construction reports when [`BuildLimits::deadline`] has passed before
/// it could finish. One condition, one sentence, whichever construction hits it.
pub(crate) const CONSTRUCTION_TIMED_OUT: &str = "the vtree construction deadline passed";
