//! The portfolio catalog: what can be built, and under what conditions.
//! [`walk`](super::walk) runs what is described here.
//!
//! Four parts, one per file: what the run is handed ([`Inputs`]), what a
//! catalog row offers ([`CatalogEntry`] and the build functions rows point
//! at), the rows themselves ([`CATALOG`]), and what the walk carries from one
//! entry to the next ([`RunState`] and the [`ScoredCandidate`]s it has built).

mod entry;
// Visible to the portfolio's tests, which check the selection reading on its
// own rather than through a build. Production code reads it through the
// re-exports below.
pub(super) mod inputs;
// Visible to the portfolio's tests for the same reason: they pin the bounds the
// run state hands out against the constants that set them.
pub(super) mod run;
// Visible to the portfolio's tests, which pin the order a dense formula walks
// against the constant that sets it.
pub(super) mod table;

pub(super) use entry::{CatalogEntry, candidate_spec};
pub(super) use inputs::Inputs;
pub(super) use run::{RunState, ScoredCandidate, work_ms_since};
pub(super) use table::{CATALOG, LAST_RESORT, catalog_with_knobs, walk_order};
