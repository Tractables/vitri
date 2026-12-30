//! Structural scores for a (vtree, formula) pair — what candidate selection
//! ranks on, read off the tree's shape without compiling anything.
//!
//! Four tables underlie all of them: the clause-LCA counts (each clause
//! bucketed at the single node where its variables first meet); per variable,
//! the shallowest clause-LCA it appears under, which fixes the segment of the
//! tree that variable crosses; per node, the variables outside it that share a
//! clause with one inside; and per node, the clauses that cross it. Clause
//! load, its spread, peak context width and the combined cost [`vtree_cost`]
//! are reductions of those; [`VtreeScores`] fuses the five the portfolio reads
//! over shared scans.
//!
//! Every metric estimates a compilation COST, so lower is better in all of
//! them, and each is a prediction from shape — never a measurement.
//!
//! Nothing here knows how a vtree was built: the module reads [`crate::vtree`]
//! and [`crate::cnf`] and nothing else, which is what lets construction,
//! candidate ranking and dot rendering all score through this one owner, and
//! lets a consumer score a vtree of its own the same way.

use crate::cnf::CnfFormula;
use crate::error::VitriError;
use crate::vtree::{Vtree, VtreeIdx};
use rustc_hash::FxHashMap;

pub(crate) mod agg;
/// Whole-formula shape statistics (clause-width and occurrence dispersion,
/// and `coloring_like`). Defined in [`crate::cnf`] beside the statistics it
/// is made of, and re-exported here for callers inspecting structure metrics
/// alongside vtree scores.
pub use crate::cnf::StructureProfile;
pub use agg::DEFAULT_MARGIN;
mod memo;
mod per_node;
pub(crate) mod tables;

pub(crate) use memo::CostMemo;
pub(crate) use per_node::FormulaIndex;
use per_node::{
    Layout, SubtreeTables, context_width_from_high_lca, max_from_counts, stddev_from_counts,
};
pub(crate) use per_node::{
    clause_lca_counts, clause_lca_nodes, load_stats, vtree_context_width_per_node,
};

/// Check that `vtree` has a leaf for every variable `formula` names, which is
/// what every scan below indexes on.
///
/// When the vtree is dense (`num_leaves == num_vars`), the declared variable
/// space is the fast answer: a formula that fits inside it cannot name a
/// variable outside it. A sparse vtree or a wider formula checks every
/// occurring literal directly so missing leaves never alias onto leaf 0.
fn covered_by(vtree: &Vtree, formula: &CnfFormula) -> Result<(), VitriError> {
    let indexed = vtree.num_vars() as usize;
    let dense = vtree.num_leaves() == vtree.num_vars();
    if dense && formula.num_vars() as usize <= indexed {
        return Ok(());
    }
    for clause in formula.clauses() {
        for lit in &clause.literals {
            if lit.var.idx() >= indexed {
                return Err(VitriError::mismatch(format!(
                    "vtree indexes {indexed} variables but the formula names DIMACS variable {}; \
                     the vtree does not belong to this formula",
                    lit.var.to_dimacs(),
                )));
            }
            if !dense && vtree.leaf_var(vtree.leaf_of(lit.var)) != lit.var {
                return Err(VitriError::mismatch(format!(
                    "vtree has {} leaves over {indexed} variable ids and has no leaf for \
                     DIMACS variable {}; the vtree does not belong to this formula",
                    vtree.num_leaves(),
                    lit.var.to_dimacs(),
                )));
            }
        }
    }
    Ok(())
}

/// What this crate's own scoring loops assert when they cannot report an
/// error: they score a vtree against the formula they have just built it from,
/// so the covering check cannot fail on them.
pub(crate) const BUILT_FROM_THIS_FORMULA: &str = "vtree was built from this formula";

/// Combined structural cost of a vtree: lower is better, and 0 when no clause
/// crosses a vtree cut.
///
/// Every internal node `t` splits the formula's variables into the ones below
/// it and the rest. The leading term is `log₂ Σ_t 2^w(t)` over the internal
/// nodes, where `w(t)` is the node's crossing-clause count scaled by its
/// inside-context width over the formula's clause count. The rest are
/// penalties, each named in [`COST_TERM_NAMES`] and computed by
/// [`vtree_cost_terms`], which returns them separately and already weighted:
/// the clause load one node carries and the spread of that load, the
/// second-best split available at each node, chain-shaped and near-linear
/// trees, joins whose two sides share an outside context, and a leading term
/// that looks optimistic beside the outside-context widths. The weights are fitted, so a
/// cost ranks trees over one formula rather than measuring one tree.
///
/// Public: a caller comparing its own vtree against one this crate produced
/// scores both through this one entry rather than reimplementing the metric.
///
/// # Errors
///
/// [`VitriError::Mismatch`] if `formula` names a variable `vtree` has no leaf
/// for, which is the one way the two arguments can fail to be about the same
/// formula.
pub fn vtree_cost(vtree: &Vtree, formula: &CnfFormula) -> Result<f64, VitriError> {
    covered_by(vtree, formula)?;
    let tables = tables::Tables::build_with_index(vtree, formula, false, false, None);
    let load_stddev = stddev_from_counts(tables.clause_at());
    Ok(
        unified_cost_terms(vtree, formula, tables.cost_tables(), load_stddev)
            .iter()
            .sum(),
    )
}

/// [`vtree_cost`] reusing precomputed formula-side indices, after [`covered_by`]
/// has already succeeded.
pub(super) fn vtree_cost_with_index(
    vtree: &Vtree,
    formula: &CnfFormula,
    index: &FormulaIndex,
) -> f64 {
    let tables = tables::Tables::build_with_index(vtree, formula, false, false, Some(index));
    let load_stddev = stddev_from_counts(tables.clause_at());
    unified_cost_terms(vtree, formula, tables.cost_tables(), load_stddev)
        .iter()
        .sum()
}

/// Which whole-tree aggregate ranker selects a portfolio build's candidates.
///
/// A description of the choice, not a loaded ranker: the model behind
/// [`Self::Shipped`] and [`Self::File`] is read and parsed once per process,
/// the first time a build needs it.
///
/// Set on
/// [`PortfolioKnobs::ranker`](crate::decompose::PortfolioKnobs::ranker), where
/// `VITRI_SCORE_AGG` fills it in
/// [`SelectionCtx::with_env_defaults`](crate::decompose::SelectionCtx::with_env_defaults).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Ranker {
    /// The ranker this crate ships: a pairwise model over the cost addends,
    /// fitted on the portfolio's own candidates. The default.
    #[default]
    Shipped,
    /// A ranker read from this JSON file, in the shipped ranker's format.
    File(std::path::PathBuf),
    /// No ranker: candidates are selected on [`vtree_cost`].
    Off,
}

/// `log2 Σ 2^v` over the strictly positive entries, max-shifted; 0 when none is
/// positive. The convention every score in this module and the offline ranker
/// tables were built with.
pub(super) fn log2_sum_exp(values: &[f64]) -> f64 {
    let peak = values
        .iter()
        .copied()
        .filter(|&value| value > 0.0)
        .reduce(f64::max);
    let Some(peak) = peak else {
        return 0.0;
    };
    peak + values
        .iter()
        .copied()
        .filter(|&value| value > 0.0)
        .map(|value| 2f64.powf(value - peak))
        .sum::<f64>()
        .log2()
}

/// The width of one internal cut for the `T` term: the crossing-clause count
/// scaled by the inside width over the clause count. It is at most the inside
/// width, and is the inside width when every clause crosses the cut.
///
/// It is not the smallest of the three bounds, which the excess term still
/// measures against. As the width `T` sums, that minimum favours a cut whose
/// outside width is small, and the chain a shallow edge-binarized reading
/// builds keeps the outside width small at every node while carrying most of
/// the formula across each cut. Those trees do not compile, and ranking them by
/// the minimum ranks them above trees that do.
fn cut_width(ctx_in: u32, cross: u32, clause_count: u64) -> f64 {
    f64::from(cross) * f64::from(ctx_in) / clause_count.max(1) as f64
}

/// The three bounds on the separator at one node — inside width, outside width
/// and crossing-clause count — in increasing order, capped at one for a leaf.
///
/// The one spelling of "the smallest of the three bounds": `separator_terms`
/// reads the first two entries, the per-node tables the first.
fn sorted_bounds(ctx_in: u32, ctx_out: u32, cross: u32, is_leaf: bool) -> [u32; 3] {
    let mut bounds = [ctx_in, ctx_out, cross];
    bounds.sort_unstable();
    if is_leaf {
        for bound in &mut bounds {
            *bound = (*bound).min(1);
        }
    }
    bounds
}

fn separator_terms(
    vtree: &Vtree,
    ctx_in: &[u32],
    ctx_out: &[u32],
    cross: &[u32],
    tight_widths: &[u32],
    clause_count: u64,
) -> (f64, f64, f64) {
    let update_peak = |peak: &mut Option<f64>, value: f64| {
        if value > 0.0 {
            *peak = Some(peak.map_or(value, |cur| cur.max(value)));
        }
    };
    let cross_width = |node: VtreeIdx| -> f64 {
        let c = cross[node.idx()];
        f64::from(if vtree.node(node).is_leaf() {
            c.min(1)
        } else {
            c
        })
    };

    let mut peak_tight = None;
    let mut peak_bound = None;
    let mut peak_capped = None;
    let mut peak_pair_cross = None;
    let mut peak_out = None;
    for (t, left, right) in vtree.internal_bottomup() {
        let i = t.idx();
        let tw = tight_widths[i];
        let second = sorted_bounds(ctx_in[i], ctx_out[i], cross[i], false)[1];
        update_peak(
            &mut peak_tight,
            cut_width(ctx_in[i], cross[i], clause_count),
        );
        update_peak(&mut peak_bound, f64::from(tw));
        update_peak(
            &mut peak_capped,
            f64::from(tw) + f64::from((second - tw).min(7)),
        );
        update_peak(&mut peak_pair_cross, cross_width(left) + cross_width(right));
        update_peak(&mut peak_out, f64::from(ctx_out[i]));
    }
    let Some(pt) = peak_tight else {
        return (0.0, 0.0, 0.0);
    };

    let mut sum_tight = 0.0f64;
    let mut sum_bound = 0.0f64;
    let mut sum_capped = 0.0f64;
    let mut sum_pair_cross = 0.0f64;
    let mut sum_out = 0.0f64;
    for (t, left, right) in vtree.internal_bottomup() {
        let i = t.idx();
        let w = cut_width(ctx_in[i], cross[i], clause_count);
        if w > 0.0 {
            sum_tight += 2f64.powf(w - pt);
        }
        let tw = tight_widths[i];
        if let Some(pb) = peak_bound {
            let b = f64::from(tw);
            if b > 0.0 {
                sum_bound += 2f64.powf(b - pb);
            }
        }
        if let Some(pc) = peak_capped {
            let second = sorted_bounds(ctx_in[i], ctx_out[i], cross[i], false)[1];
            let c = f64::from(tw) + f64::from((second - tw).min(7));
            if c > 0.0 {
                sum_capped += 2f64.powf(c - pc);
            }
        }
        if let Some(pp) = peak_pair_cross {
            let p = cross_width(left) + cross_width(right);
            if p > 0.0 {
                sum_pair_cross += 2f64.powf(p - pp);
            }
        }
        if let Some(po) = peak_out {
            let o = f64::from(ctx_out[i]);
            if o > 0.0 {
                sum_out += 2f64.powf(o - po);
            }
        }
    }

    let tight = pt + sum_tight.log2();
    // The excess term is the gap between the smallest and the second-smallest
    // of the three bounds, so it is measured against the sum of the smallest.
    let tight_bound = peak_bound.map_or(0.0, |p| p + sum_bound.log2());
    let capped_sum = peak_capped.map_or(0.0, |p| p + sum_capped.log2());
    let pair_cross_sum = peak_pair_cross.map_or(0.0, |p| p + sum_pair_cross.log2());
    let out_sum = peak_out.map_or(0.0, |p| p + sum_out.log2());
    let capped_gap = (capped_sum - tight_bound).max(0.0);
    let pair_cross_gap = (pair_cross_sum - tight_bound).max(0.0);
    let excess = (capped_gap - (1.0 + pair_cross_gap).log2()).max(0.0);
    (tight, excess, out_sum)
}

const UNIQUE_PRESSURE_THRESHOLD: f64 = 7.672_358_059_638_748;

pub(super) struct BoundaryTables {
    pub(super) outside_overlap_top2_mean: f64,
    pub(super) outside_symmetric_difference_max: u32,
    pub(super) tight_unique_sum: Vec<u32>,
}

pub(super) fn child_boundary_features(
    vtree: &Vtree,
    tight_widths: &[u32],
    outside_widths: &[u32],
    sibling_overlap: &[u32],
) -> BoundaryTables {
    let mut largest_overlap = 0u32;
    let mut second_overlap = 0u32;
    let mut internal_count = 0u32;
    let mut symmetric_difference_max = 0u32;
    let mut tight_unique_sum = vec![0u32; vtree.num_nodes()];
    for (node, left, right) in vtree.internal_bottomup() {
        internal_count += 1;
        let overlap = sibling_overlap[node.idx()];
        if overlap >= largest_overlap {
            second_overlap = largest_overlap;
            largest_overlap = overlap;
        } else if overlap > second_overlap {
            second_overlap = overlap;
        }
        symmetric_difference_max = symmetric_difference_max
            .max(outside_widths[left.idx()] + outside_widths[right.idx()] - 2 * overlap);
        let tight_overlap = overlap
            .min(tight_widths[left.idx()])
            .min(tight_widths[right.idx()]);
        tight_unique_sum[node.idx()] =
            tight_widths[left.idx()] + tight_widths[right.idx()] - tight_overlap;
    }
    let outside_overlap_top2_mean = match internal_count {
        0 => 0.0,
        1 => f64::from(largest_overlap),
        _ => f64::from(largest_overlap + second_overlap) / 2.0,
    };
    BoundaryTables {
        outside_overlap_top2_mean,
        outside_symmetric_difference_max: symmetric_difference_max,
        tight_unique_sum,
    }
}

fn successor_guard_correction(
    tight_unique_pressure_max: f64,
    outside_overlap_top2_mean: f64,
    outside_symmetric_difference_max: u32,
) -> f64 {
    0.55 * (tight_unique_pressure_max - UNIQUE_PRESSURE_THRESHOLD).clamp(0.0, 0.25)
        + 1.5 * (37.0 - outside_overlap_top2_mean).clamp(0.0, 1.0)
        + 3.84 * (outside_overlap_top2_mean - 22.5).clamp(0.0, 1.0)
        + 1.5 * (63.0 - f64::from(outside_symmetric_difference_max)).clamp(0.0, 1.0)
}

fn context_direction_sums(vtree: &Vtree, ctx_in: &[u32]) -> (f64, f64) {
    let mut peak_left: Option<f64> = None;
    let mut peak_right: Option<f64> = None;
    for (_, left, right) in vtree.internal_bottomup() {
        let l = f64::from(ctx_in[left.idx()]);
        if l > 0.0 {
            peak_left = Some(peak_left.map_or(l, |cur| cur.max(l)));
        }
        let r = f64::from(ctx_in[right.idx()]);
        if r > 0.0 {
            peak_right = Some(peak_right.map_or(r, |cur| cur.max(r)));
        }
    }
    let mut sum_left = 0.0f64;
    let mut sum_right = 0.0f64;
    if peak_left.is_some() || peak_right.is_some() {
        for (_, left, right) in vtree.internal_bottomup() {
            if let Some(pl) = peak_left {
                let l = f64::from(ctx_in[left.idx()]);
                if l > 0.0 {
                    sum_left += 2f64.powf(l - pl);
                }
            }
            if let Some(pr) = peak_right {
                let r = f64::from(ctx_in[right.idx()]);
                if r > 0.0 {
                    sum_right += 2f64.powf(r - pr);
                }
            }
        }
    }
    (
        peak_left.map_or(0.0, |p| p + sum_left.log2()),
        peak_right.map_or(0.0, |p| p + sum_right.log2()),
    )
}

fn directional_context_excess(vtree: &Vtree, ctx_in: &[u32], depth: u32) -> f64 {
    if 5 * u64::from(depth) > u64::from(vtree.num_leaves()) + 1 {
        return 0.0;
    }
    let (left, right) = context_direction_sums(vtree, ctx_in);
    (left - right - 3.0).max(0.0)
}

fn output_gap_bits(tight: f64, outside: f64) -> f64 {
    (1.0 + (outside - tight - 12.0).max(0.0)).log2()
}

fn extreme_chain_guard(leaves: u32, depth: u32) -> f64 {
    let leaves = f64::from(leaves.max(2));
    let depth_ratio = (f64::from(depth) / (leaves - 1.0)).min(1.0);
    let remaining = (1.0 / leaves).max(1.0 - depth_ratio);
    (-remaining.log2() - 2.0).max(0.0)
}

fn extreme_local_join_guard(join_excess: f64) -> f64 {
    (join_excess - 12.0).max(0.0)
}

fn clause_load_cost(vtree: &Vtree, clause_at: &[u32], subtree: &SubtreeTables) -> f64 {
    let mut child_products = 0.0;
    let mut scope = 0.0;
    for (t, left, right) in vtree.internal_bottomup() {
        child_products += subtree.clauses[left.idx()] as f64 * subtree.clauses[right.idx()] as f64;
        scope += f64::from(clause_at[t.idx()]) * f64::from(subtree.leaves[t.idx()].ilog2());
    }
    let max_load = f64::from(max_from_counts(clause_at));
    max_load.powi(3) + child_products + scope
}

fn maximum_matching_size(adjacency: &[Vec<usize>]) -> u32 {
    const NONE: u32 = u32::MAX;
    let n_left = adjacency.len();
    if n_left == 0 {
        return 0;
    }
    if n_left == 1 {
        return u32::from(!adjacency[0].is_empty());
    }

    // Remap arbitrary right-side ids to dense `0..n_right` once into a flat CSR
    // so the Hopcroft-Karp phases index plain slices with no hashing.
    let total_edges: usize = adjacency.iter().map(Vec::len).sum();
    if total_edges == 0 {
        return 0;
    }
    let mut right_ids: FxHashMap<usize, u32> = FxHashMap::default();
    let mut adj_starts = Vec::with_capacity(n_left + 1);
    let mut adj_edges = Vec::with_capacity(total_edges);
    adj_starts.push(0u32);
    for neighbours in adjacency {
        for &right in neighbours {
            let next = right_ids.len() as u32;
            let dense = *right_ids.entry(right).or_insert(next);
            adj_edges.push(dense);
        }
        adj_starts.push(adj_edges.len() as u32);
    }
    let n_right = right_ids.len();
    if n_right <= 1 {
        return n_right as u32;
    }

    let mut pair_left = vec![NONE; n_left];
    let mut pair_right = vec![NONE; n_right];
    let mut matched = 0usize;
    for u in 0..n_left {
        let s = adj_starts[u] as usize;
        let e = adj_starts[u + 1] as usize;
        for &v in &adj_edges[s..e] {
            if pair_right[v as usize] == NONE {
                pair_left[u] = v;
                pair_right[v as usize] = u as u32;
                matched += 1;
                break;
            }
        }
    }
    if matched == n_left || matched == n_right {
        return matched as u32;
    }

    let mut dist = vec![NONE; n_left];
    let mut queue = Vec::with_capacity(n_left);
    let mut next_edge = vec![0u32; n_left];
    let mut stack_u: Vec<u32> = Vec::new();
    let mut stack_v: Vec<u32> = Vec::new();

    loop {
        queue.clear();
        dist.fill(NONE);
        for (u, &mate) in pair_left.iter().enumerate() {
            if mate == NONE {
                dist[u] = 0;
                queue.push(u as u32);
            }
        }
        let mut best_dist = NONE;
        let mut head = 0usize;
        while head < queue.len() {
            let u = queue[head] as usize;
            head += 1;
            let d = dist[u];
            if d >= best_dist {
                break;
            }
            let s = adj_starts[u] as usize;
            let e = adj_starts[u + 1] as usize;
            for &v in &adj_edges[s..e] {
                let mate = pair_right[v as usize];
                if mate == NONE {
                    best_dist = d;
                    break;
                } else if dist[mate as usize] == NONE {
                    dist[mate as usize] = d + 1;
                    queue.push(mate);
                }
            }
        }
        if best_dist == NONE {
            break;
        }

        next_edge.copy_from_slice(&adj_starts[..n_left]);
        for start in 0..n_left {
            if pair_left[start] != NONE {
                continue;
            }
            stack_u.clear();
            stack_v.clear();
            stack_u.push(start as u32);
            let mut augmented = false;
            while let Some(&u_u32) = stack_u.last() {
                let u = u_u32 as usize;
                let end = adj_starts[u + 1];
                let d_next = dist[u] + 1;
                let mut pushed = false;
                while next_edge[u] < end {
                    let v = adj_edges[next_edge[u] as usize];
                    next_edge[u] += 1;
                    let mate = pair_right[v as usize];
                    if mate == NONE {
                        stack_v.push(v);
                        augmented = true;
                        break;
                    }
                    if dist[mate as usize] == d_next {
                        stack_v.push(v);
                        stack_u.push(mate);
                        pushed = true;
                        break;
                    }
                }
                if augmented {
                    break;
                }
                if !pushed {
                    dist[u] = NONE;
                    stack_u.pop();
                    stack_v.pop();
                }
            }
            if augmented {
                for (&u, &v) in stack_u.iter().zip(&stack_v) {
                    pair_left[u as usize] = v;
                    pair_right[v as usize] = u;
                    dist[u as usize] = NONE;
                }
                matched += 1;
            }
        }
        if matched == n_left || matched == n_right {
            break;
        }
    }
    matched as u32
}

/// Every clause bucketed at one node, split into the literals whose variables
/// sit in the node's left subtree and the ones that do not, each side a sorted
/// set. `entry` and `exit` are the subtree intervals a [`Layout`] holds.
///
/// The one place a node's split is read off the tree. A clause is read as the
/// SET of its literals, so a repeated one counts once, whether or not the
/// formula reached here through a parser that had already dropped it.
pub(super) fn split_at_node(
    clause_ids: &[usize],
    formula: &CnfFormula,
    vtree: &Vtree,
    left: VtreeIdx,
    entry: &[u32],
    exit: &[u32],
) -> Vec<(Vec<i32>, Vec<i32>)> {
    clause_ids
        .iter()
        .map(|&clause_idx| {
            let mut left_literals = Vec::new();
            let mut right_literals = Vec::new();
            for lit in &formula.clauses()[clause_idx].literals {
                let leaf = vtree.leaf_of(lit.var).idx();
                if entry[left.idx()] <= entry[leaf] && entry[leaf] < exit[left.idx()] {
                    left_literals.push(lit.to_dimacs());
                } else {
                    right_literals.push(lit.to_dimacs());
                }
            }
            for side in [&mut left_literals, &mut right_literals] {
                side.sort_unstable();
                side.dedup();
            }
            (left_literals, right_literals)
        })
        .collect()
}

/// The variables a set of literals is over, sorted, each once.
pub(super) fn variables_of(literals: &[i32]) -> Vec<usize> {
    let mut vars: Vec<usize> = literals.iter().map(|l| l.unsigned_abs() as usize).collect();
    vars.sort_unstable();
    vars.dedup();
    vars
}

/// The unique-boundary scale at a node whose matching corrections can activate,
/// `None` when neither can: `matching <= load` bounds both below their
/// thresholds, so a node this rejects needs no matching computed at all.
///
/// The pre-pass that decides whether the clause lists are built and the loop
/// that reads them ask this same question, so they ask it here.
fn matching_activates(load: u64, unique_sum: u32, clause_count: u64, shallow: bool) -> Option<f64> {
    let load = load as f64;
    let density_upper = load * load / clause_count.max(1) as f64;
    let unique_scale = (1.0 + f64::from(unique_sum)).log2();
    ((shallow && density_upper > 4.0) || density_upper * unique_scale > UNIQUE_PRESSURE_THRESHOLD)
        .then_some(unique_scale)
}

fn local_join_features(
    vtree: &Vtree,
    formula: &CnfFormula,
    layout: &Layout,
    clauses_at: &[Vec<usize>],
    clause_count: u64,
    shallow: bool,
    tight_unique_sum: &[u32],
) -> (f64, f64) {
    if clauses_at.is_empty() {
        return (0.0, 0.0);
    }
    let (entry, exit) = layout.intervals();
    let denom = clause_count.max(1) as f64;
    let mut peak_excess = 0.0f64;
    let mut tight_unique_pressure_max = 0.0f64;
    for (t, left, _) in vtree.internal_bottomup() {
        let clause_ids = &clauses_at[t.idx()];
        if clause_ids.is_empty() {
            continue;
        }
        let load = clause_ids.len() as u64;
        let Some(unique_scale) =
            matching_activates(load, tight_unique_sum[t.idx()], clause_count, shallow)
        else {
            continue;
        };
        let (lo, hi) = (entry[left.idx()], exit[left.idx()]);
        let matching = if clause_ids.len() == 1 {
            let (mut has_left, mut has_right) = (false, false);
            for lit in &formula.clauses()[clause_ids[0]].literals {
                let at = entry[vtree.leaf_of(lit.var).idx()];
                if lo <= at && at < hi {
                    has_left = true;
                } else {
                    has_right = true;
                }
                if has_left && has_right {
                    break;
                }
            }
            u32::from(has_left && has_right)
        } else {
            let mut left_adjacency: Vec<Vec<usize>> = Vec::with_capacity(clause_ids.len());
            let mut right_adjacency: Vec<Vec<usize>> = Vec::with_capacity(clause_ids.len());
            for &clause_idx in clause_ids {
                let mut left_vars = Vec::new();
                let mut right_vars = Vec::new();
                for lit in &formula.clauses()[clause_idx].literals {
                    let at = entry[vtree.leaf_of(lit.var).idx()];
                    let var = lit.var.idx();
                    if lo <= at && at < hi {
                        left_vars.push(var);
                    } else {
                        right_vars.push(var);
                    }
                }
                for side in [&mut left_vars, &mut right_vars] {
                    side.sort_unstable();
                    side.dedup();
                }
                left_adjacency.push(left_vars);
                right_adjacency.push(right_vars);
            }
            let m_left = maximum_matching_size(&left_adjacency);
            let upper_density = f64::from(m_left) * clause_ids.len() as f64 / denom;
            let can_improve_excess = shallow && upper_density - 4.0 > peak_excess;
            let can_improve_pressure = upper_density * unique_scale > tight_unique_pressure_max;
            if !can_improve_excess && !can_improve_pressure {
                continue;
            }
            m_left.min(maximum_matching_size(&right_adjacency))
        };
        let density = f64::from(matching) * clause_ids.len() as f64 / denom;
        if shallow {
            peak_excess = peak_excess.max(density - 4.0);
        }
        tight_unique_pressure_max = tight_unique_pressure_max.max(density * unique_scale);
    }
    (peak_excess, tight_unique_pressure_max)
}

fn local_join_features_from_density(
    vtree: &Vtree,
    clause_at: &[u32],
    density_total: &[f64],
    clause_count: u64,
    shallow: bool,
    tight_unique_sum: &[u32],
) -> (f64, f64) {
    let mut peak_excess = 0.0f64;
    let mut tight_unique_pressure_max = 0.0f64;
    for (t, _, _) in vtree.internal_bottomup() {
        let i = t.idx();
        let load = u64::from(clause_at[i]);
        if load == 0 {
            continue;
        }
        let Some(unique_scale) =
            matching_activates(load, tight_unique_sum[i], clause_count, shallow)
        else {
            continue;
        };
        let density = density_total[i];
        if shallow {
            peak_excess = peak_excess.max(density - 4.0);
        }
        tight_unique_pressure_max = tight_unique_pressure_max.max(density * unique_scale);
    }
    (peak_excess, tight_unique_pressure_max)
}

struct UnifiedCostTables<'a> {
    /// The intervals and clause meeting points the tables below were read
    /// off, kept for the clause lists the matching terms read.
    layout: &'a Layout,
    clause_at: &'a [u32],
    ctx_in: &'a [u32],
    ctx_out: &'a [u32],
    cross: &'a [u32],
    tight: &'a [u32],
    subtree: &'a SubtreeTables,
    boundaries: &'a BoundaryTables,
    depth: &'a [u32],
    /// Precomputed `local_join_density_total` per node when the split pass ran.
    density_total: Option<&'a [f64]>,
}

/// The eleven weighted addends [`vtree_cost`] sums, in the order it sums them
/// and under the names an offline fit reads them by.
pub const COST_TERM_NAMES: [&str; 11] = [
    "tight",
    "excess_half",
    "clause_load_bits",
    "high_load_25",
    "chain_3_40",
    "join_neg_half",
    "directional_half",
    "output_gap_16",
    "extreme_chain_4",
    "extreme_join_32",
    "successor_guard",
];

/// The eleven addends of [`vtree_cost`], in [`COST_TERM_NAMES`] order, each
/// already carrying its coefficient. They sum to the cost, term by term in
/// that order, so an offline fit reads exactly the quantities the cost adds.
///
/// # Errors
///
/// [`VitriError::Mismatch`] if `formula` names a variable `vtree` has no leaf
/// for.
pub fn vtree_cost_terms(vtree: &Vtree, formula: &CnfFormula) -> Result<[f64; 11], VitriError> {
    covered_by(vtree, formula)?;
    let tables = tables::Tables::build(vtree, formula, false, false);
    Ok(unified_cost_terms(
        vtree,
        formula,
        tables.cost_tables(),
        stddev_from_counts(tables.clause_at()),
    ))
}

/// The eleven addends of the cost, each already carrying its coefficient, in
/// [`COST_TERM_NAMES`] order.
///
/// Split out from the sum so a caller that ranks trees by a function of the
/// individual terms reads the ones the cost computed rather than a second
/// spelling of them.
pub(in crate::score) fn unified_cost_terms(
    vtree: &Vtree,
    formula: &CnfFormula,
    tables: UnifiedCostTables<'_>,
    load_stddev: f64,
) -> [f64; 11] {
    let clause_count: u64 = tables.clause_at.iter().map(|&load| u64::from(load)).sum();
    let (tight, excess, outside) = separator_terms(
        vtree,
        tables.ctx_in,
        tables.ctx_out,
        tables.cross,
        tables.tight,
        clause_count,
    );
    if tight == 0.0 {
        return [0.0; 11];
    }
    let depth = tables.depth.iter().copied().max().unwrap_or(0);
    let child_boundaries = tables.boundaries;
    let clause_load_cost = clause_load_cost(vtree, tables.clause_at, tables.subtree);
    let leaves = f64::from(vtree.num_leaves());
    let chain = (1.0 + (5.0 * f64::from(depth) - leaves - 1.0).max(0.0)).log2();
    let high_load = (1.0 + load_stddev).log2() * (tight - 16.0).max(0.0);
    let shallow = 5 * u64::from(depth) <= u64::from(vtree.num_leaves()) + 1;
    let (join, tight_unique_pressure) = if let Some(density_total) = tables.density_total {
        local_join_features_from_density(
            vtree,
            tables.clause_at,
            density_total,
            clause_count,
            shallow,
            &child_boundaries.tight_unique_sum,
        )
    } else {
        let clauses_at = matching_clauses_at(vtree, &tables, clause_count, shallow);
        local_join_features(
            vtree,
            formula,
            tables.layout,
            &clauses_at,
            clause_count,
            shallow,
            &child_boundaries.tight_unique_sum,
        )
    };
    let directional_context = directional_context_excess(vtree, tables.ctx_in, depth);
    let output_gap = output_gap_bits(tight, outside);
    let extreme_chain = extreme_chain_guard(vtree.num_leaves(), depth);
    let extreme_join = extreme_local_join_guard(join);
    let successor_guard = successor_guard_correction(
        tight_unique_pressure,
        child_boundaries.outside_overlap_top2_mean,
        child_boundaries.outside_symmetric_difference_max,
    );
    [
        tight,
        excess / 2.0,
        9.0 * (1.0 + clause_load_cost).log2() / 5.0,
        high_load / 25.0,
        3.0 * chain / 40.0,
        -join / 2.0,
        directional_context / 2.0,
        8.0 * output_gap / 5.0,
        4.0 * extreme_chain,
        32.0 * extreme_join,
        successor_guard,
    ]
}

fn matching_clauses_at(
    vtree: &Vtree,
    tables: &UnifiedCostTables<'_>,
    clause_count: u64,
    shallow: bool,
) -> Vec<Vec<usize>> {
    let mut want = vec![false; vtree.num_nodes()];
    let mut any = false;
    for (node, _, _) in vtree.internal_bottomup() {
        let i = node.idx();
        let load = u64::from(tables.clause_at[i]);
        if load > 0
            && matching_activates(
                load,
                tables.boundaries.tight_unique_sum[i],
                clause_count,
                shallow,
            )
            .is_some()
        {
            want[i] = true;
            any = true;
        }
    }
    if any {
        tables
            .layout
            .members(vtree, Some((tables.clause_at, &want)))
    } else {
        Vec::new()
    }
}

/// All five structural selection metrics for one realized vtree. Candidate
/// scoring stores this value and shares the intermediate tables across fields.
///
/// # Every field is LOWER-IS-BETTER
///
/// All five estimate a *cost* of compiling `formula` under `vtree`, so a smaller
/// number is a better vtree in that dimension. None of them is measured — they
/// are structural predictions, computed without compiling anything.
///
/// | field | estimates | unit |
/// | --- | --- | --- |
/// | [`clause_load_stddev`](Self::clause_load_stddev) | how EVENLY clauses spread over the tree: the standard deviation of per-node clause load, where a clause's node is the LCA of its variables' leaves. A lopsided tree piles work onto one node. | clauses |
/// | [`max_clause_load`](Self::max_clause_load) | the WORST single node: the largest number of clauses landing on any one vtree node. | clauses |
/// | [`peak_context_width_all`](Self::peak_context_width_all) | the widest CUT seen from inside: the largest number, over all nodes, of variables in a subtree that also occur in a clause crossing out of it. A rough predictor on its own. | variables |
/// | [`peak_context_width_show`](Self::peak_context_width_show) | the same peak counting only SHOW (projected-kept) variables, or `None` for a non-projected instance. | variables |
/// | [`cost`](Self::cost) | the combined structural cost. See [`vtree_cost`]. | score |
///
/// # Visibility
///
/// `pub` so a consumer can read these five numbers without a second copy of
/// the metric code, and can score any `(vtree, formula)` pair — including a
/// vtree against a formula it was not built from, which
/// [`compute`](Self::compute) answers for rather than panicking on. It is the
/// score payload of every entry in an emitted candidate set
/// ([`crate::candidates`]), which a consumer re-ranking that set reads
/// directly.
/// `Serialize` so an emitted candidate set carries the scores verbatim into
/// `components.json` — the exported numbers ARE these fields, not a
/// hand-maintained JSON mirror that could drift from them.
/// `Deserialize` so reading the manifest back yields the same type it was
/// written from.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct VtreeScores {
    /// Standard deviation of per-node clause load. Lower is better.
    pub clause_load_stddev: f64,
    /// Largest clause load on any single node. Lower is better.
    pub max_clause_load: u32,
    /// Largest all-variable context width over all nodes. Lower is better.
    pub peak_context_width_all: u32,
    /// Largest show-variable context width, or `None` without a show mask.
    /// Lower is better.
    ///
    /// Present or absent for a whole run at once: the show mask comes from the
    /// selection context, which is fixed before any candidate is built, so a
    /// set of scores from one run never mixes the two.
    pub peak_context_width_show: Option<u32>,
    /// Combined structural cost, [`vtree_cost`]. Lower is better.
    pub cost: f64,
}

impl VtreeScores {
    /// Compute all five fields for `vtree` against `formula` from shared
    /// clause-LCA tables. `show_mask` is `Some` only for projected
    /// (show-variable) selection; without it `peak_context_width_show` is `None`.
    ///
    /// # Errors
    ///
    /// [`VitriError::Mismatch`] if `formula` names a variable `vtree` has no
    /// leaf for, which is the one way the two arguments can fail to be about
    /// the same formula.
    pub fn compute(
        vtree: &Vtree,
        formula: &CnfFormula,
        show_mask: Option<&crate::cnf::ShowMask>,
    ) -> Result<Self, VitriError> {
        Self::compute_with_index(vtree, formula, show_mask, None)
    }

    /// [`Self::compute`] reusing precomputed formula-side indices when scoring
    /// several candidate trees against the same formula.
    pub(crate) fn compute_with_index(
        vtree: &Vtree,
        formula: &CnfFormula,
        show_mask: Option<&crate::cnf::ShowMask>,
        index: Option<&FormulaIndex>,
    ) -> Result<Self, VitriError> {
        covered_by(vtree, formula)?;
        let tables = tables::Tables::build_with_index(vtree, formula, false, false, index);
        let peak_show = show_mask.map(|m| {
            context_width_from_high_lca(vtree, tables.high_lca(), Some(m))
                .into_iter()
                .max()
                .unwrap_or(0)
        });
        Ok(Self::from_tables(
            vtree,
            formula,
            tables.cost_tables(),
            peak_show,
        ))
    }

    /// Structural statistics, sharing the caller's tables.
    fn from_tables(
        vtree: &Vtree,
        formula: &CnfFormula,
        tables: UnifiedCostTables<'_>,
        peak_context_width_show: Option<u32>,
    ) -> Self {
        let clause_load_stddev = stddev_from_counts(tables.clause_at);
        let max_clause_load = max_from_counts(tables.clause_at);
        let peak_context_width_all = tables.ctx_in.iter().copied().max().unwrap_or(0);
        let cost = unified_cost_terms(vtree, formula, tables, clause_load_stddev)
            .iter()
            .sum();
        Self {
            clause_load_stddev,
            max_clause_load,
            peak_context_width_all,
            peak_context_width_show,
            cost,
        }
    }
}

#[cfg(test)]
mod tests;
