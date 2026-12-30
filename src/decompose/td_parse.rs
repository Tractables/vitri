//! The PACE tree-decomposition interchange: the two graph projections of a CNF
//! (primal and incidence) around goatd's graph and decomposition types.
//!
//! Both halves of the bring-your-own-decomposer round trip — build the edges,
//! write them out, run any PACE treewidth solver, read its solution back, and
//! hand the result to [`td_to_vtree`](crate::decompose::td_to_vtree). vitri's
//! goatd-backed constructions reach the conversion through the same types.
//!
//! With the CNF still in hand, convert through
//! [`td_to_vtree_reading`](crate::decompose::td_to_vtree_reading) and pass it:
//! one decomposition names many vtrees, and the formula is what lets the
//! conversion score them and keep the cheapest by
//! [`vtree_cost`](crate::score::vtree_cost) — which is what this crate's own
//! constructions do.
//!
//! # Vertex numbering
//!
//! goatd numbers a graph's vertices from 0, and every `u32` vertex in this
//! module and the constructions built on it is one of those: variable `v` is
//! vertex `v.idx()`, and vertex `u` is `VarId::from_idx(u)`. PACE files write
//! vertices from 1, which goatd shifts on the way in and out, so in a `.gr` or
//! `.td` file vertex `k` is DIMACS variable `k`. A bag's vertex ids are bounded
//! by the count the solution line declares, not by `num_vars`: a decomposition
//! of the incidence graph legitimately carries clause vertices numbered at or
//! above the variable count.

use crate::cnf::CnfFormula;
use crate::error::VitriError;

pub use goatd::{TdBag, TreeDecomposition};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// A clause longer than this contributes nothing to the co-occurrence graph.
/// Its O(k²) pairs are a clique, and a hub clause naming a large share of the
/// formula would drop that clique over everything the short clauses say about
/// which variables belong together — outvoting them wherever the two disagree.
///
/// The force-directed layout caps a clause enumeration of its own at
/// `CO_CLAUSE_CAP` (`decompose::force`) over a different object: the weights of
/// its MST candidate edges, not which pairs a graph has.
pub(super) const COOC_CLAUSE_LEN_CAP: usize = 50;

/// Every unordered pair of `vars`, each once, in `vars` order.
///
/// THE clique enumeration: every co-occurrence relation this crate reads off a
/// clause is this loop over the clause's variables, under whatever cap and
/// filter the reader applies first.
pub(crate) fn for_each_pair(vars: &[u32], mut f: impl FnMut(u32, u32)) {
    for (i, &u) in vars.iter().enumerate() {
        for &v in &vars[(i + 1)..] {
            f(u, v);
        }
    }
}

/// Walk the clause co-occurrence relation of `formula`: `f` is handed each pair
/// of variables sharing a clause, once per clause that holds both.
///
/// THE definition of which pairs [`primal_adjacency`] has. The PACE export
/// ([`build_primal_edges`]) is a different graph and takes every clause's
/// pairs. One class of clause is left out and one class of vertex dropped; a
/// reader that saw either would be reading a different graph than the rest, on
/// the same formula:
///
/// - clauses longer than [`COOC_CLAUSE_LEN_CAP`], for the reason stated there;
/// - vertices at or above `num_vars`, which a decomposition of the incidence
///   graph legitimately carries and which name clauses rather than variables.
fn for_each_cooccurring_pair(formula: &CnfFormula, num_vars: u32, mut f: impl FnMut(u32, u32)) {
    let nv = num_vars as usize;
    let mut vars: Vec<u32> = Vec::new();
    for clause in formula.clauses() {
        if clause.literals.len() > COOC_CLAUSE_LEN_CAP {
            continue;
        }
        vars.clear();
        vars.extend(
            clause
                .literals
                .iter()
                .map(|l| l.var.idx() as u32)
                .filter(|&v| (v as usize) < nv),
        );
        for_each_pair(&vars, &mut f);
    }
}

/// The (unweighted, deduplicated) primal-graph adjacency of `formula`: `adj[v]`
/// lists the vertices that co-occur with vertex `v` in some clause, ascending.
/// Over the pairs [`for_each_cooccurring_pair`] defines.
pub(crate) fn primal_adjacency(formula: &CnfFormula, num_vars: u32) -> Vec<Vec<u32>> {
    let mut primal_adj: Vec<Vec<u32>> = vec![Vec::new(); num_vars as usize];
    for_each_cooccurring_pair(formula, num_vars, |u, v| {
        primal_adj[u as usize].push(v);
        primal_adj[v as usize].push(u);
    });
    for nbrs in &mut primal_adj {
        nbrs.sort_unstable();
        nbrs.dedup();
    }
    primal_adj
}

/// Append the clique over `vars` to `out`, each pair oriented `u < v`.
fn push_clique(vars: &[u32], out: &mut Vec<(u32, u32)>) {
    for_each_pair(vars, |u, v| out.push((u.min(v), u.max(v))));
}

/// How many edges [`build_primal_edges`] lists for `formula`, repeats
/// included: `k(k-1)/2` for each clause of `k` literals.
pub(crate) fn primal_edge_count(formula: &CnfFormula) -> u64 {
    formula
        .clauses()
        .iter()
        .map(|clause| {
            let k = clause.literals.len() as u64;
            k * k.saturating_sub(1) / 2
        })
        .sum()
}

/// Build the primal graph edges: variables as vertices, clause co-occurrence
/// edges, oriented `u < v`.
pub(crate) fn build_primal_edges(formula: &CnfFormula) -> Vec<(u32, u32)> {
    let mut edges = Vec::new();
    for clause in formula.clauses() {
        let vars: Vec<u32> = clause.literals.iter().map(|l| l.var.idx() as u32).collect();
        push_clique(&vars, &mut edges);
    }
    edges
}

/// The clauses each variable of `formula` occurs in, ascending, indexed by
/// variable. A clause naming a variable twice is listed once for it.
pub(crate) fn clause_occurrences(formula: &CnfFormula) -> Vec<Vec<u32>> {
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

/// Reusable dense-stamp scanner that visits every clause touching at least two
/// marked items or variables, in ascending clause order.
///
/// Reading clauses through the occurrence lists rather than scanning the whole
/// formula keeps a deep subproblem's work proportional to its own variables,
/// while switching to a direct formula scan once those lists cover a large
/// share of the clauses.
pub(crate) struct ClausePinScanner<'a> {
    formula: &'a CnfFormula,
    occurrences: &'a [Vec<u32>],
    /// Maps variable index to item/local position, or `u32::MAX` when unmarked.
    /// Every entry is `u32::MAX` between calls.
    var_to_item: Vec<u32>,
    /// Clause indices gathered from `occurrences` when below the full-scan cutoff.
    clauses: Vec<u32>,
    /// Per-item stamp for O(1) pin deduplication within one clause.
    item_stamp: Vec<u32>,
    stamp: u32,
    /// Reusable pin buffer handed to the caller's visitor.
    pins: Vec<u32>,
}

impl<'a> ClausePinScanner<'a> {
    /// A scanner over `formula` and its unsigned clause `occurrences`.
    pub(crate) fn new(formula: &'a CnfFormula, occurrences: &'a [Vec<u32>]) -> Self {
        Self {
            formula,
            occurrences,
            var_to_item: vec![u32::MAX; formula.num_vars() as usize],
            clauses: Vec::new(),
            item_stamp: Vec::new(),
            stamp: 0,
            pins: Vec::new(),
        }
    }

    /// Visit every clause touching at least two variables in `vars`, in
    /// ascending clause order, with `pins` holding their deduplicated local
    /// positions (`0..vars.len()`, unsorted).
    pub(crate) fn for_each_subset_clause(
        &mut self,
        vars: &[u32],
        visit: impl FnMut(&mut Vec<u32>),
    ) {
        let limit = self.occurrences.len().min(self.var_to_item.len());
        let mut occurring = 0usize;
        for (local, &v) in vars.iter().enumerate() {
            let vi = v as usize;
            if vi < limit {
                self.var_to_item[vi] = local as u32;
                occurring += self.occurrences[vi].len();
            }
        }
        if occurring > 0 {
            self.scan_marked_clauses(
                vars.len(),
                occurring,
                |occurrences, clauses| {
                    for &v in vars {
                        let vi = v as usize;
                        if vi < limit {
                            clauses.extend_from_slice(&occurrences[vi]);
                        }
                    }
                },
                visit,
            );
        }
        for &v in vars {
            let vi = v as usize;
            if vi < limit {
                self.var_to_item[vi] = u32::MAX;
            }
        }
    }

    /// Visit every clause touching at least two items named by `members` (where
    /// item `position` owns the variables `item_vars[members[position]]`), in
    /// ascending clause order, with `pins` holding their deduplicated positions
    /// (`0..members.len()`, unsorted).
    pub(crate) fn for_each_item_clause<S: AsRef<[u32]>>(
        &mut self,
        members: &[usize],
        item_vars: &[S],
        visit: impl FnMut(&mut Vec<u32>),
    ) {
        let limit = self.occurrences.len().min(self.var_to_item.len());
        let mut occurring = 0usize;
        for (position, &member) in members.iter().enumerate() {
            for &v in item_vars[member].as_ref() {
                let vi = v as usize;
                if vi < limit {
                    self.var_to_item[vi] = position as u32;
                    occurring += self.occurrences[vi].len();
                }
            }
        }
        if occurring > 0 {
            self.scan_marked_clauses(
                members.len(),
                occurring,
                |occurrences, clauses| {
                    for &member in members {
                        for &v in item_vars[member].as_ref() {
                            let vi = v as usize;
                            if vi < limit {
                                clauses.extend_from_slice(&occurrences[vi]);
                            }
                        }
                    }
                },
                visit,
            );
        }
        for &member in members {
            for &v in item_vars[member].as_ref() {
                let vi = v as usize;
                if vi < limit {
                    self.var_to_item[vi] = u32::MAX;
                }
            }
        }
    }

    fn scan_marked_clauses(
        &mut self,
        num_items: usize,
        occurring: usize,
        gather_clauses: impl FnOnce(&[Vec<u32>], &mut Vec<u32>),
        mut visit: impl FnMut(&mut Vec<u32>),
    ) {
        if self.item_stamp.len() < num_items {
            self.item_stamp.resize(num_items, 0);
        }
        let clauses = self.formula.clauses();
        let all_clauses = clauses.len();
        let use_full_scan = occurring.saturating_mul(4) >= all_clauses;
        if !use_full_scan {
            self.clauses.clear();
            gather_clauses(self.occurrences, &mut self.clauses);
            self.clauses.sort_unstable();
            self.clauses.dedup();
        }

        let mut process_clause = |c: usize,
                                  stamp: &mut u32,
                                  item_stamp: &mut [u32],
                                  pins: &mut Vec<u32>,
                                  var_to_item: &[u32]| {
            *stamp = stamp.wrapping_add(1);
            if *stamp == 0 {
                item_stamp.fill(0);
                *stamp = 1;
            }
            let cur_stamp = *stamp;
            pins.clear();
            for lit in &clauses[c].literals {
                if let Some(&item) = var_to_item.get(lit.var.idx())
                    && item != u32::MAX
                    && item_stamp[item as usize] != cur_stamp
                {
                    item_stamp[item as usize] = cur_stamp;
                    pins.push(item);
                }
            }
            if pins.len() >= 2 {
                visit(pins);
            }
        };

        if use_full_scan {
            for c in 0..all_clauses {
                process_clause(
                    c,
                    &mut self.stamp,
                    &mut self.item_stamp,
                    &mut self.pins,
                    &self.var_to_item,
                );
            }
        } else {
            for &c in &self.clauses {
                process_clause(
                    c as usize,
                    &mut self.stamp,
                    &mut self.item_stamp,
                    &mut self.pins,
                    &self.var_to_item,
                );
            }
        }
    }
}

/// Build the incidence graph edges: variable-clause bipartite edges, oriented
/// `u < v`. Variables are vertices `0..num_vars` (variable `v` is vertex
/// `v.idx()`), clauses are `num_vars..num_vars + num_clauses`.
pub(crate) fn build_incidence_edges(formula: &CnfFormula) -> Vec<(u32, u32)> {
    let mut edges = Vec::new();
    for (ci, clause) in formula.clauses().iter().enumerate() {
        let clause_vertex = formula.num_vars() + ci as u32;
        for lit in &clause.literals {
            let var_vertex = lit.var.idx() as u32;
            edges.push((var_vertex, clause_vertex));
        }
    }
    edges
}

/// Which graph over a formula a decomposer is handed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphKind {
    /// Variables are the vertices; every pair of variables sharing a clause is
    /// an edge.
    Primal,
    /// Variables AND clauses are vertices; every literal is an edge between its
    /// variable and its clause.
    Incidence,
}

impl GraphKind {
    /// This view of `formula`, as the graph a decomposer takes.
    pub fn build(self, formula: &CnfFormula) -> PaceGraph {
        let (num_vertices, edges) = match self {
            GraphKind::Primal => (formula.num_vars(), build_primal_edges(formula)),
            GraphKind::Incidence => (
                formula.num_vars() + formula.clauses().len() as u32,
                build_incidence_edges(formula),
            ),
        };
        PaceGraph {
            kind: self,
            graph: goatd::Graph::new(num_vertices, edges),
        }
    }

    /// What this view is called in a `.gr` comment line.
    fn name(self) -> &'static str {
        match self {
            GraphKind::Primal => "primal",
            GraphKind::Incidence => "incidence",
        }
    }
}

/// One graph view of a formula: an edge list together with the vertex count it
/// runs over and the view it came from, paired by [`GraphKind::build`] so no
/// caller can hand one view's edges to the other's vertex count.
///
/// The outbound half of the bring-your-own-decomposer path: build the graph,
/// render it with [`to_gr`](PaceGraph::to_gr), run whatever solver you like,
/// then bring its `.td` back through [`parse_td`](PaceGraph::parse_td) and on to
/// [`td_to_vtree`](crate::decompose::td_to_vtree). Nothing about that round
/// trip is privileged — vitri's goatd-backed constructions use the same graph
/// and decomposition types.
///
/// ```no_run
/// use vitri::CnfFormula;
/// use vitri::decompose as d;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (formula, _meta) = CnfFormula::from_dimacs("p cnf 3 2\n1 2 0\n-2 3 0\n".as_bytes())?;
///
/// let graph = d::GraphKind::Primal.build(&formula);
/// std::fs::write("instance.gr", graph.to_gr())?;
/// // Run any PACE treewidth solver on `instance.gr`, however you like.
/// let solution = std::fs::read_to_string("instance.td")?;
///
/// let td = graph.parse_td(&solution)?;
/// let vtree = d::td_to_vtree_reading(
///     &td,
///     formula.num_vars(),
///     d::Reading::default(),
///     Some(&formula),
///     None,
/// )?;
/// println!("{} vtree nodes", vtree.num_nodes());
/// # Ok(())
/// # }
/// ```
///
/// Passing the formula to the conversion is what lets it search: with nothing
/// to score a reading against, one decomposition converts one way.
#[derive(Clone, Debug, PartialEq)]
pub struct PaceGraph {
    kind: GraphKind,
    graph: goatd::Graph,
}

impl PaceGraph {
    /// Which view of the formula this graph represents.
    pub fn kind(&self) -> GraphKind {
        self.kind
    }

    /// Number of vertices. For [`GraphKind::Incidence`], variables come first
    /// and clause vertices follow them.
    pub fn num_vertices(&self) -> u32 {
        self.graph.num_vertices()
    }

    /// Canonical undirected edges, sorted and deduplicated with `u < v`.
    pub fn edges(&self) -> &[(u32, u32)] {
        self.graph.edges()
    }

    /// This formula view as the graph type goatd's algorithms take.
    pub(crate) fn as_goatd(&self) -> &goatd::Graph {
        &self.graph
    }

    /// Render as a PACE `.gr` graph (1-indexed vertices), the input format
    /// every PACE treewidth solver reads.
    pub fn to_gr(&self) -> String {
        format!("c vitri {} graph\n{}", self.kind.name(), self.graph.to_gr())
    }

    /// Parse a PACE `.td` solution and validate it against this graph.
    ///
    /// # Errors
    ///
    /// [`VitriError::Input`] when `td_output` is malformed or does not cover
    /// this graph with a valid tree decomposition.
    pub fn parse_td(&self, td_output: &str) -> Result<TreeDecomposition, VitriError> {
        let decomposition = TreeDecomposition::from_td(td_output)
            .map_err(|error| VitriError::input(error.to_string()))?;
        decomposition
            .validate(&self.graph)
            .map_err(|error| VitriError::input(error.to_string()))?;
        Ok(decomposition)
    }
}

/// Read a PACE `.td` solution — an external treewidth solver's output — into a
/// [`TreeDecomposition`] this crate can convert; the module docs say how the
/// file's vertices are numbered.
///
/// The inbound half of the path [`PaceGraph::to_gr`] opens. Validation uses the
/// exact graph that was exported, including isolated vertices and incidence
/// clause vertices.
///
/// # Errors
///
/// [`VitriError::Input`] when `td_output` is malformed or is not a valid tree
/// decomposition.
pub fn parse_pace_td(td_output: &str, graph: &PaceGraph) -> Result<TreeDecomposition, VitriError> {
    graph.parse_td(td_output)
}
