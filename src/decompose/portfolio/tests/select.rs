//! The selection rules, on hand-made candidates: what each rule picks.

use crate::decompose::portfolio::catalog::ScoredCandidate;
use crate::decompose::portfolio::select::{Selection, select};
use crate::score::VtreeScores;
use crate::score::agg::AggScore;
use crate::spec::Part;
use crate::vtree::Vtree;
use std::sync::Arc;

/// Tiny dummy ScoredCandidate (selection never inspects the vtree).
fn sc(sel_metric: f64, clause_load_stddev: f64, cost: f64, name: &'static str) -> ScoredCandidate {
    ScoredCandidate {
        sel_metric,
        stats: VtreeScores {
            clause_load_stddev,
            max_clause_load: 0,
            peak_context_width_all: sel_metric as u32,
            peak_context_width_show: None,
            cost,
        },
        agg: None,
        name,
        param: None,
        vtree: Arc::new(Vtree::balanced(2)),
        meta: None,
    }
}

/// The aggregate ranker decides the pick when it is on, and the run selects on
/// the cost when it is off. The two candidates are the d1 pair the ranker's own
/// tests score: their cost order and their aggregate order are opposite. A
/// margin narrower than the gap between the two costs takes the ranker's
/// favourite out of the field and leaves the cost pick standing.
#[test]
fn the_aggregate_ranker_picks_against_the_cost_and_only_when_it_is_on() {
    let mut cheap = sc(10.0, 1.0, 33.9617, "flowcutter-incidence");
    cheap.agg = Some(AggScore::Scalar(54.96));
    let mut wide = sc(10.0, 2.0, 35.2466, "flowcutter-primal");
    wide.agg = Some(AggScore::Scalar(51.25));
    let cands = vec![cheap, wide];
    let ranked = |margin| select(&cands, Selection::Ranked { margin }, Part::Whole);
    assert_eq!(ranked(None), Some(1));
    // The two costs are 1.28 apart.
    assert_eq!(ranked(Some(0.5)), Some(0));
    assert_eq!(ranked(Some(2.0)), Some(1));
    // Off, the cost decides and nothing else.
    assert_eq!(
        select(&cands, Selection::Cost, Part::Whole),
        Some(0),
        "the cost pick is the first candidate",
    );
}

/// The cost rule takes the first of the lowest: a later candidate replaces
/// the pick only when it is strictly cheaper, and a costlier one is not
/// taken for its tighter spread.
#[test]
fn the_cost_rule_takes_the_first_of_the_lowest() {
    let cands = vec![
        sc(10.0, 5.0, 30.0, "first"),
        sc(10.0, 1.0, 31.0, "tighter_but_costlier"),
        sc(10.0, 9.0, 30.0, "tied_later"),
    ];
    assert_eq!(select(&cands, Selection::Cost, Part::Whole), Some(0));
    assert_eq!(select(&[], Selection::Cost, Part::Whole), None);
}

/// Band selection: among candidates within the peak band it picks minimum
/// stddev, and it never reaches a lower-stddev candidate that falls OUTSIDE the
/// band.
#[test]
fn the_peak_band_takes_the_tightest_spread_within_the_band() {
    // min_peak = 10.0, rel_tol = 0.10 → band = 11.0.
    let cands = vec![
        sc(10.0, 8.0, 100.0, "in_hi_stddev"), // in band, higher stddev
        sc(11.0, 4.0, 100.0, "in_lo_stddev"), // in band (11.0 <= 11.0), lower stddev → winner
        sc(20.0, 1.0, 100.0, "out_lowest"),   // out of band; lowest stddev but excluded
    ];
    let pick = select(&cands, Selection::PeakBand { tolerance: 0.10 }, Part::Whole);
    assert_eq!(
        pick.map(|at| cands[at].name),
        Some("in_lo_stddev"),
        "the band pick must be min-stddev within band"
    );
}
