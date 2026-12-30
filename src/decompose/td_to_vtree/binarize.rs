//! Binarization: turn one bag's already-built child subtrees plus its local
//! variable leaves into a single binary vtree subtree.
//!
//! The last step of each bag's conversion in `convert`, picked by
//! [`super::Binarization`]. The two binarizations here are the ones that read
//! the CNF: a multilevel hypergraph bisection with clauses as hyperedges, and
//! the edge-aligned binarization that cuts children by shared local variables
//! and lifts each shared variable to the lowest ancestor of exactly the
//! branches using it. The third binarization is
//! [`VtreeArena::combine_balanced`], which reads no clause.
//!
//! Every binarization consumes each item exactly once: an item dropped on a
//! degenerate split is a variable missing from the finished vtree, which is
//! what the balanced and midpoint fallbacks exist to prevent. Nodes are
//! appended to the caller's arena with `parent` left `None`, and the return
//! value names the new subtree's root.

use crate::cnf::CnfFormula;
use crate::decompose::{BisectionMemo, TreeDecomposition};
use crate::vtree::{VtreeArena, VtreeIdx};
use rustc_hash::{FxHashMap, FxHashSet};

use super::super::td_parse::ClausePinScanner;
#[cfg(test)]
pub(super) use super::super::td_parse::clause_occurrences;

/// Where the hypergraph binarization reads its clauses from, kept for a whole
/// reading: the occurrence-indexed pin scanner, canonical hyperedge
/// deduplication scratch, and the shared bisection memo.
pub(super) struct HyperedgeSource<'a> {
    scanner: ClausePinScanner<'a>,
    pairs: FxHashMap<u64, u32>,
    pairs_sorted: Vec<(u32, u32, u32)>,
    multi: FxHashMap<Vec<u32>, u32>,
    multi_sorted: Vec<(Vec<u32>, u32)>,
    key_buf: Vec<u32>,
    /// Where bisections are kept between calls.
    bisections: &'a BisectionMemo,
}

impl<'a> HyperedgeSource<'a> {
    /// A source over `formula`, whose occurrence lists `occurrences` are,
    /// keeping its bisections in `bisections`.
    pub(super) fn new(
        formula: &'a CnfFormula,
        occurrences: &'a [Vec<u32>],
        bisections: &'a BisectionMemo,
    ) -> Self {
        HyperedgeSource {
            scanner: ClausePinScanner::new(formula, occurrences),
            pairs: FxHashMap::default(),
            pairs_sorted: Vec::new(),
            multi: FxHashMap::default(),
            multi_sorted: Vec::new(),
            key_buf: Vec::new(),
            bisections,
        }
    }

    /// The hyperedges joining the items `members` names, as positions in
    /// `members`: one per clause, in clause order, holding the sorted positions
    /// of the items its variables sit in, kept when it holds at least two.
    ///
    /// A variable listed by two items lands on the later one; the callers pass
    /// disjoint sets, so that does not arise.
    #[cfg(test)]
    pub(super) fn hyperedges<S: AsRef<[u32]>>(
        &mut self,
        members: &[usize],
        item_vars: &[S],
    ) -> Vec<Vec<u32>> {
        let mut hyperedges: Vec<Vec<u32>> = Vec::new();
        self.scanner
            .for_each_item_clause(members, item_vars, |pins| {
                pins.sort_unstable();
                hyperedges.push(pins.clone());
            });
        hyperedges
    }

    /// Bisect `members` using the clauses joining them, merging identical
    /// pin-sets before hitting [`BisectionMemo`]. Returns `None` when no clause
    /// touches two or more items.
    fn bisect_items<S: AsRef<[u32]>>(
        &mut self,
        members: &[usize],
        item_vars: &[S],
    ) -> Option<Vec<u8>> {
        self.pairs.clear();
        self.multi.clear();
        let pairs = &mut self.pairs;
        let multi = &mut self.multi;
        self.scanner
            .for_each_item_clause(members, item_vars, |pins| {
                if pins.len() == 2 {
                    let (a, b) = if pins[0] < pins[1] {
                        (pins[0], pins[1])
                    } else {
                        (pins[1], pins[0])
                    };
                    let key = (u64::from(a) << 32) | u64::from(b);
                    *pairs.entry(key).or_insert(0) += 1;
                } else {
                    pins.sort_unstable();
                    if let Some(weight) = multi.get_mut(pins.as_slice()) {
                        *weight += 1;
                    } else {
                        multi.insert(pins.clone(), 1);
                    }
                }
            });
        if self.pairs.is_empty() && self.multi.is_empty() {
            return None;
        }
        self.pairs_sorted.clear();
        self.pairs_sorted.extend(
            self.pairs
                .drain()
                .map(|(key, weight)| ((key >> 32) as u32, key as u32, weight)),
        );
        self.pairs_sorted.sort_unstable_by_key(|&(a, b, _)| (a, b));

        self.multi_sorted.clear();
        self.multi_sorted.extend(self.multi.drain());
        self.multi_sorted.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let dials = super::super::BisectDials {
            imbalance: super::super::IMBALANCE_BALANCED,
            base_seed: 0,
            deadline: None,
        };
        let part = self
            .bisections
            .bisect_canonical_weighted(
                members.len(),
                &self.pairs_sorted,
                &self.multi_sorted,
                dials,
                &mut self.key_buf,
            )
            .expect("internally built hypergraph bisection input is valid");
        self.multi_sorted.clear();
        Some(part)
    }
}

/// Greedy-gain bisection of `members`, which index `weights`: for each member,
/// the other members it shares weight with and how much (a symmetric table,
/// absent pairs weighing nothing).
///
/// Everything starts on the left; the member whose move most reduces the cut
/// weight moves right, repeatedly, until the right side holds half of them. The
/// lowest position wins a tie, so the split is a function of the weights alone
/// and two runs over the same table agree. Only the pairs with weight are
/// visited, so a set of members that share little costs little.
///
/// Returns one flag per position of `members`: `true` means right.
fn greedy_gain_bisect(members: &[usize], weights: &[Vec<(usize, u32)>]) -> Vec<bool> {
    let n = members.len();
    let position: rustc_hash::FxHashMap<usize, usize> =
        members.iter().enumerate().map(|(p, &i)| (i, p)).collect();
    let position = &position;
    // The positions sharing weight with position `p`, and how much.
    let partners = move |p: usize| {
        weights[members[p]]
            .iter()
            .filter_map(move |&(q, w)| position.get(&q).map(|&at| (at, i64::from(w))))
    };
    // gain[p] over positions p in `members`; start all-left. The left side is
    // ordered by highest gain, then lowest position.
    let mut gain: Vec<i64> = (0..n)
        .map(|p| -partners(p).map(|(_, w)| w).sum::<i64>())
        .collect();
    let mut left: std::collections::BTreeSet<(i64, usize)> =
        (0..n).map(|p| (-gain[p], p)).collect();
    let mut in_right = vec![false; n];
    for _ in 0..n / 2 {
        let (_, best) = left.pop_first().expect("half the members are still left");
        in_right[best] = true;
        for (p, w) in partners(best) {
            if !in_right[p] {
                left.remove(&(-gain[p], p));
                gain[p] += 2 * w;
                left.insert((-gain[p], p));
            }
        }
    }
    in_right
}

/// Combine items using multilevel hypergraph bisection: clauses touching ≥2
/// items become hyperedges for the multilevel partitioner. `item_vars[i]` holds
/// the variables under `items[i]`. Falls back to
/// [`VtreeArena::combine_balanced`] for 3 or fewer items or no hyperedges.
pub(super) fn binarize_hypergraph(
    items: &[VtreeIdx],
    item_vars: &[&[u32]],
    source: &mut HyperedgeSource<'_>,
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    if items.len() <= 3 {
        return nodes.combine_balanced(items);
    }
    let members: Vec<usize> = (0..items.len()).collect();
    bisect_members(&members, items, item_vars, source, nodes)
}

fn split_by(subset: &[usize], mut to_right: impl FnMut(usize) -> bool) -> (Vec<usize>, Vec<usize>) {
    let mut left = Vec::new();
    let mut right = Vec::new();
    for (position, &member) in subset.iter().enumerate() {
        if to_right(position) {
            right.push(member);
        } else {
            left.push(member);
        }
    }
    (left, right)
}

/// [`binarize_hypergraph`] over the items `members` names, each side of
/// a split keeping the order it had in `members`.
fn bisect_members(
    members: &[usize],
    items: &[VtreeIdx],
    item_vars: &[&[u32]],
    source: &mut HyperedgeSource<'_>,
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    let balanced = |nodes: &mut VtreeArena| nodes.balanced_over(members, &|_, &m| items[m]);
    if members.len() <= 3 {
        return balanced(nodes);
    }

    let Some(part) = source.bisect_items(members, item_vars) else {
        return balanced(nodes);
    };
    let (left, right) = split_by(members, |position| part[position] != 0);

    // Fallback if partition is degenerate
    if left.is_empty() || right.is_empty() {
        return balanced(nodes);
    }

    let l = bisect_members(&left, items, item_vars, source, nodes);
    let r = bisect_members(&right, items, item_vars, source, nodes);

    nodes.internal(l, r)
}

/// O(1) subtree bag-vertex membership index for valid tree decompositions
/// (those satisfying the running intersection property on the non-empty pruned
/// tree).
///
/// For any non-empty bag `c` and variable `u < num_vars`, `u` appears in some
/// non-empty bag in `c`'s subtree if and only if `u` is in bag `c` itself or
/// the shallowest non-empty bag containing `u` (`top_bag[u]`) lies in `c`'s
/// DFS interval `[tin[c], tout[c]]`. This replaces per-bag `FxHashSet` unions
/// across the whole decomposition with one linear pass and O(1) array lookups.
pub(super) struct SubtreeBagIndex<'a> {
    td: &'a TreeDecomposition,
    tin: Vec<u32>,
    tout: Vec<u32>,
    /// `tin[top_bag[v]]` for each `v < num_vars`, or `u32::MAX` when `v`
    /// appears in no non-empty bag.
    top_tin: Vec<u32>,
    /// Reusable dense stamp array for O(1) `v in bag[c]` checks.
    in_bag: Vec<u32>,
    stamp: u32,
}

impl<'a> SubtreeBagIndex<'a> {
    /// Build the index over the non-empty subtree of `td` (bags with at least
    /// one assigned variable in their subtree). Returns `None` if any variable's
    /// non-empty bags are disconnected (only possible on an unvalidated
    /// user-supplied decomposition), so the caller can fall back to explicit
    /// `FxHashSet` unions.
    pub(super) fn try_build(
        td: &'a TreeDecomposition,
        order: &[usize],
        parent_td: &[Option<usize>],
        component_roots: &[usize],
        vars_at: &[Vec<u32>],
        num_vars: u32,
    ) -> Option<Self> {
        let n = td.bags().len();
        let nv = num_vars as usize;
        let adj = td.adjacency();

        let mut has_subtree = vec![false; n];
        for &t in order.iter().rev() {
            if !vars_at[t].is_empty() {
                has_subtree[t] = true;
            }
            if has_subtree[t]
                && let Some(p) = parent_td[t]
            {
                has_subtree[p] = true;
            }
        }

        // Verify running intersection on the upward-closed non-empty forest and
        // record each variable's unique shallowest non-empty bag `top_bag[v]`.
        let mut top_bag = vec![usize::MAX; nv];
        let mut parent_stamp = vec![0u32; nv];
        for &cr in component_roots {
            if !has_subtree[cr] {
                continue;
            }
            for &v in td.bags()[cr].vertices() {
                let vi = v as usize;
                if vi < nv {
                    if top_bag[vi] != usize::MAX && top_bag[vi] != cr {
                        return None;
                    }
                    top_bag[vi] = cr;
                }
            }
        }
        for &p in order {
            if !has_subtree[p] {
                continue;
            }
            let p_mark = (p + 1) as u32;
            for &v in td.bags()[p].vertices() {
                let vi = v as usize;
                if vi < nv {
                    parent_stamp[vi] = p_mark;
                }
            }
            for &c in &adj[p] {
                if Some(c) == parent_td[p] || !has_subtree[c] {
                    continue;
                }
                for &v in td.bags()[c].vertices() {
                    let vi = v as usize;
                    if vi < nv && parent_stamp[vi] != p_mark {
                        if top_bag[vi] != usize::MAX && top_bag[vi] != c {
                            return None;
                        }
                        top_bag[vi] = c;
                    }
                }
            }
        }

        // Iterative DFS Euler tour over the non-empty pruned forest.
        let mut tin = vec![0u32; n];
        let mut tout = vec![0u32; n];
        let mut timer = 0u32;
        let mut stack: Vec<(usize, usize)> = Vec::new();
        for &cr in component_roots {
            if !has_subtree[cr] {
                continue;
            }
            tin[cr] = timer;
            timer += 1;
            stack.push((cr, 0));
            while let Some((u, idx)) = stack.last_mut() {
                let u = *u;
                let nbrs = &adj[u];
                if *idx < nbrs.len() {
                    let nb = nbrs[*idx];
                    *idx += 1;
                    if Some(nb) != parent_td[u] && has_subtree[nb] {
                        tin[nb] = timer;
                        timer += 1;
                        stack.push((nb, 0));
                    }
                } else {
                    tout[u] = timer - 1;
                    stack.pop();
                }
            }
        }

        let top_tin: Vec<u32> = top_bag
            .into_iter()
            .map(|b| if b == usize::MAX { u32::MAX } else { tin[b] })
            .collect();

        // Reuse `parent_stamp` zeroed as our `in_bag` scratch.
        parent_stamp.fill(0);
        Some(Self {
            td,
            tin,
            tout,
            top_tin,
            in_bag: parent_stamp,
            stamp: 0,
        })
    }

    fn mark_bag(&mut self, bag: usize) -> (u32, u32, u32) {
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.in_bag.fill(0);
            self.stamp = 1;
        }
        let cur = self.stamp;
        let nv = self.in_bag.len();
        for &w in self.td.bags()[bag].vertices() {
            let wi = w as usize;
            if wi < nv {
                self.in_bag[wi] = cur;
            }
        }
        (cur, self.tin[bag], self.tout[bag])
    }

    #[inline]
    fn contains(&self, v: usize, cur: u32, c_in: u32, c_out: u32) -> bool {
        if v >= self.in_bag.len() {
            return false;
        }
        let tt = self.top_tin[v];
        self.in_bag[v] == cur || (tt >= c_in && tt <= c_out)
    }
}

/// Edge-aligned binarization using [`SubtreeBagIndex`] (zero per-bag
/// `FxHashSet` unions).
pub(super) fn binarize_edge_aligned_indexed(
    child_items: &[VtreeIdx],
    child_bags: &[usize],
    leaf_items: &[VtreeIdx],
    leaf_vars: &[u32],
    primal_adj: &[Vec<u32>],
    index: &mut SubtreeBagIndex<'_>,
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    debug_assert_eq!(child_items.len(), child_bags.len());
    debug_assert_eq!(leaf_items.len(), leaf_vars.len());

    let k = child_items.len();
    let m = leaf_items.len();
    if k == 0 {
        return nodes.combine_balanced(leaf_items);
    }
    if k == 1 {
        if m == 0 {
            return child_items[0];
        }
        let leaves = nodes.combine_balanced(leaf_items);
        return nodes.internal(leaves, child_items[0]);
    }
    let (using, aff) =
        leaf_child_usage_and_affinity_indexed(child_bags, leaf_vars, primal_adj, index);
    binarize_edge_aligned_with_tables(child_items, leaf_items, &using, &aff, nodes)
}

/// Edge-aligned binarization of one TD node's children subtrees and its
/// bag-local variable leaves — see [`super::Binarization::Edge`] for the
/// algorithm.
///
/// Fallback path when [`SubtreeBagIndex::try_build`] declines an unvalidated
/// decomposition whose variable bags are disconnected.
pub(super) fn binarize_edge_aligned(
    child_items: &[VtreeIdx],
    child_sets: &[FxHashSet<u32>],
    leaf_items: &[VtreeIdx],
    leaf_vars: &[u32],
    primal_adj: &[Vec<u32>],
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    debug_assert_eq!(child_items.len(), child_sets.len());
    debug_assert_eq!(leaf_items.len(), leaf_vars.len());

    let k = child_items.len();
    let m = leaf_items.len();
    if k == 0 {
        return nodes.combine_balanced(leaf_items);
    }
    if k == 1 {
        if m == 0 {
            return child_items[0];
        }
        let leaves = nodes.combine_balanced(leaf_items);
        return nodes.internal(leaves, child_items[0]);
    }
    let (using, aff) = leaf_child_usage_and_affinity(child_sets, leaf_vars, primal_adj);
    binarize_edge_aligned_with_tables(child_items, leaf_items, &using, &aff, nodes)
}

fn binarize_edge_aligned_with_tables(
    child_items: &[VtreeIdx],
    leaf_items: &[VtreeIdx],
    using: &[Vec<usize>],
    aff: &[Vec<u32>],
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    let k = child_items.len();
    let m = leaf_items.len();

    // Pairwise "shared local variable" weight between children — the objective
    // the edge-aligned bisection minimises across each cut — listed per child
    // for the pairs that share any, so a bag with many children that share
    // nothing costs nothing here.
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for u in using {
        for a in 0..u.len() {
            for b in (a + 1)..u.len() {
                pairs.push((u[a], u[b]));
                pairs.push((u[b], u[a]));
            }
        }
    }
    pairs.sort_unstable();
    let mut shared: Vec<Vec<(usize, u32)>> = vec![Vec::new(); k];
    for &(a, b) in &pairs {
        match shared[a].last_mut() {
            Some((last, w)) if *last == b => *w += 1,
            _ => shared[a].push((b, 1)),
        }
    }

    let all_children: Vec<usize> = (0..k).collect();
    let all_leaves: Vec<usize> = (0..m).collect();
    let ctx = EdgeAlignCtx {
        child_items,
        leaf_items,
        using,
        aff,
        shared: &shared,
    };
    build_edge_aligned(&all_children, &all_leaves, &ctx, nodes)
}

fn leaf_child_usage_and_affinity_indexed(
    child_bags: &[usize],
    leaf_vars: &[u32],
    primal_adj: &[Vec<u32>],
    index: &mut SubtreeBagIndex<'_>,
) -> (Vec<Vec<usize>>, Vec<Vec<u32>>) {
    let k = child_bags.len();
    let m = leaf_vars.len();
    if m == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut using: Vec<Vec<usize>> = vec![Vec::new(); m];
    for (i, &c) in child_bags.iter().enumerate() {
        let (cur, c_in, c_out) = index.mark_bag(c);
        for (j, &v) in leaf_vars.iter().enumerate() {
            if index.contains(v as usize, cur, c_in, c_out) {
                using[j].push(i);
            }
        }
    }
    let mut aff: Vec<Vec<u32>> = vec![Vec::new(); m];
    let interior: Vec<usize> = (0..m).filter(|&j| using[j].is_empty()).collect();
    if !interior.is_empty() {
        for &j in &interior {
            aff[j] = vec![0u32; k];
        }
        for (i, &c) in child_bags.iter().enumerate() {
            let (cur, c_in, c_out) = index.mark_bag(c);
            for &j in &interior {
                let nbrs = primal_adj
                    .get(leaf_vars[j] as usize)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut count = 0u32;
                for &u in nbrs {
                    if index.contains(u as usize, cur, c_in, c_out) {
                        count += 1;
                    }
                }
                aff[j][i] = count;
            }
        }
    }
    (using, aff)
}

/// For each local leaf: the children (indices) that contain it, and — only for
/// interior leaves (`using[j].is_empty()`) — a per-child clause-partner
/// affinity score (`|primal_neighbours ∩ child_set|`). `using[j]` drives
/// separator lifting; `aff[j][i]` drives interior routing.
fn leaf_child_usage_and_affinity(
    child_sets: &[FxHashSet<u32>],
    leaf_vars: &[u32],
    primal_adj: &[Vec<u32>],
) -> (Vec<Vec<usize>>, Vec<Vec<u32>>) {
    let k = child_sets.len();
    let m = leaf_vars.len();
    let mut using: Vec<Vec<usize>> = vec![Vec::new(); m];
    let mut aff: Vec<Vec<u32>> = vec![Vec::new(); m];
    for (j, &v) in leaf_vars.iter().enumerate() {
        for (i, set) in child_sets.iter().enumerate() {
            if set.contains(&v) {
                using[j].push(i);
            }
        }
        // Leaves referenced by at least one child are always routed by
        // `using[j]` (lifted to the cut or sent to the unique side using them);
        // `build_edge_aligned` never reads `aff[j]` for them.
        if using[j].is_empty() {
            let nbrs = primal_adj
                .get(v as usize)
                .map(|s| s.as_slice())
                .unwrap_or(&[]);
            let mut row = Vec::with_capacity(k);
            for set in child_sets {
                let count = if set.len().saturating_mul(4) < nbrs.len() {
                    set.iter()
                        .filter(|&u| nbrs.binary_search(u).is_ok())
                        .count()
                } else {
                    nbrs.iter().filter(|&&u| set.contains(&u)).count()
                };
                row.push(count as u32);
            }
            aff[j] = row;
        }
    }
    (using, aff)
}

fn binarize_leaf_set(sel: &[usize], leaf_items: &[VtreeIdx], nodes: &mut VtreeArena) -> VtreeIdx {
    nodes.balanced_over(sel, &|_, &j| leaf_items[j])
}

/// Bisect a child subset into `(left, right)` minimising shared-variable cut
/// weight. Falls back to a balanced index split when the subset has no shared
/// structure.
fn bisect_children(subset: &[usize], shared: &[Vec<(usize, u32)>]) -> (Vec<usize>, Vec<usize>) {
    let in_right = greedy_gain_bisect(subset, shared);
    let (left, right) = split_by(subset, |p| in_right[p]);
    // Degenerate guard: never return an empty side (would drop a subtree).
    if left.is_empty() || right.is_empty() {
        let mid = subset.len() / 2;
        return (subset[..mid].to_vec(), subset[mid..].to_vec());
    }
    (left, right)
}

/// Everything the edge-aligned recursion reads but never varies: the subtrees
/// it draws from, which children use each leaf's variable, and the two weight
/// tables that route leaves and cut children. Only the two subsets and the node
/// arena change from call to call.
struct EdgeAlignCtx<'a> {
    child_items: &'a [VtreeIdx],
    leaf_items: &'a [VtreeIdx],
    using: &'a [Vec<usize>],
    aff: &'a [Vec<u32>],
    shared: &'a [Vec<(usize, u32)>],
}

/// Recursive edge-aligned build over a subset of children + the local leaves
/// routed to that subset.
fn build_edge_aligned(
    child_subset: &[usize],
    leaf_subset: &[usize],
    ctx: &EdgeAlignCtx<'_>,
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    if child_subset.is_empty() {
        // Only leaves remain (all interior to this node).
        return binarize_leaf_set(leaf_subset, ctx.leaf_items, nodes);
    }
    if child_subset.len() == 1 {
        let c = child_subset[0];
        if leaf_subset.is_empty() {
            return ctx.child_items[c];
        }
        // Leaves routed here use only this child (or are interior) — attach
        // them adjacent to the child subtree.
        let leaves = binarize_leaf_set(leaf_subset, ctx.leaf_items, nodes);
        return nodes.internal(leaves, ctx.child_items[c]);
    }

    let (left_c, right_c) = bisect_children(child_subset, ctx.shared);

    let mut left_leaves = Vec::new();
    let mut right_leaves = Vec::new();
    let mut boundary = Vec::new();
    for &j in leaf_subset {
        // Both sides keep the ascending order of `child_subset`.
        let uses = |side: &[usize]| ctx.using[j].iter().any(|i| side.binary_search(i).is_ok());
        let uses_left = uses(&left_c);
        let uses_right = uses(&right_c);
        if uses_left && uses_right {
            // Straddles the cut — lift to this (lowest shared) ancestor.
            boundary.push(j);
        } else if uses_left {
            left_leaves.push(j);
        } else if uses_right {
            right_leaves.push(j);
        } else {
            // Interior leaf: route toward the side with more clause partners.
            let ls: u32 = left_c.iter().map(|&i| ctx.aff[j][i]).sum();
            let rs: u32 = right_c.iter().map(|&i| ctx.aff[j][i]).sum();
            if rs > ls {
                right_leaves.push(j);
            } else {
                left_leaves.push(j);
            }
        }
    }

    let l = build_edge_aligned(&left_c, &left_leaves, ctx, nodes);
    let r = build_edge_aligned(&right_c, &right_leaves, ctx, nodes);
    let mut node = nodes.internal(l, r);
    // Place boundary (straddling) leaves as a chain of ancestors above the cut.
    for &j in &boundary {
        node = nodes.internal(ctx.leaf_items[j], node);
    }
    node
}
