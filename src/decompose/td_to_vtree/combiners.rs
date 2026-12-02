//! Binarization: turn one bag's already-built child subtrees plus its local
//! variable leaves into a single binary vtree subtree.
//!
//! The last step of each bag's conversion in `algo`, picked by
//! [`super::Binarization`]. The two combiners here are the ones that read the
//! CNF: a multilevel hypergraph bisection with clauses as hyperedges, and the
//! edge-aligned combiner that cuts children by shared local variables and lifts
//! each shared variable to the lowest ancestor of exactly the branches using
//! it. The third binarization is [`VtreeArena::combine_balanced`], which reads
//! no clause.
//!
//! Every combiner consumes each item exactly once: an item dropped on a
//! degenerate split is a variable missing from the finished vtree, which is
//! what the balanced and midpoint fallbacks exist to prevent. Nodes are
//! appended to the caller's arena with `parent` left `None`, and the return
//! value names the new subtree's root.

use crate::cnf::CnfFormula;
use crate::decompose::BisectionMemo;
use crate::vtree::{VtreeArena, VtreeIdx};
use rustc_hash::FxHashSet;

/// Where the hypergraph combiner reads its clauses from, kept for a whole
/// reading: the formula, the clauses each variable occurs in, and a table of
/// which item covers each variable that one call fills and clears again.
///
/// A bag's items cover only the variables below it, so the clauses that can
/// join two of its items are the ones those variables occur in. Reading them
/// through the occurrence lists rather than the whole formula is what keeps a
/// deep bag's call proportional to its own subtree.
pub(super) struct HyperedgeSource<'a> {
    formula: &'a CnfFormula,
    /// Clause indices each variable occurs in, ascending.
    occurrences: &'a [Vec<u32>],
    /// The item covering each variable, `u32::MAX` for one no item covers.
    /// Every entry is `u32::MAX` between calls.
    var_to_item: Vec<u32>,
    /// The clauses one call reads, gathered from the occurrence lists.
    clauses: Vec<u32>,
    /// Where bisections are kept between calls, when the conversion has a memo.
    bisections: Option<&'a BisectionMemo>,
}

impl<'a> HyperedgeSource<'a> {
    /// A source over `formula`, whose occurrence lists `occurrences` are,
    /// keeping its bisections in `bisections` when there is one.
    pub(super) fn new(
        formula: &'a CnfFormula,
        occurrences: &'a [Vec<u32>],
        bisections: Option<&'a BisectionMemo>,
    ) -> Self {
        HyperedgeSource {
            formula,
            occurrences,
            var_to_item: vec![u32::MAX; formula.num_vars() as usize],
            clauses: Vec::new(),
            bisections,
        }
    }

    /// The balanced bisection of `hyperedges` over `num_vertices` items, from
    /// the memo when there is one.
    fn bisect(&self, num_vertices: usize, hyperedges: Vec<Vec<u32>>, effort_scale: f64) -> Vec<u8> {
        let dials = super::super::BisectDials {
            imbalance: super::super::IMBALANCE_BALANCED,
            base_seed: 0,
            deadline: None,
        };
        match self.bisections {
            Some(memo) => memo.bisect(num_vertices, hyperedges, dials, effort_scale),
            None => super::super::multilevel_hg_bisect::multilevel_hg_bisect(
                num_vertices,
                &hyperedges,
                None,
                dials,
                effort_scale,
            ),
        }
        .expect("internally built hypergraph bisection input is valid")
    }

    /// The hyperedges joining the items `members` names, as positions in
    /// `members`: one per clause, in clause order, holding the sorted positions
    /// of the items its variables sit in, kept when it holds at least two.
    ///
    /// A variable listed by two items lands on the later one; the callers pass
    /// disjoint sets, so that does not arise.
    pub(super) fn hyperedges(
        &mut self,
        members: &[usize],
        item_vars: &[Vec<u32>],
    ) -> Vec<Vec<u32>> {
        let covered = |v: u32| (v as usize) < self.occurrences.len();
        let mut occurring = 0usize;
        for (position, &member) in members.iter().enumerate() {
            for &v in item_vars[member].iter().filter(|&&v| covered(v)) {
                self.var_to_item[v as usize] = position as u32;
                occurring += self.occurrences[v as usize].len();
            }
        }
        // The clauses to read, in ascending order. Gathering and sorting the
        // occurrences costs more than a pass over the formula once they are a
        // large share of it, and the pass reads every clause they would.
        let all_clauses = self.formula.clauses().len();
        self.clauses.clear();
        if occurring.saturating_mul(4) >= all_clauses {
            self.clauses.extend(0..all_clauses as u32);
        } else {
            for &member in members {
                for &v in item_vars[member].iter().filter(|&&v| covered(v)) {
                    self.clauses
                        .extend_from_slice(&self.occurrences[v as usize]);
                }
            }
            self.clauses.sort_unstable();
            self.clauses.dedup();
        }
        let mut hyperedges: Vec<Vec<u32>> = Vec::new();
        for &c in &self.clauses {
            let mut pins: Vec<u32> = Vec::new();
            for lit in &self.formula.clauses()[c as usize].literals {
                let v = lit.var.idx();
                if v < self.var_to_item.len() && self.var_to_item[v] != u32::MAX {
                    let item = self.var_to_item[v];
                    if !pins.contains(&item) {
                        pins.push(item);
                    }
                }
            }
            if pins.len() >= 2 {
                pins.sort_unstable();
                hyperedges.push(pins);
            }
        }
        for &member in members {
            for &v in item_vars[member].iter().filter(|&&v| covered(v)) {
                self.var_to_item[v as usize] = u32::MAX;
            }
        }
        hyperedges
    }
}

/// The clauses each variable of `formula` occurs in, ascending, indexed by
/// variable. A clause naming a variable twice is listed once for it.
pub(super) fn clause_occurrences(formula: &CnfFormula) -> Vec<Vec<u32>> {
    let mut occurrences: Vec<Vec<u32>> = vec![Vec::new(); formula.num_vars() as usize];
    for (c, clause) in formula.clauses().iter().enumerate() {
        for lit in &clause.literals {
            if let Some(list) = occurrences.get_mut(lit.var.idx())
                && list.last() != Some(&(c as u32))
            {
                list.push(c as u32);
            }
        }
    }
    occurrences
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
/// items become hyperedges for the multilevel partitioner. Falls back to
/// [`VtreeArena::combine_balanced`] for 3 or fewer items, a length-mismatched
/// `item_vars`, or no hyperedges. `effort_scale` is the bisector's
/// construction-effort multiplier (see [`crate::budget::vtree_effort_scale`]).
pub(super) fn combine_hypergraph_bisect(
    items: &[VtreeIdx],
    item_vars: &[Vec<u32>],
    source: &mut HyperedgeSource<'_>,
    effort_scale: f64,
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    if item_vars.len() != items.len() {
        return nodes.combine_balanced(items);
    }
    let members: Vec<usize> = (0..items.len()).collect();
    bisect_members(&members, items, item_vars, source, effort_scale, nodes)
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

/// [`combine_hypergraph_bisect`] over the items `members` names, each side of
/// a split keeping the order it had in `members`.
fn bisect_members(
    members: &[usize],
    items: &[VtreeIdx],
    item_vars: &[Vec<u32>],
    source: &mut HyperedgeSource<'_>,
    effort_scale: f64,
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    let balanced = |nodes: &mut VtreeArena| {
        let these: Vec<VtreeIdx> = members.iter().map(|&m| items[m]).collect();
        nodes.combine_balanced(&these)
    };
    if members.len() <= 3 {
        return balanced(nodes);
    }

    let hyperedges = source.hyperedges(members, item_vars);
    if hyperedges.is_empty() {
        return balanced(nodes);
    }

    let part = source.bisect(members.len(), hyperedges, effort_scale);
    let (left, right) = split_by(members, |position| part[position] != 0);

    // Fallback if partition is degenerate
    if left.is_empty() || right.is_empty() {
        return balanced(nodes);
    }

    let l = bisect_members(&left, items, item_vars, source, effort_scale, nodes);
    let r = bisect_members(&right, items, item_vars, source, effort_scale, nodes);

    nodes.internal(l, r)
}

/// Edge-aligned faithful combine of one TD node's children subtrees and its
/// bag-local variable leaves — see [`super::Binarization::Edge`] for the
/// algorithm.
///
/// `child_items[i]` is the already-built vtree subtree for the i-th TD child and
/// `child_sets[i]` contains the variables appearing in that TD child's bags,
/// including variables whose leaves were assigned to an ancestor. `leaf_items[j]`
/// is the vtree leaf for local variable `leaf_vars[j]` (a variable assigned to
/// THIS TD node). `primal_adj[v]` is the primal-graph neighbour list of variable
/// `v` (empty for variables with no recorded neighbours), used to route interior
/// leaves toward the child subtree holding most of their clause partners.
///
/// Deterministic: all ordering is by the caller's (deterministic) item order and
/// by ascending index on ties.
pub(super) fn combine_edge_aligned(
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
    let (using, aff) = leaf_child_usage_and_affinity(child_sets, leaf_vars, primal_adj);

    // Pairwise "shared local variable" weight between children — the objective
    // the edge-aligned bisection minimises across each cut — listed per child
    // for the pairs that share any, so a bag with many children that share
    // nothing costs nothing here.
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for u in &using {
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
        using: &using,
        aff: &aff,
        shared: &shared,
    };
    build_edge_aligned(&all_children, &all_leaves, &ctx, nodes)
}

/// For each local leaf: the children (indices) that contain it, and a
/// per-child clause-partner affinity score (`|primal_neighbours ∩ child_set|`).
/// `using[j]` drives separator lifting; `aff[j][i]` drives interior routing.
fn leaf_child_usage_and_affinity(
    child_sets: &[FxHashSet<u32>],
    leaf_vars: &[u32],
    primal_adj: &[Vec<u32>],
) -> (Vec<Vec<usize>>, Vec<Vec<u32>>) {
    let k = child_sets.len();
    let m = leaf_vars.len();
    let mut using: Vec<Vec<usize>> = vec![Vec::new(); m];
    let mut aff: Vec<Vec<u32>> = vec![vec![0u32; k]; m];
    for (j, &v) in leaf_vars.iter().enumerate() {
        for (i, set) in child_sets.iter().enumerate() {
            if set.contains(&v) {
                using[j].push(i);
            }
        }
        let nbrs = primal_adj
            .get(v as usize)
            .map(|s| s.as_slice())
            .unwrap_or(&[]);
        for (i, set) in child_sets.iter().enumerate() {
            aff[j][i] = nbrs.iter().filter(|&&u| set.contains(&u)).count() as u32;
        }
    }
    (using, aff)
}

fn combine_leaf_set(sel: &[usize], leaf_items: &[VtreeIdx], nodes: &mut VtreeArena) -> VtreeIdx {
    let items: Vec<VtreeIdx> = sel.iter().map(|&j| leaf_items[j]).collect();
    nodes.combine_balanced(&items)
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
        return combine_leaf_set(leaf_subset, ctx.leaf_items, nodes);
    }
    if child_subset.len() == 1 {
        let c = child_subset[0];
        if leaf_subset.is_empty() {
            return ctx.child_items[c];
        }
        // Leaves routed here use only this child (or are interior) — attach
        // them adjacent to the child subtree.
        let leaves = combine_leaf_set(leaf_subset, ctx.leaf_items, nodes);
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
