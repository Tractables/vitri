//! Gate detection and variable elimination for model-count-preserving BVE.
//!
//! Detects AND, OR, XOR, XNOR and ITE gate patterns in a CNF formula and eliminates
//! gate output variables. The eliminated variables can be re-introduced into the
//! compiled TDD via vtree extension and clause conjunction.
//!
//! Gate patterns (output variable y, inputs x₁, x₂, ...):
//!
//! - AND `y = x₁ ∧ x₂`: (¬y∨x₁), (¬y∨x₂), (y∨¬x₁∨¬x₂)
//! - OR  `y = x₁ ∨ x₂`: (y∨¬x₁), (y∨¬x₂), (¬y∨x₁∨x₂)
//! - XOR `y = x₁ ⊕ x₂`: 4 ternary clauses encoding parity
//! - XNOR `y = ¬(x₁ ⊕ x₂)`: the same 4 clauses with the output polarity flipped
//! - ITE `y = ITE(s,a,b)`: 4 ternary clauses encoding if-then-else

use rustc_hash::FxHashSet;

use crate::cnf::Clause;
use crate::cnf::Literal;
use crate::cnf::VarId;
use crate::cnf::occ;

/// Type of gate detected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GateType {
    /// `y = x₁ ∧ x₂`.
    And,
    /// `y = x₁ ∨ x₂`.
    Or,
    /// `y = x₁ ⊕ x₂`.
    Xor,
    /// `y = ¬(x₁ ⊕ x₂)` — XOR with a complemented output. Detected from the same
    /// 4-clause encoding as [`GateType::Xor`] but with the opposite output
    /// polarity (odd-parity clause signs). Kept distinct because a consumer has
    /// to rebuild `¬(a ⊕ b)`; collapsing it into `Xor` names the wrong function,
    /// and a kept biconditional then contradicts the formula (count → 0).
    Xnor,
    /// `y = ITE(s, a, b)`.
    Ite,
}

impl GateType {
    /// Every pattern the detector recognises, each with the name diagnostics
    /// call it by. The one place the vocabulary is written down, so a new
    /// pattern shows up in the reports by being added here.
    pub(super) const ALL: [(GateType, &'static str); 5] = [
        (GateType::And, "AND"),
        (GateType::Or, "OR"),
        (GateType::Xor, "XOR"),
        (GateType::Xnor, "XNOR"),
        (GateType::Ite, "ITE"),
    ];
}

/// A detected gate, in the terms preprocessing reads: which pattern matched, and
/// which clauses encode it. The output variable itself is recorded once, in
/// [`GateMapping::eliminated`].
#[derive(Clone, Debug)]
pub(super) struct Gate {
    pub gate_type: GateType,
    /// Indices of clauses in the original formula that define this gate.
    pub clause_indices: Vec<usize>,
}

/// Result of gate detection: the gates found, in elimination order.
#[derive(Clone, Debug)]
pub(super) struct GateMapping {
    /// Gates in elimination order (first eliminated = last re-introduced).
    pub gates: Vec<Gate>,
    /// Set of eliminated variable IDs, for quick lookup.
    pub eliminated: FxHashSet<VarId>,
}

impl GateMapping {
    /// True when no gates were detected — nothing to eliminate or re-introduce.
    pub(super) fn is_empty(&self) -> bool {
        self.gates.is_empty()
    }

    /// Number of gate output variables eliminated by this mapping.
    pub(super) fn num_eliminated(&self) -> usize {
        self.gates.len()
    }
}

/// Detect AND/OR/XOR/XNOR/ITE gates and produce a mapping of eliminable variables.
///
/// Iterates until fixpoint: eliminating one gate may make another variable
/// eliminable (its "usage" clauses were gate clauses of the just-eliminated var).
///
/// Takes the clause set and the variable count rather than a
/// [`CnfFormula`](crate::cnf::CnfFormula),
/// because that is all it reads and the DVE pipeline holds the two separately.
pub(super) fn detect_gates(clauses: &[Clause], num_vars: u32) -> GateMapping {
    let num_vars = num_vars as usize;
    let (pos_occs, neg_occs) = occ::occurrence_lists(clauses, num_vars);

    let mut gates = Vec::new();
    let mut eliminated: FxHashSet<VarId> = FxHashSet::default();
    let mut consumed_clauses: FxHashSet<usize> = FxHashSet::default();

    loop {
        let mut changed = false;
        for v in 0..num_vars {
            let var = VarId::from_idx(v);
            if eliminated.contains(&var) {
                continue;
            }

            // Cheap guard: skip vars whose occurrences have all been consumed by prior gates.
            if pos_occs[v]
                .iter()
                .chain(&neg_occs[v])
                .all(|ci| consumed_clauses.contains(ci))
            {
                continue;
            }

            let active_pos = filter_active(&pos_occs[v], &consumed_clauses);
            let active_neg = filter_active(&neg_occs[v], &consumed_clauses);

            let ctx = GateCtx {
                var,
                pos: &active_pos,
                neg: &active_neg,
                clauses,
                eliminated: &eliminated,
            };
            if let Some(gate) = try_detect_gate(&ctx) {
                consumed_clauses.extend(gate.clause_indices.iter().copied());
                eliminated.insert(var);
                gates.push(gate);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    GateMapping { gates, eliminated }
}

/// Filter an occurrence list down to clauses not yet consumed by a detected gate.
fn filter_active(indices: &[usize], consumed: &FxHashSet<usize>) -> Vec<usize> {
    indices
        .iter()
        .copied()
        .filter(|ci| !consumed.contains(ci))
        .collect()
}

/// One candidate output variable, and everything a detector has to look at to
/// judge it: the still-active clauses it occurs in under each sign, the
/// formula's clauses those index into, and the outputs eliminated so far — an
/// input that is itself an eliminated output disqualifies the gate.
struct GateCtx<'a> {
    var: VarId,
    pos: &'a [usize],
    neg: &'a [usize],
    clauses: &'a [Clause],
    eliminated: &'a FxHashSet<VarId>,
}

impl GateCtx<'_> {
    /// The occurrence count the XOR and ITE encodings share: two clauses of
    /// each sign. Their four-clause tables have no other shape.
    fn is_ternary_shaped(&self) -> bool {
        self.pos.len() == 2 && self.neg.len() == 2
    }

    /// Every active clause the candidate occurs in, positives first. This is
    /// the clause set a matched gate records.
    fn all_indices(&self) -> Vec<usize> {
        self.pos.iter().chain(self.neg.iter()).copied().collect()
    }
}

/// Try to detect any supported gate pattern for the candidate.
fn try_detect_gate(ctx: &GateCtx<'_>) -> Option<Gate> {
    try_and_or_gate(ctx, GateType::And)
        .or_else(|| try_and_or_gate(ctx, GateType::Or))
        .or_else(|| try_xor_gate(ctx))
        .or_else(|| try_ite_gate(ctx))
}

/// Try to recognise an AND / OR gate. AND and OR are structural duals, so a single
/// function handles both (parameterised by `kind`).
///
/// AND `y = x₁ ∧ … ∧ xₙ`:  n binary clauses `(¬y ∨ xᵢ)`  +  1 long clause `(y ∨ ¬x₁ ∨ … ∨ ¬xₙ)`
/// OR  `y = x₁ ∨ … ∨ xₙ`:  n binary clauses `(y ∨ ¬xᵢ)`  +  1 long clause `(¬y ∨ x₁ ∨ … ∨ xₙ)`
fn try_and_or_gate(ctx: &GateCtx<'_>, kind: GateType) -> Option<Gate> {
    // For AND the output appears positive in the long clause and negative in the binaries;
    // for OR the polarities are flipped. `y_pos_in_long` captures that one-bit difference.
    let y_pos_in_long = match kind {
        GateType::And => true,
        GateType::Or => false,
        _ => return None,
    };
    let (binary_indices, long_indices) = if y_pos_in_long {
        (ctx.neg, ctx.pos)
    } else {
        (ctx.pos, ctx.neg)
    };

    if long_indices.len() != 1 || binary_indices.is_empty() {
        return None;
    }

    let mut inputs_from_binary = collect_and_or_binary_inputs(ctx, binary_indices, y_pos_in_long)?;

    // The long clause must restate the same input set with the opposite polarity.
    let long_clause = &ctx.clauses[long_indices[0]];
    if long_clause.literals.len() != 1 + inputs_from_binary.len() {
        return None;
    }
    let mut inputs_from_long: Vec<VarId> = Vec::with_capacity(inputs_from_binary.len());
    for lit in &long_clause.literals {
        if lit.var == ctx.var {
            if lit.positive != y_pos_in_long {
                return None;
            }
        } else {
            if lit.positive == y_pos_in_long {
                return None; // inputs in long clause must be opposite polarity to y
            }
            inputs_from_long.push(lit.var);
        }
    }

    inputs_from_binary.sort_unstable();
    inputs_from_long.sort_unstable();
    if inputs_from_binary != inputs_from_long {
        return None;
    }

    Some(Gate {
        gate_type: kind,
        clause_indices: ctx.all_indices(),
    })
}

/// Collect the `xᵢ` inputs from the binary clauses of an AND/OR gate, validating each.
/// For AND (`y_pos_in_long=true`) each clause must be `(¬y ∨ xᵢ)`; for OR it's `(y ∨ ¬xᵢ)`.
/// In both cases the polarity of `xᵢ` in the binary clause equals `y_pos_in_long`.
fn collect_and_or_binary_inputs(
    ctx: &GateCtx<'_>,
    binary_indices: &[usize],
    y_pos_in_long: bool,
) -> Option<Vec<VarId>> {
    let mut inputs = Vec::with_capacity(binary_indices.len());
    for &ci in binary_indices {
        let clause = &ctx.clauses[ci];
        if clause.literals.len() != 2 {
            return None;
        }
        let other = clause.literals.iter().find(|l| l.var != ctx.var)?;
        if other.positive != y_pos_in_long || ctx.eliminated.contains(&other.var) {
            return None;
        }
        inputs.push(other.var);
    }
    Some(inputs)
}

/// Check for XOR gate: `y = x₁ ⊕ x₂`.
///
/// A 3-variable XOR has exactly 4 CNF clauses — one per falsified assignment.
/// Pattern: 2 positive + 2 negative ternary clauses, all over the same triple
/// `{y, x₁, x₂}`, with four *distinct* sign patterns sharing the same parity
/// of positive literals. (Same-parity encodes either `y = x₁⊕x₂` or its
/// negation; both are valid XOR gates up to output polarity.)
fn try_xor_gate(ctx: &GateCtx<'_>) -> Option<Gate> {
    if !ctx.is_ternary_shaped() {
        return None;
    }
    let all_indices = ctx.all_indices();

    // All 4 clauses must be ternary over exactly the 2 non-output XOR inputs.
    let inputs = collect_ternary_other_vars(ctx, &all_indices, 2)?;

    // Sign pattern per clause: `(y_positive, x₁_positive, x₂_positive)`.
    let mut patterns: Vec<(bool, bool, bool)> = all_indices
        .iter()
        .map(|&ci| ternary_signs(&ctx.clauses[ci], ctx.var, inputs[0], inputs[1]))
        .collect();
    patterns.sort();
    patterns.dedup();
    if patterns.len() != 4 {
        return None; // duplicate sign pattern → not a full XOR encoding
    }

    // Shared parity fixes the output polarity: even → XOR, odd → XNOR (see
    // `GateType::Xnor`).
    let parity_of = |(a, b, c): (bool, bool, bool)| (a as u32 + b as u32 + c as u32) % 2;
    let parity = parity_of(patterns[0]);
    if !patterns.iter().all(|&p| parity_of(p) == parity) {
        return None;
    }
    let gate_type = if parity == 0 {
        GateType::Xor
    } else {
        GateType::Xnor
    };

    Some(Gate {
        gate_type,
        clause_indices: all_indices,
    })
}

/// Extract positive/negative signs of `y`, `a`, `b` within `clause`. If any of
/// the three variables is missing the corresponding slot is `false` — callers
/// that care about presence should verify it separately.
fn ternary_signs(clause: &Clause, y: VarId, a: VarId, b: VarId) -> (bool, bool, bool) {
    let mut sy = false;
    let mut sa = false;
    let mut sb = false;
    for lit in &clause.literals {
        if lit.var == y {
            sy = lit.positive;
        } else if lit.var == a {
            sa = lit.positive;
        } else if lit.var == b {
            sb = lit.positive;
        }
    }
    (sy, sa, sb)
}

/// Walk every literal of every clause in `clause_indices`, asserting each is a
/// ternary clause, and collect the set of variables other than the candidate.
/// Returns `None` if any clause isn't ternary, any "other" variable is already
/// eliminated, or the set size ≠ `expected_size`.
fn collect_ternary_other_vars(
    ctx: &GateCtx<'_>,
    clause_indices: &[usize],
    expected_size: usize,
) -> Option<Vec<VarId>> {
    let mut others: FxHashSet<VarId> = FxHashSet::default();
    for &ci in clause_indices {
        let clause = &ctx.clauses[ci];
        if clause.literals.len() != 3 {
            return None;
        }
        for lit in &clause.literals {
            if lit.var != ctx.var {
                others.insert(lit.var);
            }
        }
    }
    if others.len() != expected_size {
        return None;
    }
    if others.iter().any(|v| ctx.eliminated.contains(v)) {
        return None;
    }
    Some(others.into_iter().collect())
}

/// Check for ITE gate: `y = ITE(s, a, b) = (s ∧ a) ∨ (¬s ∧ b)`.
///
/// Pattern: 2 positive + 2 negative ternary clauses over exactly 4 variables
/// `{y, s, a, b}`. The 4 clauses encode: if `s` then `y ↔ a`, if `¬s` then `y ↔ b`.
///
/// We don't know which of the three "other" variables is the selector `s`, so
/// we try each of the 3 × 2 role assignments (pick `s`, then pick which of the
/// remaining two is `a`) and check against the canonical clause set.
fn try_ite_gate(ctx: &GateCtx<'_>) -> Option<Gate> {
    if !ctx.is_ternary_shaped() {
        return None;
    }

    let all_indices = ctx.all_indices();
    let inputs = collect_ternary_other_vars(ctx, &all_indices, 3)?;
    let [u, v, w] = [inputs[0], inputs[1], inputs[2]];

    for (selector, a, b) in [
        (u, v, w),
        (u, w, v),
        (v, u, w),
        (v, w, u),
        (w, u, v),
        (w, v, u),
    ] {
        if check_ite_pattern(ctx, selector, a, b, &all_indices) {
            return Some(Gate {
                gate_type: GateType::Ite,
                clause_indices: all_indices,
            });
        }
    }

    None
}

/// Verify that the 4 clauses match the canonical ITE encoding `y = ITE(s, a, b)`:
///
/// ```text
///   (¬s ∨ ¬a ∨  y)   — (s, a, y) = (F, F, T)   [s=1,a=1 forces y=1]
///   (¬s ∨  a ∨ ¬y)   — (s, a, y) = (F, T, F)   [s=1,a=0 forces y=0]
///   ( s ∨ ¬b ∨  y)   — (s, b, y) = (T, F, T)
///   ( s ∨  b ∨ ¬y)   — (s, b, y) = (T, T, F)
/// ```
///
/// We return `true` iff all 4 expected clauses are present. The caller probes
/// alternative role assignments separately (selector/a/b) and the negated-output
/// form is caught by those probes swapping `a ↔ b`.
fn check_ite_pattern(
    ctx: &GateCtx<'_>,
    s: VarId,
    a: VarId,
    b: VarId,
    clause_indices: &[usize],
) -> bool {
    let sign_of = |clause: &Clause, v: VarId| -> Option<bool> {
        clause
            .literals
            .iter()
            .find(|l| l.var == v)
            .map(|l| l.positive)
    };

    // Indexed 0..=3 in the same order as the comment above.
    let mut found = [false; 4];

    for &ci in clause_indices {
        let clause = &ctx.clauses[ci];
        // Every clause must mention y and s; exactly one of a / b.
        let sy = match sign_of(clause, ctx.var) {
            Some(v) => v,
            None => return false,
        };
        let ss = match sign_of(clause, s) {
            Some(v) => v,
            None => return false,
        };
        let sa = sign_of(clause, a);
        let sb = sign_of(clause, b);

        let idx = match (ss, sa, sb) {
            // ¬s branch: uses `a`.
            (false, Some(false), None) if sy => 0,
            (false, Some(true), None) if !sy => 1,
            // s branch: uses `b`.
            (true, None, Some(false)) if sy => 2,
            (true, None, Some(true)) if !sy => 3,
            _ => return false,
        };
        if found[idx] {
            return false; // duplicate clause for the same slot
        }
        found[idx] = true;
    }

    found.iter().all(|&f| f)
}

/// An AND or OR definition found by [`and_or_definitions`]: the variables it
/// reads, and the indices of its long clause and its binaries.
#[derive(Clone, Debug)]
pub(super) struct AndOrDefinition {
    pub inputs: Vec<VarId>,
    pub clauses: Vec<usize>,
}

/// For every variable, the first AND or OR definition found, or `None`; a
/// definition that would close a cycle is dropped.
///
/// A clause `(g ∨ ¬x₁ ∨ … ∨ ¬xₖ)` of three or more literals, with each binary
/// `(¬g ∨ xᵢ)` also in `clauses`, says `g = x₁ ∧ … ∧ xₖ` (an OR is the same
/// pattern with `g` negated). Unlike [`detect_gates`], `g` may occur in any
/// other clause.
pub(super) fn and_or_definitions(
    clauses: &[Clause],
    num_vars: u32,
) -> Vec<Option<AndOrDefinition>> {
    let mut definitions = and_or_found(clauses, num_vars as usize);
    let mut reads: Vec<Option<Vec<VarId>>> = definitions
        .iter()
        .map(|d| d.as_ref().map(|d| d.inputs.clone()))
        .collect();
    drop_cycles(&mut reads, &[]);
    for (d, r) in definitions.iter_mut().zip(&reads) {
        if r.is_none() {
            *d = None;
        }
    }
    definitions
}

/// The first AND or OR definition of each variable found, cycles not yet
/// dropped.
fn and_or_found(clauses: &[Clause], n: usize) -> Vec<Option<AndOrDefinition>> {
    let code = |l: Literal| 2 * l.var.idx() + usize::from(!l.positive);
    let pair = |a: Literal, b: Literal| {
        let (a, b) = (code(a) as u64, code(b) as u64);
        (a.min(b) << 32) | a.max(b)
    };
    let mut binaries: Vec<(u64, usize)> = Vec::new();
    let mut binaries_of = vec![0u32; 2 * n];
    for (ci, clause) in clauses.iter().enumerate() {
        if let [a, b] = clause.literals[..] {
            binaries.push((pair(a, b), ci));
            binaries_of[code(a)] += 1;
            binaries_of[code(b)] += 1;
        }
    }
    binaries.sort_unstable();
    let binary = |a: Literal, b: Literal| {
        let key = pair(a, b);
        binaries
            .binary_search_by(|&(p, _)| p.cmp(&key).then(std::cmp::Ordering::Greater))
            .err()
            .and_then(|i| binaries.get(i))
            .filter(|&&(p, _)| p == key)
            .map(|&(_, ci)| ci)
    };

    let mut found: Vec<Option<AndOrDefinition>> = vec![None; n];
    for (ci, clause) in clauses.iter().enumerate() {
        let k = clause.literals.len();
        if k < 3 {
            continue;
        }
        for &g in &clause.literals {
            if found[g.var.idx()].is_some() || (binaries_of[code(g.negated())] as usize) < k - 1 {
                continue;
            }
            let mut definition = AndOrDefinition {
                inputs: Vec::with_capacity(k - 1),
                clauses: vec![ci],
            };
            let complete = clause.literals.iter().filter(|l| **l != g).all(|&l| {
                let b = if l.var == g.var {
                    None
                } else {
                    binary(g.negated(), l.negated())
                };
                if let Some(b) = b {
                    definition.inputs.push(l.var);
                    definition.clauses.push(b);
                }
                b.is_some()
            });
            if complete {
                found[g.var.idx()] = Some(definition);
            }
        }
    }
    found
}

/// Drop definitions from `reads` until no defined variable reads itself,
/// directly or through other definitions: depth first from the variables
/// `first` and then from the rest in order, a definition with an edge back to
/// a variable still on the stack is dropped. So a variable of `first` that
/// no definition reads keeps its own.
fn drop_cycles(reads: &mut [Option<Vec<VarId>>], first: &[VarId]) {
    let n = reads.len();
    const NEW: u8 = 0;
    const OPEN: u8 = 1;
    const DONE: u8 = 2;
    let mut state = vec![NEW; n];
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for root in first.iter().map(|v| v.idx()).chain(0..n) {
        if reads[root].is_none() || state[root] != NEW {
            continue;
        }
        state[root] = OPEN;
        stack.push((root, 0));
        while let Some((v, next)) = stack.last_mut() {
            let v = *v;
            let child = reads[v]
                .as_ref()
                .and_then(|r| r.get(*next))
                .map(|w| w.idx());
            *next += 1;
            match child {
                None => {
                    state[v] = DONE;
                    stack.pop();
                }
                Some(w) if reads[w].is_none() || state[w] == DONE => {}
                Some(w) if state[w] == OPEN => {
                    reads[v] = None;
                    state[v] = DONE;
                    stack.pop();
                }
                Some(w) => {
                    state[w] = OPEN;
                    stack.push((w, 0));
                }
            }
        }
    }
}
