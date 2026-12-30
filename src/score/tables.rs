//! The per-node quantities a whole-tree score reads.
//!
//! At each internal vtree node these are the numbers a ranker can rank a
//! candidate by: the tables [`super`] already builds — the clause-LCA counts,
//! the inside and outside context widths, the crossing-clause counts, the
//! sibling overlap of the two children's outside sets — with the subtree
//! sizes, per-node depths and child combinations added here; how the clauses
//! bucketed AT a node split across its two children, which costs a maximum
//! matching per node; and the cut, the node's variables against the rest of
//! the formula through the primal graph, ending in a GF(2) elimination, which
//! is the expensive one. The second and third groups are computed only when
//! something reads a column from them.
//!
//! [`Tables::build`] takes the whole (vtree, formula) pair once and answers
//! [`Feature`] by node; [`FEATURE_NAMES`] is the naming a fitted model on disk
//! refers to them by, and a file naming a quantity this module has no
//! definition for is refused at load rather than scored against a zero.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::cnf::CnfFormula;
use crate::vtree::{Vtree, VtreeIdx};

use super::per_node::{
    FormulaIndex, Layout, SubtreeTables, clause_high_lca, context_width_from_high_lca,
    crossing_clauses, node_depths, outside_context_tables, subtree_tables,
};
use super::{BoundaryTables, child_boundary_features, sorted_bounds};

// ---------------------------------------------------------------------------
// The quantities
// ---------------------------------------------------------------------------

/// One of the quantities the model reads at an internal node.
///
/// The names are the model file's, and a file naming one this list does not
/// have is refused at load rather than scored against a zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Feature {
    InsideWidth,
    OutsideWidth,
    TightWidth,
    CrossingClauses,
    LocalClauses,
    LeftInsideWidth,
    RightInsideWidth,
    LeftOutsideWidth,
    RightOutsideWidth,
    LeftTightWidth,
    RightTightWidth,
    LeftCrossingClauses,
    RightCrossingClauses,
    SubtreeLeaves,
    SubtreeClauses,
    LeftSubtreeLeaves,
    RightSubtreeLeaves,
    LeftSubtreeClauses,
    RightSubtreeClauses,
    Depth,
    SubtreeHeight,
    ChildTightSum,
    ChildTightProduct,
    ChildTightOverlap,
    ChildTightImbalance,
    ChildTightUniqueSum,
    ChildOutsideOverlap,
    ChildOutsideUnion,
    ChildOutsideSymmetricDifference,
    // The split group: how the clauses bucketed at a node divide across its two
    // children. Read out of [`CutTables`], one pass over those clauses.
    LocalJoinDensitySubtree,
    LocalJoinDensityTotal,
    SignedSplitDistinct,
    UnsignedSplitDistinct,
    SignedSplitEntropyBits,
    // The cut group: the node's variables against the rest of the formula,
    // through the primal graph. Also [`CutTables`], but a much costlier pass.
    CutRank,
    TwinIn,
    TwinOut,
    Below,
}

/// Every quantity under the name the model file uses for it.
pub(super) const FEATURE_NAMES: [(&str, Feature); 38] = [
    ("inside_width", Feature::InsideWidth),
    ("outside_width", Feature::OutsideWidth),
    ("tight_width", Feature::TightWidth),
    ("crossing_clauses", Feature::CrossingClauses),
    ("local_clauses", Feature::LocalClauses),
    ("left_inside_width", Feature::LeftInsideWidth),
    ("right_inside_width", Feature::RightInsideWidth),
    ("left_outside_width", Feature::LeftOutsideWidth),
    ("right_outside_width", Feature::RightOutsideWidth),
    ("left_tight_width", Feature::LeftTightWidth),
    ("right_tight_width", Feature::RightTightWidth),
    ("left_crossing_clauses", Feature::LeftCrossingClauses),
    ("right_crossing_clauses", Feature::RightCrossingClauses),
    ("subtree_leaves", Feature::SubtreeLeaves),
    ("subtree_clauses", Feature::SubtreeClauses),
    ("left_subtree_leaves", Feature::LeftSubtreeLeaves),
    ("right_subtree_leaves", Feature::RightSubtreeLeaves),
    ("left_subtree_clauses", Feature::LeftSubtreeClauses),
    ("right_subtree_clauses", Feature::RightSubtreeClauses),
    ("depth", Feature::Depth),
    ("subtree_height", Feature::SubtreeHeight),
    ("child_tight_sum", Feature::ChildTightSum),
    ("child_tight_product", Feature::ChildTightProduct),
    ("child_tight_overlap", Feature::ChildTightOverlap),
    ("child_tight_imbalance", Feature::ChildTightImbalance),
    ("child_tight_unique_sum", Feature::ChildTightUniqueSum),
    ("child_outside_overlap", Feature::ChildOutsideOverlap),
    ("child_outside_union", Feature::ChildOutsideUnion),
    (
        "child_outside_symmetric_difference",
        Feature::ChildOutsideSymmetricDifference,
    ),
    (
        "local_join_density_subtree",
        Feature::LocalJoinDensitySubtree,
    ),
    ("local_join_density_total", Feature::LocalJoinDensityTotal),
    ("signed_split_distinct", Feature::SignedSplitDistinct),
    ("unsigned_split_distinct", Feature::UnsignedSplitDistinct),
    ("signed_split_entropy_bits", Feature::SignedSplitEntropyBits),
    ("cutrank", Feature::CutRank),
    ("twin_in", Feature::TwinIn),
    ("twin_out", Feature::TwinOut),
    ("below", Feature::Below),
];

impl Feature {
    pub(super) fn from_name(name: &str) -> Option<Feature> {
        FEATURE_NAMES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|&(_, feature)| feature)
    }

    /// Whether this quantity comes from the split pass: one walk over the
    /// clauses bucketed at each node, plus a matching per node.
    pub(super) fn is_from_split(self) -> bool {
        matches!(
            self,
            Feature::LocalJoinDensitySubtree
                | Feature::LocalJoinDensityTotal
                | Feature::SignedSplitDistinct
                | Feature::UnsignedSplitDistinct
                | Feature::SignedSplitEntropyBits
        )
    }

    /// Whether this quantity comes from the cut pass, which is the expensive
    /// one: the primal-graph boundary at every node, and a GF(2) elimination
    /// over its distinct rows.
    pub(super) fn is_from_cut(self) -> bool {
        matches!(
            self,
            Feature::CutRank | Feature::TwinIn | Feature::TwinOut | Feature::Below
        )
    }
}

/// The split and cut quantities, per node.
///
/// The split half describes the clauses bucketed at one node — the ones whose
/// variables first meet there — and how they divide across its two children. A
/// node no clause is bucketed at keeps the zero it starts with, which is what
/// the tool that produced the fitting data records for it.
///
/// The cut half describes the node's variables against the rest of the
/// formula, through the primal graph: how many distinct boundary neighbourhoods
/// each side sees, and the GF(2) rank of the inside-by-outside adjacency. The
/// root has no cut — every variable is inside it — and the tool skips it, so
/// the four cut columns stay zero there.
struct CutTables {
    /// `matching * load` over the clauses bucketed in this subtree.
    density_subtree: Vec<f64>,
    /// `matching * load` over the formula's non-empty clauses.
    density_total: Vec<f64>,
    /// Distinct (left literals, right literals) splits among the node's clauses.
    signed_distinct: Vec<u32>,
    /// The same counting variables rather than literals.
    unsigned_distinct: Vec<u32>,
    /// Entropy of the signed-split distribution, in bits.
    signed_entropy_bits: Vec<f64>,
    /// GF(2) rank of the inside-by-outside primal adjacency, at the cap.
    cutrank: Vec<u32>,
    /// Distinct outside neighbourhoods of the variables inside.
    twin_in: Vec<u32>,
    /// Distinct inside neighbourhoods of the variables outside.
    twin_out: Vec<u32>,
    /// Variables below the node; zero at the root, which has no cut.
    below: Vec<u32>,
    /// Whether [`Self::fill_split`] ran on this table.
    has_split: bool,
    /// Which nodes the cut pass produced a row for. False at the root, and
    /// false everywhere when no column asked for the pass. The four cut
    /// columns carry zeros at the root; an aggregate over the tree leaves that
    /// node out, because the table it is checked against has no row for it.
    has_cut: Vec<bool>,
}

/// Where a rank stops being counted. The fit read the same cap, so a node over
/// it carries the cap as its value in the training data too.
const CUTRANK_CAP: usize = 4096;

impl CutTables {
    /// Every column zero at every one of `nodes` nodes, before either pass
    /// fills its half.
    fn zeros(nodes: usize) -> CutTables {
        let zeros = || vec![0u32; nodes];
        let reals = || vec![0f64; nodes];
        CutTables {
            density_subtree: reals(),
            density_total: reals(),
            signed_distinct: zeros(),
            unsigned_distinct: zeros(),
            signed_entropy_bits: reals(),
            cutrank: zeros(),
            twin_in: zeros(),
            twin_out: zeros(),
            below: zeros(),
            has_split: false,
            has_cut: vec![false; nodes],
        }
    }

    /// The clauses bucketed at each node, split across its two children.
    fn fill_split(
        &mut self,
        vtree: &Vtree,
        formula: &CnfFormula,
        layout: &Layout,
        subtree_clauses: &[u64],
        clause_at: &[u32],
    ) {
        self.has_split = true;
        let total_clauses: u64 = clause_at.iter().map(|&load| u64::from(load)).sum();
        let total_denom = total_clauses.max(1) as f64;
        // Nodes with load == 1 always have one clause straddling both children
        // (since the internal node is its LCA), so only load >= 2 nodes need
        // clause buckets, splits, distinct counts, and matchings.
        let mut want = vec![false; vtree.num_nodes()];
        let mut any_multi = false;
        for (node, _, _) in vtree.internal_bottomup() {
            let t = node.idx();
            if clause_at[t] >= 2 {
                want[t] = true;
                any_multi = true;
            }
        }
        let clauses_at = if any_multi {
            layout.members(vtree, Some((clause_at, &want)))
        } else {
            Vec::new()
        };
        let (entry, exit) = layout.intervals();
        let mut order: Vec<usize> = Vec::new();
        let mut counts: Vec<u32> = Vec::new();
        for (node, left, _right) in vtree.internal_bottomup() {
            let t = node.idx();
            let load = u64::from(clause_at[t]);
            if load == 0 {
                continue;
            }
            if load == 1 {
                self.density_subtree[t] = 1.0 / subtree_clauses[t] as f64;
                self.density_total[t] = 1.0 / total_denom;
                self.signed_distinct[t] = 1;
                self.unsigned_distinct[t] = 1;
                self.signed_entropy_bits[t] = 0.0;
                continue;
            }
            let clause_ids = &clauses_at[t];
            let split = super::split_at_node(clause_ids, formula, vtree, left, entry, exit);
            let n = split.len();
            let mut left_adjacency: Vec<Vec<usize>> = Vec::with_capacity(n);
            let mut right_adjacency: Vec<Vec<usize>> = Vec::with_capacity(n);
            for (left_literals, right_literals) in &split {
                left_adjacency.push(super::variables_of(left_literals));
                right_adjacency.push(super::variables_of(right_literals));
            }

            // Count distinct signed splits and run lengths by sorting indices
            // into `split`, avoiding map allocations and cloning.
            order.clear();
            order.extend(0..n);
            order.sort_unstable_by(|&a, &b| {
                split[a]
                    .0
                    .cmp(&split[b].0)
                    .then_with(|| split[a].1.cmp(&split[b].1))
            });
            counts.clear();
            let mut run = 1u32;
            for w in order.windows(2) {
                if split[w[0]].0 == split[w[1]].0 && split[w[0]].1 == split[w[1]].1 {
                    run += 1;
                } else {
                    counts.push(run);
                    run = 1;
                }
            }
            counts.push(run);
            let signed_distinct = counts.len() as u32;
            // Summed smallest first, over a sorted list, so the same node
            // scores the same number in every process.
            counts.sort_unstable();
            let entropy: f64 = counts
                .iter()
                .map(|&count| {
                    let share = f64::from(count) / load as f64;
                    -share * share.log2()
                })
                .sum();

            // Count distinct unsigned splits by sorting indices into the
            // adjacency lists already built for matching.
            order.sort_unstable_by(|&a, &b| {
                left_adjacency[a]
                    .cmp(&left_adjacency[b])
                    .then_with(|| right_adjacency[a].cmp(&right_adjacency[b]))
            });
            let unsigned_distinct = 1 + order
                .windows(2)
                .filter(|w| {
                    left_adjacency[w[0]] != left_adjacency[w[1]]
                        || right_adjacency[w[0]] != right_adjacency[w[1]]
                })
                .count() as u32;

            let matched = super::maximum_matching_size(&left_adjacency)
                .min(super::maximum_matching_size(&right_adjacency));
            let matched_f = f64::from(matched);
            self.density_subtree[t] = matched_f * load as f64 / subtree_clauses[t] as f64;
            self.density_total[t] = matched_f * load as f64 / total_denom;
            self.signed_distinct[t] = signed_distinct;
            self.unsigned_distinct[t] = unsigned_distinct;
            self.signed_entropy_bits[t] = entropy;
        }
    }

    /// The primal-graph boundary at each node.
    ///
    /// A variable's neighbours are the variables it shares a clause with. At a
    /// node, each variable inside contributes the set of its neighbours that are
    /// outside; the distinct such sets are the rows, and their GF(2) rank is the
    /// cut rank. The same counted from the other side gives `twin_out`.
    ///
    /// The root has no outside, so it has no cut. The fit saw no row for it and
    /// read zeros there, and these tables leave zeros there too.
    ///
    /// The pass reads every variable inside a node at each node above it, and
    /// its elimination grows with the square of the cut, so it charges the
    /// construction meter one unit per variable read and per row word written
    /// or combined: a deterministic budget pays for it as it pays for a graph
    /// kernel's touches.
    #[allow(clippy::too_many_arguments)]
    fn fill_cut(
        &mut self,
        vtree: &Vtree,
        formula: &CnfFormula,
        subtree_leaves: &[u32],
        cross: &[u32],
        high_lca: &[Option<VtreeIdx>],
        index: Option<&FormulaIndex>,
    ) {
        let space = (formula.num_vars() as usize).max(vtree.num_vars() as usize);
        if space == 0 {
            return;
        }
        let nn = vtree.num_nodes();
        // Left-to-right leaf position of every subtree's leftmost leaf. Because
        // `subtree_geometry` visits left before right, node `t`'s leaves occupy
        // `[first_leaf[t], first_leaf[t] + subtree_leaves[t])` in tree order.
        let mut first_leaf = vec![0u32; nn];
        for (node, left, right) in vtree.internal_bottomup().rev() {
            let lo = first_leaf[node.idx()];
            first_leaf[left.idx()] = lo;
            first_leaf[right.idx()] = lo + subtree_leaves[left.idx()];
        }
        let (adj_starts, adj_data) =
            primal_position_graph(vtree, formula, &first_leaf, space, index);

        // Per-node count of linked leaves (variables with >= 1 primal edge) so
        // the deterministic meter charge matches the full-subtree scan exactly.
        let mut linked_count = vec![0u32; nn];
        // For each leaf, its position if its variable crosses above the leaf,
        // else `u32::MAX`; `high_lca_of_pos[pos]` holds the shallowest clause
        // LCA node index where that variable stops crossing.
        let mut leaf_crossing = vec![u32::MAX; nn];
        let mut high_lca_of_pos = vec![u32::MAX; vtree.num_leaves() as usize];
        for (leaf, var) in vtree.leaf_bottomup() {
            let li = leaf.idx();
            let pos = first_leaf[li];
            linked_count[li] = u32::from(adj_starts[pos as usize] != adj_starts[pos as usize + 1]);
            if let Some(h) = high_lca[var.idx()]
                && h != leaf
            {
                leaf_crossing[li] = pos;
                high_lca_of_pos[pos as usize] = h.0;
            }
        }

        // Bottom-up active crossing leaf positions per internal node, kept in
        // exact left-to-right leaf order and consumed by each node's parent.
        let mut active: Vec<Vec<u32>> = vec![Vec::new(); nn];
        let mut rows: FxHashSet<(&[u32], &[u32])> = FxHashSet::default();
        let mut columns: FxHashMap<&[u32], u32> = FxHashMap::default();
        let mut reached: Vec<u32> = Vec::new();
        // The column each outside neighbour reached at this node stands in, or
        // `u32::MAX` when it is not reached.
        let mut column = vec![u32::MAX; space];
        let mut scratch = RankScratch::default();
        let mut read: u64 = 0;
        for (node, left, right) in vtree.internal_bottomup() {
            let t = node.idx();
            let l = left.idx();
            let r = right.idx();
            linked_count[t] = linked_count[l] + linked_count[r];
            if node == vtree.root() {
                continue;
            }
            self.below[t] = subtree_leaves[t];
            self.has_cut[t] = true;
            // An edge across the cut is a clause with a variable on each side,
            // so a node no clause crosses has no row, no column and rank zero.
            if cross[t] == 0 {
                let _ = std::mem::take(&mut active[l]);
                let _ = std::mem::take(&mut active[r]);
                continue;
            }

            let t_u32 = t as u32;
            let mut cur = if vtree.node(left).is_leaf() {
                let p = leaf_crossing[l];
                if p != u32::MAX && high_lca_of_pos[p as usize] != t_u32 {
                    vec![p]
                } else {
                    Vec::new()
                }
            } else {
                let mut v = std::mem::take(&mut active[l]);
                v.retain(|&p| high_lca_of_pos[p as usize] != t_u32);
                v
            };
            if vtree.node(right).is_leaf() {
                let p = leaf_crossing[r];
                if p != u32::MAX && high_lca_of_pos[p as usize] != t_u32 {
                    cur.push(p);
                }
            } else {
                let mut rv = std::mem::take(&mut active[r]);
                if cur.is_empty() {
                    rv.retain(|&p| high_lca_of_pos[p as usize] != t_u32);
                    cur = rv;
                } else {
                    cur.extend(
                        rv.into_iter()
                            .filter(|&p| high_lca_of_pos[p as usize] != t_u32),
                    );
                }
            }

            let first = first_leaf[t];
            let last = first + subtree_leaves[t];
            // A variable inside `t` has an edge outside `[first, last)` iff its
            // shallowest clause LCA lies strictly above `t`, so `cur` visits
            // the exact crossing variables in left-to-right leaf order.
            //
            // A row is the part of a list below the node's run and the part above
            // it. Every entry of the first part is below every entry of the
            // second, so two rows are the same set exactly when both parts agree,
            // and the pair stands for the row without copying it.
            rows.clear();
            reached.clear();
            for &v in &cur {
                let vi = v as usize;
                let neighbours = &adj_data[adj_starts[vi] as usize..adj_starts[vi + 1] as usize];
                let (from, to) = cut_interval_run(neighbours, first, last);
                let row = (&neighbours[..from], &neighbours[to..]);
                if row.0.is_empty() && row.1.is_empty() {
                    continue;
                }
                // Two variables with the same row reach the same outside
                // neighbours, so only a row met for the first time adds any.
                if rows.insert(row) {
                    for &n in row.0.iter().chain(row.1) {
                        if column[n as usize] == u32::MAX {
                            column[n as usize] = 0;
                            reached.push(n);
                        }
                    }
                }
            }
            active[t] = cur;
            // Outside neighbours with the same inside neighbourhood are equal
            // columns of the adjacency, and the rank counts each such class
            // once, so the elimination runs over the classes rather than over
            // the whole variable space.
            columns.clear();
            for &u in &reached {
                let ui = u as usize;
                let neighbours = &adj_data[adj_starts[ui] as usize..adj_starts[ui + 1] as usize];
                let (from, to) = cut_interval_run(neighbours, first, last);
                let next = columns.len() as u32;
                column[ui] = *columns.entry(&neighbours[from..to]).or_insert(next);
            }
            self.twin_in[t] = rows.len() as u32;
            self.twin_out[t] = columns.len() as u32;
            self.cutrank[t] = scratch.rank(
                rows.iter()
                    .map(|&(low, high)| low.iter().chain(high).map(|&n| column[n as usize])),
                columns.len(),
            );
            for &u in &reached {
                column[u as usize] = u32::MAX;
            }
            read += (linked_count[t] as usize + reached.len()) as u64;
        }
        crate::decompose::meter::charge(read + scratch.words);
    }
}

/// The run of a sorted list that falls in `[first, last)`.
#[inline]
fn cut_interval_run(neighbours: &[u32], first: u32, last: u32) -> (usize, usize) {
    let from = neighbours.partition_point(|&n| n < first);
    let to = from + neighbours[from..].partition_point(|&n| n < last);
    (from, to)
}

fn primal_position_graph(
    vtree: &Vtree,
    formula: &CnfFormula,
    first_leaf: &[u32],
    space: usize,
    index: Option<&FormulaIndex>,
) -> (Vec<u32>, Vec<u32>) {
    // Each variable is renamed to its left-to-right leaf position, and a
    // declared variable the tree has no leaf for to a position past every
    // leaf, so it stays outside every node. Renaming the variables one to
    // one changes no count of distinct sets and, being a reordering of the
    // columns, no rank.
    let mut position = vec![u32::MAX; space];
    for (leaf, var) in vtree.leaf_bottomup() {
        position[var.idx()] = first_leaf[leaf.idx()];
    }
    let unplaced = position.iter_mut().filter(|slot| **slot == u32::MAX);
    for (next, slot) in (vtree.num_leaves()..).zip(unplaced) {
        *slot = next;
    }
    // The primal graph as sorted neighbour lists over positions in flat CSR.
    // Sorted, so the neighbours inside a node are one run of each slice, found
    // by two searches, and the ones outside are what lies either side of it.
    if let Some((p_starts, p_neighbors)) = index.and_then(FormulaIndex::primal_csr) {
        let var_limit = p_starts.len().saturating_sub(1);
        let mut adj_starts = vec![0u32; space + 1];
        for v in 0..var_limit {
            let deg = p_starts[v + 1] - p_starts[v];
            if deg > 0 {
                adj_starts[position[v] as usize + 1] = deg;
            }
        }
        let mut sum = 0u32;
        for slot in &mut adj_starts {
            sum += *slot;
            *slot = sum;
        }
        let mut adj_data = vec![0u32; sum as usize];
        for v in 0..var_limit {
            let s = p_starts[v] as usize;
            let e = p_starts[v + 1] as usize;
            if s == e {
                continue;
            }
            let pv = position[v] as usize;
            let dst = &mut adj_data[adj_starts[pv] as usize..adj_starts[pv + 1] as usize];
            for (slot, &u) in dst.iter_mut().zip(&p_neighbors[s..e]) {
                *slot = position[u as usize];
            }
            dst.sort_unstable();
        }
        return (adj_starts, adj_data);
    }

    let mut adjacency: Vec<Vec<u32>> = vec![Vec::new(); space];
    let mut clause_vars: Vec<u32> = Vec::new();
    for clause in formula.clauses() {
        clause_vars.clear();
        clause_vars.extend(clause.literals.iter().map(|lit| position[lit.var.idx()]));
        clause_vars.sort_unstable();
        clause_vars.dedup();
        for &x in &clause_vars {
            for &y in &clause_vars {
                if x != y {
                    adjacency[x as usize].push(y);
                }
            }
        }
    }
    let mut adj_starts = Vec::with_capacity(space + 1);
    adj_starts.push(0u32);
    let mut total = 0usize;
    for neighbours in adjacency.iter_mut() {
        neighbours.sort_unstable();
        neighbours.dedup();
        total += neighbours.len();
        adj_starts.push(total as u32);
    }
    let mut adj_data = Vec::with_capacity(total);
    for neighbours in adjacency {
        adj_data.extend_from_slice(&neighbours);
    }
    (adj_starts, adj_data)
}

/// The working space the rank pass reuses from node to node: one basis vector
/// per pivot bit, and the index that finds the vector holding a given pivot.
#[derive(Default)]
struct RankScratch {
    /// For each bit position, which basis vector has it as its leading bit, or
    /// `u32::MAX` for none.
    at: Vec<u32>,
    /// The basis vectors themselves, kept allocated across nodes.
    basis: Vec<Vec<u64>>,
    /// The bit positions currently set in `at`, so a reset touches only those.
    used: Vec<usize>,
    /// The row being reduced.
    row: Vec<u64>,
    /// Row words written or combined so far, which is what the elimination
    /// does per unit of the construction meter.
    words: u64,
}

impl RankScratch {
    /// The GF(2) rank of `rows`, counted to [`CUTRANK_CAP`] and no further.
    ///
    /// A row is a set of bit positions below `space`, which becomes a bit
    /// vector of that width. Each row is reduced against the basis by its leading bit
    /// until it either lands on a bit no basis vector leads with, and joins the
    /// basis, or reaches zero, and does not.
    fn rank<I, R>(&mut self, rows: I, space: usize) -> u32
    where
        I: Iterator<Item = R>,
        R: IntoIterator<Item = u32>,
    {
        let RankScratch {
            at,
            basis,
            used,
            row,
            words: work,
        } = self;
        let words = space.div_ceil(64);
        for &bit in used.iter() {
            at[bit] = u32::MAX;
        }
        used.clear();
        if at.len() < space {
            at.resize(space, u32::MAX);
        }
        let mut rank = 0usize;
        for members in rows {
            row.clear();
            row.resize(words, 0);
            *work += words as u64;
            let mut max_word = 0usize;
            let mut any_bit = false;
            for v in members {
                let w = v as usize / 64;
                row[w] |= 1 << (v as usize % 64);
                if w > max_word {
                    max_word = w;
                }
                any_bit = true;
            }
            if !any_bit {
                continue;
            }
            let mut top = max_word + 1;
            while let Some(pivot) = leading_bit(&row[..top]) {
                let pivot_word = pivot / 64;
                let slot = at[pivot];
                if slot == u32::MAX {
                    at[pivot] = rank as u32;
                    used.push(pivot);
                    let prefix = &row[..=pivot_word];
                    match basis.get_mut(rank) {
                        Some(vector) => {
                            vector.clear();
                            vector.extend_from_slice(prefix);
                        }
                        None => basis.push(prefix.to_vec()),
                    }
                    rank += 1;
                    break;
                }
                for (word, &other) in row[..=pivot_word].iter_mut().zip(&basis[slot as usize]) {
                    *word ^= other;
                }
                *work += words as u64;
                top = if row[pivot_word] == 0 {
                    pivot_word
                } else {
                    pivot_word + 1
                };
            }
            if rank >= CUTRANK_CAP {
                return CUTRANK_CAP as u32;
            }
        }
        rank as u32
    }
}

/// The highest set bit of `row`, or `None` if it is zero.
fn leading_bit(row: &[u64]) -> Option<usize> {
    row.iter()
        .rposition(|&word| word != 0)
        .map(|index| index * 64 + (63 - row[index].leading_zeros() as usize))
}

/// The per-node tables every quantity is read out of, built once per
/// (vtree, formula) pair.
pub(super) struct Tables {
    /// The intervals and clause meeting points every table here was read off.
    layout: Layout,
    /// Inside context width: variables below a node that a clause crossing it
    /// also names.
    ctx_in: Vec<u32>,
    /// Outside context width: variables above a node sharing a clause with one
    /// below it.
    ctx_out: Vec<u32>,
    /// Clauses with a variable below the node and an LCA strictly above it.
    cross: Vec<u32>,
    /// Smallest of the three bounds above, with a leaf capped at one.
    tight: Vec<u32>,
    /// Clauses whose LCA is the node.
    clause_at: Vec<u32>,
    /// Where each clause's variables meet, kept because a projected build reads
    /// its peak context width off the same scan.
    high_lca: Vec<Option<VtreeIdx>>,
    /// Subtree clause sums, leaf counts and heights.
    subtree: SubtreeTables,
    depth: Vec<u32>,
    /// Variables in both children's outside sets.
    sibling_overlap: Vec<u32>,
    /// Child-boundary summaries and per-node `tight(left) + tight(right)` less
    /// the part of the overlap both can account for.
    boundaries: BoundaryTables,
    /// The split and cut quantities, `None` when no column the model reads
    /// comes from either group. Boxed so the `None` case keeps `Tables` small
    /// and never exposes an uninitialized `has_split` byte to speculative loads.
    cut: Option<Box<CutTables>>,
}

impl Tables {
    pub(super) fn build(vtree: &Vtree, formula: &CnfFormula, split: bool, cut: bool) -> Tables {
        Self::build_with_index(vtree, formula, split, cut, None)
    }

    pub(super) fn build_with_index(
        vtree: &Vtree,
        formula: &CnfFormula,
        split: bool,
        cut: bool,
        index: Option<&FormulaIndex>,
    ) -> Tables {
        let layout = Layout::new_with_index(vtree, formula, index);
        let clause_at = layout.loads(vtree);
        let high_lca = clause_high_lca(vtree, formula, &layout, index);
        let ctx_in = context_width_from_high_lca(vtree, &high_lca, None);
        let outside = outside_context_tables(vtree, formula, &layout, index);
        let cross = crossing_clauses(vtree, formula, &layout, index);
        let tight: Vec<u32> = (0..vtree.num_nodes())
            .map(|i| {
                let idx = VtreeIdx(i as u32);
                sorted_bounds(
                    ctx_in[i],
                    outside.widths[i],
                    cross[i],
                    vtree.node(idx).is_leaf(),
                )[0]
            })
            .collect();
        let subtree = subtree_tables(vtree, &clause_at);
        let boundaries =
            child_boundary_features(vtree, &tight, &outside.widths, &outside.sibling_overlap);
        let cut = (split || cut).then(|| {
            let mut tables = CutTables::zeros(vtree.num_nodes());
            if split {
                tables.fill_split(vtree, formula, &layout, &subtree.clauses, &clause_at);
            }
            if cut {
                tables.fill_cut(vtree, formula, &subtree.leaves, &cross, &high_lca, index);
            }
            Box::new(tables)
        });
        Tables {
            layout,
            ctx_in,
            ctx_out: outside.widths,
            cross,
            tight,
            clause_at,
            high_lca,
            subtree,
            depth: node_depths(vtree),
            sibling_overlap: outside.sibling_overlap,
            boundaries,
            cut,
        }
    }

    /// Where each clause's variables meet, one entry per clause. `None` for a
    /// clause with no variables.
    pub(super) fn high_lca(&self) -> &[Option<VtreeIdx>] {
        &self.high_lca
    }

    /// The split and cut tables, which are built whenever a column reads one.
    fn cut(&self) -> &CutTables {
        self.cut
            .as_deref()
            .expect("the split and cut tables are built when a model reads one of their columns")
    }

    /// Whether the cut pass produced a row for `node`. The four cut columns
    /// have no value at a node it skipped — the root — as against a value of
    /// zero; see [`CutTables::has_cut`].
    pub(super) fn has_cut_row(&self, node: VtreeIdx) -> bool {
        self.cut.as_ref().is_some_and(|cut| cut.has_cut[node.idx()])
    }

    /// The tables the structural cost is a reduction of, borrowed out of the
    /// ones already built here, so a caller wanting both the per-node
    /// quantities and the cost's own terms pays for one pass rather than two.
    pub(super) fn cost_tables(&self) -> super::UnifiedCostTables<'_> {
        super::UnifiedCostTables {
            layout: &self.layout,
            clause_at: &self.clause_at,
            ctx_in: &self.ctx_in,
            ctx_out: &self.ctx_out,
            cross: &self.cross,
            tight: &self.tight,
            subtree: &self.subtree,
            boundaries: &self.boundaries,
            depth: &self.depth,
            density_total: self
                .cut
                .as_deref()
                .filter(|cut| cut.has_split)
                .map(|cut| cut.density_total.as_slice()),
        }
    }

    /// The per-node clause-LCA counts, which the load spread is measured from.
    pub(super) fn clause_at(&self) -> &[u32] {
        &self.clause_at
    }

    /// One quantity at one internal node.
    ///
    /// `child_tight_sum` is zero at a node no clause is bucketed at, which is
    /// how the tool that produced the fitting data defines it: it comes from a
    /// pass that only visits nodes carrying a clause. It is therefore NOT the
    /// same as `child_tight_overlap + child_tight_unique_sum`, and the model
    /// reads both.
    pub(super) fn value(
        &self,
        feature: Feature,
        node: VtreeIdx,
        left: VtreeIdx,
        right: VtreeIdx,
    ) -> f64 {
        let t = node.idx();
        let l = left.idx();
        let r = right.idx();
        let overlap = self.sibling_overlap[t];
        match feature {
            Feature::InsideWidth => f64::from(self.ctx_in[t]),
            Feature::OutsideWidth => f64::from(self.ctx_out[t]),
            Feature::TightWidth => f64::from(self.tight[t]),
            Feature::CrossingClauses => f64::from(self.cross[t]),
            Feature::LocalClauses => f64::from(self.clause_at[t]),
            Feature::LeftInsideWidth => f64::from(self.ctx_in[l]),
            Feature::RightInsideWidth => f64::from(self.ctx_in[r]),
            Feature::LeftOutsideWidth => f64::from(self.ctx_out[l]),
            Feature::RightOutsideWidth => f64::from(self.ctx_out[r]),
            Feature::LeftTightWidth => f64::from(self.tight[l]),
            Feature::RightTightWidth => f64::from(self.tight[r]),
            Feature::LeftCrossingClauses => f64::from(self.cross[l]),
            Feature::RightCrossingClauses => f64::from(self.cross[r]),
            Feature::SubtreeLeaves => f64::from(self.subtree.leaves[t]),
            Feature::SubtreeClauses => self.subtree.clauses[t] as f64,
            Feature::LeftSubtreeLeaves => f64::from(self.subtree.leaves[l]),
            Feature::RightSubtreeLeaves => f64::from(self.subtree.leaves[r]),
            Feature::LeftSubtreeClauses => self.subtree.clauses[l] as f64,
            Feature::RightSubtreeClauses => self.subtree.clauses[r] as f64,
            Feature::Depth => f64::from(self.depth[t]),
            Feature::SubtreeHeight => f64::from(self.subtree.height[t]),
            Feature::ChildTightSum => {
                if self.clause_at[t] == 0 {
                    0.0
                } else {
                    f64::from(self.tight[l]) + f64::from(self.tight[r])
                }
            }
            Feature::ChildTightProduct => f64::from(self.tight[l]) * f64::from(self.tight[r]),
            Feature::ChildTightOverlap => {
                f64::from(self.tight[l] + self.tight[r] - self.boundaries.tight_unique_sum[t])
            }
            Feature::ChildTightImbalance => f64::from(self.tight[l].abs_diff(self.tight[r])),
            Feature::ChildTightUniqueSum => f64::from(self.boundaries.tight_unique_sum[t]),
            Feature::ChildOutsideOverlap => f64::from(overlap),
            Feature::ChildOutsideUnion => f64::from(self.ctx_out[l] + self.ctx_out[r] - overlap),
            Feature::ChildOutsideSymmetricDifference => {
                f64::from(self.ctx_out[l] + self.ctx_out[r] - 2 * overlap)
            }
            Feature::LocalJoinDensitySubtree => self.cut().density_subtree[t],
            Feature::LocalJoinDensityTotal => self.cut().density_total[t],
            Feature::SignedSplitDistinct => f64::from(self.cut().signed_distinct[t]),
            Feature::UnsignedSplitDistinct => f64::from(self.cut().unsigned_distinct[t]),
            Feature::SignedSplitEntropyBits => self.cut().signed_entropy_bits[t],
            Feature::CutRank => f64::from(self.cut().cutrank[t]),
            Feature::TwinIn => f64::from(self.cut().twin_in[t]),
            Feature::TwinOut => f64::from(self.cut().twin_out[t]),
            Feature::Below => f64::from(self.cut().below[t]),
        }
    }
}

#[cfg(test)]
mod tests;
