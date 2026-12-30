//! The tree-decomposition → vtree conversion itself: root each component of the
//! decomposition, assign every variable to exactly one bag, then build the
//! vtree bottom-up over the bags in reverse BFS order, handing each bag's
//! already-built child subtrees and its local leaves to a binarization.
//!
//! Every construction in this crate that starts from a decomposition ends up
//! here; the search in `search` drives it once per reading. The tree comes back
//! paired with the [`BagMetadata`] of the same run.
//!
//! One variable, one bag, one leaf. A variable occurring in several bags is
//! assigned to a single one, so a bag's assigned-variable set and its bag-vertex
//! set are different things — separator-aware binarizations need the second,
//! which is why it is tracked separately. Variables in no bag at all become top-level
//! leaves beside the component roots.

use std::cell::OnceCell;

use rustc_hash::FxHashSet;

use crate::cnf::CnfFormula;
use crate::vtree::{VarId, Vtree, VtreeArena, VtreeIdx};

use super::super::TreeDecomposition;
use super::super::td_parse::{clause_occurrences, primal_adjacency};
use super::binarize::{
    HyperedgeSource, SubtreeBagIndex, binarize_edge_aligned, binarize_edge_aligned_indexed,
    binarize_hypergraph,
};
use super::meta::BagMetadata;
use super::reading::{Binarization, FixedReading, Place, RootPick};
use super::search::ConversionMemo;

/// What is being converted, as opposed to how: the decomposition, the variable
/// space it is converted into, and the formula behind it when the caller has
/// one.
///
/// These three are fixed for a whole conversion — a search that reads one
/// decomposition a dozen ways varies only the reading, and carrying the fixed
/// part as one value is what makes that visible at each of its call sites.
#[derive(Clone, Copy)]
pub(crate) struct ConversionInput<'a> {
    /// The decomposition to convert.
    pub td: &'a TreeDecomposition,
    /// The variable space of the vtree to build: its leaves cover
    /// `1..=num_vars`, vertex `u` of the decomposition being variable
    /// `VarId::from_idx(u)`.
    pub num_vars: u32,
    /// The formula the decomposition describes, when the caller still holds it.
    /// `None` leaves the clause-aware heuristics nothing to order by, and they
    /// fall back to the plain balanced binarization.
    pub formula: Option<&'a CnfFormula>,
}

/// A search's immutable input, together with the shared formula memo when
/// available and local fallbacks for readings whose formula or variable count
/// differs from the memo's.
pub(super) struct Converter<'a> {
    pub(super) input: ConversionInput<'a>,
    /// Shared formula-level caches (primal adjacency, clause occurrences,
    /// hypergraph bisections).
    memo: Option<&'a ConversionMemo<'a>>,
    /// Fallback primal adjacency when `memo` is absent or for another formula /
    /// variable count.
    primal_adj: OnceCell<Vec<Vec<u32>>>,
    /// Fallback occurrence lists when `memo` is absent or for another formula.
    occurrences: OnceCell<Vec<Vec<u32>>>,
}

impl<'a> Converter<'a> {
    pub(super) fn new(input: ConversionInput<'a>, memo: Option<&'a ConversionMemo<'a>>) -> Self {
        Self {
            input,
            memo,
            primal_adj: OnceCell::new(),
            occurrences: OnceCell::new(),
        }
    }

    fn primal_adj(&self, formula: &CnfFormula) -> &[Vec<u32>] {
        if let Some(adj) = self
            .memo
            .and_then(|memo| memo.primal_adj(formula, self.input.num_vars))
        {
            return adj;
        }
        self.primal_adj
            .get_or_init(|| primal_adjacency(formula, self.input.num_vars))
            .as_slice()
    }

    fn occurrences(&self, formula: &CnfFormula) -> &[Vec<u32>] {
        if let Some(occ) = self.memo.and_then(|memo| memo.occurrences(formula)) {
            return occ;
        }
        self.occurrences
            .get_or_init(|| clause_occurrences(formula))
            .as_slice()
    }

    /// Build one reading together with the metadata of its bag assignment.
    pub(super) fn build(&self, reading: FixedReading) -> (Vtree, BagMetadata) {
        let ConversionInput {
            td,
            num_vars,
            formula,
        } = self.input;
        let primal_adj = formula
            .filter(|_| reading.place == Place::Deep || reading.binarize == Binarization::Edge)
            .map(|f| self.primal_adj(f));
        let n = td.bags().len();

        // `chosen.chain(0..n)`: the named root(s) go first and claim their
        // component; 0..n then supplies a root for every component they didn't
        // reach.
        let chosen = root_bags(td, reading.root);
        let forest = td
            .rooted_forest(chosen.iter().copied())
            .expect("conversion roots are bag indices");
        let order = forest.order();
        let parent_td = forest.parents();
        let depth = forest.depths();
        let component_roots = forest.component_roots();

        let var_bag = assign_var_bags(td, num_vars, order, depth, reading.place, primal_adj);

        // Bag assignment is final here — build the TD metadata from the very arrays
        // the conversion just produced (no second assignment pass anywhere).
        let meta = BagMetadata::from_assignment(num_vars, &var_bag, order, n, td.treewidth());

        // vars_at[t] = variables assigned to TD node t.
        let mut vars_at: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut in_any_bag = vec![false; num_vars as usize];
        for v in 0..num_vars as usize {
            if var_bag[v] != usize::MAX {
                vars_at[var_bag[v]].push(v as u32);
                in_any_bag[v] = true;
            }
        }

        // --- Step 2: build the vtree bottom-up ---------------------------------
        let mut nodes = VtreeArena::new();
        let td_vtree_idx = self.build_bag_subtrees(
            order,
            parent_td,
            component_roots,
            &vars_at,
            reading.binarize,
            primal_adj,
            &mut nodes,
        );

        let top_items = collect_top_items(component_roots, &td_vtree_idx, &in_any_bag, &mut nodes);
        let root = nodes.combine_balanced(&top_items);
        (Vtree::covering(nodes.into_nodes(), root, num_vars), meta)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_bag_subtrees(
        &self,
        order: &[usize],
        parent_td: &[Option<usize>],
        component_roots: &[usize],
        vars_at: &[Vec<u32>],
        binarize: Binarization,
        primal_adj: Option<&[Vec<u32>]>,
        nodes: &mut VtreeArena,
    ) -> Vec<Option<VtreeIdx>> {
        let ConversionInput {
            td,
            num_vars,
            formula,
        } = self.input;
        let mut hyperedge_source: Option<HyperedgeSource<'_>> = None;
        let n = td.bags().len();
        let mut td_vtree_idx: Vec<Option<VtreeIdx>> = vec![None; n];
        // Only the hypergraph binarization reads assigned-variable lists.
        let track_assigned_vars = binarize == Binarization::Hypergraph && formula.is_some();
        let mut td_vars = if track_assigned_vars {
            vec![Vec::new(); n]
        } else {
            Vec::new()
        };
        // Subtree bag-vertex membership for [`Binarization::Edge`]: prefer the
        // O(1) DFS-interval index when running intersection holds (all valid
        // decompositions), falling back to explicit per-bag `FxHashSet` unions
        // only for unvalidated decompositions with disconnected variable bags.
        let need_bag_vars = binarize == Binarization::Edge && formula.is_some();
        let mut bag_index = if need_bag_vars {
            SubtreeBagIndex::try_build(td, order, parent_td, component_roots, vars_at, num_vars)
        } else {
            None
        };
        let track_bag_sets = need_bag_vars && bag_index.is_none();
        let mut td_bag_vars = if track_bag_sets {
            vec![FxHashSet::default(); n]
        } else {
            Vec::new()
        };

        let mut child_items: Vec<VtreeIdx> = Vec::new();
        let mut child_bags: Vec<usize> = Vec::new();
        let mut child_var_sets: Vec<Vec<u32>> = Vec::new();
        let mut child_bag_var_sets: Vec<FxHashSet<u32>> = Vec::new();
        let mut var_items: Vec<VtreeIdx> = Vec::new();

        for &t in order.iter().rev() {
            child_items.clear();
            child_bags.clear();
            child_var_sets.clear();
            child_bag_var_sets.clear();
            collect_child_subtrees(
                &td.adjacency()[t],
                parent_td[t],
                &td_vtree_idx,
                &mut td_vars,
                &mut td_bag_vars,
                &mut child_items,
                &mut child_bags,
                &mut child_var_sets,
                &mut child_bag_var_sets,
            );

            var_items.clear();
            var_items.extend(
                vars_at[t]
                    .iter()
                    .map(|&v| nodes.leaf(VarId::from_idx(v as usize))),
            );

            let total_items = child_items.len() + var_items.len();
            td_vtree_idx[t] = (total_items > 0).then(|| match binarize {
                Binarization::Hypergraph if total_items > 3 => {
                    if let Some((f, memo)) = formula.zip(self.memo) {
                        let source = hyperedge_source.get_or_insert_with(|| {
                            HyperedgeSource::new(f, self.occurrences(f), &memo.bisections)
                        });
                        let mut items = Vec::with_capacity(total_items);
                        items.extend_from_slice(&child_items);
                        items.extend_from_slice(&var_items);
                        let mut item_vars: Vec<&[u32]> = Vec::with_capacity(total_items);
                        item_vars.extend(child_var_sets.iter().map(Vec::as_slice));
                        item_vars.extend(vars_at[t].iter().map(std::slice::from_ref));
                        debug_assert_eq!(
                            item_vars.len(),
                            items.len(),
                            "item_vars len {} != items len {} (children={}, vars={})",
                            item_vars.len(),
                            items.len(),
                            child_items.len(),
                            vars_at[t].len()
                        );
                        binarize_hypergraph(&items, &item_vars, source, nodes)
                    } else {
                        combine_balanced_pair(&child_items, &var_items, nodes)
                    }
                }
                Binarization::Edge => {
                    if let Some(edge_primal_adj) = primal_adj {
                        if let Some(index) = bag_index.as_mut() {
                            binarize_edge_aligned_indexed(
                                &child_items,
                                &child_bags,
                                &var_items,
                                &vars_at[t],
                                edge_primal_adj,
                                index,
                                nodes,
                            )
                        } else {
                            binarize_edge_aligned(
                                &child_items,
                                &child_bag_var_sets,
                                &var_items,
                                &vars_at[t],
                                edge_primal_adj,
                                nodes,
                            )
                        }
                    } else {
                        combine_balanced_pair(&child_items, &var_items, nodes)
                    }
                }
                _ => combine_balanced_pair(&child_items, &var_items, nodes),
            });

            if parent_td[t].is_some() && td_vtree_idx[t].is_some() {
                if track_assigned_vars {
                    td_vars[t] = merge_assigned_vars(&mut child_var_sets, &vars_at[t]);
                }
                if track_bag_sets {
                    td_bag_vars[t] = union_bag_vertices(
                        &mut child_bag_var_sets,
                        td.bags()[t].vertices(),
                        num_vars,
                    );
                }
            }
        }
        td_vtree_idx
    }
}

/// Top-level vtree roots: one per TD component, then the isolated variables.
fn collect_top_items(
    component_roots: &[usize],
    td_vtree_idx: &[Option<VtreeIdx>],
    in_any_bag: &[bool],
    nodes: &mut VtreeArena,
) -> Vec<VtreeIdx> {
    let mut top_items: Vec<VtreeIdx> = Vec::new();
    for &cr in component_roots {
        if let Some(root_idx) = td_vtree_idx[cr] {
            top_items.push(root_idx);
        }
    }
    for (v, &bagged) in in_any_bag.iter().enumerate() {
        if !bagged {
            let idx = nodes.leaf(VarId::from_idx(v));
            top_items.push(idx);
        }
    }
    assert!(!top_items.is_empty(), "td_to_vtree: no variables found");
    top_items
}

#[allow(clippy::too_many_arguments)]
fn collect_child_subtrees(
    neighbours: &[usize],
    parent: Option<usize>,
    td_vtree_idx: &[Option<VtreeIdx>],
    td_vars: &mut [Vec<u32>],
    td_bag_vars: &mut [FxHashSet<u32>],
    child_items: &mut Vec<VtreeIdx>,
    child_bags: &mut Vec<usize>,
    child_var_sets: &mut Vec<Vec<u32>>,
    child_bag_var_sets: &mut Vec<FxHashSet<u32>>,
) {
    for &nb in neighbours {
        if Some(nb) != parent
            && let Some(child_idx) = td_vtree_idx[nb]
        {
            child_items.push(child_idx);
            child_bags.push(nb);
            if !td_vars.is_empty() {
                child_var_sets.push(std::mem::take(&mut td_vars[nb]));
            }
            if !td_bag_vars.is_empty() {
                child_bag_var_sets.push(std::mem::take(&mut td_bag_vars[nb]));
            }
        }
    }
}

/// Merge child assigned-variable lists with this bag's local variables,
/// reusing the largest child allocation (small-to-large). Variable order inside
/// a subtree list never affects hypergraph binarization, which marks a dense
/// table and sorts gathered clause indices.
fn merge_assigned_vars(child_var_sets: &mut Vec<Vec<u32>>, vars_here: &[u32]) -> Vec<u32> {
    let largest = child_var_sets
        .iter()
        .enumerate()
        .max_by_key(|(_, vars)| vars.len())
        .map(|(index, _)| index);
    let mut all_vars = largest
        .map(|index| child_var_sets.swap_remove(index))
        .unwrap_or_default();
    let extra: usize = child_var_sets.iter().map(Vec::len).sum::<usize>() + vars_here.len();
    all_vars.reserve(extra);
    for child_vars in child_var_sets.drain(..) {
        all_vars.extend_from_slice(&child_vars);
    }
    all_vars.extend_from_slice(vars_here);
    all_vars
}

fn union_bag_vertices(
    child_bag_var_sets: &mut Vec<FxHashSet<u32>>,
    bag_vertices: &[u32],
    num_vars: u32,
) -> FxHashSet<u32> {
    // Child memberships have been read. Reuse the largest allocation;
    // set iteration order never determines a binarization decision.
    let largest = child_bag_var_sets
        .iter()
        .enumerate()
        .max_by_key(|(_, vars)| vars.len())
        .map(|(index, _)| index);
    let mut bag_union = largest
        .map(|index| child_bag_var_sets.swap_remove(index))
        .unwrap_or_default();
    for child_vars in child_bag_var_sets.drain(..) {
        bag_union.extend(child_vars);
    }
    bag_union.extend(bag_vertices.iter().copied().filter(|&v| v < num_vars));
    bag_union
}

/// Balanced combine over `first` followed by `second`, avoiding heap allocation
/// when either side is empty or the combined count is at most three.
fn combine_balanced_pair(
    first: &[VtreeIdx],
    second: &[VtreeIdx],
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    if first.is_empty() {
        return nodes.combine_balanced(second);
    }
    if second.is_empty() {
        return nodes.combine_balanced(first);
    }
    let total = first.len() + second.len();
    if total <= 3 {
        let mut stack = [first[0]; 3];
        stack[..first.len()].copy_from_slice(first);
        stack[first.len()..total].copy_from_slice(second);
        return nodes.combine_balanced(&stack[..total]);
    }
    let mut items = Vec::with_capacity(total);
    items.extend_from_slice(first);
    items.extend_from_slice(second);
    nodes.combine_balanced(&items)
}

/// The bag each component of `td` is rooted at, as `root` asks for it: the one
/// bag it names, or one per component chosen by its strategy.
///
/// Also what the search reads to tell two root strategies apart before spending
/// a build on each.
pub(super) fn root_bags(td: &TreeDecomposition, root: RootPick) -> Vec<usize> {
    // Lowest-index bag of each component, in component-discovery order.
    let first = || {
        td.rooted_forest(0..td.bags().len())
            .expect("all generated roots are bag indices")
            .component_roots()
            .to_vec()
    };
    match root {
        RootPick::Leaf(bag) => vec![bag],
        RootPick::First => first(),
        RootPick::Centroid => centroids(td),
    }
}

const DEPTH_UNSEEN: u8 = 0;
const DEPTH_UNIQUE: u8 = 1;
const DEPTH_TIED: u8 = 2;
const DEPTH_CROSSED: u8 = 3;

/// The bag each variable is assigned to, `usize::MAX` for one no bag holds.
///
/// Exactly one bag per variable, which is what makes the subtree variable sets
/// the build then accumulates disjoint. `order` and `depth` come from the
/// rooted forest; `primal_adj` breaks ties by clause co-occurrence where it can.
fn assign_var_bags(
    td: &TreeDecomposition,
    num_vars: u32,
    order: &[usize],
    depth: &[usize],
    place: Place,
    primal_adj: Option<&[Vec<u32>]>,
) -> Vec<usize> {
    let nv = num_vars as usize;
    let mut var_bag = vec![usize::MAX; nv];
    match place {
        Place::Deep => {
            // Pass 1: BFS order is shallowest-first, so the last write wins and
            // each variable lands in its deepest bag. Track which variables
            // appear in more than one bag at that depth so Pass 2 skips the rest.
            let mut var_max_depth = vec![0usize; nv];
            let mut depth_state = vec![DEPTH_UNSEEN; nv];
            let mut any_tied = false;
            for &bag_idx in order {
                let d = depth[bag_idx];
                for &v in td.bags()[bag_idx].vertices() {
                    let vi = v as usize;
                    if vi < nv {
                        let prev_bag = var_bag[vi];
                        match depth_state[vi] {
                            DEPTH_UNSEEN => {
                                var_max_depth[vi] = d;
                                depth_state[vi] = DEPTH_UNIQUE;
                            }
                            DEPTH_CROSSED => {
                                var_max_depth[vi] = d;
                            }
                            _ if d > var_max_depth[vi] => {
                                var_max_depth[vi] = d;
                                depth_state[vi] = DEPTH_UNIQUE;
                            }
                            _ if d < var_max_depth[vi] => {
                                // Only possible if a variable spans disconnected
                                // components in a user-supplied TD; stay sticky
                                // so Pass 2 still scores it conservatively.
                                var_max_depth[vi] = d;
                                depth_state[vi] = DEPTH_CROSSED;
                                any_tied = true;
                            }
                            _ if prev_bag != bag_idx => {
                                depth_state[vi] = DEPTH_TIED;
                                any_tied = true;
                            }
                            _ => {}
                        }
                        var_bag[vi] = bag_idx;
                    }
                }
            }
            // Pass 2 (co-occurrence tie-break): among equal-depth bags, prefer
            // the one sharing the most clauses with the variable.
            if any_tied && let Some(primal_adj) = primal_adj {
                apply_cooc_tiebreak(
                    &BagWalk { td, order, depth },
                    primal_adj,
                    num_vars,
                    &mut var_bag,
                    &var_max_depth,
                    &depth_state,
                );
            }
        }
        Place::Shallow => {
            for (bag_idx, bag) in td.bags().iter().enumerate() {
                for &v in bag.vertices() {
                    let vi = v as usize;
                    if vi < nv {
                        let cur = var_bag[vi];
                        if cur == usize::MAX || depth[bag_idx] < depth[cur] {
                            var_bag[vi] = bag_idx;
                        }
                    }
                }
            }
        }
    }
    var_bag
}

/// The centroid of each component of `td`, in the order of its lowest-index
/// bag: the bag whose removal leaves the smallest largest part, the first in
/// breadth-first order from that lowest-index bag on a tie.
///
/// One walk of the whole forest: a walk per component would cost a pass over
/// every bag each, which on a decomposition of many small components is
/// quadratic.
pub(super) fn centroids(td: &TreeDecomposition) -> Vec<usize> {
    let adj = td.adjacency();
    let forest = td
        .rooted_forest(0..adj.len())
        .expect("all generated roots are bag indices");
    let parent = forest.parents();
    let mut subtree_size = vec![1usize; adj.len()];
    for &t in forest.order().iter().rev() {
        if let Some(parent) = parent[t] {
            let child_size = subtree_size[t];
            subtree_size[parent] += child_size;
        }
    }
    // The walk lists each component whole, starting at its root.
    let mut centroids = Vec::with_capacity(forest.component_roots().len());
    let mut rest = forest.order();
    while let Some(&start) = rest.first() {
        let component_size = subtree_size[start];
        let (order, after) = rest.split_at(component_size);
        rest = after;
        let mut best_node = start;
        let mut best_max = component_size;
        if component_size > 2 {
            for &t in order {
                let mut max_part = component_size - subtree_size[t]; // "upward" partition
                for &nb in &adj[t] {
                    // Every neighbour of a walked bag was walked with it, so a
                    // bag other than the parent is a child.
                    if Some(nb) != parent[t] {
                        max_part = max_part.max(subtree_size[nb]);
                    }
                }
                if max_part < best_max {
                    best_max = max_part;
                    best_node = t;
                }
            }
        }
        centroids.push(best_node);
    }
    centroids
}

/// A tree decomposition together with the BFS walk over its bags: the visit
/// order, and the depth the walk reached each bag at.
struct BagWalk<'a> {
    td: &'a TreeDecomposition,
    order: &'a [usize],
    depth: &'a [usize],
}

/// Co-occurrence tiebreak pass: for each variable tied at its maximum depth,
/// re-assign it to whichever equal-depth bag holds the most of its primal-graph
/// neighbours.
fn apply_cooc_tiebreak(
    walk: &BagWalk<'_>,
    primal_adj: &[Vec<u32>],
    num_vars: u32,
    var_bag: &mut [usize],
    var_max_depth: &[usize],
    depth_state: &[u8],
) {
    let nv = num_vars as usize;

    // Scoring scratch: per-variable best in-bag co-occurrence count.
    let mut best_score_u: Vec<u32> = vec![0u32; nv];
    // Bool array marking which variables are in the current bag.
    let mut in_bag = vec![false; nv];

    for &bag_idx in walk.order {
        let d = walk.depth[bag_idx];
        let verts = walk.td.bags()[bag_idx].vertices();
        let has_tied = verts.iter().any(|&v| {
            let vi = v as usize;
            vi < nv && depth_state[vi] >= DEPTH_TIED && d == var_max_depth[vi]
        });
        if !has_tied {
            continue;
        }
        for &v in verts {
            let vi = v as usize;
            if vi < nv {
                in_bag[vi] = true;
            }
        }
        for &v in verts {
            let vi = v as usize;
            if vi < nv && depth_state[vi] >= DEPTH_TIED && d == var_max_depth[vi] {
                let score: u32 = primal_adj[vi]
                    .iter()
                    .filter(|&&u| in_bag[u as usize])
                    .count() as u32;
                // ">=" keeps BFS-last behavior on exact ties (last-write wins).
                if score >= best_score_u[vi] {
                    best_score_u[vi] = score;
                    var_bag[vi] = bag_idx;
                }
            }
        }
        for &v in verts {
            let vi = v as usize;
            if vi < nv {
                in_bag[vi] = false;
            }
        }
    }
}
