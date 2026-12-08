//! The gates [`super::inline`] marks, set apart from the clauses preprocessing
//! works on.
//!
//! A marked gate is a function of the other variables through its AND or OR
//! definition, and once its readers are written over its operands no clause
//! needs it as a variable. So the plain count's preprocessing runs on the
//! clauses that hold no marked gate, with every marked gate fixed to false and
//! the variables the set-apart clauses read (the held variables) kept as
//! variables, and the set-apart clauses come back at the end, written over the
//! reduced variables, with the marked gates numbered after them. The count of
//! the result is the formula's: each marked gate takes the one value its
//! definition gives it.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::cnf::{Clause, CnfFormula, Literal, VarId, contains_empty_clause};

/// The clauses set apart from a formula, in its numbering.
pub(crate) struct GateSplit {
    /// Every clause that holds a marked gate, after unit propagation and
    /// equivalence substitution: the gates' readers and their definitions.
    pub clauses: Vec<Clause>,
    /// The marked gates, ascending.
    pub marked: Vec<VarId>,
    /// Each marked gate's definition, in the order of `marked`: a literal of
    /// the gate, and the literals whose conjunction it equals.
    pub definitions: Vec<(Literal, Vec<Literal>)>,
    /// The unmarked variables of `clauses`, ascending.
    pub held: Vec<VarId>,
}

/// Where preprocessing took a held variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Held {
    /// Equal to this literal of the formula the clauses are written into.
    Lit(Literal),
    /// Fixed to this value.
    Const(bool),
}

/// The marked gates of a formula whose variables above
/// [`unmarked`](Self::unmarked) are gates no constraint needs as a variable.
///
/// Each such variable has a definition: it equals the conjunction of some
/// literals (an OR gate is the conjunction of the negations, defining the
/// negated literal). Every other clause that holds one is a constraint over the
/// unmarked variables its gates read, directly or through other gates. The
/// formula's count is its count over the unmarked variables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GateMarks {
    /// The number of unmarked variables: variables `1..=unmarked` are
    /// variables of the problem, the rest are marked gates.
    pub unmarked: u32,
    /// The definition of marked variable `unmarked + 1 + i` at index `i`.
    pub definitions: Vec<GateDefinition>,
}

/// One marked gate's definition, in DIMACS literals: `out` equals the
/// conjunction of `ins` (true when `ins` is empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateDefinition {
    /// A literal of the gate.
    pub out: i32,
    /// The literals, sorted by variable, whose conjunction `out` equals.
    pub ins: Vec<i32>,
}

impl GateMarks {
    /// The definition of the marked variable `var` (DIMACS), or `None` when
    /// `var` is not marked.
    pub fn definition(&self, var: u32) -> Option<&GateDefinition> {
        var.checked_sub(self.unmarked + 1)
            .and_then(|i| self.definitions.get(i as usize))
    }

    /// Whether `clause` (DIMACS literals) is one of the clauses that state a
    /// marked gate's definition: `(-out | x)` for an input `x`, or
    /// `(out | -x_1 | ... | -x_k)`. Every such clause follows from the
    /// definitions, so a consumer that evaluates the gates drops it.
    pub fn is_definition_clause(&self, clause: &[i32]) -> bool {
        clause.iter().any(|&l| {
            let Some(d) = self.definition(l.unsigned_abs()) else {
                return false;
            };
            let has = |x: i32| {
                d.ins
                    .binary_search_by_key(&(x.unsigned_abs(), x), |&y| (y.unsigned_abs(), y))
                    .is_ok()
            };
            if l == -d.out {
                clause.len() == 2 && clause.iter().any(|&x| x != l && has(x))
            } else {
                l == d.out
                    && clause.len() == d.ins.len() + 1
                    && clause.iter().all(|&x| x == l || has(-x))
            }
        })
    }

    /// The unmarked variables (DIMACS) each marked gate reads, directly or
    /// through other marked gates, ascending, by marked index.
    pub fn supports(&self) -> Vec<Vec<u32>> {
        let n = self.definitions.len();
        let mut support: Vec<Option<Vec<u32>>> = vec![None; n];
        let mut stack: Vec<usize> = Vec::new();
        for root in 0..n {
            stack.push(root);
            while let Some(&i) = stack.last() {
                if support[i].is_some() {
                    stack.pop();
                    continue;
                }
                let pending: Vec<usize> = self.definitions[i]
                    .ins
                    .iter()
                    .filter_map(|&x| self.marked_index(x))
                    .filter(|&j| support[j].is_none())
                    .collect();
                if !pending.is_empty() {
                    stack.extend(pending);
                    continue;
                }
                let mut s: Vec<u32> = Vec::new();
                for &x in &self.definitions[i].ins {
                    match self.marked_index(x) {
                        Some(j) => s.extend_from_slice(support[j].as_ref().expect("built first")),
                        None => s.push(x.unsigned_abs()),
                    }
                }
                s.sort_unstable();
                s.dedup();
                support[i] = Some(s);
                stack.pop();
            }
        }
        support.into_iter().map(|s| s.unwrap_or_default()).collect()
    }

    fn marked_index(&self, lit: i32) -> Option<usize> {
        let v = lit.unsigned_abs();
        (v > self.unmarked).then(|| (v - self.unmarked - 1) as usize)
    }

    /// `formula`, which these marks describe, over its unmarked variables for
    /// tree construction: each clause without a marked variable as it is, each
    /// constraint as a clause over the unmarked variables it reads, and no
    /// definition clause. The clauses stand for scopes, not for the formula's
    /// meaning.
    pub(crate) fn structure(&self, formula: &CnfFormula) -> CnfFormula {
        let supports = self.supports();
        let mut clauses: Vec<Clause> = Vec::new();
        let mut dimacs: Vec<i32> = Vec::new();
        for c in formula.clauses() {
            if c.literals.iter().all(|l| l.var.get() <= self.unmarked) {
                clauses.push(c.clone());
                continue;
            }
            dimacs.clear();
            dimacs.extend(c.literals.iter().map(|l| l.to_dimacs()));
            if self.is_definition_clause(&dimacs) {
                continue;
            }
            let mut scope: Vec<u32> = Vec::new();
            for &l in &dimacs {
                match self.marked_index(l) {
                    Some(i) => scope.extend_from_slice(&supports[i]),
                    None => scope.push(l.unsigned_abs()),
                }
            }
            scope.sort_unstable();
            scope.dedup();
            if !scope.is_empty() {
                clauses.push(Clause::new(
                    scope
                        .iter()
                        .map(|&v| Literal::pos(VarId::from_idx(v as usize - 1)))
                        .collect(),
                ));
            }
        }
        CnfFormula::from_parts(self.unmarked, clauses)
    }
}

/// Marks the gates of `formula` after unit propagation and equivalence
/// substitution, and splits it: the formula preprocessing works on (the
/// clauses without a marked gate, the propagated units, and each marked gate
/// fixed to false), over the same variables, and the clauses set apart.
/// `None` when propagation refutes the formula, which preprocessing then finds
/// itself, or when the split would not pay. It takes each marked gate out of
/// the variables the tree and the compile work over, and it costs
/// preprocessing every held variable, which it may no longer eliminate. So it
/// is taken only when every other variable is held or bound to one by an
/// equivalence, so that every variable is a function of the held ones and
/// Arjun has nothing to eliminate around them, and when the marked gates
/// outnumber the variables they hold.
pub(crate) fn split_marked(formula: &CnfFormula) -> Option<(CnfFormula, GateSplit)> {
    let n = formula.num_vars();
    let t0 = std::time::Instant::now();
    let (clauses, mut forced) = super::unit_propagation::propagate(formula.clauses(), n);
    let t_prop = t0.elapsed();
    if contains_empty_clause(&clauses) {
        return None;
    }
    let (eq, mapping) =
        super::equivalence::extract_equivalences_with_mapping(&CnfFormula::from_parts(n, clauses));
    if eq.is_unsat {
        return None;
    }
    let mut clauses = eq.formula.into_clauses();
    // Each variable stays bound to its representative, so the formula keeps
    // its variables and its count.
    if let Some(m) = &mapping {
        for (v, &rep) in m.var_to_rep.iter().enumerate() {
            let x = Literal::pos(VarId::from_idx(v));
            if rep != x {
                clauses.push(Clause::new(vec![x.negated(), rep]));
                clauses.push(Clause::new(vec![x, rep.negated()]));
            }
        }
    }
    let (clauses, more) = super::unit_propagation::propagate(&clauses, n);
    if contains_empty_clause(&clauses) {
        return None;
    }
    forced.extend(more);
    let t_eq = t0.elapsed();
    let (marks, found) = super::inline::marks_and_definitions(&clauses, n, false);
    crate::diagnostics::diag!(
        "[marks] split: propagation {:.2} s, equivalences and propagation {:.2} s, marks pass {:.2} s, {} marked",
        t_prop.as_secs_f64(),
        (t_eq - t_prop).as_secs_f64(),
        (t0.elapsed() - t_eq).as_secs_f64(),
        marks.marked.len()
    );
    if marks.marked.is_empty() {
        return None;
    }
    let definitions: Vec<(Literal, Vec<Literal>)> = marks
        .marked
        .iter()
        .map(|&g| {
            let d = found[g.idx()]
                .as_ref()
                .expect("a marked gate has a definition");
            let long = &clauses[d.clauses[0]].literals;
            let out = *long
                .iter()
                .find(|l| l.var == g)
                .expect("the long clause holds its gate");
            let ins = long
                .iter()
                .filter(|l| l.var != g)
                .map(|l| l.negated())
                .collect();
            (out, ins)
        })
        .collect();
    let mut is_marked = vec![false; n as usize];
    for v in &marks.marked {
        is_marked[v.idx()] = true;
    }
    let mut is_held = vec![false; n as usize];
    let mut kept: Vec<Clause> = Vec::new();
    let mut apart: Vec<Clause> = Vec::new();
    for c in clauses {
        if c.literals.iter().any(|l| is_marked[l.var.idx()]) {
            for l in c.literals.iter().filter(|l| !is_marked[l.var.idx()]) {
                is_held[l.var.idx()] = true;
            }
            apart.push(c);
        } else {
            kept.push(c);
        }
    }
    let bound = |v: VarId| {
        mapping
            .as_ref()
            .is_some_and(|m| m.var_to_rep[v.idx()].var != v)
    };
    let outside = kept
        .iter()
        .flat_map(|c| &c.literals)
        .filter(|l| !is_held[l.var.idx()] && !bound(l.var))
        .map(|l| l.var)
        .collect::<FxHashSet<_>>()
        .len();
    crate::diagnostics::diag!(
        "[marks] split: {} clauses kept, {} set apart, {} variables neither marked, held nor bound",
        kept.len(),
        apart.len(),
        outside
    );
    kept.extend(forced.into_iter().map(|l| Clause::new(vec![l])));
    kept.extend(
        marks
            .marked
            .iter()
            .map(|&g| Clause::new(vec![Literal::new(g, false)])),
    );
    let held: Vec<VarId> = (0..n as usize)
        .filter(|&v| is_held[v])
        .map(VarId::from_idx)
        .collect();
    if outside > 0 || marks.marked.len() <= held.len() {
        crate::diagnostics::diag!(
            "[marks] {} gates marked hold {} variables, {} others: not set apart",
            marks.marked.len(),
            held.len(),
            outside
        );
        return None;
    }
    Some((
        CnfFormula::from_parts(n, kept),
        GateSplit {
            clauses: apart,
            marked: marks.marked,
            definitions,
            held,
        },
    ))
}

impl GateSplit {
    /// `base` with the set-apart clauses written into its numbering, and their
    /// marks: `held(v)` says where held variable `v` went, and the marked gates
    /// follow `base`'s variables in order.
    pub(crate) fn attach(
        &self,
        base: &CnfFormula,
        held: &FxHashMap<VarId, Held>,
    ) -> (CnfFormula, GateMarks) {
        let nb = base.num_vars();
        let to = |l: Literal| -> Held {
            if let Ok(i) = self.marked.binary_search(&l.var) {
                return Held::Lit(Literal::new(VarId::from_idx(nb as usize + i), l.positive));
            }
            match held[&l.var] {
                Held::Lit(x) => Held::Lit(if l.positive { x } else { x.negated() }),
                Held::Const(b) => Held::Const(b == l.positive),
            }
        };
        let mut clauses: Vec<Clause> = base.clauses().to_vec();
        'clause: for c in &self.clauses {
            let mut lits: Vec<Literal> = Vec::with_capacity(c.literals.len());
            for &l in &c.literals {
                match to(l) {
                    Held::Const(true) => continue 'clause,
                    Held::Const(false) => {}
                    Held::Lit(x) => lits.push(x),
                }
            }
            lits.sort_unstable_by_key(|l| (l.var, l.positive));
            lits.dedup();
            if lits.windows(2).any(|w| w[0].var == w[1].var) {
                continue;
            }
            clauses.push(Clause::new(lits));
        }
        let definitions = self
            .definitions
            .iter()
            .map(|(out, ins)| {
                let Held::Lit(out) = to(*out) else {
                    unreachable!("a marked gate stays a variable")
                };
                let mut lits: Vec<Literal> = Vec::with_capacity(ins.len());
                let mut false_in = false;
                for &x in ins {
                    match to(x) {
                        Held::Const(true) => {}
                        Held::Const(false) => false_in = true,
                        Held::Lit(y) => lits.push(y),
                    }
                }
                lits.sort_unstable_by_key(|l| (l.var, l.positive));
                lits.dedup();
                false_in |= lits.windows(2).any(|w| w[0].var == w[1].var);
                if false_in {
                    // The conjunction is false: the negated gate is the empty one.
                    GateDefinition {
                        out: out.negated().to_dimacs(),
                        ins: Vec::new(),
                    }
                } else {
                    GateDefinition {
                        out: out.to_dimacs(),
                        ins: lits.iter().map(|l| l.to_dimacs()).collect(),
                    }
                }
            })
            .collect();
        let num_vars = nb + self.marked.len() as u32;
        (
            CnfFormula::from_parts(num_vars, clauses),
            GateMarks {
                unmarked: nb,
                definitions,
            },
        )
    }
}
