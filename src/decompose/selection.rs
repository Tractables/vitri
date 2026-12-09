//! What a construction optimizes for, and the research knobs it carries:
//! [`SelectionCtx`].

use super::{GoatdKnobs, PortfolioKnobs};

/// Explicit selection context threaded through vtree construction: whether the
/// portfolio ranks candidates by ([`SelectionObjective`]): `plain` = ordinary
/// model counting; `peak` = projected counting with the all-var peak;
/// `projected(mask)` = projected counting with the show-aware peak. Threaded by
/// value down the construction call chain. The `Rc` a show mask travels in
/// deliberately keeps it `!Send`, so a projected ctx cannot silently leak into
/// a worker thread: moving a projected build across threads requires explicitly
/// rebuilding the ctx on the far side.
///
/// It also carries the construction RESEARCH KNOBS, and it carries them
/// explicitly: a build whose settings came from the process environment is one
/// an embedder can neither inspect ahead of time nor vary between two
/// concurrent builds. Each backend that has knobs owns its own set, so the
/// context names the backend rather than restating what the knob does; every
/// constructor below leaves them at the production defaults, and
/// [`SelectionCtx::with_env_defaults`] is the one place this crate fills THESE
/// from `VITRI_*` variables. That is a statement about construction only —
/// elsewhere in a run, notably preprocessing, other `VITRI_*` variables are
/// resolved where they apply; `docs/env.md` is the inventory.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectionCtx {
    /// What selection minimizes.
    pub objective: SelectionObjective,

    /// Whether the formula being built is a function-preserving reduction, as
    /// [`Mode::Compile`](crate::cnf::Mode::Compile) preprocessing leaves it:
    /// only forced literals, equivalent literals and free variables were taken
    /// out, so its clauses are the source's own. A portfolio build of such a
    /// formula builds every component with `force` instead when the formula
    /// splits into components, has at least 1000 variables and at least 4.5
    /// clauses per variable, and no component holds more than three quarters
    /// of the variables.
    /// `false` is the construction-only default. The full [`crate::run`]
    /// pipeline ignores this field and sets it from the run's resolved mode.
    pub preserves_function: bool,

    /// What the portfolio construction is configured with.
    pub portfolio: PortfolioKnobs,

    /// What the goatd schedule is configured with.
    pub goatd: GoatdKnobs,

    /// What the TD → vtree conversion is configured with.
    pub conversion: ConversionKnobs,
}

/// What the TD → vtree conversion is configured with, beyond the reading the
/// caller asks for and the deadline it runs under.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConversionKnobs {
    /// Report every reading the search reaches, not just the one it kept.
    pub trace: bool,
}

impl ConversionKnobs {
    /// Fill the knobs from the `VITRI_*` process environment: a variable that is
    /// set overrides the knob it names, an unset one leaves the caller's value.
    ///
    /// # Errors
    ///
    /// [`VitriError`](crate::error::VitriError) naming the offending variable
    /// and the form it expects.
    fn with_env_defaults(self) -> Result<Self, crate::error::VitriError> {
        Ok(ConversionKnobs {
            trace: crate::env::env_raw(
                "VITRI_CONVERSION_TRACE",
                "any value to trace every reading the conversion scores",
            )?
            .is_some()
                || self.trace,
        })
    }
}

/// What candidate selection ranks by — the three modes a run can be in, and no
/// fourth.
///
/// Peak context width is the projected-counting objective: a hidden variable
/// crossing a cut is ∃-forgotten when its scope completes, so the width that
/// predicts the compile is the one counted over the variables that survive to
/// the root. Which those are is the show mask, and a projected run that has no
/// show set to narrow the count falls back to every variable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectionObjective {
    /// Clause-load balance: ordinary model counting.
    ClauseBalance,
    /// Peak context width over every variable.
    PeakWidthAll,
    /// Peak context width over the shown variables only.
    PeakWidthShow(std::rc::Rc<crate::cnf::ShowMask>),
}

impl SelectionObjective {
    /// Is the ranking peak context width rather than clause-load balance?
    pub fn is_peak(&self) -> bool {
        !matches!(self, SelectionObjective::ClauseBalance)
    }

    /// The mask the peak is counted over, `None` when it is counted over every
    /// variable or not at all.
    pub fn show_mask(&self) -> Option<&crate::cnf::ShowMask> {
        match self {
            SelectionObjective::PeakWidthShow(mask) => Some(mask),
            _ => None,
        }
    }

    /// The same objective over `mask` instead of whatever mask it carries.
    ///
    /// What a per-component build needs: each component is scored over its own
    /// variables, so the mask is re-derived per component while the choice of
    /// objective is the run's and stays put. A projected run whose component
    /// has no shown variables counts the peak over all of them.
    pub fn with_mask(&self, mask: Option<std::rc::Rc<crate::cnf::ShowMask>>) -> Self {
        match (self, mask) {
            (SelectionObjective::ClauseBalance, _) => SelectionObjective::ClauseBalance,
            (_, Some(mask)) => SelectionObjective::PeakWidthShow(mask),
            (_, None) => SelectionObjective::PeakWidthAll,
        }
    }
}

impl SelectionCtx {
    pub(crate) fn validate(&self) -> Result<(), crate::error::VitriError> {
        self.goatd.validate()?;
        let tolerance = self.portfolio.peak_tolerance;
        if !tolerance.is_finite() || tolerance < 0.0 {
            return Err(crate::error::VitriError::config(format!(
                "portfolio.peak_tolerance must be finite and nonnegative, got {tolerance}"
            )));
        }
        Ok(())
    }

    /// Plain model counting: greedy clause-load-balance selection, no show mask.
    pub fn plain() -> Self {
        SelectionCtx {
            objective: SelectionObjective::ClauseBalance,
            preserves_function: false,
            portfolio: PortfolioKnobs::default(),
            goatd: GoatdKnobs::default(),
            conversion: ConversionKnobs::default(),
        }
    }

    /// Projected counting, all-var peak: select by peak context width.
    pub fn peak() -> Self {
        SelectionCtx {
            objective: SelectionObjective::PeakWidthAll,
            ..Self::plain()
        }
    }

    /// Projected counting, show-aware peak: the peak metric scores context
    /// width over the shown variables only.
    pub fn projected(mask: std::rc::Rc<crate::cnf::ShowMask>) -> Self {
        SelectionCtx {
            objective: SelectionObjective::PeakWidthShow(mask),
            ..Self::plain()
        }
    }

    /// Fill the research knobs from the `VITRI_*` process environment — THE one
    /// place this crate reads any of them.
    ///
    /// Meant for a program that wants the environment to configure it, which is
    /// this crate's own command-line tool. An embedded caller normally skips it
    /// and sets the fields it cares about directly, so that its behaviour cannot
    /// change because of a variable someone exported in the shell that launched
    /// it. The selection mode is untouched: call it on whichever constructor
    /// above the run needs.
    ///
    /// # Errors
    ///
    /// [`VitriError`](crate::error::VitriError) naming the offending variable
    /// and the form it expects.
    pub fn with_env_defaults(self) -> Result<Self, crate::error::VitriError> {
        Ok(SelectionCtx {
            portfolio: self.portfolio.with_env_defaults()?,
            goatd: self.goatd.with_env_defaults()?,
            conversion: self.conversion.with_env_defaults()?,
            ..self
        })
    }

    /// Set the selection mode from `show` over a formula with `num_vars`
    /// variables, keeping every other knob this context carries. `show` must be
    /// over the formula being built, after any per-branch renumbering, so the
    /// mask is always correct for it.
    ///
    /// `None` sets plain selection: selection is show-aware exactly when the
    /// formula it is scoring vtrees for carries a show set. That is the whole
    /// rule — stated here so no consumer restates the "no show set ⇒ plain
    /// selection" branch, and THE one path that installs a show set, so no
    /// consumer sets the mode and the mask as two separate fields.
    pub fn with_show<S: crate::cnf::Space>(
        self,
        show: Option<&crate::cnf::ShowSet<S>>,
        num_vars: u32,
    ) -> Self {
        let objective = match show {
            Some(s) => SelectionObjective::PeakWidthShow(std::rc::Rc::new(s.mask(num_vars))),
            None => SelectionObjective::ClauseBalance,
        };
        SelectionCtx { objective, ..self }
    }

    /// Build the selection ctx for `show` over a formula with `num_vars`
    /// variables, with every other knob at its default.
    pub fn for_show<S: crate::cnf::Space>(
        show: Option<&crate::cnf::ShowSet<S>>,
        num_vars: u32,
    ) -> Self {
        Self::plain().with_show(show, num_vars)
    }
}
