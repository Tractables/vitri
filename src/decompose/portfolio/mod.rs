//! Portfolio vtree construction: several backends built for the same formula,
//! one of them selected on a cost score.

mod catalog;
mod driver;
mod report;
mod select;
mod walk;

#[cfg(test)]
mod tests;

pub(crate) use driver::vtree_from_portfolio;

use crate::score::Ranker;

/// Projected selection's tie band, as a fraction of the narrowest peak
/// frontier. Tuned, not derived.
const DEFAULT_PEAK_TOLERANCE: f64 = 0.10;

/// What a portfolio build is configured with, beyond the formula and the
/// budget.
///
/// One value rather than four loose fields on the selection context: every one
/// of them is read here and nowhere else, so this is where they are named, and
/// a caller varying them is varying one thing.
#[derive(Clone, Debug, PartialEq)]
pub struct PortfolioKnobs {
    /// Seed for the goatd candidate (the FlowCutter candidates seed
    /// themselves). `0` is the production setting; a different seed is a cheap
    /// vtree-diversity axis for retry experiments.
    pub seed: u64,

    /// How much of the candidate trace to print. The trace goes through the
    /// diagnostics channel, so it prints only after the consumer has called
    /// [`crate::diagnostics::set_verbose`]; the knob alone prints nothing.
    pub trace: TraceLevel,

    /// Relative tolerance band for projected selection. Candidates whose peak
    /// context width is within this fraction of the narrowest are
    /// treated as a tie and decided on clause-load balance instead, because a
    /// marginally narrower frontier is not worth a much worse balanced tree.
    /// Must be finite and nonnegative. `0.0` makes peak width an exact argmin.
    pub peak_tolerance: f64,

    /// Built-in catalog entries left out of this build, by base name, read
    /// once and parsed from `VITRI_PORTFOLIO_SKIP`. A name the catalog does
    /// not have is refused, and so is a list that leaves nothing to build.
    /// The default is empty, which skips nothing.
    pub skip: Vec<&'static str>,

    /// Which whole-tree aggregate ranker selects this build's candidates.
    /// [`Ranker::Off`] selects on the structural cost with no model read at
    /// all, for a caller that wants the ranker on some of its builds and not
    /// others in one process. `VITRI_SCORE_AGG` fills this in
    /// [`SelectionCtx::with_env_defaults`](crate::decompose::SelectionCtx::with_env_defaults),
    /// which leaves [`Ranker::Off`] off.
    pub ranker: Ranker,

    /// How far above the cost pick's cost a candidate may sit and still be
    /// ranked, in the cost's own units; the default is
    /// [`DEFAULT_MARGIN`](crate::score::DEFAULT_MARGIN). `None` ranks every
    /// candidate; a build with no ranker has no field to narrow and ignores
    /// this. `VITRI_SCORE_AGG_MARGIN` fills it in
    /// [`SelectionCtx::with_env_defaults`](crate::decompose::SelectionCtx::with_env_defaults).
    pub margin: Option<f64>,
}

impl Default for PortfolioKnobs {
    /// The production configuration: the fixed seed, no trace, the tuned tie
    /// band, the whole catalog and the ranker on.
    fn default() -> Self {
        PortfolioKnobs {
            seed: 0,
            trace: TraceLevel::Off,
            peak_tolerance: DEFAULT_PEAK_TOLERANCE,
            skip: Vec::new(),
            ranker: Ranker::default(),
            margin: Some(crate::score::DEFAULT_MARGIN),
        }
    }
}

/// How much of a portfolio build to narrate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TraceLevel {
    /// Print nothing.
    #[default]
    Off,
    /// One line per scored candidate.
    Scored,
}

impl PortfolioKnobs {
    /// Fill the knobs from the `VITRI_*` process environment: a variable that is
    /// set overrides the knob it names, an unset one leaves the caller's value.
    ///
    /// # Errors
    ///
    /// [`VitriError`](crate::error::VitriError) naming the offending variable
    /// and the form it expects.
    pub(super) fn with_env_defaults(self) -> Result<Self, crate::error::VitriError> {
        use crate::env::{env_raw, parse};
        let PortfolioKnobs {
            seed,
            trace,
            peak_tolerance,
            skip,
            ranker,
            margin,
        } = self;
        // The ranker and its margin are read together: the margin is refused
        // under a ranker that is off, so the choice has to be resolved first.
        // A caller that turned the ranker off for this build keeps it off —
        // no variable turns one back on.
        let ranker = match ranker {
            Ranker::Off => Ranker::Off,
            _ => crate::score::agg::ranker_from_env()?,
        };
        let margin = crate::score::agg::margin_over(margin, ranker != Ranker::Off)?;
        Ok(PortfolioKnobs {
            seed: parse(
                "VITRI_PORTFOLIO_SEED",
                seed,
                "a non-negative integer seed for the portfolio's goatd-incidence candidate",
            )?,
            trace: trace_from_env(trace)?,
            peak_tolerance,
            skip: match env_raw(
                "VITRI_PORTFOLIO_SKIP",
                "built-in catalog entry names separated by `;`, left out of the portfolio; \
                 empty leaves none out",
            )? {
                Some(raw) => parse_skip_names(&raw)?,
                None => skip,
            },
            ranker,
            margin,
        })
    }
}

/// The one place a trace level is spelled as text: any value at all turns the
/// trace on.
fn trace_from_env(default: TraceLevel) -> Result<TraceLevel, crate::error::VitriError> {
    match crate::env::env_raw(
        "VITRI_PORTFOLIO_TRACE",
        "any value to trace every scored candidate",
    )? {
        Some(_) => Ok(TraceLevel::Scored),
        None => Ok(default),
    }
}

/// Parse `VITRI_PORTFOLIO_SKIP`'s value into the built-in entries it names,
/// in writing order. Each name is matched against the catalog and what is
/// kept is the catalog's own `&'static str` for it
/// ([`catalog::CatalogEntry::name`]), so nothing read from the
/// environment has to outlive this call.
///
/// Names are separated by `;`, whitespace around each is not part of it, and
/// an empty piece contributes nothing. A name that is not a built-in entry's
/// base name is refused, and so is a list naming every built-in entry, which
/// would leave the portfolio nothing to build.
fn parse_skip_names(raw: &str) -> Result<Vec<&'static str>, crate::error::VitriError> {
    let known: Vec<&'static str> = catalog::CATALOG.iter().map(|c| c.name).collect();
    let mut names = Vec::new();
    for piece in raw.split(';') {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let Some(&name) = known.iter().find(|k| **k == piece) else {
            return Err(crate::error::VitriError::env(
                "VITRI_PORTFOLIO_SKIP",
                format!("{piece:?} is not a built-in catalog entry; the entries are {known:?}"),
            ));
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if known.iter().all(|k| names.contains(k)) {
        return Err(crate::error::VitriError::env(
            "VITRI_PORTFOLIO_SKIP",
            "names every built-in entry, which leaves the portfolio nothing to build",
        ));
    }
    Ok(names)
}
