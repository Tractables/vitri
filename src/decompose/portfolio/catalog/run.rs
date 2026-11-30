//! What the catalog walk carries from one entry to the next: the running best,
//! the candidates retained for export, and the fold that decides both.
//!
//! One fold, so every candidate meets the incumbent under the same rule
//! whichever entry built it.

use std::sync::Arc;

use crate::decompose::goatd::candidate_param;
use crate::decompose::{BagMetadata, FcBudget, TdConversion, WallCapMode};
use crate::diagnostics::diag;
use crate::score::VtreeScores;
use crate::score::agg::{AggScore, agg_score};
use crate::vtree::Vtree;

use super::entry::{CatalogEntry, HG_BISECT, HG_BISECT_PARAM, TraceRow, candidate_spec};
use super::inputs::Inputs;

/// One built-and-scored candidate, retained past its scoring, for two
/// independent reasons:
/// 1. Projected (`peak_mode`) selection — the whole catalog must be collected
///    before the blended band selection ([`super::super::driver::select_peak_band`])
///    can pick a winner.
/// 2. A caller that asked for an exported candidate set
///    ([`Inputs::candidate_capacity`]). This adds no selection semantics:
///    plain-MC selection never reads `cands`.
#[derive(Clone)]
pub(crate) struct ScoredCandidate {
    /// This candidate's score under the run's ranking metric
    /// ([`Inputs::rank_metric`]). The blended projected selection minimizes it.
    pub(crate) sel_metric: f64,
    /// Every metric this candidate scored, carried whole rather than as the two
    /// selection needs, so the retained candidate set can report the same five numbers
    /// the selector saw without recomputing any of them.
    pub(crate) stats: VtreeScores,
    /// The ranker's score for this candidate — or, for the boosted kind, its
    /// inputs until the component's candidates are all known; `None` when the
    /// build selects on the cost alone.
    pub(crate) agg: Option<AggScore>,
    pub(crate) name: &'static str,
    /// The parameter this candidate was built at, carried beside the name so
    /// the retained set can publish a spec rather than a bare family.
    pub(crate) param: Option<&'static str>,
    pub(crate) vtree: Arc<Vtree>,
    /// TD bag metadata for this candidate's vtree (`None` for non-TD families).
    /// Carried per candidate so only the selected one's metadata escapes.
    pub(crate) meta: Option<Arc<BagMetadata>>,
}

/// The candidate a selection has adopted.
///
/// The whole candidate rather than a handful of fields off it, because none of
/// them means anything without the rest: the bag metadata describes THIS tree
/// and no other, and the name and parameter are what would rebuild it. Adoption
/// replaces one value, which is what makes "kept in lockstep" a property of the
/// code rather than a warning in a comment.
#[derive(Default)]
pub(crate) struct Incumbent {
    /// `None` until something is adopted.
    pub(crate) candidate: Option<ScoredCandidate>,
}

impl Incumbent {
    /// Take over from whatever was adopted before.
    pub(crate) fn adopt(&mut self, candidate: ScoredCandidate) {
        self.candidate = Some(candidate);
    }

    /// The adopted tree's combined cost, or the maximum before anything is
    /// adopted, so the first candidate scored beats it.
    pub(crate) fn cost(&self) -> f64 {
        self.candidate.as_ref().map_or(f64::MAX, |c| c.stats.cost)
    }

    /// Its clause-load standard deviation, under the same rule.
    pub(crate) fn stddev(&self) -> f64 {
        self.candidate
            .as_ref()
            .map_or(f64::MAX, |c| c.stats.clause_load_stddev)
    }

    /// The family that built it, `"none"` before anything is adopted.
    pub(crate) fn name(&self) -> &'static str {
        self.candidate.as_ref().map_or("none", |c| c.name)
    }
}

/// The least time, in ms, a FlowCutter build after the first is allowed when
/// it is bounded by the first one's decomposition time
/// ([`RunState::fc_time_cap_ms`]).
///
/// Calibrated under `--mode compile` at a two-minute run, on the reductions
/// of the 2020-2026 Model Counting Competition track-1 instances: the 36 whose
/// portfolio build took ten seconds or more, and 125 whose build took three
/// to ten. On 13 of the 36 the second FlowCutter build ran longer than the
/// first, and it won none of those 13. Under the bound construction took less
/// time on the slow builds, every instance compiled as before, and none of
/// the 125 changed its pick. The floor keeps a first decomposition found in
/// milliseconds from cutting the other view off before it has found one of
/// its own.
pub(crate) const LATER_FLOWCUTTER_MIN_MS: i64 = 1_000;

/// The least wall budget, in ms, a goatd build is given when its fair share is
/// larger ([`RunState::goatd_budget_ms`]).
///
/// Calibrated under `--mode compile` at a two-minute run, on the reductions
/// of the 2020-2026 Model Counting Competition track-1 instances: the 36 whose
/// portfolio build took ten seconds or more, and 125 whose build took three
/// to ten. At this floor every instance compiled as before; four of the 36
/// changed their pick, and none of the 125 did. At half of it, measured with
/// the bound on the second FlowCutter view, three of the 125, all sharing one
/// component, no longer compiled: with less search goatd returned a tree that
/// ran out of time, where the one it returned before ran out of memory and the
/// compiler's retry on another construction finished.
pub(crate) const GOATD_BUDGET_FLOOR_MS: i64 = 12_000;

/// What the build has produced so far: the running selection accumulators,
/// the retained side tables, and the effort/budget dials the driver re-aims
/// per entry.
pub(crate) struct RunState {
    /// FlowCutter step budget for the TD entries.
    pub(crate) reduced_steps: i64,
    /// FlowCutter restart breadth, alongside `reduced_steps`.
    pub(crate) iters: i32,
    /// This entry's fair share of the remaining budget, in ms; `None` = no
    /// limit, which is the `deadline == None` case. Recomputed by the driver
    /// loop at each entry's start, so a
    /// builder that finishes early rolls its unspent time forward to the rest.
    ///
    /// This is the SCHEDULE, not the bound: how much of the budget this entry is
    /// planned to use, and what the anytime goatd builder takes as its budget.
    /// What an entry may not outlive is `cand_wall_ms`.
    pub(crate) cand_cap_ms: Option<i64>,
    /// Wall bound, in ms, for the entry being built, taken from the time left in
    /// the construction budget. `None` = no deadline.
    ///
    /// Set by the driver loop at each entry's start from the whole time left,
    /// not from the fair share, so an entry that behaves is bounded only by a
    /// wall it never reaches. The deadline is otherwise consulted only between
    /// entries, which cannot stop the one that has already begun.
    ///
    /// It is an outer bound, not a ceiling. A FlowCutter build takes it as a
    /// timeout the backend cannot apply until the search holds a first
    /// decomposition, so on a formula where that first one costs more than the
    /// whole budget the build outlives this wall. The step ceiling is the
    /// primary limit; see `fc_time_cap_ms`.
    ///
    /// The one exception is the attempt the driver allows when the deadline is
    /// already spent and nothing has been built: there the share and the wall
    /// are both a fixed short number, because what is left is zero or less.
    pub(crate) cand_wall_ms: Option<i64>,
    /// Latched once some entry has overrun its own fair share, and set outright
    /// for the one attempt a spent deadline allows. Until it latches every entry
    /// is bounded only by the whole remaining budget; after it latches the
    /// remaining FlowCutter builds are additionally tightened to the fair share,
    /// and take the tight search with it (see `fc_time_cap_ms` and
    /// `fc_cap_mode`).
    pub(crate) behind_schedule: bool,
    /// What the first FlowCutter decomposition this build found took, in ms on
    /// the construction clock; `None` until one has been found. Every
    /// FlowCutter build after it is bounded by this time (see
    /// `fc_time_cap_ms`).
    pub(crate) first_flowcutter_ms: Option<i64>,
    /// What the FlowCutter entries of this build have taken so far,
    /// decomposition and conversion together, in ms on the construction clock.
    /// It bounds the goatd budget (see `goatd_budget_ms`).
    pub(crate) flowcutter_ms: i64,
    pub(crate) flowcutter_incidence_td_cache: Option<crate::decompose::TreeDecomposition>,
    /// The candidate plain-MC greedy selection has adopted so far.
    pub(crate) best: Incumbent,
    /// Machine-parseable per-candidate trace rows. Populated only when
    /// tracing; fully inert otherwise.
    pub(crate) trace_rows: Vec<TraceRow>,
    // Projected (peak_mode) collects every generated candidate and picks via
    // blended selection, rather than greedy argmin.
    pub(crate) cands: Vec<ScoredCandidate>,
    /// Whether the hypergraph-bisect family was scored by the chain itself, so the
    /// score-everything trace simulation does not re-score the one imbalance
    /// point production already covered. Only ever set while tracing.
    pub(crate) hypergraph_bisect_040_built: bool,
    /// The preferred candidate, kept as it is scored so the selection tail can
    /// adopt it whatever the scores said. `None` on every build that asked for
    /// no preference, and on one whose preferred candidate did not build —
    /// which are the two cases the tail has to tell apart.
    pub(crate) preferred: Option<ScoredCandidate>,
}

impl RunState {
    /// Whether a candidate has been kept. Which of the two places a candidate
    /// lands in depends on the mode: plain selection adopts into `best`,
    /// projected selection collects into `cands` and chooses at the end.
    pub(crate) fn holds_a_candidate(&self) -> bool {
        self.best.candidate.is_some() || !self.cands.is_empty()
    }

    pub(crate) fn new(reduced_steps: i64, iters: i32) -> RunState {
        RunState {
            reduced_steps,
            iters,
            cand_cap_ms: None,
            cand_wall_ms: None,
            behind_schedule: false,
            first_flowcutter_ms: None,
            flowcutter_ms: 0,
            flowcutter_incidence_td_cache: None,
            best: Incumbent::default(),
            trace_rows: Vec::new(),
            cands: Vec::new(),
            hypergraph_bisect_040_built: false,
            preferred: None,
        }
    }

    /// Wall cap (ms) to hand a FlowCutter build; `None` = no cap, which is the
    /// deterministic step-budgeted search.
    ///
    /// Four sources, and the tightest wins:
    /// - `cand_wall_ms`, the time actually left in the construction budget when
    ///   this entry started — or the fixed short wall of the one attempt a spent
    ///   deadline allows, where the time left is zero or less. Under a deadline
    ///   this is always armed, the first entry included. It bounds the build
    ///   from outside rather than capping it: the backend applies the timeout
    ///   only once the search holds a decomposition, so a build whose first one
    ///   is expensive runs past it.
    /// - `cand_cap_ms`, this entry's fair share, once `behind_schedule` has
    ///   latched. That is the scheduling tightening the latch has always
    ///   applied; it no longer decides whether a cap exists at all.
    /// - the caller's projected large-component cap;
    /// - under a deadline, for every FlowCutter build after the first, the
    ///   time the first one's decomposition took, or
    ///   [`LATER_FLOWCUTTER_MIN_MS`] when that is more. The views decompose
    ///   the same formula, and once one of them has a decomposition, letting
    ///   the other search many times as long has not bought a better tree.
    ///   It stops the search rather than tightening it: `fc_cap_mode` does
    ///   not read it. Without a deadline it is not armed, so the
    ///   step-budgeted search stays deterministic.
    pub(crate) fn fc_time_cap_ms(&self, inp: &Inputs) -> Option<i64> {
        let share = if self.behind_schedule {
            self.cand_cap_ms
        } else {
            None
        };
        let later = self
            .first_flowcutter_ms
            .filter(|_| self.cand_wall_ms.is_some())
            .map(|first| first.max(LATER_FLOWCUTTER_MIN_MS));
        [self.cand_wall_ms, share, inp.flowcutter_cap_ms, later]
            .into_iter()
            .flatten()
            .min()
    }

    /// Whether the cap `fc_time_cap_ms` hands FlowCutter is expected to bite.
    ///
    /// Tightness changes what the search considers, not only when it stops (see
    /// [`WallCapMode`]), so it is keyed on the two conditions that mean the
    /// build is already in the regime where finishing beats searching:
    /// - `behind_schedule` — some entry has already overrun its fair share, or
    ///   this is the one attempt a spent deadline allows;
    /// - `flowcutter_cap_ms` — the projected large-component cap, whose whole
    ///   purpose is to cut a grinding `flowcutter-primal` short.
    ///
    /// Any other wall gets a search identical to the unbounded one, and stops it
    /// once there is a decomposition to stop on.
    pub(crate) fn fc_cap_mode(&self, inp: &Inputs) -> WallCapMode {
        if self.behind_schedule || inp.flowcutter_cap_ms.is_some() {
            WallCapMode::Tight
        } else {
            WallCapMode::BoundOnly
        }
    }

    /// The budget both FlowCutter entries search under: this run's step and
    /// iteration dials, timed once `fc_time_cap_ms` says the build owes time
    /// back. Without a cap the search is the deterministic step-budgeted one.
    pub(super) fn fc_budget(&self, inp: &Inputs) -> FcBudget {
        match self.fc_time_cap_ms(inp) {
            None => FcBudget::Steps {
                steps: self.reduced_steps,
                iters: self.iters,
            },
            Some(timeout_ms) => FcBudget::Timed {
                timeout_ms,
                patience_ms: 0,
                iters: self.iters,
                steps: self.reduced_steps,
                cap_mode: self.fc_cap_mode(inp),
            },
        }
    }

    /// Wall budget for a goatd build, or `None` when there is no deadline: its
    /// fair share, or the time the FlowCutter entries have taken so far when
    /// that is less, but never under [`GOATD_BUDGET_FLOOR_MS`] unless the fair
    /// share itself is. Unlike the FlowCutter cap this is armed
    /// unconditionally — the goatd schedule and its post-process refinement
    /// are anytime by construction (the lex-min picker keeps the best TD found
    /// so far, and both deadline checks sit between phases), so a budget that
    /// trips still returns the best decomposition found by then.
    ///
    /// The FlowCutter time measures how hard the formula is to decompose: a
    /// formula FlowCutter finished quickly gives goatd's search little to gain
    /// from the rest of its share.
    pub(crate) fn goatd_budget_ms(&self) -> Option<u64> {
        self.cand_cap_ms
            .map(|cap| cap.min(self.flowcutter_ms.max(GOATD_BUDGET_FLOOR_MS)) as u64)
    }

    /// Scores a freshly built candidate and folds it into selection — the one
    /// fold for the whole catalog. `index` is the tree's place among what the
    /// entry offered: the first carries the entry's own parameter, the rest are
    /// named by [`candidate_param`]. Any of them can be the preferred
    /// candidate, since any of them can be published as the winner.
    pub(crate) fn fold(
        &mut self,
        inp: &Inputs,
        entry: &CatalogEntry,
        index: usize,
        built: TdConversion,
    ) {
        let candidate = score_candidate(inp, entry, index, built);
        // Kept whatever the mode, and independently of the retained set: plain
        // selection retains no candidate at all, so without this the preference
        // would have nothing left to adopt by the time the catalog is done.
        if self.preferred.is_none() && inp.prefers(entry, index) {
            self.preferred = Some(candidate.clone());
        }
        if !inp.peak_mode {
            // Record every candidate for the trace (built=true) before the greedy
            // adoption, so the row exists even for candidates the chain built but
            // did not adopt.
            if inp.trace {
                self.trace_rows.push(TraceRow::from_scores(
                    entry.name,
                    candidate.param.unwrap_or("-").to_string(),
                    &candidate.stats,
                    true,
                ));
                // Matched on the pair, not the name alone, so a bare
                // family name cannot stand in for this one point.
                if entry.name == HG_BISECT && entry.param == Some(HG_BISECT_PARAM) {
                    self.hypergraph_bisect_040_built = true;
                }
            }
            if candidate.stats.cost < self.best.cost() {
                self.best.adopt(candidate.clone());
            }
        }
        // Retained when the selection waits for the whole catalog: peak_mode,
        // the ranker (which compares the cost pick against its own once every
        // candidate is in), or an exported candidate set. A build selecting on
        // the cost alone with `candidate_capacity <= 1` keeps nothing: no
        // retained vtree, nothing alive past this function.
        if inp.peak_mode || inp.candidate_capacity > 1 || inp.score_agg.is_some() {
            self.cands.push(candidate);
        }
    }
}

fn score_candidate(
    inp: &Inputs,
    entry: &CatalogEntry,
    index: usize,
    built: TdConversion,
) -> ScoredCandidate {
    let TdConversion { vtree, td } = built;
    let param = candidate_param(index).or(entry.param);
    // Only TD-based families' metadata describes the vtree just built;
    // bisection families recombine several conversions, so theirs would
    // describe a different tree.
    let meta = if entry.td_based { td.meta } else { None };
    let formula = inp.formula;
    let (stats, agg) = if let Some(model) = inp.score_agg {
        let (stats, score) = agg_score(&vtree, formula, model, inp.show_mask)
            .expect(crate::score::BUILT_FROM_THIS_FORMULA);
        (stats, Some(score))
    } else {
        (
            VtreeScores::compute(&vtree, formula, inp.show_mask)
                .expect(crate::score::BUILT_FROM_THIS_FORMULA),
            None,
        )
    };
    let sel_metric = inp.rank_metric.value(&stats);
    if inp.trace && entry.td_based {
        diag!(
            "[portfolio] cand {:18} stddev={:8.2} peak_ctx={:5} peak_context_width_show={:>5} cost={:.2}",
            candidate_spec(entry.name, candidate_param(index)),
            stats.clause_load_stddev,
            stats.peak_context_width_all,
            stats
                .peak_context_width_show
                .map(|s| s.to_string())
                .unwrap_or_else(|| "-".to_string()),
            stats.cost,
        );
    }
    ScoredCandidate {
        sel_metric,
        stats,
        agg,
        name: entry.name,
        param,
        vtree,
        meta,
    }
}

/// Milliseconds of construction work done since `start`, measured on the
/// construction clock ([`crate::decompose::meter::now`]).
///
/// The one spelling of that read. Under a deterministic construction budget the
/// clock advances with the work charged rather than with the wall, so a bound
/// expressed through this function is a bound on what the build DOES; without
/// one it is `start.elapsed()` and the bound is the wall it always was. Every
/// portfolio bound that decides how hard the search tries — the projected
/// large-component cap, the behind-schedule latch — is measured with it, so all
/// of them change currency together and none can be left reading the other
/// clock.
pub(crate) fn work_ms_since(start: std::time::Instant) -> u64 {
    crate::decompose::meter::now()
        .saturating_duration_since(start)
        .as_millis() as u64
}

/// This build has less room than the last portfolio build in its caller-owned
/// history actually took.
///
/// `was` is a measurement, not a forecast, and `None` before the first build in
/// the history finishes. A build with more room than the measurement is not
/// gated, so nothing changes on a run whose builds fit the room left. Without a
/// deadline `remaining_ms` is `None` and the gate cannot fire at all.
pub(crate) fn outspent(remaining_ms: Option<i64>, was: Option<u64>) -> bool {
    remaining_ms
        .zip(was)
        .is_some_and(|(left, was)| left > 0 && (left as u64) <= was)
}
