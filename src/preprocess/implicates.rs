//! Clauses a component's CNF implies, found over the vtree built for it.
//!
//! The pass runs after construction and reads the finished tree, so the tree is
//! the same whether it runs or not. A variable is open at an internal node when
//! some clause holding it reaches outside the node's leaves.
//!
//! It has two steps over one solver session. The pair step's candidates are
//! the binary clauses over a variable open in a node's left child and one open
//! in its right child, all four sign patterns, at every internal node. The
//! triple step's are the ternary clauses over three variables open at one node,
//! each at the smallest such node (its home), with the binary clauses over two
//! such variables alongside: a ternary clause that holds a proven binary one is
//! not prime and is dropped. At a node with more than 20 open variables the
//! triple step takes the 20 that occur in the most clauses.
//!
//! A candidate is dropped when a model of the formula falsifies it: first 32
//! models drawn from the solver with random phases, then every model a search
//! call returns. Of the candidates the first 32 leave that are not clauses of
//! the formula, each step keeps, per clause length, at most 8,192 at a node and
//! 65,536 in the component when the run's allowance is at most 2,000 ms, and
//! more in proportion to a longer one, those of highest score. The score is how unlikely it
//! is, were the clause's literals independent with their frequencies in the
//! models, that no model falsifies it, plus the log of one plus the number of
//! the formula's clauses (of at most 64 literals) that hold two of its
//! variables, summed over its pairs of variables.
//!
//! In the pair step, up to 16,384 of the kept candidates are first tried by
//! unit propagation alone under the negated clause, on a solver of their own:
//! the half of highest score, best first, then the other half spread evenly
//! over the rest in score order. Then the kept candidates are proven one by
//! one, bottom-up by the size of the node, by unit propagation under the
//! negated clause or else by a search capped at a conflict limit; a candidate
//! the cap stops waits for the next round at a ten times larger cap. In the
//! triple step each round proves the binary candidates first, then the ternary
//! ones. Every proven clause is added to the solver, so later proofs use it. A
//! candidate that holds a literal the formula implies on its own is dropped
//! rather than proven.
//!
//! A proven ternary clause is emitted only when the clauses inside its home,
//! with the emitted binary clauses, do not already imply it. Last, in each step
//! a proven clause is dropped when unit propagation over the formula's clauses
//! and the other kept clauses that lie inside its lowest common ancestor's
//! leaves already refutes its negation.
//!
//! Once a drought passes with no clause proven that could be emitted (a binary
//! one in the pair step, a ternary one in the triple step), counted from the
//! end of the pair step's propagation tries, both proof steps end and the
//! local check and minimizing run on what was proven. The drought is a fifth
//! of the run's whole allowance (400 ms of a 2,000 ms allowance). Drawing the
//! models also ends once a fifth of the allowance passes; gathering the
//! candidates, the screen for implied literals and the propagation tries are
//! bounded by their stage alone.
//!
//! A component's whole set is dropped when more than three quarters of its
//! clauses have a lowest common ancestor whose leaves hold no clause of the
//! formula. Below such a node a compiler that follows the vtree has little
//! state for the clause to cut, so the clause mostly adds to what it builds.
//!
//! Each emitted clause is implied by the component's formula, so adding it
//! leaves the formula's models, and every count over them, unchanged.

use std::cell::Cell as Shared;
use std::fmt;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rand::SeedableRng;
use rand::rngs::SmallRng;
use rustc_hash::FxHashSet;

use super::allowance::{Allowance, Spend};
use super::backbone::read_model;
use super::cadical_ffi::{Bounded, CaDiCal, Status, Terminator, note_solver_unavailable};
use super::meter::{PreprocessMeter, SolverCall};
use super::unit_propagation::ScopedUnits;
use crate::bundle::PreprocessPhase;
use crate::cnf::{Clause, CnfFormula, Literal, VarId};
use crate::config::PreprocessClock;
use crate::vtree::{Vtree, VtreeIdx, VtreeNode};

/// Models drawn before any proof: the seed model and the rest with random
/// phases.
const MODELS: usize = 32;
/// The conflict caps of the pair step's rounds. The last also caps each solve
/// that draws a model.
const PAIR_CAPS: [i32; 3] = [1_000, 10_000, 100_000];
/// The conflict caps of the triple step's rounds; the last also caps each
/// call of the local check.
const TRIPLE_CAPS: [i32; 3] = [200, 2_000, 20_000];
/// Candidates a step keeps at one node, per clause length, at a run
/// allowance of at most [`KEEP_AT`].
const NODE_KEEP: usize = 8_192;
/// Candidates a step keeps in one component, per clause length, at a run
/// allowance of at most [`KEEP_AT`].
const COMPONENT_KEEP: usize = 65_536;
/// The run allowance up to which a step keeps [`NODE_KEEP`] and
/// [`COMPONENT_KEEP`] candidates; a longer one raises both in proportion.
const KEEP_AT: Duration = Duration::from_millis(2_000);
/// The pair step's candidates tried by propagation alone before its search
/// rounds and their drought.
const PROPAGATION_TRIES: usize = 16_384;
/// The share of a step's stage that gathering its candidates may take.
const GATHER_SHARE: f64 = 0.5;
/// The triple step takes at most this many of a node's open variables: those
/// in the most clauses.
const TRIPLE_VARS: usize = 20;
/// Longer clauses of the formula do not count among the clauses two variables
/// share.
const SHARED_MAX_LEN: usize = 64;
/// The share of the triple step's time kept for the local check.
const LOCAL_SHARE: f64 = 0.1;
/// Seed of the random phases.
const PHASE_SEED: u64 = 1;
/// The proof steps end once the run's whole allowance divided by this passes,
/// in the clock's currency, with no clause proven that could be emitted.
const DROUGHT_PARTS: u32 = 5;
/// Under the deterministic clock, a proof stage that reaches its end while
/// clauses are still being proven goes on until the drought passes with no
/// proof, but not once the component has been charged this many times its
/// allowance. The stages after it move by as much.
const EXTEND_FACTOR: u32 = 2;
/// Scanned literals charged one work unit: a literal read in a scan costs
/// about a twelfth of the wall a work unit stands for.
const LITERALS_PER_UNIT: u64 = 12;
/// Work units a component is charged per literal of its formula for setting
/// the pass up: its layout, its solvers and the scores.
const SETUP_UNITS_PER_LITERAL: u64 = 76;
/// A component's clauses are all dropped when more than this share of them
/// have a lowest common ancestor whose leaves hold no clause of the formula.
const MAX_EMPTY_SHARE: f64 = 0.75;

/// How many candidates a step keeps per clause length, at most.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Keep {
    /// At one node.
    pub node: usize,
    /// In one component.
    pub component: usize,
}

impl Keep {
    /// [`NODE_KEEP`] and [`COMPONENT_KEEP`] for a run whose whole allowance
    /// is `total`, times `total` over [`KEEP_AT`] when that is above one.
    pub(crate) fn of_run(total: Duration) -> Self {
        let scale = |n: usize| {
            let n = n as u128 * total.max(KEEP_AT).as_millis() / KEEP_AT.as_millis();
            usize::try_from(n).unwrap_or(usize::MAX)
        };
        Keep {
            node: scale(NODE_KEEP),
            component: scale(COMPONENT_KEEP),
        }
    }
}

/// What one component's implied-clause search may spend, together with the
/// whole run's drought and candidate caps.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImplicatesBudget {
    pub allowance: Allowance,
    /// How long the proof steps go on with no clause proven that could be
    /// emitted: the whole run's allowance over [`DROUGHT_PARTS`].
    pub drought: Duration,
    /// How many candidates a step keeps, from the whole run's allowance.
    pub keep: Keep,
}

impl ImplicatesBudget {
    /// `nominal` out of a run whose whole allowance is `total`.
    pub(crate) fn of_run(
        clock: PreprocessClock,
        nominal: Duration,
        total: Duration,
        deadline: Option<Instant>,
    ) -> Self {
        ImplicatesBudget {
            allowance: Allowance::new(clock, nominal, deadline),
            drought: total / DROUGHT_PARTS,
            keep: Keep::of_run(total),
        }
    }
}

/// The clauses one call found, and how the call went.
pub(crate) struct Found {
    /// Emitted clauses, binary and ternary, sorted, over the formula's own
    /// variables. Empty when `dropped`.
    pub clauses: Vec<Clause>,
    /// Binary clauses found, counted before any drop.
    pub binary: usize,
    /// Ternary clauses found, counted before any drop.
    pub ternary: usize,
    /// What the pass spent, in the clock's currency.
    pub spent: Duration,
    /// What ended the pass early; none when it ran to the end.
    pub stopped_by: Option<StoppedBy>,
    /// Clauses found whose lowest common ancestor's leaves hold no clause of
    /// the formula.
    pub at_empty_nodes: usize,
    /// Whether the set was dropped for having too many of those
    /// ([`MAX_EMPTY_SHARE`]).
    pub dropped: bool,
}

/// What ended a call of the pass early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoppedBy {
    /// The allowance's drought passed with no clause proven that could be
    /// emitted.
    Drought,
    /// The allowance ran out.
    Allowance,
}

impl fmt::Display for StoppedBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StoppedBy::Drought => "drought",
            StoppedBy::Allowance => "allowance",
        })
    }
}

/// What a proof round does with each model an answer gives, beyond refuting
/// its own cells.
enum AlsoRefute<'a> {
    None,
    Queue {
        batches: &'a mut Vec<ModelBatch>,
        vars: &'a [u32],
        n: usize,
    },
    Cells(&'a mut Cells),
}

/// Precomputed tree tables shared between candidate counting and search.
pub(super) struct TreePrep {
    layout: Layout,
    reach: Reach,
    open: OpenCounts,
}

impl TreePrep {
    pub(super) fn new(formula: &CnfFormula, vtree: &Vtree) -> Self {
        let layout = Layout::new(vtree);
        let reach = Reach::new(formula, &layout);
        let open = OpenCounts::new(vtree, &layout, &reach);
        TreePrep {
            layout,
            reach,
            open,
        }
    }

    /// Static count of the pair step's candidates of this tree, at most
    /// `keep.node` per node and `keep.component` in all: what the run's
    /// allowance is divided by.
    pub(super) fn candidate_cells(&self, keep: Keep) -> u64 {
        let cells: u64 = (0..self.layout.nodes.len())
            .map(|i| {
                (4 * self.open.left[i] as u64 * self.open.right[i] as u64).min(keep.node as u64)
            })
            .sum();
        cells.min(keep.component as u64)
    }
}

/// [`find_prepared`] over each of `parts` in turn, `total` divided among them, each
/// set then kept or dropped whole by [`drop_if_mostly_at_empty_nodes`]. Each
/// gets the share of what is left that its candidate count, as the caps bound
/// it, is of the candidates left, so what one leaves unspent goes to the later
/// ones. A part with no candidates is skipped (`None`).
pub(crate) fn find_shared(
    parts: &[(&CnfFormula, &Vtree)],
    total: Duration,
    clock: PreprocessClock,
    deadline: Option<Instant>,
) -> Vec<Option<Found>> {
    let keep = Keep::of_run(total);
    let preps: Vec<TreePrep> = parts.iter().map(|(f, t)| TreePrep::new(f, t)).collect();
    let cells: Vec<u64> = preps.iter().map(|p| p.candidate_cells(keep)).collect();
    let mut cells_left: u64 = cells.iter().sum();
    let mut spent = Duration::ZERO;
    let mut out = Vec::with_capacity(parts.len());
    for (((f, t), prep), c) in parts.iter().zip(preps).zip(cells) {
        if c == 0 {
            out.push(None);
            continue;
        }
        let left = total.saturating_sub(spent);
        let share = left.mul_f64(c as f64 / cells_left as f64);
        cells_left -= c;
        let found = find_prepared(
            f,
            t,
            &prep,
            &ImplicatesBudget::of_run(clock, share, total, deadline),
        );
        // A part that ran past the run's deadline reports `Duration::MAX`.
        spent = spent.saturating_add(found.spent);
        out.push(Some(drop_if_mostly_at_empty_nodes(found)));
    }
    out
}

/// `found` with no clauses when more than [`MAX_EMPTY_SHARE`] of them have a
/// lowest common ancestor whose leaves hold no clause of the formula.
fn drop_if_mostly_at_empty_nodes(mut found: Found) -> Found {
    if found.at_empty_nodes as f64 > MAX_EMPTY_SHARE * found.clauses.len() as f64 {
        found.dropped = true;
        found.clauses.clear();
    }
    found
}

/// Binary clauses `formula` implies whose two variables are open at their
/// lowest common ancestor in `vtree`, and ternary clauses it implies over
/// three variables open at one node, found within `budget`.
pub(super) fn find_prepared(
    formula: &CnfFormula,
    vtree: &Vtree,
    prep: &TreePrep,
    budget: &ImplicatesBudget,
) -> Found {
    let TreePrep {
        layout,
        reach,
        open,
    } = prep;

    let allowance = &budget.allowance;
    let meter = PreprocessMeter::new(allowance.clock).with_backstop(allowance.deadline);
    let allowed = allowance.limit();
    // Under the wall clock each solver call stops at its stage's end, so a
    // stage cannot go on past it.
    let bound = if meter.deterministic() {
        allowance
            .clock
            .limit(allowed.saturating_mul(EXTEND_FACTOR), allowance.deadline)
    } else {
        Duration::ZERO
    };
    let base = Spend::begin(meter, PreprocessPhase::Implicates, allowed, allowed / 2);
    let mut spend = StepSpend::new(base, budget.drought, bound);
    let literals: usize = formula.clauses().iter().map(|c| c.literals.len()).sum();
    spend
        .base
        .meter
        .charge((literals as u64).saturating_mul(SETUP_UNITS_PER_LITERAL));
    let tree = Tree {
        formula,
        vtree,
        layout,
        reach,
        open,
        keep: budget.keep,
    };
    let (mut clauses, ran_out) = if open.any() {
        spend.arm();
        run_steps(&tree, &mut spend, allowed)
    } else {
        (Vec::new(), false)
    };
    let stopped_by = if spend.dried.is_some() {
        Some(StoppedBy::Drought)
    } else if ran_out {
        Some(StoppedBy::Allowance)
    } else {
        None
    };
    clauses.sort();
    Found {
        binary: clauses.iter().filter(|c| c.len() == 2).count(),
        ternary: clauses.iter().filter(|c| c.len() == 3).count(),
        at_empty_nodes: at_empty_nodes(formula, vtree, layout, &clauses),
        clauses: clauses
            .into_iter()
            .map(|c| Clause::new(c.into_iter().map(Literal::from).collect()))
            .collect(),
        spent: spend.used(),
        stopped_by,
        dropped: false,
    }
}

/// The component and what the steps read of its tree.
struct Tree<'a> {
    formula: &'a CnfFormula,
    vtree: &'a Vtree,
    layout: &'a Layout,
    reach: &'a Reach,
    open: &'a OpenCounts,
    keep: Keep,
}

/// Both steps within `allowed`, the pair step taking up to half: the kept
/// clauses, unsorted, and whether the allowance ran out in a proof step.
fn run_steps(tree: &Tree<'_>, spend: &mut StepSpend, allowed: Duration) -> (Vec<Vec<i32>>, bool) {
    let Tree {
        formula,
        vtree,
        layout,
        ..
    } = *tree;
    let Some(mut solver) = CaDiCal::new() else {
        note_solver_unavailable("implicates", "no implied clauses are emitted");
        return (Vec::new(), false);
    };
    let n = formula.num_vars() as usize;
    solver.add_formula(formula);
    let Some(batch) = draw_models(&mut solver, n, spend) else {
        return (Vec::new(), false);
    };
    freeze_occurring(&mut solver, formula);
    spend.disarm();
    let mut rank = Rank::new(formula, &batch);
    let mut pairs = pair_cells(tree, &batch, &mut rank, spend);
    let mut ran_out = prove_pairs(
        formula,
        &mut Bounded::new(&mut solver, spend.stop()),
        &mut pairs,
        &mut rank,
        spend,
    );
    let mut end = spend.moved(allowed);
    let kept_pairs = minimize_pairs(formula, layout, &pairs, spend);
    let used = spend.used();
    spend.base.limit = used + end.saturating_sub(used).mul_f64(1.0 - LOCAL_SHARE);
    if spend.dried.is_some() {
        return (kept_pairs, ran_out);
    }
    let nodes = triple_nodes(tree, spend);
    let mut seen = FxHashSet::default();
    let mut small_pairs = set_cells(tree, &nodes, 2, &mut seen, &batch, &mut rank, spend);
    let mut triples = set_cells(tree, &nodes, 3, &mut seen, &batch, &mut rank, spend);
    if triples.len() == 0 {
        return (kept_pairs, ran_out);
    }
    ran_out |= prove_triples(
        formula,
        &mut Bounded::new(&mut solver, spend.stop()),
        &mut small_pairs,
        &mut triples,
        spend,
    );
    drop(solver);
    end = spend.moved(end);
    spend.disarm();
    spend.base.limit = end;
    let emitted = local_check(formula, vtree, layout, &kept_pairs, &triples, spend);
    let kept_triples = minimize_triples(
        formula,
        vtree,
        layout,
        &kept_pairs,
        &triples,
        &emitted,
        spend,
    );
    (
        kept_pairs.into_iter().chain(kept_triples).collect(),
        ran_out,
    )
}

/// How many of `clauses` have a lowest common ancestor in `vtree` whose leaves
/// hold no clause of `formula`.
fn at_empty_nodes(
    formula: &CnfFormula,
    vtree: &Vtree,
    layout: &Layout,
    clauses: &[Vec<i32>],
) -> usize {
    if clauses.is_empty() {
        return 0;
    }
    // Per vtree node: whether some clause of the formula lies inside it.
    let mut holds = vec![false; vtree.num_nodes()];
    for c in formula.clauses().iter().filter(|c| !c.literals.is_empty()) {
        let lits: Vec<i32> = c.literals.iter().map(|l| l.to_dimacs()).collect();
        holds[layout.lca(vtree, &lits).0.idx()] = true;
    }
    for t in vtree.bottomup() {
        if let VtreeNode::Internal { left, right, .. } = *vtree.node(t) {
            holds[t.idx()] |= holds[left.idx()] || holds[right.idx()];
        }
    }
    clauses
        .iter()
        .filter(|c| !holds[layout.lca(vtree, c).0.idx()])
        .count()
}

// ── The tree ────────────────────────────────────────────────────────────────

/// Leaf positions left to right, and each node's interval.
struct Layout {
    /// Variable index → leaf position.
    pos: Vec<u32>,
    /// Leaf position → variable index.
    order: Vec<u32>,
    /// Per vtree node: its leaves `lo[t]..hi[t]`.
    lo: Vec<u32>,
    hi: Vec<u32>,
    /// Internal nodes, children before parents.
    nodes: Vec<Span>,
    /// The vtree node of each entry of `nodes`.
    ids: Vec<VtreeIdx>,
}

/// An internal node's leaves `lo..hi`.
#[derive(Clone, Copy)]
struct Span {
    lo: u32,
    hi: u32,
}

impl Span {
    fn leaves(self) -> u32 {
        self.hi - self.lo
    }
}

impl Layout {
    fn new(vtree: &Vtree) -> Self {
        let n = vtree.num_vars() as usize;
        let mut pos = vec![0u32; n];
        let mut order = vec![0u32; n];
        let mut lo = vec![0u32; vtree.num_nodes()];
        let mut hi = vec![0u32; vtree.num_nodes()];
        let mut cursor = 0u32;
        let mut stack = vec![(vtree.root(), false)];
        while let Some((t, done)) = stack.pop() {
            match *vtree.node(t) {
                VtreeNode::Leaf { var, .. } => {
                    pos[var.idx()] = cursor;
                    order[cursor as usize] = var.idx() as u32;
                    lo[t.idx()] = cursor;
                    hi[t.idx()] = cursor + 1;
                    cursor += 1;
                }
                VtreeNode::Internal { left, right, .. } if done => {
                    lo[t.idx()] = lo[left.idx()];
                    hi[t.idx()] = hi[right.idx()];
                }
                VtreeNode::Internal { left, right, .. } => {
                    stack.extend([(t, true), (right, false), (left, false)]);
                }
            }
        }
        let mut nodes = Vec::new();
        let mut ids = Vec::new();
        for t in vtree.bottomup() {
            if let VtreeNode::Internal { .. } = *vtree.node(t) {
                nodes.push(Span {
                    lo: lo[t.idx()],
                    hi: hi[t.idx()],
                });
                ids.push(t);
            }
        }
        Layout {
            pos,
            order,
            lo,
            hi,
            nodes,
            ids,
        }
    }

    /// Leaf positions `lo..=hi` a clause spans.
    fn span_of(&self, lits: impl Iterator<Item = usize>) -> (u32, u32) {
        lits.fold((u32::MAX, 0), |(lo, hi), v| {
            let p = self.pos[v];
            (lo.min(p), hi.max(p))
        })
    }

    /// The lowest common ancestor of a clause's variables, and its leaves
    /// `lo..hi`.
    fn lca(&self, vtree: &Vtree, lits: &[i32]) -> (VtreeIdx, u32, u32) {
        let (a, b) = self.span_of(lits.iter().map(|l| l.unsigned_abs() as usize - 1));
        let leaf = |p: u32| vtree.leaf_of(VarId::from_idx(self.order[p as usize] as usize));
        let t = vtree.lca(leaf(a), leaf(b));
        (t, self.lo[t.idx()], self.hi[t.idx()])
    }
}

/// Per variable, the smallest and largest leaf position over the clauses that
/// hold it.
struct Reach {
    lo: Vec<u32>,
    hi: Vec<u32>,
}

impl Reach {
    fn new(formula: &CnfFormula, layout: &Layout) -> Self {
        let mut lo = layout.pos.clone();
        let mut hi = layout.pos.clone();
        for clause in formula.clauses() {
            let (a, b) = layout.span_of(clause.literals.iter().map(|l| l.var.idx()));
            for lit in &clause.literals {
                let v = lit.var.idx();
                lo[v] = lo[v].min(a);
                hi[v] = hi[v].max(b);
            }
        }
        Reach { lo, hi }
    }
}

/// Per entry of [`Layout::nodes`], how many variables of its left and of its
/// right child are open at it.
struct OpenCounts {
    left: Vec<u32>,
    right: Vec<u32>,
}

impl OpenCounts {
    /// A variable is open at the internal nodes from its leaf up to, but not
    /// including, the lowest node whose leaves hold every clause it is in (its
    /// closing node). So a child's variables open at its parent are its leaves
    /// less those that close inside it or at the parent.
    fn new(vtree: &Vtree, layout: &Layout, reach: &Reach) -> Self {
        let leaf = |p: u32| vtree.leaf_of(VarId::from_idx(layout.order[p as usize] as usize));
        // Per vtree node: the variables that close inside it, and those of its
        // left and right child that close at it.
        let mut inside = vec![0u32; vtree.num_nodes()];
        let mut from_left = vec![0u32; vtree.num_nodes()];
        let mut from_right = vec![0u32; vtree.num_nodes()];
        for v in 0..layout.pos.len() {
            let c = vtree.lca(leaf(reach.lo[v]), leaf(reach.hi[v]));
            inside[c.idx()] += 1;
            if let VtreeNode::Internal { left, .. } = *vtree.node(c) {
                if layout.pos[v] < layout.hi[left.idx()] {
                    from_left[c.idx()] += 1;
                } else {
                    from_right[c.idx()] += 1;
                }
            }
        }
        for t in vtree.bottomup() {
            if let VtreeNode::Internal { left, right, .. } = *vtree.node(t) {
                inside[t.idx()] += inside[left.idx()] + inside[right.idx()];
            }
        }
        let open = |child: VtreeIdx, at_parent: u32| {
            layout.hi[child.idx()] - layout.lo[child.idx()] - inside[child.idx()] - at_parent
        };
        let (mut l, mut r) = (Vec::new(), Vec::new());
        for &t in &layout.ids {
            if let VtreeNode::Internal { left, right, .. } = *vtree.node(t) {
                l.push(open(left, from_left[t.idx()]));
                r.push(open(right, from_right[t.idx()]));
            }
        }
        OpenCounts { left: l, right: r }
    }

    /// Whether either step has a candidate.
    fn any(&self) -> bool {
        self.left
            .iter()
            .zip(&self.right)
            .any(|(&l, &r)| l * r > 0 || l + r >= 3)
    }
}

/// Variables of `child` that remain open at its parent `s`, in leaf order,
/// consuming `active[child]` for an internal child.
fn take_open_child(
    vtree: &Vtree,
    reach: &Reach,
    active: &mut [Vec<u32>],
    child: VtreeIdx,
    s: Span,
) -> Vec<u32> {
    match *vtree.node(child) {
        VtreeNode::Leaf { var, .. } => {
            let v = var.idx();
            if reach.lo[v] < s.lo || reach.hi[v] >= s.hi {
                vec![v as u32]
            } else {
                Vec::new()
            }
        }
        VtreeNode::Internal { .. } => {
            let mut vars = std::mem::take(&mut active[child.idx()]);
            vars.retain(|&v| reach.lo[v as usize] < s.lo || reach.hi[v as usize] >= s.hi);
            vars
        }
    }
}

/// The triple step's nodes, fewest leaves first, each with its open variables
/// in index order, at most [`TRIPLE_VARS`] of them: those in the most clauses.
fn triple_nodes(tree: &Tree<'_>, spend: &mut StepSpend) -> Vec<(usize, Vec<u32>)> {
    let mut occurs = vec![0u32; tree.formula.num_vars() as usize];
    for clause in tree.formula.clauses() {
        for lit in &clause.literals {
            occurs[lit.var.idx()] += 1;
        }
    }
    let mut active: Vec<Vec<u32>> = vec![Vec::new(); tree.vtree.num_nodes()];
    let mut out = Vec::new();
    for node in 0..tree.layout.nodes.len() {
        let t = tree.layout.ids[node];
        let VtreeNode::Internal {
            left: l_child,
            right: r_child,
            ..
        } = *tree.vtree.node(t)
        else {
            unreachable!("layout.ids holds internal nodes");
        };
        let l = tree.open.left[node];
        let r = tree.open.right[node];
        if l + r == 0 {
            let _ = std::mem::take(&mut active[l_child.idx()]);
            let _ = std::mem::take(&mut active[r_child.idx()]);
            continue;
        }
        if l + r >= 2 && spend.out() {
            break;
        }
        let s = tree.layout.nodes[node];
        let mut merged = if l > 0 {
            take_open_child(tree.vtree, tree.reach, &mut active, l_child, s)
        } else {
            let _ = std::mem::take(&mut active[l_child.idx()]);
            Vec::new()
        };
        let right = if r > 0 {
            take_open_child(tree.vtree, tree.reach, &mut active, r_child, s)
        } else {
            let _ = std::mem::take(&mut active[r_child.idx()]);
            Vec::new()
        };
        if merged.is_empty() {
            merged = right;
        } else {
            merged.extend_from_slice(&right);
        }
        debug_assert_eq!(merged.len(), (l + r) as usize);
        if l + r < 2 {
            active[t.idx()] = merged;
            continue;
        }
        spend.scan(s.leaves() as u64);
        let mut open = merged.clone();
        active[t.idx()] = merged;
        if open.len() > TRIPLE_VARS {
            open.sort_unstable_by_key(|&v| (std::cmp::Reverse(occurs[v as usize]), v));
            open.truncate(TRIPLE_VARS);
        }
        open.sort_unstable();
        out.push((node, open));
    }
    out.sort_by_key(|(node, _)| tree.layout.nodes[*node].leaves());
    out
}

// ── Candidates ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cell {
    Open,
    /// Unknown at the cap of its last round: retried in the next round, if
    /// there is one.
    Deferred,
    /// Falsified by a model.
    Refuted,
    /// Holds a literal the formula implies.
    Unit,
    InCnf,
    /// Holds a proven binary clause.
    NotPrime,
    ByPropagation,
    BySearch,
}

impl Cell {
    fn open(self) -> bool {
        matches!(self, Cell::Open | Cell::Deferred)
    }
    fn proven(self) -> bool {
        matches!(self, Cell::ByPropagation | Cell::BySearch)
    }
    /// Known to be implied, whether proven here or not.
    fn implied(self) -> bool {
        self.proven() || matches!(self, Cell::InCnf | Cell::Unit)
    }
}

/// Candidate clauses of one length, stored flat.
struct Cells {
    r: usize,
    lits: Vec<i32>,
    span: Vec<Span>,
    /// The home node, an index into [`Layout::nodes`].
    node: Vec<u32>,
    status: Vec<Cell>,
    /// Compact indices of cells that may still be `Cell::open()`, pruned on
    /// refutation and unit-drop passes.
    active: Vec<u32>,
    /// Whether a proof here could be emitted, and so ends a drought.
    emits: bool,
}

impl Cells {
    fn empty(r: usize, emits: bool) -> Self {
        Cells {
            r,
            emits,
            lits: Vec::new(),
            span: Vec::new(),
            node: Vec::new(),
            status: Vec::new(),
            active: Vec::new(),
        }
    }

    fn push_with_status(&mut self, lits: &[i32], layout: &Layout, node: usize, status: Cell) {
        let idx = self.status.len() as u32;
        self.lits.extend_from_slice(lits);
        self.span.push(layout.nodes[node]);
        self.node.push(node as u32);
        self.status.push(status);
        if status.open() {
            self.active.push(idx);
        }
    }

    fn len(&self) -> usize {
        self.status.len()
    }

    fn lits(&self, i: usize) -> &[i32] {
        &self.lits[i * self.r..(i + 1) * self.r]
    }

    fn count(&self, which: Cell) -> usize {
        self.status.iter().filter(|&&s| s == which).count()
    }

    /// Indices of the cells in state `which`.
    fn with(&self, which: fn(Cell) -> bool) -> impl Iterator<Item = usize> + '_ {
        (0..self.len()).filter(move |&i| which(self.status[i]))
    }

    /// Mark `Refuted` every open cell some model of `batch` falsifies. Returns
    /// the literals read.
    fn refute(&mut self, batch: &ModelBatch) -> u64 {
        if batch.count == 0 {
            return 0;
        }
        let r = self.r;
        let lits = &self.lits;
        let status = &mut self.status;
        let mut read = 0u64;
        self.active.retain(|&idx| {
            let i = idx as usize;
            if !status[i].open() {
                return false;
            }
            read += r as u64;
            if batch.refutes(&lits[i * r..(i + 1) * r]) {
                status[i] = Cell::Refuted;
                return false;
            }
            true
        });
        read
    }

    /// Mark `Refuted` every open cell falsified by the solver's current model,
    /// reading only the variables referenced by open cells via `cache`. Returns
    /// the literals read.
    fn refute_from_solver(&mut self, solver: &mut CaDiCal, cache: &mut ModelCache) -> u64 {
        let r = self.r;
        let lits = &self.lits;
        let status = &mut self.status;
        let mut read = 0u64;
        self.active.retain(|&idx| {
            let i = idx as usize;
            if !status[i].open() {
                return false;
            }
            read += r as u64;
            let cell_lits = &lits[i * r..(i + 1) * r];
            let mut refuted = true;
            for &l in cell_lits {
                let v = l.unsigned_abs() as usize - 1;
                if cache.is_true(solver, v) == (l > 0) {
                    refuted = false;
                    break;
                }
            }
            if refuted {
                status[i] = Cell::Refuted;
                return false;
            }
            true
        });
        read
    }

    /// Mark `Unit` every open cell that holds one of `units` (sorted).
    fn drop_units(&mut self, units: &[i32]) {
        if units.is_empty() {
            return;
        }
        let r = self.r;
        let lits = &self.lits;
        let status = &mut self.status;
        self.active.retain(|&idx| {
            let i = idx as usize;
            if !status[i].open() {
                return false;
            }
            if status[i] == Cell::Open
                && lits[i * r..(i + 1) * r]
                    .iter()
                    .any(|l| units.binary_search(l).is_ok())
            {
                status[i] = Cell::Unit;
                return false;
            }
            true
        });
    }

    /// Sorted distinct 0-based variables occurring in currently open cells.
    fn open_vars(&self) -> Vec<u32> {
        let mut vars = Vec::new();
        for &idx in &self.active {
            let i = idx as usize;
            if self.status[i].open() {
                for &l in self.lits(i) {
                    vars.push(l.unsigned_abs() - 1);
                }
            }
        }
        vars.sort_unstable();
        vars.dedup();
        vars
    }

    /// Open cells, bottom-up by the size of their node.
    fn order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = self.with(|s| s == Cell::Open).collect();
        order.sort_by_key(|&i| self.span[i].leaves());
        order
    }
}

// ── Ranking ─────────────────────────────────────────────────────────────────

/// What scores a candidate: the models' literal frequencies and the clauses
/// the formula's variables share.
struct Rank<'a> {
    formula: &'a CnfFormula,
    models: f64,
    /// Per variable, the share of the models in which it is false.
    false_share: Vec<f64>,
    /// Per variable, each variable it shares a clause of at most
    /// [`SHARED_MAX_LEN`] literals with and in how many, by variable; built
    /// when a cap first binds.
    shared: Option<Vec<Vec<(u32, u32)>>>,
}

impl<'a> Rank<'a> {
    fn new(formula: &'a CnfFormula, batch: &ModelBatch) -> Self {
        let k = batch.count as u32;
        Rank {
            formula,
            models: f64::from(k),
            false_share: batch
                .words
                .iter()
                .map(|w| f64::from(k - w.count_ones()) / f64::from(k))
                .collect(),
            shared: None,
        }
    }

    /// `-k ln(1 - q)`, where `q` is the product over `lits` of the share of
    /// the `k` models falsifying each, plus `ln(1 + s)`, where `s` sums over
    /// the pairs of `lits` the clauses that hold both variables.
    fn score(&mut self, lits: &[i32], spend: &mut StepSpend) -> f64 {
        let var = |l: i32| l.unsigned_abs() as usize - 1;
        let q: f64 = lits
            .iter()
            .map(|&l| {
                let f = self.false_share[var(l)];
                if l > 0 { f } else { 1.0 - f }
            })
            .product();
        let unlikely = -self.models * (1.0 - q).max(f64::MIN_POSITIVE).ln();
        let formula = self.formula;
        let shared = self
            .shared
            .get_or_insert_with(|| shared_clauses(formula, spend));
        let mut s = 0u64;
        for (k, &a) in lits.iter().enumerate() {
            let row = &shared[var(a)];
            for &b in &lits[k + 1..] {
                if let Ok(j) = row.binary_search_by_key(&(var(b) as u32), |&(w, _)| w) {
                    s += u64::from(row[j].1);
                }
            }
        }
        unlikely + (1.0 + s as f64).ln()
    }
}

/// Per variable of `formula`, each other variable it shares a clause of at
/// most [`SHARED_MAX_LEN`] literals with and in how many, by variable.
fn shared_clauses(formula: &CnfFormula, spend: &mut StepSpend) -> Vec<Vec<(u32, u32)>> {
    let mut adj: Vec<Vec<u32>> = vec![Vec::new(); formula.num_vars() as usize];
    let mut read = 0u64;
    for clause in formula.clauses() {
        let lits = &clause.literals;
        if lits.len() > SHARED_MAX_LEN {
            continue;
        }
        read += (lits.len() * lits.len()) as u64;
        for (k, a) in lits.iter().enumerate() {
            for b in &lits[k + 1..] {
                adj[a.var.idx()].push(b.var.idx() as u32);
                adj[b.var.idx()].push(a.var.idx() as u32);
            }
        }
    }
    spend.scan(read);
    adj.into_iter()
        .map(|mut row| {
            row.sort_unstable();
            let mut out: Vec<(u32, u32)> = Vec::new();
            for v in row {
                match out.last_mut() {
                    Some((w, c)) if *w == v => *c += 1,
                    _ => out.push((v, 1)),
                }
            }
            out
        })
        .collect()
}

/// A candidate while the caps choose: its literals, its home node, its place
/// in candidate order, and its score (NaN until a cap needs it).
#[derive(Clone, Copy)]
struct Ranked {
    lits: [i32; 3],
    node: u32,
    seq: u64,
    score: f64,
}

/// Cut `items` to the `keep` of highest score, ties to the earlier in
/// candidate order, in no particular order. Scores are computed only when
/// there are more than `keep`.
fn keep_best(
    items: &mut Vec<Ranked>,
    keep: usize,
    r: usize,
    rank: &mut Rank,
    spend: &mut StepSpend,
) {
    if items.len() <= keep {
        return;
    }
    for item in items.iter_mut().filter(|it| it.score.is_nan()) {
        item.score = rank.score(&item.lits[..r], spend);
    }
    items.select_nth_unstable_by(keep - 1, |a, b| {
        b.score.total_cmp(&a.score).then(a.seq.cmp(&b.seq))
    });
    items.truncate(keep);
}

/// One step's candidates of one length, gathered under the caps: those no
/// model of the batch falsifies and that are not clauses of the formula, at
/// most `keep.node` per node and `keep.component` in all.
struct Gather {
    r: usize,
    keep: Keep,
    emits: bool,
    /// The formula's clauses of length `r`, sorted.
    in_formula: FxHashSet<[i32; 3]>,
    /// Whether candidates in the formula are kept, as known (uncapped).
    keep_known: bool,
    node: Vec<Ranked>,
    all: Vec<Ranked>,
    known: Vec<Ranked>,
    read: u64,
}

impl Gather {
    fn new(formula: &CnfFormula, r: usize, emits: bool, keep: Keep) -> Self {
        let in_formula = formula
            .clauses()
            .iter()
            .filter(|c| c.literals.len() == r)
            .map(|c| {
                let mut key = [0i32; 3];
                for (k, l) in c.literals.iter().enumerate() {
                    key[k] = l.to_dimacs();
                }
                key[..r].sort_unstable();
                key
            })
            .collect();
        Gather {
            r,
            keep,
            emits,
            in_formula,
            keep_known: r == 2,
            node: Vec::new(),
            all: Vec::new(),
            known: Vec::new(),
            read: 0,
        }
    }

    /// Consider the candidate `lits` of node `node`, `seq`-th in candidate
    /// order.
    fn offer(&mut self, lits: &[i32], node: usize, seq: u64, batch: &ModelBatch) {
        if batch.refutes(lits) {
            return;
        }
        let mut item = Ranked {
            lits: [0; 3],
            node: node as u32,
            seq,
            score: f64::NAN,
        };
        item.lits[..self.r].copy_from_slice(lits);
        let mut key = item.lits;
        key[..self.r].sort_unstable();
        if self.in_formula.contains(&key) {
            if self.keep_known {
                self.known.push(item);
            }
            return;
        }
        self.node.push(item);
    }

    /// Charge what was read since the last charge.
    fn charge(&mut self, spend: &mut StepSpend) {
        spend.scan(std::mem::take(&mut self.read));
    }

    /// Cut the current node's candidates to its cap, when they are twice it.
    fn trim(&mut self, rank: &mut Rank, spend: &mut StepSpend) {
        if self.node.len() >= 2 * self.keep.node {
            keep_best(&mut self.node, self.keep.node, self.r, rank, spend);
        }
    }

    /// The current node is done: its best join the component's.
    fn end_node(&mut self, rank: &mut Rank, spend: &mut StepSpend) {
        self.charge(spend);
        keep_best(&mut self.node, self.keep.node, self.r, rank, spend);
        self.all.append(&mut self.node);
        if self.all.len() >= 2 * self.keep.component {
            keep_best(&mut self.all, self.keep.component, self.r, rank, spend);
        }
    }

    /// The kept candidates as cells, in candidate order.
    fn finish(mut self, layout: &Layout, rank: &mut Rank, spend: &mut StepSpend) -> Cells {
        self.end_node(rank, spend);
        keep_best(&mut self.all, self.keep.component, self.r, rank, spend);
        let mut items: Vec<(Ranked, Cell)> = self
            .all
            .into_iter()
            .map(|it| (it, Cell::Open))
            .chain(self.known.into_iter().map(|it| (it, Cell::InCnf)))
            .collect();
        items.sort_by_key(|(it, _)| it.seq);
        let mut cells = Cells::empty(self.r, self.emits);
        for (it, status) in items {
            cells.push_with_status(&it.lits[..self.r], layout, it.node as usize, status);
        }
        cells
    }
}

/// The pair step's candidates: per node, the four sign patterns of open-left
/// times open-right, left-major, as [`Gather`] keeps them. Each pair of
/// variables read is charged one unit.
fn pair_cells(
    tree: &Tree<'_>,
    batch: &ModelBatch,
    rank: &mut Rank,
    spend: &mut StepSpend,
) -> Cells {
    const SIGNS: [(i32, i32); 4] = [(1, 1), (1, -1), (-1, 1), (-1, -1)];
    let mut gather = Gather::new(tree.formula, 2, true, tree.keep);
    let until = spend.gather_until();
    let mut seq = 0u64;
    let mut active: Vec<Vec<u32>> = vec![Vec::new(); tree.vtree.num_nodes()];
    'nodes: for node in 0..tree.layout.nodes.len() {
        let t = tree.layout.ids[node];
        let VtreeNode::Internal {
            left: l_child,
            right: r_child,
            ..
        } = *tree.vtree.node(t)
        else {
            unreachable!("layout.ids holds internal nodes");
        };
        let (l, r) = (tree.open.left[node] as u64, tree.open.right[node] as u64);
        if l + r == 0 {
            let _ = std::mem::take(&mut active[l_child.idx()]);
            let _ = std::mem::take(&mut active[r_child.idx()]);
            continue;
        }
        let s = tree.layout.nodes[node];
        let mut left = if l > 0 {
            take_open_child(tree.vtree, tree.reach, &mut active, l_child, s)
        } else {
            let _ = std::mem::take(&mut active[l_child.idx()]);
            Vec::new()
        };
        let right = if r > 0 {
            take_open_child(tree.vtree, tree.reach, &mut active, r_child, s)
        } else {
            let _ = std::mem::take(&mut active[r_child.idx()]);
            Vec::new()
        };
        debug_assert_eq!(left.len(), l as usize);
        debug_assert_eq!(right.len(), r as usize);
        if l * r == 0 {
            active[t.idx()] = if left.is_empty() { right } else { left };
            continue;
        }
        spend.scan(s.leaves() as u64);
        for (ia, &a) in left.iter().enumerate() {
            gather.read += r;
            gather.charge(spend);
            if spend.out() || spend.used() >= until {
                break 'nodes;
            }
            for (ib, &b) in right.iter().enumerate() {
                for (k, &(sx, sy)) in SIGNS.iter().enumerate() {
                    let at = seq + k as u64 * l * r + ia as u64 * r + ib as u64;
                    gather.offer(&[sx * (a as i32 + 1), sy * (b as i32 + 1)], node, at, batch);
                }
            }
            gather.trim(rank, spend);
        }
        gather.end_node(rank, spend);
        seq += 4 * l * r;
        left.extend_from_slice(&right);
        active[t.idx()] = left;
    }
    gather.finish(tree.layout, rank, spend)
}

/// Every `r`-set of a node's variables in `nodes` not taken by a smaller node,
/// with each of its sign patterns, as [`Gather`] keeps them. `seen` holds the
/// sets already taken. Each set read is charged one unit.
fn set_cells(
    tree: &Tree<'_>,
    nodes: &[(usize, Vec<u32>)],
    r: usize,
    seen: &mut FxHashSet<[u32; 3]>,
    batch: &ModelBatch,
    rank: &mut Rank,
    spend: &mut StepSpend,
) -> Cells {
    let mut gather = Gather::new(tree.formula, r, r == 3, tree.keep);
    let mut lits = vec![0i32; r];
    let until = spend.gather_until();
    let mut seq = 0u64;
    for (node, open) in nodes {
        gather.charge(spend);
        if spend.out() || spend.used() >= until {
            break;
        }
        for_each_subset(open.len(), r, |ix| {
            let mut key = [u32::MAX; 3];
            for (k, &j) in ix.iter().enumerate() {
                key[k] = open[j];
            }
            if !seen.insert(key) {
                return;
            }
            gather.read += 1;
            for signs in 0..1u32 << r {
                for (k, &j) in ix.iter().enumerate() {
                    let v = open[j] as i32 + 1;
                    lits[k] = if (signs >> (r - 1 - k)) & 1 == 0 {
                        v
                    } else {
                        -v
                    };
                }
                gather.offer(&lits, *node, seq, batch);
                seq += 1;
            }
            gather.trim(rank, spend);
        });
        gather.end_node(rank, spend);
    }
    gather.finish(tree.layout, rank, spend)
}

/// Call `f` with each `r`-subset of `0..k` as increasing indices, in
/// lexicographic order.
fn for_each_subset(k: usize, r: usize, mut f: impl FnMut(&[usize])) {
    if r > k {
        return;
    }
    let mut ix: Vec<usize> = (0..r).collect();
    loop {
        f(&ix);
        let Some(j) = (0..r).rev().find(|&j| ix[j] < k - r + j) else {
            return;
        };
        ix[j] += 1;
        for m in j + 1..r {
            ix[m] = ix[m - 1] + 1;
        }
    }
}

/// Mark `NotPrime` every ternary cell in a state `which` accepts that holds a
/// binary clause the pair cells know to be implied.
fn drop_not_prime(pairs: &Cells, triples: &mut Cells, which: impl Fn(Cell) -> bool) {
    let implied: FxHashSet<(i32, i32)> = pairs
        .with(Cell::implied)
        .map(|i| {
            let l = pairs.lits(i);
            (l[0], l[1])
        })
        .collect();
    if implied.is_empty() {
        return;
    }
    for i in 0..triples.len() {
        if !which(triples.status[i]) {
            continue;
        }
        // Both kinds of cell list their variables in index order.
        let t = triples.lits(i);
        if [(0, 1), (0, 2), (1, 2)]
            .iter()
            .any(|&(a, b)| implied.contains(&(t[a], t[b])))
        {
            triples.status[i] = Cell::NotPrime;
        }
    }
}

/// Up to 64 models, one bit per model in each variable's word.
struct ModelBatch {
    words: Vec<u64>,
    count: usize,
}

impl ModelBatch {
    fn new(vars: usize) -> Self {
        ModelBatch {
            words: vec![0; vars],
            count: 0,
        }
    }

    fn push(&mut self, model: &[i32]) {
        let bit = 1u64 << self.count;
        for (w, &v) in self.words.iter_mut().zip(model) {
            if v > 0 {
                *w |= bit;
            }
        }
        self.count += 1;
    }

    /// Whether some model in this batch falsifies every literal of `lits`.
    fn refutes(&self, lits: &[i32]) -> bool {
        let full = if self.count == 64 {
            u64::MAX
        } else {
            (1u64 << self.count) - 1
        };
        let mut f = full;
        for &l in lits {
            let w = self.words[l.unsigned_abs() as usize - 1];
            f &= if l > 0 { !w } else { w };
        }
        f != 0
    }
}

/// Stamped per-variable model cache so single-model refutation reads each
/// referenced variable from CaDiCaL at most once per SAT answer.
struct ModelCache {
    stamp: Vec<u32>,
    val: Vec<bool>,
    generation: u32,
}

impl ModelCache {
    fn new(vars: usize) -> Self {
        ModelCache {
            stamp: vec![0; vars],
            val: vec![false; vars],
            generation: 0,
        }
    }

    fn next_model(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.stamp.fill(0);
            self.generation = 1;
        }
    }

    #[inline]
    fn is_true(&mut self, solver: &mut CaDiCal, var_idx: usize) -> bool {
        if self.stamp[var_idx] != self.generation {
            self.stamp[var_idx] = self.generation;
            self.val[var_idx] = solver.val(var_idx as i32 + 1) > 0;
        }
        self.val[var_idx]
    }
}

// ── Spending ────────────────────────────────────────────────────────────────

/// Stops a call at the wall deadline, when there is one, or when the
/// drought ends the proof steps.
struct Stop {
    at: Option<Instant>,
    drought_at: Rc<Shared<Option<Instant>>>,
}

impl Terminator for Stop {
    fn terminated(&mut self) -> bool {
        let now = Instant::now();
        self.at.is_some_and(|d| now >= d) || self.drought_at.get().is_some_and(|d| now >= d)
    }
}

/// The allowance as the pass's stages spend it.
struct StepSpend {
    /// What has been charged; its limit is where the current stage ends.
    base: Spend,
    /// When the last clause that could be emitted was proven, in the clock's
    /// currency spent; the drought counts from here. `Duration::MAX`
    /// while no drought is counted.
    last_proof: Duration,
    /// While the drought is counted under the wall clock, the instant it
    /// ends the proof steps, shared with each [`Stop`].
    drought_at: Rc<Shared<Option<Instant>>>,
    /// When the drought ended the proof steps.
    dried: Option<Duration>,
    /// How long the proof steps go on without a proof.
    drought: Duration,
    /// Literals scanned so far.
    scanned: u64,
    /// How far a proof stage may go on past the stage's limit while proofs keep coming
    /// ([`EXTEND_FACTOR`]); zero when it may not.
    bound: Duration,
    /// Whether the proof steps have begun and not yet ended.
    proving: bool,
    /// Whether the current proof stage went on past its limit.
    extended: bool,
}

impl StepSpend {
    fn new(base: Spend, drought: Duration, bound: Duration) -> Self {
        StepSpend {
            base,
            drought,
            bound,
            proving: false,
            extended: false,
            scanned: 0,
            last_proof: Duration::ZERO,
            drought_at: Rc::new(Shared::new(None)),
            dried: None,
        }
    }

    fn used(&self) -> Duration {
        self.base.used()
    }

    /// Whether the current stage is over: its limit reached, or, in the proof
    /// steps, the drought. A proof stage past its limit goes on while the last
    /// drought window had a proof, up to `bound`; a drought there ends the
    /// stage, not the pass.
    fn out(&mut self) -> bool {
        let used = self.used();
        if self.armed() && self.dried.is_none() {
            let silent = used.saturating_sub(self.last_proof);
            if self.proving && used >= self.base.limit && self.bound > self.base.limit {
                let over = silent >= self.drought || used >= self.bound;
                self.extended |= !over;
                return over;
            }
            if silent >= self.drought {
                self.dried = Some(used);
            }
        }
        used >= self.base.limit || (self.armed() && self.dried.is_some())
    }

    /// `end`, where the pass's stages end, moved by how far the proof stage
    /// just over went on past its limit, but not past `bound`. After such a
    /// stage the drought counts anew, since its own drought ended only it.
    fn moved(&mut self, end: Duration) -> Duration {
        if !std::mem::take(&mut self.extended) {
            return end;
        }
        // Past the run's deadline `used` reads as `Duration::MAX`.
        let used = self.used();
        self.last_proof = used;
        end.saturating_add(used.saturating_sub(self.base.limit))
            .min(self.bound)
            .max(end)
    }

    /// Whether the current stage's limit is reached, the drought aside.
    fn past_limit(&self) -> bool {
        self.base.out()
    }

    fn armed(&self) -> bool {
        self.last_proof != Duration::MAX
    }

    /// Count the drought, from the last proof.
    fn arm(&mut self) {
        if !self.base.meter.deterministic() {
            let silent = self.used().saturating_sub(self.last_proof);
            self.drought_at
                .set(Some(Instant::now() + self.drought.saturating_sub(silent)));
        }
    }

    /// Stop counting the drought.
    fn disarm(&mut self) {
        self.proving = false;
        self.last_proof = Duration::MAX;
        self.drought_at.set(None);
    }

    /// Count the drought from now: the proofs start.
    fn restart_drought(&mut self) {
        self.proving = true;
        self.dried = None;
        self.last_proof = self.used();
        self.arm();
    }

    /// Where gathering candidates ends: [`GATHER_SHARE`] of what is left of
    /// the current stage.
    fn gather_until(&self) -> Duration {
        let used = self.used();
        used + self.base.limit.saturating_sub(used).mul_f64(GATHER_SHARE)
    }

    fn proved(&mut self) {
        if self.armed() {
            self.last_proof = self.used();
            self.arm();
        }
    }

    /// The wall instant at which the current stage ends; under the
    /// deterministic clock, where charged work stops the pass and each call is
    /// bounded by its conflict cap, only the run's backstop.
    fn stop(&self) -> Stop {
        Stop {
            at: self.base.meter.wall_stop(
                (!self.base.meter.deterministic())
                    .then(|| Instant::now() + self.base.limit.saturating_sub(self.used())),
            ),
            drought_at: Rc::clone(&self.drought_at),
        }
    }

    /// Run one solver call, charging what its search did.
    fn call(&mut self, solver: &mut CaDiCal, call: SolverCall) -> Status {
        self.base
            .meter
            .call(PreprocessPhase::Implicates, solver, call)
    }

    /// Charge `literals` scanned, a unit per [`LITERALS_PER_UNIT`].
    fn scan(&mut self, literals: u64) {
        let before = self.scanned / LITERALS_PER_UNIT;
        self.scanned += literals;
        self.base
            .meter
            .charge(self.scanned / LITERALS_PER_UNIT - before);
    }
}

// ── Proving ─────────────────────────────────────────────────────────────────

fn add_clause(solver: &mut CaDiCal, lits: &[i32]) {
    for &l in lits {
        solver.add(l);
    }
    solver.add(0);
}

/// Freeze every variable a clause of `formula` holds, so no later call
/// eliminates one. The proofs assume candidate literals, and CaDiCaL scans its
/// whole extension stack before each call that names a literal elimination
/// took out. Freezing after the models are drawn keeps the models as an
/// unfrozen session finds them. A variable no clause holds is left alone:
/// freezing it would make the solver decide it.
fn freeze_occurring(solver: &mut CaDiCal, formula: &CnfFormula) {
    let freq = crate::cnf::occ::frequency(formula.clauses(), formula.num_vars() as usize);
    for (v, &f) in freq.iter().enumerate() {
        if f > 0 {
            solver.freeze(VarId::from_idx(v).to_dimacs());
        }
    }
}

/// The seed model and up to `MODELS - 1` more with random phases; none when
/// the formula is unsatisfiable or no model is found.
fn draw_models(solver: &mut CaDiCal, n: usize, spend: &mut StepSpend) -> Option<ModelBatch> {
    let mut bounded = Bounded::new(solver, spend.stop());
    let mut batch = ModelBatch::new(n);
    let mut rng = SmallRng::seed_from_u64(PHASE_SEED);
    let last_cap = PAIR_CAPS[PAIR_CAPS.len() - 1];
    for k in 0..MODELS {
        if k > 0 && (batch.count == 0 || spend.out()) {
            break;
        }
        if k > 0 {
            use rand::RngExt;
            for v in 1..=n as i32 {
                bounded.phase(if rng.random::<bool>() { v } else { -v });
            }
        }
        bounded.limit(c"conflicts", last_cap);
        match spend.call(&mut bounded, SolverCall::Solve) {
            Status::Satisfiable => batch.push(&read_model(&mut bounded, n)),
            Status::Unsatisfiable => break,
            Status::Unknown => {}
        }
    }
    for v in 1..=n as i32 {
        bounded.unphase(v);
    }
    (batch.count > 0).then_some(batch)
}

/// Mark the open candidates that hold a literal the formula implies on its
/// own.
fn screen(solver: &mut CaDiCal, cells: &mut [&mut Cells], spend: &mut StepSpend) {
    let units = find_units(solver, cells, spend);
    for c in cells.iter_mut() {
        c.drop_units(&units);
    }
}

/// Literals the formula implies on its own among those of the open cells,
/// within the stage's limit whatever the drought. Returns them sorted.
fn find_units(solver: &mut CaDiCal, cells: &[&mut Cells], spend: &mut StepSpend) -> Vec<i32> {
    let mut lits = Vec::new();
    for c in cells {
        for &idx in &c.active {
            let i = idx as usize;
            if c.status[i] == Cell::Open {
                lits.extend_from_slice(c.lits(i));
            }
        }
    }
    lits.sort_unstable();
    lits.dedup();
    let mut units = Vec::new();
    for l in lits {
        if spend.past_limit() {
            break;
        }
        solver.assume(-l);
        if spend.call(solver, SolverCall::Propagate) == Status::Unsatisfiable {
            units.push(l);
        }
    }
    units
}

/// The pair step: the screen, the propagation tries, then the proof rounds,
/// the drought counted from their start. Returns whether the allowance ran
/// out.
fn prove_pairs(
    formula: &CnfFormula,
    solver: &mut CaDiCal,
    cells: &mut Cells,
    rank: &mut Rank,
    spend: &mut StepSpend,
) -> bool {
    let n = formula.num_vars() as usize;
    screen(solver, &mut [&mut *cells], spend);
    let mut cache = ModelCache::new(n);
    propagation_tries(formula, solver, cells, rank, &mut cache, spend);
    spend.restart_drought();
    let order = cells.order();
    let finished = PAIR_CAPS.iter().all(|&cap| {
        proof_round(
            solver,
            cells,
            &order,
            cap,
            &mut cache,
            spend,
            &mut AlsoRefute::None,
        )
    });
    spend.out() || (!finished && cells.count(Cell::Deferred) > 0)
}

/// The triple step's proofs: per round, the binary candidates, then the
/// ternary ones that hold no proven binary clause. Returns whether the
/// allowance ran out.
fn prove_triples(
    formula: &CnfFormula,
    solver: &mut CaDiCal,
    pairs: &mut Cells,
    triples: &mut Cells,
    spend: &mut StepSpend,
) -> bool {
    let n = formula.num_vars() as usize;
    screen(solver, &mut [&mut *pairs, &mut *triples], spend);
    let porder = pairs.order();
    let torder = triples.order();
    let triple_vars = triples.open_vars();
    let mut cache = ModelCache::new(n);
    // Models the binary calls return reach the ternary cells 64 at a time,
    // before each ternary round.
    let mut queued: Vec<ModelBatch> = Vec::new();
    let mut finished = true;
    for &cap in &TRIPLE_CAPS {
        let pairs_done = proof_round(
            solver,
            pairs,
            &porder,
            cap,
            &mut cache,
            spend,
            &mut AlsoRefute::Queue {
                batches: &mut queued,
                vars: &triple_vars,
                n,
            },
        );
        drop_not_prime(pairs, triples, Cell::open);
        for b in &queued {
            let read = triples.refute(b);
            spend.scan(read);
        }
        queued.clear();
        finished = pairs_done
            && proof_round(
                solver,
                triples,
                &torder,
                cap,
                &mut cache,
                spend,
                &mut AlsoRefute::Cells(pairs),
            );
        if !finished {
            break;
        }
    }
    drop_not_prime(pairs, triples, Cell::proven);
    spend.out() || (!finished && pairs.count(Cell::Deferred) + triples.count(Cell::Deferred) > 0)
}

/// One round at conflict cap `cap` over the open cells of `order`, then, when
/// a search proved some, one pass of propagation alone over them, which the
/// clauses proven since can now settle. Every model an answer gives refutes
/// the open cells and is passed to `also`. Returns whether the round finished
/// inside the allowance.
fn proof_round(
    solver: &mut CaDiCal,
    cells: &mut Cells,
    order: &[usize],
    cap: i32,
    cache: &mut ModelCache,
    spend: &mut StepSpend,
    also: &mut AlsoRefute<'_>,
) -> bool {
    let before = cells.count(Cell::BySearch);
    search_round(solver, cells, order, cap, cache, spend, also)
        && (cells.count(Cell::BySearch) == before || propagation_pass(solver, cells, order, spend))
}

/// Propagation alone under the negation of [`PROPAGATION_TRIES`] open cells,
/// within the stage's limit whatever the drought: when more are open, the
/// half of highest score, best first, then the other half spread evenly over
/// the rest in score order (ties to the earlier in candidate order); else all,
/// in candidate order. The tries run on a solver of their own that holds the
/// formula alone, so the solver of the search rounds is changed only by the
/// clauses they prove, which it is given.
fn propagation_tries(
    formula: &CnfFormula,
    solver: &mut CaDiCal,
    cells: &mut Cells,
    rank: &mut Rank,
    cache: &mut ModelCache,
    spend: &mut StepSpend,
) {
    let mut tries: Vec<(f64, usize)> = cells.with(|s| s == Cell::Open).map(|i| (0.0, i)).collect();
    if tries.len() > PROPAGATION_TRIES {
        for (score, i) in &mut tries {
            *score = rank.score(cells.lits(*i), spend);
        }
        tries.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let best = PROPAGATION_TRIES / 2;
        let spread = PROPAGATION_TRIES - best;
        let rest = tries.len() - best;
        tries = (0..best)
            .map(|k| tries[k])
            .chain((0..spread).map(|k| tries[best + k * rest / spread]))
            .collect();
    }
    if tries.is_empty() {
        return;
    }
    let Some(mut own) = CaDiCal::new() else {
        return;
    };
    own.add_formula(formula);
    spend.scan(
        formula
            .clauses()
            .iter()
            .map(|c| c.literals.len() as u64)
            .sum(),
    );
    for (_, i) in tries {
        if spend.past_limit() {
            break;
        }
        if !cells.status[i].open() {
            continue;
        }
        match propagate_negation(&mut own, cells, i, spend) {
            Status::Unsatisfiable => {
                mark_proven(&mut own, cells, i, Cell::ByPropagation, spend);
                add_clause(solver, cells.lits(i));
            }
            Status::Satisfiable => {
                refute_by_answer(&mut own, cells, cache, spend, &mut AlsoRefute::None);
            }
            Status::Unknown => {}
        }
    }
}

fn mark_proven(
    solver: &mut CaDiCal,
    cells: &mut Cells,
    i: usize,
    how: Cell,
    spend: &mut StepSpend,
) {
    cells.status[i] = how;
    if cells.emits {
        spend.proved();
    }
    add_clause(solver, cells.lits(i));
}

/// What propagation under the negation of cell `i` gives.
fn propagate_negation(
    solver: &mut CaDiCal,
    cells: &Cells,
    i: usize,
    spend: &mut StepSpend,
) -> Status {
    for &l in cells.lits(i) {
        solver.assume(-l);
    }
    spend.call(solver, SolverCall::Propagate)
}

/// Each open cell of `order` in turn: propagation, then a search capped at
/// `cap`. Returns whether it finished inside the allowance.
fn search_round(
    solver: &mut CaDiCal,
    cells: &mut Cells,
    order: &[usize],
    cap: i32,
    cache: &mut ModelCache,
    spend: &mut StepSpend,
    also: &mut AlsoRefute<'_>,
) -> bool {
    for &i in order {
        if !cells.status[i].open() {
            continue;
        }
        if spend.out() {
            return false;
        }
        match propagate_negation(solver, cells, i, spend) {
            Status::Unsatisfiable => {
                mark_proven(solver, cells, i, Cell::ByPropagation, spend);
                continue;
            }
            Status::Satisfiable => {
                refute_by_answer(solver, cells, cache, spend, also);
                continue;
            }
            Status::Unknown => {}
        }
        for &l in cells.lits(i) {
            solver.assume(-l);
        }
        solver.limit(c"conflicts", cap);
        match spend.call(solver, SolverCall::Solve) {
            Status::Unsatisfiable => mark_proven(solver, cells, i, Cell::BySearch, spend),
            Status::Satisfiable => refute_by_answer(solver, cells, cache, spend, also),
            Status::Unknown if spend.out() => return false,
            Status::Unknown => cells.status[i] = Cell::Deferred,
        }
    }
    true
}

fn refute_by_answer(
    solver: &mut CaDiCal,
    cells: &mut Cells,
    cache: &mut ModelCache,
    spend: &mut StepSpend,
    also: &mut AlsoRefute<'_>,
) {
    cache.next_model();
    let read = cells.refute_from_solver(solver, cache);
    spend.scan(read);
    match also {
        AlsoRefute::None => {}
        AlsoRefute::Queue { batches, vars, n } => {
            if batches.last().is_none_or(|b| b.count == 64) {
                batches.push(ModelBatch::new(*n));
            }
            let batch = batches.last_mut().expect("just pushed or non-empty");
            let bit = 1u64 << batch.count;
            for &v in *vars {
                if cache.is_true(solver, v as usize) {
                    batch.words[v as usize] |= bit;
                }
            }
            batch.count += 1;
        }
        AlsoRefute::Cells(other) => {
            let read = other.refute_from_solver(solver, cache);
            spend.scan(read);
        }
    }
}

/// One pass of propagation alone over the open cells of `order`. Returns
/// whether it finished inside the allowance.
fn propagation_pass(
    solver: &mut CaDiCal,
    cells: &mut Cells,
    order: &[usize],
    spend: &mut StepSpend,
) -> bool {
    for &i in order {
        if !cells.status[i].open() {
            continue;
        }
        if spend.out() {
            return false;
        }
        if propagate_negation(solver, cells, i, spend) == Status::Unsatisfiable {
            mark_proven(solver, cells, i, Cell::ByPropagation, spend);
        }
    }
    true
}

// ── The local check ─────────────────────────────────────────────────────────

/// The proven ternary cells that the clauses inside their home node, the
/// formula's and the kept binary ones, do not imply: those a capped search
/// over that part alone finds a model against. One solver holds every clause
/// guarded by a selector of its lowest common ancestor, and a node's selector
/// switches on its children's, so assuming a node's selector switches on
/// exactly the clauses inside it.
/// First selector variable id for `local_check`, if every selector
/// `num_vars + 1 ..= num_vars + num_nodes` fits in positive DIMACS `i32` ids.
pub(super) fn selector_base(num_vars: u32, num_nodes: usize) -> Option<i32> {
    let base = i32::try_from(num_vars).ok()?.checked_add(1)?;
    if num_nodes > 0 {
        let last_offset = i32::try_from(num_nodes - 1).ok()?;
        base.checked_add(last_offset)?;
    }
    Some(base)
}

fn local_check(
    formula: &CnfFormula,
    vtree: &Vtree,
    layout: &Layout,
    kept_pairs: &[Vec<i32>],
    triples: &Cells,
    spend: &mut StepSpend,
) -> Vec<usize> {
    let proven: Vec<usize> = triples.with(Cell::proven).collect();
    let mut emitted = Vec::new();
    if proven.is_empty() {
        return emitted;
    }
    let Some(base) = selector_base(formula.num_vars(), vtree.num_nodes()) else {
        return emitted;
    };
    let Some(mut solver) = CaDiCal::new() else {
        return emitted;
    };
    let select = |t: VtreeIdx| base + i32::try_from(t.0).expect("selector_base checked num_nodes");
    for t in 0..vtree.num_nodes() {
        let t = VtreeIdx(t as u32);
        if let Some(p) = vtree.node(t).parent() {
            add_clause(&mut solver, &[-select(p), select(t)]);
        }
    }
    let mut guarded = Vec::new();
    let clauses = formula
        .clauses()
        .iter()
        .map(|c| {
            c.literals
                .iter()
                .map(|l| l.to_dimacs())
                .collect::<Vec<i32>>()
        })
        .chain(kept_pairs.iter().cloned());
    for c in clauses {
        let (t, _, _) = layout.lca(vtree, &c);
        guarded.clear();
        guarded.extend_from_slice(&c);
        guarded.push(-select(t));
        add_clause(&mut solver, &guarded);
    }
    let cap = TRIPLE_CAPS[TRIPLE_CAPS.len() - 1];
    let mut solver = Bounded::new(&mut solver, spend.stop());
    for i in proven {
        if spend.out() {
            break;
        }
        let home = select(layout.ids[triples.node[i] as usize]);
        let assume = |s: &mut CaDiCal| {
            s.assume(home);
            for &l in triples.lits(i) {
                s.assume(-l);
            }
        };
        assume(&mut solver);
        if spend.call(&mut solver, SolverCall::Propagate) == Status::Unsatisfiable {
            continue;
        }
        assume(&mut solver);
        solver.limit(c"conflicts", cap);
        match spend.call(&mut solver, SolverCall::Solve) {
            Status::Satisfiable => emitted.push(i),
            Status::Unknown if spend.out() => break,
            Status::Unsatisfiable | Status::Unknown => {}
        }
    }
    emitted
}

// ── Minimizing ──────────────────────────────────────────────────────────────

/// The clauses of `cands`, taken in the given order, that unit propagation
/// inside their window, over the formula, the `fixed` clauses and the other
/// candidates not yet dropped, does not already prove. A window is the
/// leaves `lo..hi` of the clause's lowest common ancestor. Not bounded by the
/// allowance; its work is charged.
fn minimize(
    formula: &CnfFormula,
    layout: &Layout,
    fixed: &[Vec<i32>],
    cands: &[(&[i32], u32, u32)],
    spend: &mut StepSpend,
) -> Vec<Vec<i32>> {
    let mut units = ScopedUnits::new(formula.num_vars() as usize);
    let var = |l: &i32| l.unsigned_abs() as usize - 1;
    for clause in formula.clauses() {
        let lits: Vec<i32> = clause.literals.iter().map(|l| l.to_dimacs()).collect();
        let (lo, hi) = layout.span_of(lits.iter().map(var));
        units.push(&lits, lo, hi);
    }
    for c in fixed {
        let (lo, hi) = layout.span_of(c.iter().map(var));
        units.push(c, lo, hi);
    }
    let ids: Vec<usize> = cands
        .iter()
        .map(|(lits, _, _)| {
            let (lo, hi) = layout.span_of(lits.iter().map(var));
            units.push(lits, lo, hi)
        })
        .collect();
    let mut kept = Vec::new();
    let mut negated = Vec::new();
    for (&(lits, lo, hi), id) in cands.iter().zip(ids) {
        units.set_active(id, false);
        negated.clear();
        negated.extend(lits.iter().map(|l| -l));
        let (refuted, read) = units.refutes(&negated, lo, hi);
        spend.scan(read);
        if !refuted {
            units.set_active(id, true);
            kept.push(lits.to_vec());
        }
    }
    kept
}

/// The kept proven pair cells' clauses: largest nodes first, a node's cells
/// in candidate order.
fn minimize_pairs(
    formula: &CnfFormula,
    layout: &Layout,
    cells: &Cells,
    spend: &mut StepSpend,
) -> Vec<Vec<i32>> {
    let mut proven: Vec<usize> = cells.with(Cell::proven).collect();
    proven.sort_by_key(|&i| (std::cmp::Reverse(cells.span[i].leaves()), i));
    let cands: Vec<(&[i32], u32, u32)> = proven
        .iter()
        .map(|&i| (cells.lits(i), cells.span[i].lo, cells.span[i].hi))
        .collect();
    minimize(formula, layout, &[], &cands, spend)
}

/// The kept emitted triple cells' clauses, over the formula and the kept
/// binary clauses: largest lowest common ancestor first, then by literals.
fn minimize_triples(
    formula: &CnfFormula,
    vtree: &Vtree,
    layout: &Layout,
    kept_pairs: &[Vec<i32>],
    cells: &Cells,
    emitted: &[usize],
    spend: &mut StepSpend,
) -> Vec<Vec<i32>> {
    let mut cands: Vec<(&[i32], u32, u32)> = emitted
        .iter()
        .map(|&i| {
            let (_, lo, hi) = layout.lca(vtree, cells.lits(i));
            (cells.lits(i), lo, hi)
        })
        .collect();
    cands.sort_by(|a, b| (b.2 - b.1).cmp(&(a.2 - a.1)).then_with(|| a.0.cmp(b.0)));
    minimize(formula, layout, kept_pairs, &cands, spend)
}
