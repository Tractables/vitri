use crate::preprocess::inline::inline_marks;
use crate::tests::common::make_formula;

/// The clauses of `g = a ∧ b`.
fn and(g: i32, a: i32, b: i32) -> Vec<Vec<i32>> {
    vec![vec![-g, a], vec![-g, b], vec![g, -a, -b]]
}

fn marked(num_vars: u32, clauses: Vec<Vec<i32>>) -> (Vec<i32>, crate::preprocess::InlineMarks) {
    let f = make_formula(num_vars, clauses);
    let m = inline_marks(f.clauses(), f.num_vars());
    (m.marked.iter().map(|v| v.to_dimacs()).collect(), m)
}

#[test]
fn a_two_level_circuit_is_marked_entirely() {
    // 4 = 1∧2, 5 = 2∧3, 6 = 1∧3: their inputs are pairwise adjacent, so the
    // clause (4 ∨ 5 ∨ 6) is rewritten over 1, 2, 3 and no gate is left.
    let mut clauses = [and(4, 1, 2), and(5, 2, 3), and(6, 1, 3)].concat();
    clauses.push(vec![4, 5, 6]);
    let (marks, m) = marked(6, clauses);
    assert_eq!(marks, vec![4, 5, 6]);
    assert_eq!(
        (m.kept, m.dropped, m.rewritten, m.readers_with_gate),
        (0, 0, 1, 1)
    );
    assert_eq!((m.largest_before, m.largest_after), (3, 3));
    assert_eq!(m.held, 3);
}

#[test]
fn a_fan_in_two_chain_keeps_every_gate() {
    // 6 = 1∧2, 7 = 6∧3, 8 = 7∧4, read by (8 ∨ 5): no operand of a gate shares a
    // clause with the other variables of its reader.
    let mut clauses = [and(6, 1, 2), and(7, 6, 3), and(8, 7, 4)].concat();
    clauses.push(vec![8, 5]);
    let (marks, m) = marked(8, clauses);
    assert!(marks.is_empty());
    assert_eq!((m.kept, m.rewritten, m.readers_with_gate), (3, 0, 3));
    assert_eq!(m.held, 0);
}

#[test]
fn one_pair_not_adjacent_keeps_all_the_gates_it_touches() {
    // 5 = 1∧2 and 6 = 3∧4 read by (5 ∨ 6); every pair of 1..4 shares a clause
    // but 1 and 4, so neither gate is inlined.
    let mut clauses = [and(5, 1, 2), and(6, 3, 4)].concat();
    clauses.extend([vec![1, 3], vec![2, 3], vec![2, 4], vec![5, 6]]);
    let (marks, m) = marked(6, clauses);
    assert!(marks.is_empty());
    assert_eq!((m.kept, m.rewritten), (2, 0));
    assert_eq!(m.refused_pairs.len(), 1);
}

#[test]
fn a_gate_over_gates_is_inlined_through_both_levels() {
    // 4 = 1∧2, 5 = 2∧3, 6 = 4∧5, read by (6 ∨ 1 ∨ 3); (3 ∨ 4) and (1 ∨ 5)
    // cover the pairs the first step needs. The reader goes to {1, 3, 4, 5} and
    // then to {1, 2, 3}.
    let mut clauses = [and(4, 1, 2), and(5, 2, 3), and(6, 4, 5)].concat();
    clauses.extend([vec![6, 1, 3], vec![3, 4], vec![1, 5]]);
    let (marks, m) = marked(6, clauses);
    assert_eq!(marks, vec![4, 5, 6]);
    assert_eq!(m.largest_after, 3);
}

#[test]
fn a_gate_nothing_reads_is_dropped_not_marked() {
    let mut clauses = and(3, 1, 2);
    clauses.push(vec![1, 4]);
    let (marks, m) = marked(4, clauses);
    assert!(marks.is_empty());
    assert_eq!((m.definitions, m.dropped), (1, 1));
}

#[test]
fn shrink_only_counts_a_refused_trade_that_would_shrink_the_scope() {
    // Three gates over 1 and 2 read by (3 ∨ 4 ∨ 5 ∨ 6 ∨ 7): trading them for
    // 1 and 2 would shrink the scope, but 1 and 3 share no clause.
    let mut clauses = [and(5, 1, 2), and(6, 1, 2), and(7, 1, 2)].concat();
    clauses.push(vec![3, 4, 5, 6, 7]);
    let (marks, m) = marked(7, clauses);
    assert!(marks.is_empty());
    assert_eq!(m.shrink_only, 1);
}
