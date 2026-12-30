//! Safe wrapper over the CaDiCaL C shim (`vendor/arjun/cadical_shim.cpp`).
//!
//! There is exactly one CaDiCaL in the process: the copy the vendored Arjun
//! stack builds. Arjun, CryptoMiniSat and CadiBack all require meelgroup's fork
//! (it adds `get_eqiv_lits` / `traverse_red_clauses` / `conflicts`), and that
//! fork is upstream 2.1.3 plus those additions -- every option default is
//! identical and no pre-existing function body changed -- so our preprocessing
//! runs on it too rather than linking a second, stock copy.
//!
//! Keeping it to one copy is what lets the whole stack link statically: two
//! same-version CaDiCaLs would share COMDAT groups (vtables, libstdc++ template
//! instantiations) that a static merge cannot safely separate.
//!
//! # Safety
//!
//! Two facts are shared by the `unsafe` blocks below; the per-site comments add
//! only what is specific to a call.
//!
//! * **The handle.** `CaDiCal::handle` is what the shim's constructor returned,
//!   null-checked at the one place it is called, so every later call has a live
//!   solver. It is released exactly once, in `Drop`; the struct is neither
//!   `Copy` nor `Clone`, so no second owner can release it or call through it
//!   afterwards, and the raw pointer field keeps the type off `Send`/`Sync`.
//! * **Callback state.** The three trampolines receive a pointer to a wrapper
//!   state on the Rust side, cast back to the type the trampoline was
//!   instantiated for. For the clause iterator and the enumeration's stop the
//!   state lives on the caller's stack frame for exactly the call; for the
//!   terminator it is heap-allocated via `Box::into_raw` and kept in place as a
//!   raw pointer until `Bounded::drop` disconnects it before reclaiming the
//!   allocation with `Box::from_raw`. Every trampoline catches Rust panics with
//!   `catch_unwind`, records the payload in the wrapper state, and signals C++
//!   to stop cleanly so no panic unwinds across `extern "C"`; the Rust side
//!   resumes the unwind once C++ returns.

use std::any::Any;
use std::ffi::{CStr, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use super::enumerate::{EnumerationLimits, EnumerationProgress};
use crate::diagnostics::diag;

mod ffi {
    use std::ffi::{c_char, c_double, c_int, c_longlong, c_ulong, c_ulonglong, c_void};

    /// The solver the shim hands back, opaque exactly as its header declares
    /// it: an incomplete type nothing outside the shim can build, read or
    /// measure.
    ///
    /// Zero-sized rather than an alias for `c_void`, so that a pointer to one
    /// is its OWN type: under an alias a solver handle and the `*mut c_void`
    /// of a callback state are the same type, and the signatures below take
    /// one of each.
    #[repr(C)]
    pub(super) struct Solver {
        _private: [u8; 0],
    }

    pub(super) type TerminateCb = extern "C" fn(state: *mut c_void) -> bool;
    pub(super) type ClauseCb =
        extern "C" fn(state: *mut c_void, lits: *const c_int, len: c_int) -> bool;
    pub(super) type EnumStopCb =
        extern "C" fn(state: *mut c_void, models: c_ulonglong, literals: c_ulonglong) -> bool;

    // SAFETY: hand-written mirror of the C declarations in
    // `vendor/arjun/cadical_shim.h`, which is vendored here and compiled by the
    // build script from that same header — the two sides move together. Each
    // signature spells the header's own types; the plain-Rust surface is the
    // safe wrapper above.
    unsafe extern "C" {
        pub(super) fn cadical_shim_new() -> *mut Solver;
        pub(super) fn cadical_shim_delete(s: *mut Solver);
        pub(super) fn cadical_shim_add(s: *mut Solver, lit: c_int);
        pub(super) fn cadical_shim_assume(s: *mut Solver, lit: c_int);
        pub(super) fn cadical_shim_constrain(s: *mut Solver, lit: c_int);
        pub(super) fn cadical_shim_solve(s: *mut Solver) -> c_int;
        pub(super) fn cadical_shim_simplify(s: *mut Solver, rounds: c_int) -> c_int;
        pub(super) fn cadical_shim_val(s: *mut Solver, lit: c_int) -> c_int;
        pub(super) fn cadical_shim_fixed(s: *mut Solver, lit: c_int) -> c_int;
        pub(super) fn cadical_shim_flippable(s: *mut Solver, lit: c_int) -> bool;
        pub(super) fn cadical_shim_is_satisfied(s: *mut Solver) -> bool;
        pub(super) fn cadical_shim_is_ready(s: *mut Solver) -> bool;
        pub(super) fn cadical_shim_phase(s: *mut Solver, lit: c_int);
        pub(super) fn cadical_shim_unphase(s: *mut Solver, lit: c_int);
        pub(super) fn cadical_shim_propagate(s: *mut Solver) -> c_int;
        pub(super) fn cadical_shim_freeze(s: *mut Solver, lit: c_int);
        pub(super) fn cadical_shim_melt(s: *mut Solver, lit: c_int);
        pub(super) fn cadical_shim_frozen(s: *mut Solver, lit: c_int) -> bool;
        pub(super) fn cadical_shim_reserve(s: *mut Solver, min_max_var: c_int);
        pub(super) fn cadical_shim_limit(s: *mut Solver, name: *const c_char, val: c_int) -> bool;
        pub(super) fn cadical_shim_set_option(
            s: *mut Solver,
            name: *const c_char,
            val: c_int,
        ) -> bool;
        pub(super) fn cadical_shim_traverse_clauses(
            s: *mut Solver,
            cb: ClauseCb,
            state: *mut c_void,
        ) -> bool;
        pub(super) fn cadical_shim_connect_terminator(
            s: *mut Solver,
            cb: TerminateCb,
            state: *mut c_void,
        );
        pub(super) fn cadical_shim_disconnect_terminator(s: *mut Solver);
        pub(super) fn cadical_shim_enumerate(
            s: *mut Solver,
            vars: *const c_int,
            nvars: c_int,
            max_models: c_ulonglong,
            max_literals: c_ulonglong,
            stop: EnumStopCb,
            state: *mut c_void,
            models: *mut c_ulonglong,
            literals: *mut c_ulonglong,
        ) -> c_int;
        pub(super) fn cadical_shim_redundant(s: *mut Solver) -> c_longlong;
        pub(super) fn cadical_shim_irredundant(s: *mut Solver) -> c_longlong;
        pub(super) fn cadical_shim_score_of(s: *mut Solver, lit: c_int) -> c_double;
        pub(super) fn cadical_shim_search_stats(s: *mut Solver, out: *mut c_longlong, n: c_ulong);
    }
}

/// Result of [`CaDiCal::solve`] / [`CaDiCal::simplify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The call stopped before deciding — a limit, or a terminator that fired.
    Unknown,
    /// A model exists; [`CaDiCal::val`] reads it.
    Satisfiable,
    /// No model exists under the assumptions the call was made with.
    Unsatisfiable,
}

impl Status {
    fn from_raw(v: c_int) -> Self {
        match v {
            10 => Status::Satisfiable,
            20 => Status::Unsatisfiable,
            _ => Status::Unknown,
        }
    }
}

/// Asked between rounds/phases; return `true` to stop the solver.
///
/// Attach one with [`Bounded`], which is what keeps the solver from holding a
/// pointer to a terminator that has gone away.
pub trait Terminator {
    /// Whether the solver should stop now.
    fn terminated(&mut self) -> bool;
}

/// Receives each clause during [`CaDiCal::traverse_clauses`]; return `false`
/// to stop the traversal.
pub trait ClauseIterator {
    /// One clause, as literals in DIMACS numbering. Return `false` to stop.
    fn clause(&mut self, clause: &[i32]) -> bool;
}

struct TerminatorState<T> {
    term: T,
    panic: Option<Box<dyn Any + Send>>,
}

struct ClauseState<'a, I> {
    iter: &'a mut I,
    panic: Option<Box<dyn Any + Send>>,
}

struct EnumStopState<'a, F> {
    stop: &'a mut F,
    panic: Option<Box<dyn Any + Send>>,
}

extern "C" fn terminate_trampoline<T: Terminator>(state: *mut c_void) -> bool {
    let state = state.cast::<TerminatorState<T>>();
    // SAFETY: `state` is the heap allocation `Bounded::new` created via
    // `Box::into_raw` and stays live until `Bounded::drop` disconnects it.
    // Projecting directly to each field avoids forming an `&mut TerminatorState<T>`
    // that would overlap with `CaDiCal::terminator_panic`.
    if unsafe { (*state).panic.is_some() } {
        return true;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: this callback runs synchronously inside a solver call, so
        // nothing else can touch `term` while this runs.
        unsafe { (*state).term.terminated() }
    })) {
        Ok(stop) => stop,
        Err(payload) => {
            // SAFETY: `term.terminated()` has ended; store the payload so Rust
            // resumes the unwind once C++ returns.
            unsafe { (*state).panic = Some(payload) };
            true
        }
    }
}

extern "C" fn enum_stop_trampoline<F: FnMut(EnumerationProgress) -> bool>(
    state: *mut c_void,
    models: std::ffi::c_ulonglong,
    literals: std::ffi::c_ulonglong,
) -> bool {
    // SAFETY: callback state (§ Safety) — the `EnumStopState` local that
    // `enumerate` owns for the whole solve, so nothing else can reach it while
    // this runs.
    let state = unsafe { &mut *state.cast::<EnumStopState<'_, F>>() };
    if state.panic.is_some() {
        return true;
    }
    let progress = EnumerationProgress {
        models,
        blocking_literals: literals,
    };
    match catch_unwind(AssertUnwindSafe(|| (state.stop)(progress))) {
        Ok(stop) => stop,
        Err(payload) => {
            state.panic = Some(payload);
            true
        }
    }
}

extern "C" fn clause_trampoline<I: ClauseIterator>(
    state: *mut c_void,
    lits: *const c_int,
    len: c_int,
) -> bool {
    // The EMPTY clause is a real thing to traverse — CaDiCaL holds one for a
    // formula it has proved unsatisfiable — and `std::vector::data()` is
    // permitted to return null when the vector is empty. `from_raw_parts`
    // requires a non-null, aligned pointer even for a zero-length slice, so the
    // empty case must never reach it: that is UB, and the debug-build
    // precondition check turns it into a non-unwinding abort.
    let slice: &[c_int] = if len <= 0 || lits.is_null() {
        &[]
    } else {
        // SAFETY: the shim passes the clause vector's own buffer, valid for the
        // duration of this call and holding `len` initialized `int`s.
        unsafe { std::slice::from_raw_parts(lits, len as usize) }
    };
    // SAFETY: callback state (§ Safety) — the `ClauseState` local that
    // `traverse_clauses` owns for the whole traversal, so nothing else can
    // reach it while this runs.
    let state = unsafe { &mut *state.cast::<ClauseState<'_, I>>() };
    if state.panic.is_some() {
        return false;
    }
    match catch_unwind(AssertUnwindSafe(|| state.iter.clause(slice))) {
        Ok(cont) => cont,
        Err(payload) => {
            state.panic = Some(payload);
            false
        }
    }
}

/// An owned CaDiCaL solver.
///
/// The incremental interface — [`add`](Self::add), [`assume`](Self::assume),
/// [`solve`](Self::solve), [`val`](Self::val) — plus the inprocessing and
/// introspection hooks vitri's own preprocessing needed. It is not a general
/// solver abstraction and does not try to be.
///
/// Neither `Send` nor `Sync`: the handle is a raw pointer into a C++ object
/// with no internal synchronisation.
pub struct CaDiCal {
    handle: *mut ffi::Solver,
    /// Panic slot inside the currently connected terminator state, or null when
    /// no terminator is attached.
    terminator_panic: *mut Option<Box<dyn Any + Send>>,
}

/// Report that [`CaDiCal::new`] came back empty, and what `stage` gives up as a
/// result. The reason is this constructor's to tell, not each caller's: a
/// caller that reconstructs it from what it knows today would keep saying
/// "allocation failed" after a second failure cause appeared here.
pub(super) fn note_solver_unavailable(stage: &str, consequence: &str) {
    diag!("[{stage}] no CaDiCaL solver — {consequence}");
}

fn assert_clause_lit(method: &str, lit: i32) {
    assert!(
        lit != i32::MIN,
        "CaDiCal::{method}: literal cannot be i32::MIN",
    );
}

fn assert_nonzero_lit(method: &str, lit: i32) {
    assert!(
        lit != 0 && lit != i32::MIN,
        "CaDiCal::{method}: literal must be non-zero and not i32::MIN, got {lit}",
    );
}

impl CaDiCal {
    /// A fresh solver, or `None` when the shim could not allocate one.
    ///
    /// This is a library path, so an allocation that failed comes back as a
    /// value the caller decides about — every caller here has a "this stage
    /// found nothing" answer — rather than ending the calling program.
    pub fn new() -> Option<Self> {
        // SAFETY: no arguments and no precondition. The shim allocates with
        // `new (std::nothrow)`, so a failure arrives as null rather than as an
        // exception, and the check below is what stops a null reaching any of
        // the calls that dereference it.
        let handle = unsafe { ffi::cadical_shim_new() };
        if handle.is_null() {
            None
        } else {
            Some(Self {
                handle,
                terminator_panic: std::ptr::null_mut(),
            })
        }
    }

    fn resume_terminator_panic(&mut self) {
        if !self.terminator_panic.is_null() {
            // SAFETY: `connect_terminator` set this pointer to the `panic` slot
            // of a live `TerminatorState`, and `disconnect_terminator` clears
            // it before that state is freed. The C++ call just returned, so the
            // trampoline is not running and we hold `&mut self`.
            if let Some(payload) = unsafe { (*self.terminator_panic).take() } {
                resume_unwind(payload);
            }
        }
    }

    fn is_satisfied(&self) -> bool {
        // SAFETY: live handle (§ Safety). Read-only state query.
        unsafe { ffi::cadical_shim_is_satisfied(self.handle) }
    }

    fn is_ready(&self) -> bool {
        // SAFETY: live handle (§ Safety). Read-only state query.
        unsafe { ffi::cadical_shim_is_ready(self.handle) }
    }

    fn is_frozen(&self, lit: i32) -> bool {
        // SAFETY: live handle (§ Safety); callers verify `lit` is non-zero and not `i32::MIN`.
        unsafe { ffi::cadical_shim_frozen(self.handle, lit) }
    }

    /// Add a literal to the current clause; `0` closes it.
    ///
    /// # Panics
    ///
    /// Panics if `lit == i32::MIN`.
    pub fn add(&mut self, lit: i32) {
        assert_clause_lit("add", lit);
        // SAFETY: live handle (§ Safety); `lit != i32::MIN` satisfies CaDiCaL's contract.
        unsafe { ffi::cadical_shim_add(self.handle, lit) }
    }

    /// Add every clause of `clauses` to the solver.
    pub(crate) fn add_clauses(&mut self, clauses: &[crate::cnf::Clause]) {
        for clause in clauses {
            for lit in &clause.literals {
                self.add(lit.to_dimacs());
            }
            self.add(0);
        }
    }

    /// Add every clause of `formula` to the solver.
    pub(crate) fn add_formula(&mut self, formula: &crate::cnf::CnfFormula) {
        self.add_clauses(formula.clauses());
    }

    /// Assume `lit` true for the next [`solve`](Self::solve) only.
    ///
    /// # Panics
    ///
    /// Panics if `lit` is `0` or `i32::MIN`.
    pub fn assume(&mut self, lit: i32) {
        assert_nonzero_lit("assume", lit);
        // SAFETY: live handle (§ Safety); `lit` is non-zero and not `i32::MIN`.
        unsafe { ffi::cadical_shim_assume(self.handle, lit) }
    }

    /// Add a literal to the constraint clause for the next
    /// [`solve`](Self::solve); `0` closes it. Unlike an assumption the
    /// constraint is a clause, so it holds if any of its literals does.
    ///
    /// # Panics
    ///
    /// Panics if `lit == i32::MIN`.
    pub fn constrain(&mut self, lit: i32) {
        assert_clause_lit("constrain", lit);
        // SAFETY: live handle (§ Safety); `lit != i32::MIN` satisfies CaDiCaL's contract.
        unsafe { ffi::cadical_shim_constrain(self.handle, lit) }
    }

    /// Solve under the current assumptions and constraint.
    ///
    /// A search stopped by an attached terminator, or by a
    /// [`limit`](Self::limit) it reached, answers [`Status::Unknown`]; the
    /// terminator is honoured strictly.
    ///
    /// # Panics
    ///
    /// Panics if an open clause or constraint has not been closed with `0`.
    pub fn solve(&mut self) -> Status {
        assert!(
            self.is_ready(),
            "CaDiCal::solve requires all open clauses and constraints to be closed with 0",
        );
        // SAFETY: live handle (§ Safety); solver state is ready.
        let status = Status::from_raw(unsafe { ffi::cadical_shim_solve(self.handle) });
        self.resume_terminator_panic();
        status
    }

    /// Run `rounds` of inprocessing without searching for a model. Frozen
    /// variables survive it; see [`freeze`](Self::freeze).
    ///
    /// An attached terminator is polled between rounds and phases rather than
    /// continuously, so a budget bounds this closely enough to stop a runaway
    /// pass but not to the millisecond.
    ///
    /// # Panics
    ///
    /// Panics if `rounds < 0` or an open clause or constraint has not been
    /// closed with `0`.
    pub fn simplify(&mut self, rounds: i32) -> Status {
        assert!(
            rounds >= 0,
            "CaDiCal::simplify: rounds must be non-negative, got {rounds}",
        );
        assert!(
            self.is_ready(),
            "CaDiCal::simplify requires all open clauses and constraints to be closed with 0",
        );
        // SAFETY: live handle (§ Safety); `rounds >= 0` and solver state is ready.
        let status = Status::from_raw(unsafe { ffi::cadical_shim_simplify(self.handle, rounds) });
        self.resume_terminator_panic();
        status
    }

    /// The value of `lit` in the model of the last satisfiable solve:
    /// positive for true, negative for false.
    ///
    /// # Panics
    ///
    /// Panics if `lit` is `0` or `i32::MIN`, or if the solver is not in a
    /// satisfied state.
    pub fn val(&mut self, lit: i32) -> i32 {
        assert_nonzero_lit("val", lit);
        assert!(
            self.is_satisfied(),
            "CaDiCal::val requires a satisfied solver state",
        );
        // SAFETY: live handle (§ Safety); `lit` is valid and the solver is satisfied.
        unsafe { ffi::cadical_shim_val(self.handle, lit) }
    }

    /// Whether `lit` is fixed at the root: `1` true, `-1` false, `0` neither.
    ///
    /// # Panics
    ///
    /// Panics if `lit` is `0` or `i32::MIN`.
    pub fn fixed(&mut self, lit: i32) -> i32 {
        assert_nonzero_lit("fixed", lit);
        // SAFETY: live handle (§ Safety); `lit` is non-zero and not `i32::MIN`.
        unsafe { ffi::cadical_shim_fixed(self.handle, lit) }
    }

    /// Whether `lit`'s value in the current model can be flipped and still
    /// satisfy every clause.
    ///
    /// # Panics
    ///
    /// Panics if `lit` is `0` or `i32::MIN`, or if the solver is not in a
    /// satisfied state.
    pub fn flippable(&mut self, lit: i32) -> bool {
        assert_nonzero_lit("flippable", lit);
        assert!(
            self.is_satisfied(),
            "CaDiCal::flippable requires a satisfied solver state",
        );
        // SAFETY: live handle (§ Safety); `lit` is valid and the solver is satisfied.
        unsafe { ffi::cadical_shim_flippable(self.handle, lit) }
    }

    /// Prefer `lit` as the decision phase for its variable.
    ///
    /// This changes search order only; it does not add an assumption or alter
    /// the formula. Passing the opposite literal replaces the preference.
    ///
    /// # Panics
    ///
    /// Panics if `lit` is `0` or `i32::MIN`.
    pub fn phase(&mut self, lit: i32) {
        assert_nonzero_lit("phase", lit);
        // SAFETY: live handle (§ Safety); `lit` is non-zero and not `i32::MIN`.
        unsafe { ffi::cadical_shim_phase(self.handle, lit) }
    }

    /// Drop the preference [`phase`](Self::phase) set for `lit`'s variable.
    ///
    /// # Panics
    ///
    /// Panics if `lit` is `0` or `i32::MIN`.
    pub fn unphase(&mut self, lit: i32) {
        assert_nonzero_lit("unphase", lit);
        // SAFETY: live handle (§ Safety); `lit` is non-zero and not `i32::MIN`.
        unsafe { ffi::cadical_shim_unphase(self.handle, lit) }
    }

    /// Unit propagation under the current assumptions, with no decisions
    /// past them: [`Status::Unsatisfiable`] when it reaches a conflict, so
    /// the assumptions are refuted, [`Status::Satisfiable`] when it satisfies
    /// every clause, and [`Status::Unknown`] otherwise. Consumes the
    /// assumptions as [`solve`](Self::solve) does.
    pub fn propagate(&mut self) -> Status {
        // SAFETY: live handle (§ Safety); propagation runs on the solver's own state.
        let status = Status::from_raw(unsafe { ffi::cadical_shim_propagate(self.handle) });
        self.resume_terminator_panic();
        status
    }

    /// Frozen variables are never BVE/BCE-eliminated, which is what preserves
    /// the model count across preprocessing. A caller that will ask about a
    /// variable after [`simplify`](Self::simplify) freezes it first.
    ///
    /// # Panics
    ///
    /// Panics if `lit` is `0` or `i32::MIN`.
    pub fn freeze(&mut self, lit: i32) {
        assert_nonzero_lit("freeze", lit);
        // SAFETY: live handle (§ Safety); `lit` is non-zero and not `i32::MIN`.
        unsafe { ffi::cadical_shim_freeze(self.handle, lit) }
    }

    /// Undo one [`freeze`](Self::freeze) of `lit`'s variable; CaDiCaL counts
    /// freezes, and the variable is eliminable again once every freeze is
    /// undone.
    ///
    /// # Panics
    ///
    /// Panics if `lit` is `0` or `i32::MIN`, or if `lit`'s variable is not
    /// currently frozen.
    pub fn melt(&mut self, lit: i32) {
        assert_nonzero_lit("melt", lit);
        assert!(
            self.is_frozen(lit),
            "CaDiCal::melt requires a frozen literal, got {lit}",
        );
        // SAFETY: live handle (§ Safety); `lit` is valid and currently frozen.
        unsafe { ffi::cadical_shim_melt(self.handle, lit) }
    }

    /// Pre-size the solver for `min_max_var` variables, so adding them does
    /// not reallocate repeatedly.
    pub fn reserve(&mut self, min_max_var: i32) {
        // SAFETY: live handle (§ Safety); the shim sizes its own vectors.
        unsafe { ffi::cadical_shim_reserve(self.handle, min_max_var) }
    }

    /// Set a named limit (`c"conflicts"`). Returns false if CaDiCaL does not
    /// know the name.
    ///
    /// The name is a `CStr` because every one this crate sets is a literal:
    /// taking the C form directly is one fewer allocation per call — the
    /// probe loop sets a limit before every probe — and there is no run-time
    /// name left to reject for an interior NUL.
    pub fn limit(&mut self, name: &CStr, val: i32) -> bool {
        // SAFETY: live handle (§ Safety). `name` is NUL-terminated and outlives
        // the call; CaDiCaL compares it against its own table and keeps no
        // pointer to it.
        unsafe { ffi::cadical_shim_limit(self.handle, name.as_ptr(), val) }
    }

    /// Set a named option, such as `c"elim"` to 0 to turn off variable
    /// elimination. Returns false, changing nothing, if CaDiCaL does not know
    /// the name; a value outside the option's range is clamped to it.
    ///
    /// Call it on a fresh solver, before [`add`](Self::add),
    /// [`reserve`](Self::reserve), [`assume`](Self::assume) or any solve:
    /// after those CaDiCaL aborts the process on any option but `log`,
    /// `quiet`, `report` and `verbose`.
    pub fn set_option(&mut self, name: &CStr, val: i32) -> bool {
        // SAFETY: live handle (§ Safety). `name` is NUL-terminated and outlives
        // the call; CaDiCaL compares it against its own table and keeps no
        // pointer to it.
        unsafe { ffi::cadical_shim_set_option(self.handle, name.as_ptr(), val) }
    }

    /// Visit the irredundant clauses. Returns false if `it` stopped early.
    pub fn traverse_clauses<I: ClauseIterator>(&mut self, it: &mut I) -> bool {
        let mut state = ClauseState {
            iter: it,
            panic: None,
        };
        // SAFETY: live handle (§ Safety). `state` lives on this stack frame for
        // the whole traversal, and the trampoline is instantiated for that same
        // `I`, so the cast inside it restores the original type. The shim builds
        // its iterator adapter on the stack for the call only, so nothing
        // outlives this frame.
        let finished = unsafe {
            ffi::cadical_shim_traverse_clauses(
                self.handle,
                clause_trampoline::<I>,
                (&raw mut state).cast::<c_void>(),
            )
        };
        if let Some(payload) = state.panic {
            resume_unwind(payload);
        }
        finished
    }

    /// Number of redundant (learnt) clauses currently in the database.
    pub fn redundant(&self) -> i64 {
        // SAFETY: live handle (§ Safety). A read-only query on the public class.
        unsafe { ffi::cadical_shim_redundant(self.handle) }
    }

    /// Number of irredundant (original) clauses currently in the database.
    pub fn irredundant(&self) -> i64 {
        // SAFETY: live handle (§ Safety). A read-only query on the public class.
        unsafe { ffi::cadical_shim_irredundant(self.handle) }
    }

    /// The solver's current activity score for `lit`'s variable — a property of
    /// the variable, so the two literals over it read the same. Returns `0.0`
    /// for `0`, `i32::MIN`, unseen variables, and variables eliminated from the
    /// internal solver.
    ///
    /// Meaningful only after a search that accumulated some: on an untouched
    /// solver every variable reads the same initial value. So does one whose
    /// search was short, because CaDiCaL keeps variable activity in one of two
    /// schemes and alternates between them, and this reads only one of the two.
    /// Read the result as a signal about which variables *this* search found
    /// contentious — it is not a stable property of the formula, and two runs
    /// that take different search paths will disagree.
    pub fn score_of(&self, lit: i32) -> f64 {
        // SAFETY: live handle (§ Safety). The accessor reads one score off the
        // solver's internal state and keeps nothing.
        unsafe { ffi::cadical_shim_score_of(self.handle, lit) }
    }

    /// CDCL search counters, read off the solver's internal statistics.
    ///
    /// Cumulative over this handle's lifetime — an incremental solver keeps
    /// accumulating across [`solve`](Self::solve) calls — so a caller measuring
    /// one interval takes two snapshots and differences them with
    /// [`SearchStats::since`].
    pub fn search_stats(&self) -> SearchStats {
        let mut slots = [0 as std::ffi::c_longlong; SearchStats::SLOTS];
        // SAFETY: live handle (§ Safety). `slots` is a live array of exactly
        // the length passed, and the accessor fills it and zeroes what it does
        // not have — see the slot-order contract in
        // `vendor/arjun/cadical_internal_stats.cpp`.
        unsafe {
            ffi::cadical_shim_search_stats(
                self.handle,
                slots.as_mut_ptr(),
                SearchStats::SLOTS as std::ffi::c_ulong,
            )
        };
        SearchStats::from_slots(slots)
    }

    /// Count the models of the clauses added so far over `vars` by one
    /// enumerating solve (`cadical_shim_enumerate`); see
    /// [`count_models`](super::enumerate::count_models), the one caller. Every
    /// variable of a clause must be in `vars`, or the count is wrong. The
    /// solver keeps the blocking clauses and is meant to be dropped after.
    pub(super) fn enumerate<F: FnMut(EnumerationProgress) -> bool>(
        &mut self,
        vars: &[i32],
        limits: EnumerationLimits,
        stop: &mut F,
    ) -> (c_int, EnumerationProgress) {
        let (mut models, mut literals) = (0, 0);
        let nvars = c_int::try_from(vars.len()).expect("a variable count CaDiCaL can hold");
        let mut state = EnumStopState { stop, panic: None };
        // SAFETY: live handle (§ Safety). `vars` is read during the call only.
        // `state` lives on this stack frame for exactly this call, which is the
        // only time the shim calls back with it (§ Safety, callback state); the
        // two out-pointers are locals that outlive the call.
        let code = unsafe {
            ffi::cadical_shim_enumerate(
                self.handle,
                vars.as_ptr(),
                nvars,
                limits.max_models,
                limits.max_blocking_literals,
                enum_stop_trampoline::<F>,
                (&raw mut state).cast::<c_void>(),
                &mut models,
                &mut literals,
            )
        };
        if let Some(payload) = state.panic {
            resume_unwind(payload);
        }
        (
            code,
            EnumerationProgress {
                models,
                blocking_literals: literals,
            },
        )
    }

    /// Hand CaDiCaL a callback that asks `state`'s terminator whether to stop.
    ///
    /// Private: [`Bounded`] is the only caller, and its `Drop` is what
    /// discharges the obligation below.
    ///
    /// # Safety
    ///
    /// This stores a raw pointer to `state` inside the solver and does not
    /// borrow it for the lifetime of that pointer. The caller must keep
    /// `state` alive, in place, and free of conflicting aliases until
    /// [`Self::disconnect_terminator`].
    unsafe fn connect_terminator<T: Terminator>(&mut self, state: *mut TerminatorState<T>) {
        // SAFETY: the caller's obligation above keeps `state` valid until
        // `disconnect_terminator`. Taking a raw field pointer avoids creating
        // an intermediate reference to `TerminatorState<T>`.
        self.terminator_panic = unsafe { &raw mut (*state).panic };
        // SAFETY: the caller's obligation above keeps `state` valid for as long
        // as the solver holds it; the trampoline is instantiated for the same
        // `T` the pointer came from, so its cast restores the original type.
        unsafe {
            ffi::cadical_shim_connect_terminator(
                self.handle,
                terminate_trampoline::<T>,
                state.cast::<c_void>(),
            )
        }
    }

    fn disconnect_terminator(&mut self) {
        self.terminator_panic = std::ptr::null_mut();
        // SAFETY: live handle (§ Safety). Disconnecting is what ends the solver's
        // hold on the terminator state, and it is sound whether or not one is
        // connected — the shim clears an already-empty slot.
        unsafe { ffi::cadical_shim_disconnect_terminator(self.handle) }
    }
}

/// A snapshot of the CDCL search counters. See [`CaDiCal::search_stats`].
///
/// Every field is cumulative over the solver's lifetime;
/// [`since`](SearchStats::since) turns two snapshots into the work done between
/// them.
///
/// `#[non_exhaustive]`: the accessor's slot order is append-only, so a counter
/// added later must not be a breaking change for a caller that constructs one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SearchStats {
    /// Conflicts encountered.
    pub conflicts: i64,
    /// Decisions taken.
    pub decisions: i64,
    /// Propagations performed during search, not during inprocessing.
    pub propagations: i64,
    /// Restarts performed.
    pub restarts: i64,
    /// Clauses learnt.
    pub learned_clauses: i64,
    /// Variables the decision loop scanned looking for an unassigned one.
    pub searched: i64,
    /// Propagations outside search: probing, vivification, transitive
    /// reduction, instantiation, covered clauses and local search.
    pub inprocessing_propagations: i64,
    /// Literals in the clauses learnt.
    pub learned_literals: i64,
    /// Pairwise subsumption checks.
    pub subsumption_checks: i64,
    /// Resolvents tried by variable elimination.
    pub resolvents: i64,
    /// Memory accesses of search propagation: one per propagated literal,
    /// one per cache line of its watch list and one per long clause visited.
    pub search_ticks: i64,
}

impl SearchStats {
    /// How many slots the accessor is asked for. The C side fills what the
    /// caller asks for and zeroes the rest, so this number and the field count
    /// must agree or a field silently reads zero; every field is one
    /// `c_longlong`, so the count is the struct's own size rather than a second
    /// place to keep in step.
    pub(crate) const SLOTS: usize = size_of::<SearchStats>() / size_of::<std::ffi::c_longlong>();

    /// Read the accessor's slots in the order
    /// `vendor/arjun/cadical_internal_stats.cpp` documents. The one place that
    /// order is spelled on this side.
    pub(crate) fn from_slots(v: [std::ffi::c_longlong; Self::SLOTS]) -> Self {
        SearchStats {
            conflicts: v[0],
            decisions: v[1],
            propagations: v[2],
            restarts: v[3],
            learned_clauses: v[4],
            searched: v[5],
            inprocessing_propagations: v[6],
            learned_literals: v[7],
            subsumption_checks: v[8],
            resolvents: v[9],
            search_ticks: v[10],
        }
    }

    /// The work done since `earlier`, field by field.
    ///
    /// Saturates at zero rather than wrapping, so differencing two snapshots in
    /// the wrong order reports no work rather than a huge one.
    pub fn since(self, earlier: Self) -> Self {
        SearchStats {
            conflicts: self.conflicts.saturating_sub(earlier.conflicts).max(0),
            decisions: self.decisions.saturating_sub(earlier.decisions).max(0),
            propagations: self
                .propagations
                .saturating_sub(earlier.propagations)
                .max(0),
            restarts: self.restarts.saturating_sub(earlier.restarts).max(0),
            learned_clauses: self
                .learned_clauses
                .saturating_sub(earlier.learned_clauses)
                .max(0),
            searched: self.searched.saturating_sub(earlier.searched).max(0),
            inprocessing_propagations: self
                .inprocessing_propagations
                .saturating_sub(earlier.inprocessing_propagations)
                .max(0),
            learned_literals: self
                .learned_literals
                .saturating_sub(earlier.learned_literals)
                .max(0),
            subsumption_checks: self
                .subsumption_checks
                .saturating_sub(earlier.subsumption_checks)
                .max(0),
            resolvents: self.resolvents.saturating_sub(earlier.resolvents).max(0),
            search_ticks: self
                .search_ticks
                .saturating_sub(earlier.search_ticks)
                .max(0),
        }
    }
}

/// A solver with a terminator attached for as long as the guard lives.
///
/// The guard owns the terminator and disconnects it on drop, so the obligation
/// that attaching one carries is discharged structurally: no path out of the
/// bounded region — early return, `?`, or unwind — can leave CaDiCaL holding a
/// pointer to a terminator that is gone. It is the only way to attach one.
/// Deref reaches the solver, so the bounded region is written against the guard
/// exactly as it would be against the solver.
pub struct Bounded<'s, T: Terminator> {
    solver: &'s mut CaDiCal,
    /// Heap-allocated terminator state owned as a raw pointer so moving the
    /// guard never asserts unique `Box` access over memory C++ points into.
    /// Reclaimed with `Box::from_raw` in `Drop` after disconnecting it.
    state: *mut TerminatorState<T>,
}

impl<'s, T: Terminator> Bounded<'s, T> {
    /// Connect `term` to `solver` for as long as the guard lives.
    pub fn new(solver: &'s mut CaDiCal, term: T) -> Self {
        let state = Box::into_raw(Box::new(TerminatorState { term, panic: None }));
        // SAFETY: `state` stays at one heap address as a raw pointer (moving
        // `Bounded` never retags it as a unique `Box`), and `Drop` disconnects
        // before freeing via `Box::from_raw`.
        unsafe { solver.connect_terminator(state) };
        Bounded { solver, state }
    }
}

impl<T: Terminator> Drop for Bounded<'_, T> {
    fn drop(&mut self) {
        self.solver.disconnect_terminator();
        // SAFETY: `self.state` came from `Box::into_raw` in `Bounded::new`,
        // has not been freed before, and `disconnect_terminator` above ensured
        // CaDiCaL will not touch it again.
        let TerminatorState { term, panic } = unsafe { *Box::from_raw(self.state) };
        drop(term);
        if let Some(payload) = panic
            && !std::thread::panicking()
        {
            resume_unwind(payload);
        }
    }
}

impl<T: Terminator> std::ops::Deref for Bounded<'_, T> {
    type Target = CaDiCal;
    fn deref(&self) -> &CaDiCal {
        &*self.solver
    }
}

impl<T: Terminator> std::ops::DerefMut for Bounded<'_, T> {
    fn deref_mut(&mut self) -> &mut CaDiCal {
        &mut *self.solver
    }
}

/// Clauses a solver must hold when it is dropped for the drop to return the C
/// heap's free memory to the system. A smaller solver leaves too little behind
/// to be worth the scan of the heap.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const TRIM_AFTER_CLAUSES: i64 = 1 << 20;

impl Drop for CaDiCal {
    fn drop(&mut self) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        let large = self.irredundant() + self.redundant() >= TRIM_AFTER_CLAUSES;
        // SAFETY: the handle (§ Safety); this is the one release it describes.
        unsafe { ffi::cadical_shim_delete(self.handle) }
        // The solver's memory comes from the C allocator, which keeps a freed
        // heap mapped. Under an address-space limit that space is lost to the
        // Rust allocator, which maps its own, so a large solver's heap is
        // handed back as soon as it is freed.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if large {
            // SAFETY: `malloc_trim` only releases memory no allocation holds.
            unsafe { libc::malloc_trim(0) };
        }
    }
}
