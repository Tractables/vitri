//! What a pass on the preprocessing clock may spend, and what it has spent.
//!
//! An [`Allowance`] is handed to the implied-clause search, the model draws
//! and repairs, and the learned tree. [`Spend`] charges one against its clock
//! and says when it is spent.

use std::time::{Duration, Instant};

use super::cadical_ffi::{CaDiCal, Status, Terminator};
use super::implicates::{DROUGHT_PARTS, Keep};
use super::meter::{PhaseMark, PreprocessMeter};
use crate::bundle::PreprocessPhase;
use crate::config::PreprocessClock;

/// What a pass may spend, in the currency of `clock`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Allowance {
    /// The run's preprocessing clock: wall time, or charged work.
    pub clock: PreprocessClock,
    /// The nominal allowance.
    pub nominal: Duration,
    /// The run's deadline, which the allowance never passes.
    pub deadline: Option<Instant>,
    /// How long the implied-clause proof steps go on with no clause proven
    /// that could be emitted: the whole run's allowance over
    /// [`DROUGHT_PARTS`].
    pub drought: Duration,
    /// How many candidates an implied-clause step keeps, from the whole run's
    /// allowance.
    pub keep: Keep,
}

impl Allowance {
    /// `nominal` out of a run whose whole allowance is `total`.
    pub(crate) fn of_run(
        clock: PreprocessClock,
        nominal: Duration,
        total: Duration,
        deadline: Option<Instant>,
    ) -> Self {
        Allowance {
            clock,
            nominal,
            deadline,
            drought: total / DROUGHT_PARTS,
            keep: Keep::of_run(total),
        }
    }

    /// What the allowance comes to in its clock's currency: the nominal
    /// allowance, clamped to the run's deadline (under the wall clock, to what
    /// is left of it now).
    pub(crate) fn limit(&self) -> Duration {
        PreprocessMeter::new(self.clock).clamp(self.nominal, self.deadline)
    }

    /// The wall instant work begun at `started` within the allowance stops at.
    /// Under the wall clock that is the end of the allowance. Charged work is
    /// only an estimate of wall time: on a formula whose solver calls each run
    /// to their conflict cap, a call costs far more wall than its propagations
    /// are charged. So under charged work it stops at the phases' runaway wall
    /// ([`PreprocessMeter::phase_stop`]) or at the deadline, whichever comes
    /// first. Work the stop never reached is the same on every machine.
    pub(crate) fn wall_stop(&self, started: Instant) -> Option<Instant> {
        PreprocessMeter::new(self.clock)
            .with_backstop(self.deadline)
            .phase_stop(started, self.limit())
    }
}

/// What an allowance has been charged, and when it is spent.
pub(super) struct Spend {
    pub(super) meter: PreprocessMeter,
    phase: PreprocessPhase,
    mark: PhaseMark,
    /// Where spending ends, in the clock's currency since `mark`.
    pub(super) limit: Duration,
    /// Where it ends in wall time.
    wall: Option<Instant>,
    /// Solver calls made through [`Spend::solve`].
    pub(super) calls: u64,
}

impl Spend {
    /// `allowance` charged as `phase`, ending at its [`Allowance::limit`] or
    /// its [`Allowance::wall_stop`].
    pub(super) fn new(allowance: &Allowance, phase: PreprocessPhase) -> Self {
        let limit = allowance.limit();
        let mut spend = Spend::begin(PreprocessMeter::new(allowance.clock), phase, limit, limit);
        spend.wall = allowance.wall_stop(Instant::now());
        spend
    }

    /// Charges to `meter` from now as `phase`, whose nominal allowance is
    /// `nominal`, ending at `limit` and at no wall instant of its own.
    pub(super) fn begin(
        meter: PreprocessMeter,
        phase: PreprocessPhase,
        nominal: Duration,
        limit: Duration,
    ) -> Self {
        let mark = meter.begin(phase, nominal);
        Spend {
            meter,
            phase,
            mark,
            limit,
            wall: None,
            calls: 0,
        }
    }

    pub(super) fn used(&self) -> Duration {
        self.meter.elapsed(self.mark)
    }

    pub(super) fn out(&self) -> bool {
        self.used() >= self.limit || self.wall.is_some_and(|w| Instant::now() >= w)
    }

    /// Stops a solver call at the wall instant spending ends.
    pub(super) fn stop(&self) -> WallStop {
        WallStop(self.wall)
    }

    /// Solve under the solver's assumptions, charging the search's work
    /// ([`PreprocessMeter::solve`]) and the `assumed` literals.
    pub(super) fn solve(&mut self, solver: &mut CaDiCal, assumed: usize) -> Status {
        self.calls += 1;
        let status = self.meter.solve(self.phase, solver);
        self.meter.charge(assumed as u64);
        status
    }
}

/// Stops a solver call at an instant, if there is one.
pub(super) struct WallStop(Option<Instant>);

impl Terminator for WallStop {
    fn terminated(&mut self) -> bool {
        self.0.is_some_and(|d| Instant::now() >= d)
    }
}
