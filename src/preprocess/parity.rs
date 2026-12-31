//! Parity constraints: elimination over GF(2) on a formula whose clauses all
//! come from XORs, for the forced literals and equivalences the XORs imply
//! together. SAT probing can need exponentially many conflicts for each of
//! these.
//!
//! An XOR over `k` variables is the `2^(k-1)` clauses over them whose numbers
//! of negated literals share one parity; a unit clause is the case `k = 1`.

use rustc_hash::FxHashMap;

use crate::cnf::{Clause, CnfFormula, Literal, VarId};
use crate::diagnostics::diag;

/// The longest XOR looked for: a `u64` holds one bit per sign pattern.
const LONGEST: usize = 6;

/// The longest implied XOR added. Without those of three and four variables,
/// the formula left once the forced literals are gone can be harder to compile
/// than the input.
const LONGEST_ADDED: usize = 4;

/// The most row words the elimination may touch, about 0.1 s of work.
const ELIMINATION_WORDS: usize = 1 << 28;

/// The variables, ascending, sum to 1 (`odd`) or to 0.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Xor {
    vars: Vec<VarId>,
    odd: bool,
}

/// The sign patterns of the clauses of an XOR over `k` variables: bit `i` is
/// set where the `i`-th literal is negated.
fn sign_patterns(k: usize, odd: bool) -> impl Iterator<Item = u32> {
    (0..1u32 << k).filter(move |negated| (negated.count_ones() % 2 == 1) != odd)
}

impl Xor {
    fn clauses(&self) -> impl Iterator<Item = Clause> {
        sign_patterns(self.vars.len(), self.odd).map(|negated| {
            let lits = self.vars.iter().enumerate();
            Clause::new(
                lits.map(|(i, &v)| Literal::new(v, negated >> i & 1 == 0))
                    .collect(),
            )
        })
    }
}

/// The XORs `clauses` consist of: units and XORs over three to [`LONGEST`]
/// variables. `None` if some clause belongs to neither.
fn constraints(clauses: &[Clause]) -> Option<Vec<Xor>> {
    let mut patterns: FxHashMap<Vec<VarId>, u64> = FxHashMap::default();
    for clause in clauses {
        if !matches!(clause.literals.len(), 1 | 3..=LONGEST) {
            return None;
        }
        let mut lits = clause.literals.clone();
        lits.sort_unstable_by_key(|l| l.var);
        if lits.windows(2).any(|w| w[0].var == w[1].var) {
            return None;
        }
        let negated =
            (lits.iter().enumerate()).fold(0, |p, (i, l)| p | u32::from(!l.positive) << i);
        *patterns
            .entry(lits.iter().map(|l| l.var).collect())
            .or_default() |= 1 << negated;
    }
    let mut system = Vec::new();
    for (vars, seen) in patterns {
        for odd in [false, true] {
            let all = sign_patterns(vars.len(), odd).fold(0, |m, p| m | 1 << p);
            if seen & all == all {
                system.push(Xor {
                    vars: vars.clone(),
                    odd,
                });
            } else if seen & all != 0 {
                return None;
            }
        }
    }
    system.sort_unstable();
    Some(system)
}

/// The reduced row echelon form of `system`, zero rows dropped; `None` if it
/// would take more than [`ELIMINATION_WORDS`].
fn reduced(system: &[Xor]) -> Option<Vec<Xor>> {
    let mut vars: Vec<VarId> = system.iter().flat_map(|x| &x.vars).copied().collect();
    vars.sort_unstable();
    vars.dedup();
    // One column a variable, and the last for the sum.
    let sum = vars.len();
    let words = sum / 64 + 1;
    if words * system.len() * system.len() > ELIMINATION_WORDS {
        return None;
    }
    let has = |row: &[u64], col: usize| row[col / 64] >> (col % 64) & 1 == 1;
    let mut rows: Vec<Vec<u64>> = Vec::with_capacity(system.len());
    for xor in system {
        let mut row = vec![0; words];
        row[sum / 64] |= u64::from(xor.odd) << (sum % 64);
        for v in &xor.vars {
            let col = vars.binary_search(v).expect("collected above");
            row[col / 64] |= 1 << (col % 64);
        }
        rows.push(row);
    }
    let mut rank = 0;
    for col in 0..sum {
        let Some(found) = (rank..rows.len()).find(|&r| has(&rows[r], col)) else {
            continue;
        };
        rows.swap(rank, found);
        let pivot = rows[rank].clone();
        for (r, row) in rows.iter_mut().enumerate() {
            if r != rank && has(row, col) {
                row.iter_mut().zip(&pivot).for_each(|(a, b)| *a ^= b);
            }
        }
        rank += 1;
    }
    let read = |row: &Vec<u64>| Xor {
        vars: (0..sum).filter(|&c| has(row, c)).map(|c| vars[c]).collect(),
        odd: has(row, sum),
    };
    let nonzero = |x: &Xor| x.odd || !x.vars.is_empty();
    Some(rows.iter().map(read).filter(nonzero).collect())
}

/// Every forced literal of `system`, equivalences that generate all the
/// others, and the rows of up to [`LONGEST_ADDED`] variables of its reduced
/// form; the XOR over no variables, a contradiction, if it has no solution.
/// `None` if the forced literals are those given and there is no equivalence.
fn implied(system: &[Xor]) -> Option<Vec<Xor>> {
    let rows = reduced(system)?;
    let units = |xors: &[Xor]| xors.iter().filter(|x| x.vars.len() == 1).count();
    let mut news = units(&rows) > units(system);
    let mut out = Vec::new();
    // A row's first variable is in no other row, so two rows that agree on
    // the rest make their first variables equivalent.
    let mut by_rest: FxHashMap<Vec<VarId>, (VarId, bool)> = FxHashMap::default();
    for Xor { vars, odd } in rows {
        news |= matches!(vars.len(), 0 | 2);
        if vars.len() > 2 {
            let (first, first_odd) = *by_rest.entry(vars[1..].to_vec()).or_insert((vars[0], odd));
            if first != vars[0] {
                news = true;
                out.push(Xor {
                    vars: vec![first, vars[0]],
                    odd: odd != first_odd,
                });
            }
        }
        if vars.len() <= LONGEST_ADDED {
            out.push(Xor { vars, odd });
        }
    }
    news.then_some(out)
}

/// `formula` with the short XORs its own XORs imply added as clauses. `None`
/// if some clause is neither a unit nor part of an XOR, or if they imply no
/// new forced literal and no equivalence.
pub(super) fn add_implied(formula: &CnfFormula) -> Option<CnfFormula> {
    let system = constraints(formula.clauses())?;
    let added = implied(&system)?;
    diag!("[parity] {} XORs, {} added", system.len(), added.len());
    let mut out = formula.clone();
    out.clauses_mut()
        .extend(added.iter().flat_map(Xor::clauses));
    Some(out)
}
