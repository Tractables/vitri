//! The per-node tables every score is a reduction of.
//!
//! One pass over the (vtree, formula) pair produces a vector indexed by vtree
//! node: which clauses meet at each node, how wide its context is inside and
//! out, how many clauses cross it, what its subtree holds. [`super`] reduces
//! them to the cost, [`super::tables`] answers a ranker's feature by node from
//! the same tables, and neither builds a table of its own.

use crate::cnf::CnfFormula;
use crate::vtree::{VarId, Vtree, VtreeIdx};

/// Sentinel in [`Layout::clause_lca`] for a clause with no literals.
const NO_LCA: u32 = u32::MAX;

/// Maximum number of directed primal-graph edges cached by [`FormulaIndex`].
/// Above this cap (formulas with very wide clauses), [`OutsideIndex::Occurrences`]
/// keeps memory linear in total literal count.
const PRIMAL_EDGE_CAP: usize = 4_000_000;

/// Formula-side adjacency index for [`outside_context_tables`].
enum OutsideIndex {
    /// Deduplicated primal-graph neighbours per variable, stored flat.
    Primal {
        starts: Vec<u32>,
        neighbors: Vec<u32>,
    },
    /// Flat unsigned clause-occurrence CSR over clauses with at least two literals.
    Occurrences { starts: Vec<u32>, clauses: Vec<u32> },
}

impl OutsideIndex {
    /// Flat unsigned occurrence CSR for one-shot calls, reading clauses directly.
    fn occurrences_from_formula(formula: &CnfFormula, n_vars: usize) -> Self {
        let clauses = formula.clauses();
        let mut starts = vec![0u32; n_vars + 1];
        for clause in clauses {
            if clause.literals.len() < 2 {
                continue;
            }
            for lit in &clause.literals {
                let vi = lit.var.idx();
                if vi < n_vars {
                    starts[vi + 1] += 1;
                }
            }
        }
        let mut sum = 0u32;
        for slot in &mut starts {
            sum += *slot;
            *slot = sum;
        }
        let mut flat = vec![0u32; sum as usize];
        let mut write = starts[..n_vars].to_vec();
        for (ci, clause) in clauses.iter().enumerate() {
            if clause.literals.len() < 2 {
                continue;
            }
            let ci_u32 = ci as u32;
            for lit in &clause.literals {
                let vi = lit.var.idx();
                if vi < n_vars {
                    let pos = &mut write[vi];
                    flat[*pos as usize] = ci_u32;
                    *pos += 1;
                }
            }
        }
        OutsideIndex::Occurrences {
            starts,
            clauses: flat,
        }
    }
}

/// Formula-only indices cached across repeated scorings of one formula.
///
/// Flattens clause variable lists into one contiguous slice (avoiding per-clause
/// pointer chasing during layout, context-width and crossing scans) and caches
/// the primal-neighbour or unsigned occurrence CSR for [`outside_context_tables`].
pub(crate) struct FormulaIndex {
    clause_starts: Vec<u32>,
    clause_vars: Vec<VarId>,
    outside: OutsideIndex,
}

impl FormulaIndex {
    pub(crate) fn new(formula: &CnfFormula) -> Self {
        let clauses = formula.clauses();
        let total_lits: usize = clauses.iter().map(|c| c.literals.len()).sum();
        let mut clause_starts = Vec::with_capacity(clauses.len() + 1);
        let mut clause_vars = Vec::with_capacity(total_lits);
        clause_starts.push(0u32);
        let mut var_limit = 0usize;
        for clause in clauses {
            if clause.literals.len() >= 2 {
                for lit in &clause.literals {
                    var_limit = var_limit.max(lit.var.idx() + 1);
                    clause_vars.push(lit.var);
                }
            } else {
                for lit in &clause.literals {
                    clause_vars.push(lit.var);
                }
            }
            clause_starts.push(clause_vars.len() as u32);
        }

        let mut occ_starts = vec![0u32; var_limit + 1];
        for ci in 0..clauses.len() {
            let s = clause_starts[ci] as usize;
            let e = clause_starts[ci + 1] as usize;
            if e - s < 2 {
                continue;
            }
            for &var in &clause_vars[s..e] {
                occ_starts[var.idx() + 1] += 1;
            }
        }
        let mut sum = 0u32;
        for slot in &mut occ_starts {
            sum += *slot;
            *slot = sum;
        }
        let mut occ_clauses = vec![0u32; sum as usize];
        let mut write = occ_starts[..var_limit].to_vec();
        for ci in 0..clauses.len() {
            let s = clause_starts[ci] as usize;
            let e = clause_starts[ci + 1] as usize;
            if e - s < 2 {
                continue;
            }
            let ci_u32 = ci as u32;
            for &var in &clause_vars[s..e] {
                let pos = &mut write[var.idx()];
                occ_clauses[*pos as usize] = ci_u32;
                *pos += 1;
            }
        }

        let mut primal_starts = Vec::with_capacity(var_limit + 1);
        primal_starts.push(0u32);
        let mut neighbors: Vec<u32> = Vec::new();
        let mut seen = vec![u32::MAX; var_limit];
        let mut within_cap = true;
        'build: for v in 0..var_limit {
            let v_u32 = v as u32;
            seen[v] = v_u32;
            let os = occ_starts[v] as usize;
            let oe = occ_starts[v + 1] as usize;
            for &ci in &occ_clauses[os..oe] {
                let cs = clause_starts[ci as usize] as usize;
                let ce = clause_starts[ci as usize + 1] as usize;
                for &var in &clause_vars[cs..ce] {
                    let u = var.idx();
                    if seen[u] != v_u32 {
                        seen[u] = v_u32;
                        neighbors.push(u as u32);
                        if neighbors.len() > PRIMAL_EDGE_CAP {
                            within_cap = false;
                            break 'build;
                        }
                    }
                }
            }
            primal_starts.push(neighbors.len() as u32);
        }
        let outside = if within_cap {
            OutsideIndex::Primal {
                starts: primal_starts,
                neighbors,
            }
        } else {
            OutsideIndex::Occurrences {
                starts: occ_starts,
                clauses: occ_clauses,
            }
        };

        FormulaIndex {
            clause_starts,
            clause_vars,
            outside,
        }
    }

    #[inline]
    fn num_clauses(&self) -> usize {
        self.clause_starts.len() - 1
    }

    #[inline]
    fn clause_vars(&self, ci: usize) -> &[VarId] {
        let s = self.clause_starts[ci] as usize;
        let e = self.clause_starts[ci + 1] as usize;
        &self.clause_vars[s..e]
    }
}

/// What every table below reads before it reads a clause: where each node's
/// subtree lies in a preorder numbering of the tree, flat parent/sibling links,
/// and the node where each clause's variables meet (the LCA of its literals' leaves).
///
/// Built once per (vtree, formula) pair and handed to every table a score
/// reads, so each clause's meeting point is found once rather than once per
/// table.
pub(crate) struct Layout {
    /// Each node's preorder number.
    entry: Vec<u32>,
    /// One past the largest preorder number in each node's subtree: node `t`
    /// holds the node numbered `at` exactly when `entry[t] <= at < exit[t]`.
    exit: Vec<u32>,
    /// `(parent, sibling)` node indices per node; `(u32::MAX, u32::MAX)` at the root.
    parent_sibling: Vec<(u32, u32)>,
    /// Each clause's meeting point, by clause index; [`NO_LCA`] for a clause with
    /// no literals, which meets nowhere.
    clause_lca: Vec<u32>,
}

impl Layout {
    pub(crate) fn new(vtree: &Vtree, formula: &CnfFormula) -> Layout {
        Self::new_with_index(vtree, formula, None)
    }

    pub(super) fn new_with_index(
        vtree: &Vtree,
        formula: &CnfFormula,
        index: Option<&FormulaIndex>,
    ) -> Layout {
        let (entry, exit, parent_sibling) = subtree_geometry(vtree);
        let clause_lca = match index {
            Some(idx) => (0..idx.num_clauses())
                .map(|ci| {
                    meeting_point_vars(
                        vtree,
                        &entry,
                        &exit,
                        &parent_sibling,
                        idx.clause_vars(ci).iter().copied(),
                    )
                })
                .collect(),
            None => formula
                .clauses()
                .iter()
                .map(|clause| {
                    meeting_point_vars(
                        vtree,
                        &entry,
                        &exit,
                        &parent_sibling,
                        clause.literals.iter().map(|lit| lit.var),
                    )
                })
                .collect(),
        };
        Layout {
            entry,
            exit,
            parent_sibling,
            clause_lca,
        }
    }

    /// Each node's preorder number and the end of its subtree's range, as
    /// [`subtree_geometry`] returns them.
    pub(super) fn intervals(&self) -> (&[u32], &[u32]) {
        (&self.entry, &self.exit)
    }

    /// Call `f` with the meeting point of each non-empty clause, in clause
    /// order.
    ///
    /// The one scan every clause table below is a reduction of. A clause with
    /// no literals meets nowhere and is skipped, so the clauses reported here
    /// are the non-empty ones, in the order the formula lists them.
    fn for_each_clause_lca(&self, mut f: impl FnMut(usize, VtreeIdx)) {
        for (clause_idx, &lca) in self.clause_lca.iter().enumerate() {
            if lca != NO_LCA {
                f(clause_idx, VtreeIdx(lca));
            }
        }
    }

    /// The clause load per node: how many non-empty clauses meet there.
    pub(super) fn loads(&self, vtree: &Vtree) -> Vec<u32> {
        let mut clause_at = vec![0u32; vtree.num_nodes()];
        self.for_each_clause_lca(|_, lca| clause_at[lca.idx()] += 1);
        clause_at
    }

    /// The clauses meeting at each node, by clause index in formula order.
    /// When `filter` is `Some((clause_at, want))`, only nodes marked true in
    /// `want` are populated, each pre-sized from `clause_at`.
    pub(super) fn members(
        &self,
        vtree: &Vtree,
        filter: Option<(&[u32], &[bool])>,
    ) -> Vec<Vec<usize>> {
        match filter {
            Some((clause_at, want)) => {
                let mut clauses_at: Vec<Vec<usize>> = (0..vtree.num_nodes())
                    .map(|i| {
                        if want[i] {
                            Vec::with_capacity(clause_at[i] as usize)
                        } else {
                            Vec::new()
                        }
                    })
                    .collect();
                self.for_each_clause_lca(|clause_idx, lca| {
                    let i = lca.idx();
                    if want[i] {
                        clauses_at[i].push(clause_idx);
                    }
                });
                clauses_at
            }
            None => {
                let mut clauses_at = vec![Vec::new(); vtree.num_nodes()];
                self.for_each_clause_lca(|clause_idx, lca| {
                    clauses_at[lca.idx()].push(clause_idx);
                });
                clauses_at
            }
        }
    }
}

/// The node where a clause's variables meet; [`NO_LCA`] for the empty clause.
///
/// The leaves of a set meet where the first of them in preorder first reaches
/// the last, so this is one walk up from the first leaf, testing each node's
/// interval against the last.
#[inline]
fn meeting_point_vars(
    vtree: &Vtree,
    entry: &[u32],
    exit: &[u32],
    parent_sibling: &[(u32, u32)],
    vars: impl Iterator<Item = VarId>,
) -> u32 {
    let mut leaves = vars.map(|var| vtree.leaf_of(var).idx());
    let Some(first) = leaves.next() else {
        return NO_LCA;
    };
    let first_at = entry[first];
    let (mut low, mut low_at, mut high) = (first, first_at, first_at);
    for leaf in leaves {
        let at = entry[leaf];
        if at < low_at {
            low = leaf;
            low_at = at;
        }
        if at > high {
            high = at;
        }
    }
    let mut node = low;
    while exit[node] <= high {
        node = parent_sibling[node].0 as usize;
    }
    node as u32
}

/// For each non-empty clause, increment the count at the vtree node where the
/// clause's variables meet. Returns a vector of length `vtree.num_nodes()` with
/// clause counts per node.
///
/// A node's "clause load" is this count: the two names are the same number, one
/// from the scoring vocabulary and one from the picture `--dot` draws.
pub(crate) fn clause_lca_counts(vtree: &Vtree, formula: &CnfFormula) -> Vec<u32> {
    Layout::new(vtree, formula).loads(vtree)
}

/// The clause load per node together with the node each non-empty clause
/// landed on, in clause order.
///
/// For a caller that has to go back from an overloaded node to the clauses
/// sitting on it, which the counts alone cannot answer.
pub(crate) fn clause_lca_nodes(vtree: &Vtree, formula: &CnfFormula) -> (Vec<VtreeIdx>, Vec<u32>) {
    let layout = Layout::new(vtree, formula);
    let mut per_clause = Vec::with_capacity(formula.clauses().len());
    let mut clause_at = vec![0u32; vtree.num_nodes()];
    layout.for_each_clause_lca(|_, lca| {
        per_clause.push(lca);
        clause_at[lca.idx()] += 1;
    });
    (per_clause, clause_at)
}

/// Shallowest (closest-to-root) clause-LCA per variable; `None` = the var never
/// crosses a node boundary (only appears in unit/empty clauses). Shared by the
/// all-var and `keep`-restricted context-width metrics — the crossing structure
/// is identical; only the per-node accumulation differs.
pub(super) fn clause_high_lca(
    vtree: &Vtree,
    formula: &CnfFormula,
    layout: &Layout,
    index: Option<&FormulaIndex>,
) -> Vec<Option<VtreeIdx>> {
    let n_vars = vtree.num_vars() as usize;
    let mut high_lca: Vec<Option<VtreeIdx>> = vec![None; n_vars];
    // `high_pos[vi]` stores `topo_pos(lca) + 1`, or `0` when `high_lca[vi]` is `None`,
    // avoiding a second `vtree.topo_pos` lookup per literal.
    let mut high_pos = vec![0u32; n_vars];
    match index {
        Some(idx) => {
            for (ci, &lca_raw) in layout.clause_lca.iter().enumerate() {
                let vars = idx.clause_vars(ci);
                if vars.len() < 2 {
                    continue;
                }
                debug_assert_ne!(lca_raw, NO_LCA);
                let lca = VtreeIdx(lca_raw);
                let lpos = vtree.topo_pos(lca) + 1;
                for &var in vars {
                    let vi = var.idx();
                    if lpos > high_pos[vi] {
                        high_pos[vi] = lpos;
                        high_lca[vi] = Some(lca);
                    }
                }
            }
        }
        None => {
            for (clause, &lca_raw) in formula.clauses().iter().zip(&layout.clause_lca) {
                if clause.literals.len() < 2 {
                    continue; // unit/empty clause crosses no node boundary
                }
                debug_assert_ne!(lca_raw, NO_LCA);
                let lca = VtreeIdx(lca_raw);
                let lpos = vtree.topo_pos(lca) + 1;
                for lit in &clause.literals {
                    let vi = lit.var.idx();
                    if lpos > high_pos[vi] {
                        high_pos[vi] = lpos;
                        high_lca[vi] = Some(lca);
                    }
                }
            }
        }
    }
    high_lca
}

/// The context-width walk over a `high_lca` table the caller already has, which
/// is what lets `VtreeScores::compute` count both widths off ONE shared table.
///
/// Accumulated via a tree difference array in one bottom-up pass: each variable
/// with shallowest clause-LCA `l` strictly above its leaf adds `+1` at its leaf
/// and `-1` at `l`, then leaves are cleared to zero because a leaf has no
/// strict descendants crossing out of it.
pub(super) fn context_width_from_high_lca(
    vtree: &Vtree,
    high_lca: &[Option<VtreeIdx>],
    show: Option<&crate::cnf::ShowMask>,
) -> Vec<u32> {
    let mut ctx = vec![0u32; vtree.num_nodes()];
    let mut any = false;
    for (vi, &lca) in high_lca.iter().enumerate() {
        if let Some(mask) = show
            && !mask.as_slice().get(vi).copied().unwrap_or(false)
        {
            continue;
        }
        if let Some(l) = lca {
            let leaf = vtree.leaf_of(VarId::from_idx(vi));
            if l == leaf {
                continue;
            }
            ctx[leaf.idx()] = ctx[leaf.idx()].wrapping_add(1);
            ctx[l.idx()] = ctx[l.idx()].wrapping_sub(1);
            any = true;
        }
    }
    if any {
        for t in vtree.bottomup() {
            if !vtree.node(t).is_leaf() {
                let (left, right) = vtree.children(t);
                ctx[t.idx()] = ctx[t.idx()]
                    .wrapping_add(ctx[left.idx()])
                    .wrapping_add(ctx[right.idx()]);
            }
        }
        for (leaf, _) in vtree.leaf_bottomup() {
            ctx[leaf.idx()] = 0;
        }
    }

    ctx
}

/// Context width per vtree node: the number of *distinct* variables in
/// `subtree(t)` that also appear in a clause crossing `t`'s boundary (a clause
/// whose LCA is a strict ancestor of `t`) — the inside end of the separator at
/// `t`. Unlike the `clause_load_*` metrics (which only count clauses bucketed
/// at their LCA), this measures how many variables leak across each split.
/// `2^ctx[t]` is not a bound on the diagram at `t` (a single inside variable
/// under the clauses `a ∨ c` and `¬a ∨ d` already has three subfunctions), and
/// the peak alone is a rough predictor of compile size; [`super::vtree_cost`]
/// reads it together with the outside end.
///
/// A variable `v` crosses node `t` iff `t` lies strictly between `leaf(v)` and
/// the *shallowest* clause-LCA among clauses containing `v` (shallowest = the
/// widest-spanning clause, so it gives the longest crossing segment). We find
/// that shallowest LCA per variable (closest to root = largest `topo_pos`),
/// then accumulate each segment in one bottom-up pass.
///
/// Returns the per-node context-width array, length `vtree.num_nodes()`.
/// Cost: O(|clause literals| + |vtree nodes|).
///
/// `show` restricts the count to the shown variables, which is the binding cost
/// under PROJECTED counting: a hidden variable crossing a cut is ∃-forgotten
/// when its scope completes, collapsing that part of the frontier, whereas a
/// shown variable persists to the root. So a vtree whose wide cuts are dominated
/// by hidden variables compiles cheaply under ∃-forget even though its all-var
/// peak is large — and conversely a low all-var peak can hide a show-heavy
/// separator that blows up. The crossing structure is computed over ALL clauses
/// either way; only the per-node accumulation is filtered.
pub(crate) fn vtree_context_width_per_node(
    vtree: &Vtree,
    formula: &CnfFormula,
    show: Option<&crate::cnf::ShowMask>,
) -> Vec<u32> {
    let layout = Layout::new(vtree, formula);
    let high_lca = clause_high_lca(vtree, formula, &layout, None);
    context_width_from_high_lca(vtree, &high_lca, show)
}

/// Outside context width per vtree node: the number of *distinct* variables
/// OUTSIDE `subtree(t)` that share a clause with a variable inside it — the
/// outside end of the same clauses [`vtree_context_width_per_node`] counts the
/// inside end of. The subfunctions the compiler can form at `t` are indexed by
/// an assignment to these variables.
///
pub(super) struct OutsideContextTables {
    pub(super) widths: Vec<u32>,
    pub(super) sibling_overlap: Vec<u32>,
}

/// Outside-context width per node, and each node's overlap with its sibling.
///
/// Per variable `v`: every node that contains a clause-mate of `v` but not `v`
/// itself, which is every node strictly below `lca(v, u)` on the path up from
/// `leaf(u)`, for each mate `u`. A single stamp per variable marks only nodes
/// where `v` is outside, so it both stops the next mate's walk at an already
/// counted node and lets a parent detect when `v` is outside both children; a
/// walk also ends at the first node containing `v`, which the subtree intervals
/// answer without touching `v`'s own path to the root.
///
/// Both arrays have length `vtree.num_nodes()`. A leaf's width counts the
/// mates of its own variable.
pub(super) fn outside_context_tables(
    vtree: &Vtree,
    formula: &CnfFormula,
    layout: &Layout,
    index: Option<&FormulaIndex>,
) -> OutsideContextTables {
    let nn = vtree.num_nodes();
    let mut ctx_out = vec![0u32; nn];
    let mut sibling_overlap = vec![0u32; nn];
    // `stamp[t] == v` marks node `t` as counted as outside for variable `v`:
    // the next mate to reach it stops there, and a sibling check against the
    // same stamp counts variables outside both children of a parent.
    let mut stamp: Vec<u32> = vec![u32::MAX; nn];
    let entry = &layout.entry;
    let exit = &layout.exit;
    let ps = &layout.parent_sibling;

    let mark_mate_path = |leaf_i: usize,
                          v_id: u32,
                          at: u32,
                          stamp: &mut [u32],
                          ctx_out: &mut [u32],
                          sibling_overlap: &mut [u32]| {
        stamp[leaf_i] = v_id;
        ctx_out[leaf_i] += 1;
        let (p, sib) = ps[leaf_i];
        if stamp[sib as usize] == v_id {
            sibling_overlap[p as usize] += 1;
        }
        let mut i = p as usize;
        while stamp[i] != v_id && !(entry[i] <= at && at < exit[i]) {
            stamp[i] = v_id;
            ctx_out[i] += 1;
            let (p, sib) = ps[i];
            if stamp[sib as usize] == v_id {
                sibling_overlap[p as usize] += 1;
            }
            i = p as usize;
        }
    };

    match index {
        Some(idx) => match &idx.outside {
            OutsideIndex::Primal { starts, neighbors } => {
                for v in 0..starts.len().saturating_sub(1) {
                    let s = starts[v] as usize;
                    let e = starts[v + 1] as usize;
                    if s == e {
                        continue;
                    }
                    let v_id = v as u32;
                    let at = entry[vtree.leaf_of(VarId::from_idx(v)).idx()];
                    for &u in &neighbors[s..e] {
                        let leaf_i = vtree.leaf_of(VarId::from_idx(u as usize)).idx();
                        mark_mate_path(
                            leaf_i,
                            v_id,
                            at,
                            &mut stamp,
                            &mut ctx_out,
                            &mut sibling_overlap,
                        );
                    }
                }
            }
            OutsideIndex::Occurrences { starts, clauses } => {
                for v in 0..starts.len().saturating_sub(1) {
                    let s = starts[v] as usize;
                    let e = starts[v + 1] as usize;
                    if s == e {
                        continue;
                    }
                    let v_id = v as u32;
                    let at = entry[vtree.leaf_of(VarId::from_idx(v)).idx()];
                    for &ci in &clauses[s..e] {
                        for &var in idx.clause_vars(ci as usize) {
                            if var.idx() == v {
                                continue;
                            }
                            let leaf_i = vtree.leaf_of(var).idx();
                            if stamp[leaf_i] == v_id {
                                continue;
                            }
                            mark_mate_path(
                                leaf_i,
                                v_id,
                                at,
                                &mut stamp,
                                &mut ctx_out,
                                &mut sibling_overlap,
                            );
                        }
                    }
                }
            }
        },
        None => {
            let n_vars = vtree.num_vars() as usize;
            let OutsideIndex::Occurrences { starts, clauses } =
                OutsideIndex::occurrences_from_formula(formula, n_vars)
            else {
                unreachable!("occurrences_from_formula always returns Occurrences");
            };
            let formula_clauses = formula.clauses();
            for v in 0..n_vars {
                let s = starts[v] as usize;
                let e = starts[v + 1] as usize;
                if s == e {
                    continue;
                }
                let v_id = v as u32;
                let at = entry[vtree.leaf_of(VarId::from_idx(v)).idx()];
                for &ci in &clauses[s..e] {
                    for lit in &formula_clauses[ci as usize].literals {
                        if lit.var.idx() == v {
                            continue;
                        }
                        let leaf_i = vtree.leaf_of(lit.var).idx();
                        if stamp[leaf_i] == v_id {
                            continue;
                        }
                        mark_mate_path(
                            leaf_i,
                            v_id,
                            at,
                            &mut stamp,
                            &mut ctx_out,
                            &mut sibling_overlap,
                        );
                    }
                }
            }
        }
    }
    OutsideContextTables {
        widths: ctx_out,
        sibling_overlap,
    }
}

/// Crossing clauses per vtree node: the number of clauses with a variable
/// inside `subtree(t)` and one outside it, i.e. with at least two literals and
/// an LCA strictly above `t`. The third count the separator at `t` can be
/// measured by, beside the two variable counts.
///
/// Binary and ternary clauses accumulate into a tree difference array in O(1)
/// and one short walk respectively; wider clauses stamp their LCA and walk up
/// from each literal's leaf until reaching a node already stamped for that
/// clause.
///
/// Returns the per-node array, length `vtree.num_nodes()`, read off the
/// clause meeting points in `layout`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn add_ternary_crossing(
    vtree: &Vtree,
    entry: &[u32],
    exit: &[u32],
    ps: &[(u32, u32)],
    diff: &mut [u32],
    lca: u32,
    v0: VarId,
    v1: VarId,
    v2: VarId,
) {
    let mut a = vtree.leaf_of(v0).idx();
    let mut b = vtree.leaf_of(v1).idx();
    let mut c = vtree.leaf_of(v2).idx();
    let mut ea = entry[a];
    let mut eb = entry[b];
    let mut ec = entry[c];
    if ea > eb {
        std::mem::swap(&mut a, &mut b);
        std::mem::swap(&mut ea, &mut eb);
    }
    if eb > ec {
        std::mem::swap(&mut b, &mut c);
        std::mem::swap(&mut eb, &mut ec);
        if ea > eb {
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut ea, &mut eb);
        }
    }
    if a == c {
        return;
    }
    let l = lca as usize;
    let (left, _) = vtree.children(VtreeIdx(lca));
    let mid = if eb < exit[left.idx()] {
        let mut cur = a;
        while exit[cur] <= eb {
            cur = ps[cur].0 as usize;
        }
        cur
    } else {
        let mut cur = b;
        while exit[cur] <= ec {
            cur = ps[cur].0 as usize;
        }
        cur
    };
    diff[a] = diff[a].wrapping_add(1);
    diff[b] = diff[b].wrapping_add(1);
    diff[c] = diff[c].wrapping_add(1);
    diff[mid] = diff[mid].wrapping_sub(1);
    diff[l] = diff[l].wrapping_sub(2);
}

pub(super) fn crossing_clauses(
    vtree: &Vtree,
    formula: &CnfFormula,
    layout: &Layout,
    index: Option<&FormulaIndex>,
) -> Vec<u32> {
    let nn = vtree.num_nodes();
    let entry = &layout.entry;
    let exit = &layout.exit;
    let ps = &layout.parent_sibling;
    let mut cross: Vec<u32> = Vec::new();
    let mut diff: Vec<u32> = Vec::new();
    let mut stamp: Vec<u32> = Vec::new();

    match index {
        Some(idx) => {
            for (ci, &lca) in layout.clause_lca.iter().enumerate() {
                let vars = idx.clause_vars(ci);
                match vars.len() {
                    0 | 1 => {}
                    2 => {
                        if diff.is_empty() {
                            diff.resize(nn, 0);
                        }
                        let a = vtree.leaf_of(vars[0]).idx();
                        let b = vtree.leaf_of(vars[1]).idx();
                        diff[a] = diff[a].wrapping_add(1);
                        diff[b] = diff[b].wrapping_add(1);
                        diff[lca as usize] = diff[lca as usize].wrapping_sub(2);
                    }
                    3 => {
                        if diff.is_empty() {
                            diff.resize(nn, 0);
                        }
                        add_ternary_crossing(
                            vtree, entry, exit, ps, &mut diff, lca, vars[0], vars[1], vars[2],
                        );
                    }
                    _ => {
                        if stamp.is_empty() {
                            stamp.resize(nn, u32::MAX);
                            cross.resize(nn, 0);
                        }
                        let ci_u32 = ci as u32;
                        stamp[lca as usize] = ci_u32;
                        for &var in vars {
                            let mut cur = vtree.leaf_of(var).idx();
                            while stamp[cur] != ci_u32 {
                                stamp[cur] = ci_u32;
                                cross[cur] += 1;
                                cur = ps[cur].0 as usize;
                            }
                        }
                    }
                }
            }
        }
        None => {
            for (ci, (clause, &lca)) in formula.clauses().iter().zip(&layout.clause_lca).enumerate()
            {
                let lits = &clause.literals;
                match lits.len() {
                    0 | 1 => {}
                    2 => {
                        if diff.is_empty() {
                            diff.resize(nn, 0);
                        }
                        let a = vtree.leaf_of(lits[0].var).idx();
                        let b = vtree.leaf_of(lits[1].var).idx();
                        diff[a] = diff[a].wrapping_add(1);
                        diff[b] = diff[b].wrapping_add(1);
                        diff[lca as usize] = diff[lca as usize].wrapping_sub(2);
                    }
                    3 => {
                        if diff.is_empty() {
                            diff.resize(nn, 0);
                        }
                        add_ternary_crossing(
                            vtree,
                            entry,
                            exit,
                            ps,
                            &mut diff,
                            lca,
                            lits[0].var,
                            lits[1].var,
                            lits[2].var,
                        );
                    }
                    _ => {
                        if stamp.is_empty() {
                            stamp.resize(nn, u32::MAX);
                            cross.resize(nn, 0);
                        }
                        let ci_u32 = ci as u32;
                        stamp[lca as usize] = ci_u32;
                        for lit in lits {
                            let mut cur = vtree.leaf_of(lit.var).idx();
                            while stamp[cur] != ci_u32 {
                                stamp[cur] = ci_u32;
                                cross[cur] += 1;
                                cur = ps[cur].0 as usize;
                            }
                        }
                    }
                }
            }
        }
    }

    if diff.is_empty() {
        if cross.is_empty() {
            vec![0u32; nn]
        } else {
            cross
        }
    } else if cross.is_empty() {
        for t in vtree.bottomup() {
            if !vtree.node(t).is_leaf() {
                let (left, right) = vtree.children(t);
                diff[t.idx()] = diff[t.idx()]
                    .wrapping_add(diff[left.idx()])
                    .wrapping_add(diff[right.idx()]);
            }
        }
        diff
    } else {
        for t in vtree.bottomup() {
            let i = t.idx();
            if !vtree.node(t).is_leaf() {
                let (left, right) = vtree.children(t);
                diff[i] = diff[i]
                    .wrapping_add(diff[left.idx()])
                    .wrapping_add(diff[right.idx()]);
            }
            cross[i] += diff[i];
        }
        cross
    }
}

/// What lies below each vtree node, over a precomputed clause-LCA count table.
pub(super) struct SubtreeTables {
    /// Clauses bucketed anywhere in the subtree, the node's own load included.
    pub(super) clauses: Vec<u64>,
    /// Leaves in the subtree; 1 at a leaf.
    pub(super) leaves: Vec<u32>,
    /// Edges from the node down to its deepest leaf; 0 at a leaf.
    pub(super) height: Vec<u32>,
}

/// Accumulate [`SubtreeTables`] in one bottom-up pass.
pub(super) fn subtree_tables(vtree: &Vtree, clause_at: &[u32]) -> SubtreeTables {
    let mut clauses = vec![0u64; vtree.num_nodes()];
    let mut leaves = vec![0u32; vtree.num_nodes()];
    let mut height = vec![0u32; vtree.num_nodes()];
    for t in vtree.bottomup() {
        let i = t.idx();
        if vtree.node(t).is_leaf() {
            clauses[i] = u64::from(clause_at[i]);
            leaves[i] = 1;
            continue;
        }
        let (left, right) = vtree.children(t);
        clauses[i] = u64::from(clause_at[i]) + clauses[left.idx()] + clauses[right.idx()];
        leaves[i] = leaves[left.idx()] + leaves[right.idx()];
        height[i] = 1 + height[left.idx()].max(height[right.idx()]);
    }
    SubtreeTables {
        clauses,
        leaves,
        height,
    }
}

/// Edges from the root to each node, indexed by node; the root is 0.
///
/// One top-down pass over the maintained topological order, which visits every
/// parent before its children when read backwards.
pub(super) fn node_depths(vtree: &Vtree) -> Vec<u32> {
    let mut depth = vec![0u32; vtree.num_nodes()];
    for node in vtree.bottomup().rev() {
        if !vtree.node(node).is_leaf() {
            let (left, right) = vtree.children(node);
            depth[left.idx()] = depth[node.idx()] + 1;
            depth[right.idx()] = depth[node.idx()] + 1;
        }
    }
    depth
}

pub(super) fn subtree_geometry(vtree: &Vtree) -> (Vec<u32>, Vec<u32>, Vec<(u32, u32)>) {
    let nn = vtree.num_nodes();
    let mut entry = vec![0u32; nn];
    let mut exit = vec![0u32; nn];
    let mut parent_sibling = vec![(u32::MAX, u32::MAX); nn];
    let mut next = 0u32;
    let mut stack = Vec::with_capacity(nn.min(256));
    stack.push((vtree.root(), false));
    while let Some((node, leaving)) = stack.pop() {
        if leaving {
            exit[node.idx()] = next;
            continue;
        }
        entry[node.idx()] = next;
        next += 1;
        stack.push((node, true));
        if !vtree.node(node).is_leaf() {
            let (left, right) = vtree.children(node);
            parent_sibling[left.idx()] = (node.idx() as u32, right.idx() as u32);
            parent_sibling[right.idx()] = (node.idx() as u32, left.idx() as u32);
            stack.push((right, false));
            stack.push((left, false));
        }
    }
    (entry, exit, parent_sibling)
}

/// What a load table says about the nodes carrying a load.
pub(crate) struct LoadStats {
    /// Mean load over the counted nodes, `0.0` when none is counted.
    pub(crate) mean: f64,
    /// Sample standard deviation of that load, `0.0` below two counted nodes.
    pub(crate) stddev: f64,
    /// How many nodes were counted.
    pub(crate) count: usize,
}

/// Summarize a per-node load table over the loaded nodes `keep` admits.
///
/// A node with no load is never counted: it is a node no clause chose, not a
/// node that carries an unusually light one, so counting it would pull the mean
/// toward zero and report a spread that is mostly the empty tree. `keep` narrows
/// that further for a caller reading only part of the tree.
pub(crate) fn load_stats(loads: &[u32], keep: impl Fn(VtreeIdx) -> bool) -> LoadStats {
    let mut sum: f64 = 0.0;
    let mut sum_sq: f64 = 0.0;
    let mut count: usize = 0;
    for (idx, &load) in loads.iter().enumerate() {
        if load > 0 && keep(VtreeIdx(idx as u32)) {
            sum += load as f64;
            sum_sq += (load as f64) * (load as f64);
            count += 1;
        }
    }

    if count == 0 {
        return LoadStats {
            mean: 0.0,
            stddev: 0.0,
            count: 0,
        };
    }

    let mean = sum / count as f64;
    let stddev = if count == 1 {
        0.0
    } else {
        ((sum_sq - sum * mean) / (count - 1) as f64).max(0.0).sqrt()
    };
    LoadStats {
        mean,
        stddev,
        count,
    }
}

/// Maximum clause load over a precomputed clause-LCA count table: the largest
/// number of clauses whose LCA is any single vtree node.
pub(super) fn max_from_counts(clause_at: &[u32]) -> u32 {
    clause_at.iter().copied().max().unwrap_or(0)
}

/// Standard deviation of clause loads across vtree nodes, over a precomputed
/// clause-LCA count table: for each node, the "clause load" is the number of
/// clauses whose LCA is that node. The canonical arithmetic, so
/// `VtreeScores::compute` and the pin that checks it against a separately
/// spelled-out computation cannot drift apart.
pub(super) fn stddev_from_counts(clause_at: &[u32]) -> f64 {
    load_stats(clause_at, |_| true).stddev
}

impl FormulaIndex {
    /// Cached deduplicated primal-neighbour CSR `(starts, neighbors)` when the
    /// formula stayed within [`PRIMAL_EDGE_CAP`], or `None` when it fell back
    /// to clause occurrences.
    pub(super) fn primal_csr(&self) -> Option<(&[u32], &[u32])> {
        match &self.outside {
            OutsideIndex::Primal { starts, neighbors } => Some((starts, neighbors)),
            OutsideIndex::Occurrences { .. } => None,
        }
    }
}
