use crate::preprocess::cadical_ffi::*;

struct Collect(Vec<Vec<i32>>);
impl ClauseIterator for Collect {
    fn clause(&mut self, c: &[i32]) -> bool {
        self.0.push(c.to_vec());
        true
    }
}

struct Never;
impl Terminator for Never {
    fn terminated(&mut self) -> bool {
        false
    }
}

#[test]
fn solves_a_trivial_sat_instance() {
    let mut s = CaDiCal::new().expect("the solver allocates");
    for lit in [1, 2, 0, -1, 0] {
        s.add(lit);
    }
    assert_eq!(s.solve(), Status::Satisfiable);
    assert_eq!(s.val(1), -1);
    assert_eq!(s.val(2), 2);
}

#[test]
fn detects_unsatisfiable() {
    let mut s = CaDiCal::new().expect("the solver allocates");
    for lit in [1, 0, -1, 0] {
        s.add(lit);
    }
    assert_eq!(s.solve(), Status::Unsatisfiable);
}

#[test]
fn fixed_reports_units_and_traverse_sees_clauses() {
    let mut s = CaDiCal::new().expect("the solver allocates");
    for lit in [1, 0, -1, 2, 0] {
        s.add(lit);
    }
    s.freeze(1);
    s.freeze(2);
    Bounded::new(&mut s, Never).simplify(3);
    assert_eq!(s.fixed(1), 1, "unit clause (1) should be forced true");

    let mut c = Collect(Vec::new());
    s.traverse_clauses(&mut c);
    assert!(
        !c.0.is_empty(),
        "traversal should yield the irredundant clauses"
    );
}

#[test]
fn terminator_stops_a_pass() {
    struct Always;
    impl Terminator for Always {
        fn terminated(&mut self) -> bool {
            true
        }
    }
    let mut s = CaDiCal::new().expect("the solver allocates");
    for lit in [1, 2, 0, -1, 3, 0] {
        s.add(lit);
    }
    // Must return rather than hang; the status itself is not what is under
    // test (CaDiCaL may still finish such a tiny formula).
    let _ = Bounded::new(&mut s, Always).simplify(3);
}

/// Regression: traversing a formula CaDiCaL has refuted must not abort.
///
/// An empty clause reaches `clause_trampoline` as `len == 0` with a
/// possibly-null pointer (`std::vector::data()` may return null when the
/// vector is empty). Feeding that to `slice::from_raw_parts` is UB, and in a
/// debug build the precondition check makes it a NON-UNWINDING abort — the
/// whole test binary dies with SIGABRT rather than failing one test.
#[test]
fn traverse_survives_the_empty_clause() {
    let mut s = CaDiCal::new().expect("the solver allocates");
    s.add(1);
    s.add(0);
    s.add(-1);
    s.add(0);
    assert_eq!(s.solve(), Status::Unsatisfiable);

    // The assertion that matters is that this returns at all.
    let mut c = Collect(Vec::new());
    s.traverse_clauses(&mut c);
    assert!(
        c.0.iter().all(|cl| cl.len() <= 2),
        "refuted formula should yield only its own small clauses, got {:?}",
        c.0,
    );
}

#[test]
fn limit_accepts_a_known_name_and_rejects_junk() {
    let mut s = CaDiCal::new().expect("the solver allocates");
    assert!(s.limit(c"conflicts", 1000));
    assert!(!s.limit(c"definitely-not-a-cadical-limit", 1));
}

#[test]
fn propagate_reports_a_conflict_the_assumptions_reach_by_propagation() {
    let mut s = CaDiCal::new().expect("the solver allocates");
    for lit in [-1, 2, 0, -2, 3, 0, 1, 3, 4, 0] {
        s.add(lit);
    }
    s.assume(1);
    s.assume(-3);
    assert_eq!(s.propagate(), Status::Unsatisfiable);
    s.assume(1);
    s.assume(-3);
    assert_eq!(s.solve(), Status::Unsatisfiable);
}

#[test]
fn propagate_does_not_search_past_the_assumptions() {
    let mut s = CaDiCal::new().expect("the solver allocates");
    for lit in [-1, 2, 3, 0, -1, 2, -3, 0, -1, -2, 4, 0, -1, -2, -4, 0] {
        s.add(lit);
    }
    s.assume(1);
    assert_eq!(s.propagate(), Status::Unknown);
    s.assume(1);
    assert_eq!(s.solve(), Status::Unsatisfiable);
}

#[test]
fn an_unknown_propagate_leaves_no_assumption_behind() {
    let mut s = CaDiCal::new().expect("the solver allocates");
    for lit in [-1, 2, 3, 0, -1, 2, -3, 0] {
        s.add(lit);
    }
    s.assume(-2);
    assert_eq!(s.propagate(), Status::Unknown);
    s.assume(1);
    assert_eq!(s.propagate(), Status::Unknown);
    s.assume(1);
    assert_eq!(s.solve(), Status::Satisfiable);
}

fn clauses_left_after_simplify(configure: impl FnOnce(&mut CaDiCal)) -> usize {
    let mut s = CaDiCal::new().expect("the solver allocates");
    configure(&mut s);
    for lit in [1, 2, 0, -1, 3, 0] {
        s.add(lit);
    }
    s.simplify(3);
    let mut c = Collect(Vec::new());
    s.traverse_clauses(&mut c);
    c.0.len()
}

#[test]
fn set_option_turns_off_elimination() {
    assert!(
        clauses_left_after_simplify(|_| {}) < 2,
        "elimination should remove a variable and its clauses"
    );
    let kept = clauses_left_after_simplify(|s| assert!(s.set_option(c"elim", 0)));
    assert_eq!(kept, 2);
}

#[test]
fn set_option_rejects_an_unknown_name() {
    let mut s = CaDiCal::new().expect("the solver allocates");
    assert!(!s.set_option(c"no-such-option", 1));
}

fn add_pigeonhole(s: &mut CaDiCal, pigeons: i32, holes: i32) {
    let var = |i: i32, h: i32| i * holes + h + 1;
    s.reserve(pigeons * holes);
    for i in 0..pigeons {
        for h in 0..holes {
            s.add(var(i, h));
        }
        s.add(0);
    }
    for h in 0..holes {
        for i in 0..pigeons {
            for j in (i + 1)..pigeons {
                s.add(-var(i, h));
                s.add(-var(j, h));
                s.add(0);
            }
        }
    }
}

#[test]
fn a_panicking_clause_iterator_unwinds_cleanly_in_rust() {
    struct Boom {
        calls: usize,
    }
    impl ClauseIterator for Boom {
        fn clause(&mut self, _c: &[i32]) -> bool {
            self.calls += 1;
            panic!("clause callback boom");
        }
    }

    let mut s = CaDiCal::new().expect("the solver allocates");
    for lit in [1, 2, 0, -1, 3, 0] {
        s.add(lit);
    }
    let mut it = Boom { calls: 0 };
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        s.traverse_clauses(&mut it);
    }))
    .expect_err("a panicking clause callback must unwind into Rust");
    assert_eq!(err.downcast_ref::<&str>(), Some(&"clause callback boom"));
    assert_eq!(it.calls, 1, "traversal must stop after the first panic");
    assert_eq!(s.solve(), Status::Satisfiable);
}

#[test]
fn a_panicking_terminator_unwinds_cleanly_in_rust() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Boom {
        calls: Arc<AtomicUsize>,
    }
    impl Terminator for Boom {
        fn terminated(&mut self) -> bool {
            self.calls.fetch_add(1, Ordering::Relaxed);
            panic!("terminator boom");
        }
    }

    let mut s = CaDiCal::new().expect("the solver allocates");
    add_pigeonhole(&mut s, 5, 4);
    let calls = Arc::new(AtomicUsize::new(0));
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut bounded = Bounded::new(
            &mut s,
            Boom {
                calls: Arc::clone(&calls),
            },
        );
        // Call through `&mut CaDiCal` to verify the panic resumes at `solve`,
        // not only when `Bounded` drops.
        let solver: &mut CaDiCal = &mut bounded;
        let _ = solver.solve();
        unreachable!("solve must resume the terminator panic before returning");
    }))
    .expect_err("a panicking terminator must unwind into Rust");
    assert_eq!(err.downcast_ref::<&str>(), Some(&"terminator boom"));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "terminator must not be invoked again after panicking"
    );
    // Guard disconnected cleanly on unwind; solver remains usable.
    assert_eq!(s.solve(), Status::Unsatisfiable);
}

#[test]
fn a_panicking_enumeration_stop_unwinds_cleanly_in_rust() {
    use crate::preprocess::enumerate::EnumerationLimits;

    let mut s = CaDiCal::new().expect("the solver allocates");
    s.set_option(c"chrono", 0);
    add_pigeonhole(&mut s, 5, 4);
    let vars: Vec<i32> = (1..=20).collect();
    let mut calls = 0usize;
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut stop = |_| {
            calls += 1;
            panic!("enum stop boom");
        };
        let limits = EnumerationLimits {
            max_models: 100_000,
            max_blocking_literals: 1 << 20,
        };
        let _ = s.enumerate(&vars, limits, &mut stop);
    }))
    .expect_err("a panicking enumeration stop must unwind into Rust");
    assert_eq!(err.downcast_ref::<&str>(), Some(&"enum stop boom"));
    assert_eq!(
        calls, 1,
        "enumeration stop must not be invoked again after panicking"
    );
}

#[test]
fn freeze_and_melt_restore_an_eliminated_variable_and_respect_the_freeze_count() {
    let clauses_of = |s: &mut CaDiCal| {
        let mut c = Collect(Vec::new());
        s.traverse_clauses(&mut c);
        c.0
    };

    let mut s = CaDiCal::new().expect("the solver allocates");
    for lit in [1, 2, 0, -1, 3, 0] {
        s.add(lit);
    }
    s.freeze(2);
    s.freeze(3);
    s.simplify(3);
    let eliminated = clauses_of(&mut s);
    assert!(
        eliminated.iter().all(|c| c.iter().all(|l| l.abs() != 1)),
        "unfrozen variable 1 should be eliminated: {eliminated:?}",
    );

    // Naming both polarities (freeze `lit`, freeze `-lit`, melt `-lit`) restores
    // both eliminated clauses on the next simplify while leaving a net freeze
    // count of one.
    s.freeze(1);
    s.freeze(-1);
    s.melt(-1);
    s.simplify(3);
    let restored = clauses_of(&mut s);
    assert!(
        restored.iter().any(|c| c.contains(&1)) && restored.iter().any(|c| c.contains(&-1)),
        "dual-polarity freeze/melt should restore both polarities of variable 1: {restored:?}",
    );

    // The remaining freeze still prevents re-elimination until matched by a
    // second melt.
    s.melt(1);
    s.simplify(3);
    let remelted = clauses_of(&mut s);
    assert!(
        remelted.iter().all(|c| c.iter().all(|l| l.abs() != 1)),
        "variable 1 should be eliminable again after its last freeze is melted: {remelted:?}",
    );
}
