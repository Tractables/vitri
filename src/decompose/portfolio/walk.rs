//! The walk over the catalog: each entry built in turn, inside the share of
//! the budget it is given, until the catalog or the budget runs out.

use crate::decompose::GraphKind;
use crate::diagnostics::diag;

use super::catalog::{CatalogEntry, Inputs, LAST_RESORT, RunState, work_ms_since};

/// FlowCutter's step budget for each decomposition entry, before the effort
/// scale.
pub(super) const PORTFOLIO_STEPS: i64 = 150_000;
/// FlowCutter iterations for each decomposition entry, before the effort scale.
pub(super) const PORTFOLIO_ITERS: i32 = 15;

/// The FlowCutter search this build runs its decomposition entries at: the
/// steps and the iterations over them, both scaled by `effort_scale`.
///
/// Each scales by the square root of the multiplier, so the work the pair
/// stands for grows with it rather than with its square.
pub(super) fn flowcutter_effort(effort_scale: f64) -> (i64, i32) {
    let root = effort_scale.sqrt();
    (
        (PORTFOLIO_STEPS as f64 * root) as i64,
        (f64::from(PORTFOLIO_ITERS) * root).round().max(1.0) as i32,
    )
}

/// The most edges, repeats included, the primal graph of a portfolio build may
/// list ([`primal_edge_count`](crate::decompose::td_parse::primal_edge_count)).
/// The edge list takes 8 bytes an edge and the graph built from it copies it,
/// so this bounds the primal view near 1.5 GiB. A clause of `k` literals lists
/// `k(k-1)/2` edges, so a few clauses of thousands of literals list more than
/// fit in memory; the incidence view lists `k` for the same clause.
pub(super) const PRIMAL_VIEW_MAX_EDGES: u64 = 1 << 26;

/// Whether entry `c`'s graph fits: false for an entry of the primal view when
/// the primal graph lists more than [`PRIMAL_VIEW_MAX_EDGES`] edges, which
/// `primal_edges` counts.
pub(super) fn view_fits(c: &CatalogEntry, primal_edges: u64) -> bool {
    let fits = c.view != Some(GraphKind::Primal) || primal_edges <= PRIMAL_VIEW_MAX_EDGES;
    if !fits {
        diag!(
            "[portfolio] {}: the primal graph lists {primal_edges} edges, over {PRIMAL_VIEW_MAX_EDGES} \u{2192} skip",
            c.name,
        );
    }
    fits
}

/// Walk the catalog in order: build each entry whose view fits, add what it
/// offered to `run`. Returns the entries never started, in catalog order.
///
/// A deadline already passed on entry — common once a multi-component build has
/// spent its budget on earlier components — would skip the whole catalog on the
/// first iteration and fail the construction outright. A tree built late is
/// worth more than the deadline it misses, so when nothing has been built yet
/// [`LAST_RESORT`] builds one; the rest of the catalog is skipped either way.
pub(super) fn walk_catalog(
    inp: &Inputs<'_>,
    run: &mut RunState,
    catalog: &[&'static CatalogEntry],
) -> Vec<&'static str> {
    let mut skipped: Vec<&'static str> = Vec::new();
    let primal_edges = crate::decompose::td_parse::primal_edge_count(inp.formula);
    for (i, c) in catalog.iter().enumerate() {
        if inp.out_of_time() {
            skipped.extend(catalog[i..].iter().map(|c| c.name));
            if !run.holds_a_candidate() {
                diag!(
                    "[portfolio] deadline spent with nothing built; falling back to {}",
                    LAST_RESORT.name,
                );
                for (index, built) in LAST_RESORT.offer(inp, run).into_iter().enumerate() {
                    run.add(inp, &LAST_RESORT, index, built);
                }
            }
            break;
        }
        set_candidate_slice_bounds(inp, run, catalog.len() - i);
        // Where this entry's slice starts, on the construction clock: what the
        // latch below decides — whether the entries behind this one search less
        // patiently — is a decision about which tree comes out, so it is
        // measured in the work the entry does rather than in the time it took.
        let slice_start = crate::decompose::meter::now();
        if view_fits(c, primal_edges) {
            let wall_start = std::time::Instant::now();
            for (index, built) in c.offer(inp, run).into_iter().enumerate() {
                // Scoring a candidate takes seconds on a large formula, so once
                // the run's wall deadline has stopped a deterministic build, one
                // is scored only while nothing is held.
                if crate::decompose::meter::past_backstop() && run.holds_a_candidate() {
                    break;
                }
                run.add(inp, c, index, built);
            }
            diag!(
                "[portfolio] entry {name} wall_ms={wall} work_ms={work}",
                name = c.name,
                wall = wall_start.elapsed().as_millis(),
                work = work_ms_since(slice_start),
            );
        }
        if run
            .cand_cap_ms
            .is_some_and(|cap| (work_ms_since(slice_start) as i64) > cap)
        {
            run.behind_schedule = true;
        }
    }
    skipped
}

fn set_candidate_slice_bounds(inp: &Inputs<'_>, run: &mut RunState, remaining_entries: usize) {
    run.cand_cap_ms = inp.fair_share_ms(remaining_entries);
    // The hard bound: whatever is still left of the whole construction
    // budget. `out_of_time` above has already ruled out a non-positive one.
    run.cand_wall_ms = inp.remaining_ms().map(|r| r.max(1));
}
