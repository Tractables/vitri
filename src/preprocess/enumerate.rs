//! Model counting by enumeration in one CaDiCaL solve.
//!
//! An external propagator copies the solver's trail. At each complete model it
//! adds the negation of the model's decision literals as a clause. Unit
//! propagation from those decisions rebuilds the whole model, so each clause
//! blocks exactly one model, and the solve ends unsatisfiable once every model
//! is blocked. It pays where a formula has few models, however large the
//! formula: no preprocessing, no compile, one blocking clause per model.

use num_bigint::BigUint;

use super::cadical_ffi::CaDiCal;
use crate::cnf::CnfFormula;

/// The caps on [`count_models`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnumerationLimits {
    /// Stop once this many models are found without the last one proved.
    pub max_models: u64,
    /// Stop once the blocking clauses hold this many literals in all. They are
    /// never deleted, so this bounds their memory: four bytes a literal and
    /// CaDiCaL's per-clause overhead.
    pub max_blocking_literals: u64,
}

/// How far an enumeration has come, as the stop callback of [`count_models`]
/// sees it and as a stopped one reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EnumerationProgress {
    /// Models found so far.
    pub models: u64,
    /// Literals in the blocking clauses added so far.
    pub blocking_literals: u64,
}

/// Why [`count_models`] stopped before it had every model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnumerationStop {
    /// The stop callback asked.
    Stopped,
    /// [`EnumerationLimits::max_models`] models were found.
    ModelCap,
    /// The blocking clauses reached [`EnumerationLimits::max_blocking_literals`].
    LiteralCap,
    /// The propagator's copy of the trail disagreed with a model, so the
    /// decisions it would block are not the solver's.
    Untracked,
    /// No solver could be allocated.
    NoSolver,
}

/// What [`count_models`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enumeration {
    /// Every model was found: the model count over the formula's variables,
    /// those in no clause included.
    Exact(BigUint),
    /// It stopped first.
    Stopped {
        /// Why.
        why: EnumerationStop,
        /// How far it had come.
        progress: EnumerationProgress,
    },
}

/// Count the models of `formula` over its `num_vars` variables by enumerating
/// them in one solve, within `limits`.
///
/// `stop` is asked whenever the solver polls for termination, many times a
/// second during search, with the progress so far; it returns `true` to stop.
/// A wall clock goes there, for instance a
/// [`WallClockTerminator`](super::cadical::WallClockTerminator)'s
/// `terminated`. Variables that occur in no clause are not enumerated; each
/// doubles the count. The solver, with its blocking clauses, is dropped
/// before this returns.
///
/// ```
/// use vitri::cnf::CnfFormula;
/// use vitri::sat::{Enumeration, EnumerationLimits, count_models};
///
/// let (formula, _) = CnfFormula::from_dimacs("p cnf 3 1\n1 2 0\n".as_bytes()).unwrap();
/// let limits = EnumerationLimits { max_models: 100, max_blocking_literals: 1 << 20 };
/// assert_eq!(count_models(&formula, limits, |_| false), Enumeration::Exact(6u32.into()));
/// ```
pub fn count_models<F: FnMut(EnumerationProgress) -> bool>(
    formula: &CnfFormula,
    limits: EnumerationLimits,
    mut stop: F,
) -> Enumeration {
    let n = formula.num_vars() as usize;
    let mut occurs = vec![false; n + 1];
    for clause in formula.clauses() {
        if clause.literals.is_empty() {
            return Enumeration::Exact(BigUint::ZERO);
        }
        for lit in &clause.literals {
            occurs[lit.var.to_dimacs() as usize] = true;
        }
    }
    let vars: Vec<i32> = (1..=n as i32).filter(|&v| occurs[v as usize]).collect();
    let free = n - vars.len();
    if vars.is_empty() {
        return Enumeration::Exact(BigUint::from(1u8) << free);
    }
    let Some(mut solver) = CaDiCal::new() else {
        return Enumeration::Stopped {
            why: EnumerationStop::NoSolver,
            progress: EnumerationProgress::default(),
        };
    };
    // Chronological backtracking leaves literals of lower levels above those
    // of higher ones on the trail, and the propagator, which cuts its copy of
    // the trail at level starts, would lose track of them.
    solver.set_option(c"chrono", 0);
    for clause in formula.clauses() {
        for lit in &clause.literals {
            solver.add(lit.to_dimacs());
        }
        solver.add(0);
    }
    let (code, progress) = solver.enumerate(&vars, limits, &mut stop);
    drop(solver);
    let why = match code {
        0 => return Enumeration::Exact(BigUint::from(progress.models) << free),
        2 => EnumerationStop::ModelCap,
        3 => EnumerationStop::LiteralCap,
        4 => EnumerationStop::Untracked,
        _ => EnumerationStop::Stopped,
    };
    Enumeration::Stopped { why, progress }
}
