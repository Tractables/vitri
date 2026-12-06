//! Marks the AND and OR gates that no constraint needs as a variable.
//!
//! A constraint (a clause outside every definition, or the definition of a gate
//! that stays a variable) is rewritten over the operands of the defined gates it
//! holds when those operands are already pairwise adjacent in the formula: some
//! clause holds each pair. A gate that no rewritten constraint holds is marked.
//! Every rewritten scope is a clique of the formula's primal graph, so the
//! constraints over the unmarked variables fit any tree decomposition of the
//! formula with the marked gates deleted from its bags.

use rustc_hash::FxHashMap;

use crate::cnf::Clause;
use crate::cnf::VarId;
use crate::preprocess::gates::{AndOrDefinition, and_or_definitions};

/// What [`inline_marks`] decided, and the counts behind it.
#[derive(Clone, Debug, Default)]
pub struct InlineMarks {
    /// The marked gates, in variable order.
    pub marked: Vec<VarId>,
    /// Variables occurring in some clause.
    pub variables: usize,
    /// Variables with an AND or OR definition.
    pub definitions: usize,
    /// Defined variables that no clause outside the definitions reads, directly
    /// or through other definitions.
    pub dropped: usize,
    /// Defined variables that some rewritten constraint still holds.
    pub kept: usize,
    /// Constraints that hold a defined variable other than their own output.
    pub readers_with_gate: usize,
    /// Of those, the constraints rewritten over operands.
    pub rewritten: usize,
    /// Unmarked variables in a clause that holds a marked one.
    pub held: usize,
    /// Variables of clauses without a marked or dropped variable that are not
    /// in `held`.
    pub clausal_outside_held: usize,
    /// Largest scope of a rewritten constraint before its rewrite.
    pub largest_before: usize,
    /// Largest scope of a rewritten constraint after its rewrite.
    pub largest_after: usize,
    /// Adjacency questions answered by scanning an occurrence list.
    pub adjacency_scans: u64,
    /// Constraints left as they are although trading some of their gates for
    /// the operands not already in scope would make the scope strictly smaller.
    pub shrink_only: usize,
    /// The first pairs found not adjacent, at most 20.
    pub refused_pairs: Vec<(VarId, VarId)>,
}

/// How many refused pairs [`InlineMarks::refused_pairs`] keeps.
const REFUSED_SAMPLE: usize = 20;

/// Finds the AND and OR definitions of `clauses` and marks the gates that no
/// constraint holds once each is rewritten over adjacent operands.
pub fn inline_marks(clauses: &[Clause], num_vars: u32) -> InlineMarks {
    marks_and_definitions(clauses, num_vars, true).0
}

/// [`inline_marks`], with every variable's definition as the pass used it;
/// `shrink_only` is counted only when `census` asks for it.
pub(crate) fn marks_and_definitions(
    clauses: &[Clause],
    num_vars: u32,
    census: bool,
) -> (InlineMarks, Vec<Option<AndOrDefinition>>) {
    let n = num_vars as usize;
    let definitions = and_or_definitions(clauses, num_vars);
    let mut in_definition = vec![false; clauses.len()];
    for d in definitions.iter().flatten() {
        for &ci in &d.clauses {
            in_definition[ci] = true;
        }
    }
    let mut out = InlineMarks {
        definitions: definitions.iter().flatten().count(),
        ..InlineMarks::default()
    };
    let mut pass = Pass::new(clauses, n, &definitions);
    pass.census = census;

    // Readers: the clauses outside the definitions, then the definition of every
    // gate a finished scope holds.
    let mut kept = vec![false; n];
    let mut queue: Vec<VarId> = Vec::new();
    let mut finish = |scope: &[VarId], own: Option<VarId>, queue: &mut Vec<VarId>| {
        for &v in scope {
            if definitions[v.idx()].is_some() && Some(v) != own && !kept[v.idx()] {
                kept[v.idx()] = true;
                queue.push(v);
            }
        }
    };
    for (ci, clause) in clauses.iter().enumerate() {
        if in_definition[ci] {
            continue;
        }
        let scope: Vec<VarId> = clause.literals.iter().map(|l| l.var).collect();
        let scope = pass.rewrite(scope, None, &mut out);
        finish(&scope, None, &mut queue);
    }
    while let Some(g) = queue.pop() {
        let mut scope = definitions[g.idx()]
            .as_ref()
            .map_or_else(Vec::new, |d| d.inputs.clone());
        scope.push(g);
        let scope = pass.rewrite(scope, Some(g), &mut out);
        finish(&scope, Some(g), &mut queue);
    }
    out.adjacency_scans = pass.scans;
    out.refused_pairs = pass.refused;

    // Reached: read by a clause outside the definitions, directly or through the
    // definitions of reached gates.
    let mut reached = vec![false; n];
    let mut stack: Vec<VarId> = Vec::new();
    for (ci, clause) in clauses.iter().enumerate() {
        if !in_definition[ci] {
            for l in &clause.literals {
                if !reached[l.var.idx()] {
                    reached[l.var.idx()] = true;
                    stack.push(l.var);
                }
            }
        }
    }
    while let Some(v) = stack.pop() {
        if let Some(d) = &definitions[v.idx()] {
            for &w in &d.inputs {
                if !reached[w.idx()] {
                    reached[w.idx()] = true;
                    stack.push(w);
                }
            }
        }
    }
    let mut marked = vec![false; n];
    let mut gone = vec![false; n];
    for v in 0..n {
        if definitions[v].is_none() {
            continue;
        }
        gone[v] = true;
        if !reached[v] {
            out.dropped += 1;
        } else if kept[v] {
            out.kept += 1;
            gone[v] = false;
        } else {
            marked[v] = true;
            out.marked.push(VarId::from_idx(v));
        }
    }

    let mut occurs = vec![false; n];
    let mut held = vec![false; n];
    let mut clausal = vec![false; n];
    for clause in clauses {
        let vars = || clause.literals.iter().map(|l| l.var.idx());
        vars().for_each(|v| occurs[v] = true);
        if vars().any(|v| marked[v]) {
            vars().filter(|&v| !gone[v]).for_each(|v| held[v] = true);
        } else if !vars().any(|v| gone[v]) {
            vars().for_each(|v| clausal[v] = true);
        }
    }
    out.variables = occurs.iter().filter(|&&b| b).count();
    out.held = held.iter().filter(|&&b| b).count();
    out.clausal_outside_held = (0..n).filter(|&v| clausal[v] && !held[v]).count();
    (out, definitions)
}

/// The adjacency oracle and the rewrite of one constraint.
struct Pass<'a> {
    definitions: &'a [Option<AndOrDefinition>],
    /// The clauses of each variable.
    occurrences: Vec<Vec<u32>>,
    /// Per variable, the literal slots its clauses give to other variables: an
    /// upper bound on how many variables it is adjacent to.
    slots: Vec<u64>,
    memo: FxHashMap<u64, bool>,
    scans: u64,
    refused: Vec<(VarId, VarId)>,
    /// `stamp[v] == epoch`: v is in the scope being rewritten.
    stamp: Vec<u32>,
    epoch: u32,
    /// `decided[v] == round`: whether new variable v fits this round's scope
    /// is known, and is `fit[v]`.
    decided: Vec<u32>,
    fit: Vec<bool>,
    round: u32,
    /// Whether to count `shrink_only`, which only the census reports.
    census: bool,
}

impl<'a> Pass<'a> {
    fn new(clauses: &'a [Clause], n: usize, definitions: &'a [Option<AndOrDefinition>]) -> Self {
        let mut occurrences: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut slots = vec![0u64; n];
        for (ci, clause) in clauses.iter().enumerate() {
            for l in &clause.literals {
                occurrences[l.var.idx()].push(ci as u32);
                slots[l.var.idx()] += clause.literals.len() as u64 - 1;
            }
        }
        Pass {
            definitions,
            occurrences,
            slots,
            memo: FxHashMap::default(),
            scans: 0,
            refused: Vec::new(),
            stamp: vec![0; n],
            epoch: 0,
            decided: vec![0; n],
            fit: vec![false; n],
            round: 0,
            census: false,
        }
    }

    /// Whether some clause holds both `a` and `b`: whether their occurrence
    /// lists, both in clause order, meet. Each clause of the shorter list is
    /// looked up in the rest of the longer one, so a test costs the shorter
    /// list times the logarithm of the longer, whatever the clauses' lengths.
    fn adjacent(&mut self, a: VarId, b: VarId) -> bool {
        let (lo, hi) = if a.idx() < b.idx() { (a, b) } else { (b, a) };
        let key = ((lo.idx() as u64) << 32) | hi.idx() as u64;
        if let Some(&known) = self.memo.get(&key) {
            return known;
        }
        let (short, long) = if self.occurrences[a.idx()].len() <= self.occurrences[b.idx()].len() {
            (&self.occurrences[a.idx()], &self.occurrences[b.idx()])
        } else {
            (&self.occurrences[b.idx()], &self.occurrences[a.idx()])
        };
        self.scans += 1;
        let mut rest: &[u32] = long;
        let found = short.iter().any(|&ci| {
            let at = rest.partition_point(|&cj| cj < ci);
            rest = &rest[at..];
            rest.first() == Some(&ci)
        });
        self.memo.insert(key, found);
        if !found && self.refused.len() < REFUSED_SAMPLE {
            self.refused.push((lo, hi));
        }
        found
    }

    /// The defined gates of `scope` other than `own`, sorted.
    fn gates_of(&self, scope: &[VarId], own: Option<VarId>) -> Vec<VarId> {
        let mut gates: Vec<VarId> = scope
            .iter()
            .copied()
            .filter(|&v| Some(v) != own && self.definitions[v.idx()].is_some())
            .collect();
        gates.sort_unstable();
        gates
    }

    fn operands(&self, g: VarId) -> &'a [VarId] {
        self.definitions[g.idx()]
            .as_ref()
            .map_or(&[], |d| &d.inputs)
    }

    /// Whether new variable `u`, an operand of `gates[i]`, is adjacent to every
    /// other variable of the scope that replaces `gates` in a scope whose
    /// variables still in it are `old`, with `need` other variables. The
    /// operands of `gates[i]` share its long clause with `u`, so they are not
    /// asked. Decided once a round, whichever gate asks first.
    fn fits(&mut self, u: VarId, i: usize, gates: &[VarId], old: &[VarId], need: u64) -> bool {
        if self.decided[u.idx()] == self.round {
            return self.fit[u.idx()];
        }
        let mut fits = self.slots[u.idx()] >= need;
        if fits {
            fits = old.iter().all(|&v| self.adjacent(u, v));
        }
        for (j, &h) in gates.iter().enumerate() {
            if !fits {
                break;
            }
            if j == i {
                continue;
            }
            for &v in self.operands(h) {
                if v != u && self.stamp[v.idx()] != self.epoch && !self.adjacent(u, v) {
                    fits = false;
                    break;
                }
            }
        }
        self.decided[u.idx()] = self.round;
        self.fit[u.idx()] = fits;
        fits
    }

    /// `scope` with the sorted `gates` replaced by their operands, sorted.
    fn replaced(&self, scope: &[VarId], gates: &[VarId]) -> Vec<VarId> {
        let mut out: Vec<VarId> = scope
            .iter()
            .copied()
            .filter(|v| gates.binary_search(v).is_err())
            .collect();
        for &g in gates {
            out.extend_from_slice(self.operands(g));
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Rewrites one constraint's `scope` over operands while they are pairwise
    /// adjacent, and returns the scope it ends with.
    fn rewrite(
        &mut self,
        mut scope: Vec<VarId>,
        own: Option<VarId>,
        out: &mut InlineMarks,
    ) -> Vec<VarId> {
        let first = self.gates_of(&scope, own);
        if first.is_empty() {
            return scope;
        }
        out.readers_with_gate += 1;
        let before = scope.len();
        let mut rewritten = false;
        loop {
            let mut gates = self.gates_of(&scope, own);
            self.epoch += 1;
            for &v in &scope {
                self.stamp[v.idx()] = self.epoch;
            }
            while !gates.is_empty() {
                let next = self.replaced(&scope, &gates);
                let old: Vec<VarId> = next
                    .iter()
                    .copied()
                    .filter(|v| self.stamp[v.idx()] == self.epoch)
                    .collect();
                let need = next.len() as u64 - 1;
                self.round += 1;
                // A gate stays when each operand it brings in is adjacent to
                // every other variable of `next`; the gates that stay are tried
                // again until none is dropped.
                let mut stays = vec![true; gates.len()];
                for (i, &g) in gates.iter().enumerate() {
                    for &u in self.operands(g) {
                        if self.stamp[u.idx()] != self.epoch && !self.fits(u, i, &gates, &old, need)
                        {
                            stays[i] = false;
                            break;
                        }
                    }
                }
                if stays.iter().all(|&s| s) {
                    break;
                }
                let mut at = 0;
                gates.retain(|_| {
                    at += 1;
                    stays[at - 1]
                });
            }
            if gates.is_empty() {
                break;
            }
            scope = self.replaced(&scope, &gates);
            rewritten = true;
        }
        if rewritten {
            out.rewritten += 1;
            out.largest_before = out.largest_before.max(before);
            out.largest_after = out.largest_after.max(scope.len());
        } else if self.census && self.shrinks(&scope, &first) {
            out.shrink_only += 1;
        }
        scope
    }

    /// Whether some set of `gates` has fewer operands outside `scope` than
    /// members: a matching of the gates into those operands misses a gate.
    fn shrinks(&self, scope: &[VarId], gates: &[VarId]) -> bool {
        let mut sorted_scope = scope.to_vec();
        sorted_scope.sort_unstable();
        let mut index: FxHashMap<VarId, usize> = FxHashMap::default();
        let adjacency: Vec<Vec<usize>> = gates
            .iter()
            .map(|&g| {
                self.operands(g)
                    .iter()
                    .filter(|o| sorted_scope.binary_search(o).is_err())
                    .map(|&o| {
                        let next = index.len();
                        *index.entry(o).or_insert(next)
                    })
                    .collect()
            })
            .collect();
        if adjacency.iter().any(Vec::is_empty) {
            return true;
        }
        let mut owner: Vec<Option<usize>> = vec![None; index.len()];
        for g in 0..gates.len() {
            let mut seen = vec![false; index.len()];
            if !augment(g, &adjacency, &mut owner, &mut seen) {
                return true;
            }
        }
        false
    }
}

/// Kuhn's augmenting path from gate `g`.
fn augment(
    g: usize,
    adjacency: &[Vec<usize>],
    owner: &mut [Option<usize>],
    seen: &mut [bool],
) -> bool {
    for &o in &adjacency[g] {
        if seen[o] {
            continue;
        }
        seen[o] = true;
        if owner[o].is_none_or(|h| augment(h, adjacency, owner, seen)) {
            owner[o] = Some(g);
            return true;
        }
    }
    false
}
