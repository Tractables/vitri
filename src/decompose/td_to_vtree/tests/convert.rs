use crate::cnf::CnfFormula;
use crate::decompose::TreeDecomposition;
use crate::decompose::td_to_vtree::*;
use crate::tests::common::{make_formula, make_td};
use crate::vtree::{VarId, Vtree, VtreeIdx};

/// The number of variables the fixture below spans: five the bags hold, then
/// enough beyond them to pad a hub clause past the cap.
const CAP_NUM_VARS: u32 = 60;

/// The cap fixture's decomposition: a root bag and two children of equal depth,
/// both holding vertex 0, which is variable 1.
///
/// Variable 1 is therefore at the same depth in two bags, which is the tie
/// `Place::Deep` breaks by clause co-occurrence — bag 1 if 1 shares clauses
/// with 4 and 5 (vertices 3 and 4), bag 2 otherwise, since an exact tie keeps
/// the bag the walk reached last.
fn cap_td() -> TreeDecomposition {
    make_td(
        vec![vec![0, 1, 2], vec![0, 3, 4], vec![0, 1, 2]],
        vec![(0, 1), (0, 2)],
        5,
    )
}

/// One clause of `len` literals naming variables 1, 4 and 5, padded out with
/// variables no bag holds — which is what a hub clause looks like.
///
/// It is the ONLY clause putting 1 with 4 and 5, so whether the tie-break sees
/// it is the whole difference between the two bags.
fn hub_formula(len: usize) -> CnfFormula {
    let mut hub = vec![1, 4, 5];
    hub.extend(6..(3 + len as i32));
    assert_eq!(hub.len(), len, "hub clause built to the wrong length");
    make_formula(CAP_NUM_VARS, vec![hub])
}

/// Whether variable 1 was placed in the bag holding 4 and 5 — which is the bag
/// the tie-break picks when it can see the hub clause.
///
/// Read off the tree rather than off the assignment, which is internal: a bag's
/// variables are the leaves of one subtree, so 1 landing in bag 1 means the
/// join of 1 and 4 stays inside a subtree bag 2's variables are absent from.
///
/// The decomposition is written out here rather than decomposed from the
/// formula, so the clause set is the only input that differs between calls. The
/// reading is named in full, so the conversion builds that one tree rather than
/// searching for a cheaper one.
fn placed_with_its_partners(formula: &CnfFormula) -> bool {
    let reading = Reading {
        root: Some(Root::First),
        place: Some(Place::Deep),
        binarize: Some(Binarization::Balanced),
    };
    let vtree = td_to_vtree_reading(&cap_td(), CAP_NUM_VARS, reading, Some(formula), None)
        .expect("the fixture decomposition covers the fixture formula");
    let join = vtree.lca(
        vtree.leaf_of(VarId::from_dimacs(1)),
        vtree.leaf_of(VarId::from_dimacs(4)),
    );
    !leaves_under(&vtree, join).contains(&2)
}

/// The variables at the leaves under `idx`.
fn leaves_under(vtree: &Vtree, idx: VtreeIdx) -> Vec<u32> {
    let mut out = Vec::new();
    let mut stack = vec![idx];
    while let Some(node) = stack.pop() {
        if vtree.node(node).is_leaf() {
            out.push(vtree.leaf_var(node).get());
        } else {
            let (l, r) = vtree.children(node);
            stack.push(l);
            stack.push(r);
        }
    }
    out
}

/// A clause too long to belong in the co-occurrence graph does not place a
/// variable.
///
/// The graph the deep-placement tie-break ranks bags by leaves out clauses over
/// `COOC_CLAUSE_LEN_CAP`: one hub clause naming half a formula contributes a
/// clique that says nothing about which variables belong together, and would
/// otherwise outvote every short clause in every bag it touches.
///
/// The second assertion is the control. Without it the first would also hold if
/// the fixture could not see a hub clause at all, and the test would pass for
/// the wrong reason.
#[test]
fn a_clause_over_the_length_cap_does_not_place_a_variable() {
    let cap = crate::decompose::td_parse::COOC_CLAUSE_LEN_CAP;

    assert!(
        !placed_with_its_partners(&hub_formula(cap + 1)),
        "a clause longer than the cap reached the co-occurrence graph the \
         deep-placement tie-break ranks by"
    );
    assert!(
        placed_with_its_partners(&hub_formula(cap)),
        "control: the same clause one literal shorter must still reach it"
    );
}

#[test]
fn a_component_centroid_ignores_other_components() {
    let td = make_td(
        vec![vec![0], vec![1], vec![2], vec![3], vec![4]],
        vec![(0, 1), (1, 2), (3, 4)],
        5,
    );

    assert_eq!(
        crate::decompose::td_to_vtree::convert::centroids(&td),
        vec![1, 3],
    );
}

fn expected_hyperedges(
    formula: &CnfFormula,
    members: &[usize],
    item_vars: &[Vec<u32>],
) -> Vec<Vec<u32>> {
    let mut expected: Vec<Vec<u32>> = Vec::new();
    for clause in formula.clauses() {
        let mut pins: Vec<u32> = Vec::new();
        for lit in &clause.literals {
            let v = lit.var.idx() as u32;
            if let Some(position) = members.iter().position(|&m| item_vars[m].contains(&v))
                && !pins.contains(&(position as u32))
            {
                pins.push(position as u32);
            }
        }
        if pins.len() >= 2 {
            pins.sort_unstable();
            expected.push(pins);
        }
    }
    expected
}

/// The hypergraph binarization reads a bag's clauses through the occurrence lists
/// of its items' variables, or through the whole formula once those are a
/// large share of it. Either way its hyperedges are the definition's: one per
/// clause, in clause order, holding the sorted positions of the items the
/// clause's variables sit in, kept when it holds two or more.
#[test]
fn hyperedges_read_through_occurrence_lists_are_the_ones_the_whole_formula_gives() {
    use crate::decompose::td_parse::{ClausePinScanner, clause_occurrences};
    use crate::tests::common::Lcg;
    let read_hyperedges =
        |scanner: &mut ClausePinScanner<'_>, members: &[usize], item_vars: &[Vec<u32>]| {
            let mut hyperedges: Vec<Vec<u32>> = Vec::new();
            scanner.for_each_item_clause(members, item_vars, |pins| {
                pins.sort_unstable();
                hyperedges.push(pins.clone());
            });
            hyperedges
        };
    let mut rng = Lcg::new(11);
    for round in 0..40 {
        let num_vars = 4 + rng.below(40) as u32;
        let clauses: Vec<Vec<i32>> = (0..1 + rng.below(60))
            .map(|_| {
                let mut chosen: Vec<i32> = Vec::new();
                for _ in 0..1 + rng.below(5) {
                    let v = 1 + rng.below(u64::from(num_vars)) as i32;
                    if !chosen.contains(&v) && !chosen.contains(&-v) {
                        chosen.push(if rng.below(2) == 0 { v } else { -v });
                    }
                }
                chosen
            })
            .collect();
        let formula = make_formula(num_vars, clauses);
        let occurrences = clause_occurrences(&formula);
        let mut scanner = ClausePinScanner::new(&formula, &occurrences);
        // Disjoint items over a random share of the variables, from a few
        // variables (read through the lists) to most of them (the whole pass).
        let mut item_vars: Vec<Vec<u32>> = Vec::new();
        let share = 1 + rng.below(8);
        for v in 0..num_vars {
            if rng.below(8) < share {
                if item_vars.is_empty() || rng.below(3) == 0 {
                    item_vars.push(Vec::new());
                }
                item_vars.last_mut().unwrap().push(v);
            }
        }
        let members: Vec<usize> = (0..item_vars.len()).filter(|_| rng.below(4) != 0).collect();
        let expected = expected_hyperedges(&formula, &members, &item_vars);
        assert_eq!(
            read_hyperedges(&mut scanner, &members, &item_vars),
            expected,
            "round {round}"
        );
        assert_eq!(
            read_hyperedges(&mut scanner, &members, &item_vars),
            expected,
            "round {round}, read again through the cleared table"
        );
    }
}

/// Converting with a shared memo whose formula has a different variable count
/// than `num_vars` still matches an un-memoized conversion under every
/// binarization and placement.
#[test]
fn a_shared_memo_falls_back_when_num_vars_differs_from_the_formula() {
    use super::super::convert::ConversionInput;
    use super::super::search::{ConversionMemo, ConversionRequest, convert};

    // Declared 8 variables, clauses mention 1..=5, so `num_vars = 5` still
    // covers every clause variable while differing from `formula.num_vars()`.
    let formula = make_formula(
        8,
        vec![vec![1, 2, 3], vec![2, 4, 5], vec![1, 4, 5], vec![3, 5]],
    );
    let memo = ConversionMemo::new(&formula);
    let td = make_td(
        vec![
            vec![0, 1, 2],
            vec![0, 1, 2, 3, 4],
            vec![3, 4],
            vec![0, 3, 4],
        ],
        vec![(0, 1), (1, 2), (1, 3)],
        5,
    );
    for num_vars in [5u32, 8, 10] {
        for place in [Place::Deep, Place::Shallow] {
            for binarize in [
                Binarization::Balanced,
                Binarization::Edge,
                Binarization::Hypergraph,
            ] {
                let reading = Reading {
                    root: Some(Root::First),
                    place: Some(place),
                    binarize: Some(binarize),
                };
                let input = ConversionInput {
                    td: &td,
                    num_vars,
                    formula: Some(&formula),
                };
                let (plain, _) = convert(input, ConversionRequest::open(reading, None)).unwrap();
                let (shared, _) = convert(
                    input,
                    ConversionRequest {
                        memo: Some(&memo),
                        ..ConversionRequest::open(reading, None)
                    },
                )
                .unwrap();
                assert_eq!(
                    shared.to_vtree_text(),
                    plain.to_vtree_text(),
                    "num_vars={num_vars} place={place:?} binarize={binarize:?}"
                );
            }
        }
    }
}

/// The O(1) DFS-interval `SubtreeBagIndex` must agree with explicit per-bag
/// `FxHashSet` unions on every non-empty bag of a valid decomposition,
/// including under `Place::Shallow` where leaf bags can become empty.
#[test]
fn subtree_bag_index_matches_explicit_bag_var_sets() {
    use rustc_hash::FxHashSet;

    use super::super::binarize::{
        SubtreeBagIndex, binarize_edge_aligned, binarize_edge_aligned_indexed,
    };
    use crate::decompose::td_parse::primal_adjacency;
    use crate::tests::common::Lcg;
    use crate::vtree::VtreeArena;

    let mut rng = Lcg::new(29);
    // Build a multi-branch TD with shared separators and some empty-assigned leaf bags.
    let td = make_td(
        vec![
            vec![0, 1, 2, 3],       // 0: root
            vec![0, 1, 4, 5],       // 1: child A
            vec![2, 3, 6, 7],       // 2: child B
            vec![1, 4, 8, 9],       // 3: grandchild A1
            vec![0, 5, 10],         // 4: grandchild A2
            vec![2, 6, 11],         // 5: grandchild B1
            vec![0, 1],             // 6: subset leaf (empty under Shallow)
            vec![3, 7, 12, 13, 14], // 7: grandchild B2 (extra interior vars)
        ],
        vec![(0, 1), (0, 2), (1, 3), (1, 4), (2, 5), (1, 6), (2, 7)],
        15,
    );
    let num_vars = 15u32;
    let mut clauses = Vec::new();
    for _ in 0..40 {
        let a = 1 + rng.below(u64::from(num_vars)) as i32;
        let b = 1 + rng.below(u64::from(num_vars)) as i32;
        if a != b {
            clauses.push(vec![a, -b]);
        }
    }
    let formula = make_formula(num_vars, clauses);
    let primal_adj = primal_adjacency(&formula, num_vars);

    for root in 0..td.bags().len() {
        let forest = td.rooted_forest([root]).unwrap();
        let order = forest.order();
        let parent_td = forest.parents();
        let roots = forest.component_roots();

        // Assign each variable to its shallowest bag (leaves bag 6 empty when root=0).
        let mut vars_at: Vec<Vec<u32>> = vec![Vec::new(); td.bags().len()];
        let mut assigned = vec![false; num_vars as usize];
        for &b in order {
            for &v in td.bags()[b].vertices() {
                if !assigned[v as usize] {
                    assigned[v as usize] = true;
                    vars_at[b].push(v);
                }
            }
        }

        let mut index =
            SubtreeBagIndex::try_build(&td, order, parent_td, roots, &vars_at, num_vars)
                .expect("valid decomposition builds SubtreeBagIndex");

        let mut nodes_set = VtreeArena::new();
        let mut nodes_idx = VtreeArena::new();
        let mut vtree_set: Vec<Option<VtreeIdx>> = vec![None; td.bags().len()];
        let mut vtree_idx: Vec<Option<VtreeIdx>> = vec![None; td.bags().len()];
        let mut bag_sets: Vec<FxHashSet<u32>> = vec![FxHashSet::default(); td.bags().len()];

        for &t in order.iter().rev() {
            let mut c_items_s = Vec::new();
            let mut c_items_i = Vec::new();
            let mut c_bags = Vec::new();
            let mut c_sets = Vec::new();
            for &nb in &td.adjacency()[t] {
                if Some(nb) != parent_td[t]
                    && let Some(ci_s) = vtree_set[nb]
                {
                    c_items_s.push(ci_s);
                    c_items_i.push(vtree_idx[nb].unwrap());
                    c_bags.push(nb);
                    c_sets.push(std::mem::take(&mut bag_sets[nb]));
                }
            }
            let l_items_s: Vec<VtreeIdx> = vars_at[t]
                .iter()
                .map(|&v| nodes_set.leaf(VarId::from_idx(v as usize)))
                .collect();
            let l_items_i: Vec<VtreeIdx> = vars_at[t]
                .iter()
                .map(|&v| nodes_idx.leaf(VarId::from_idx(v as usize)))
                .collect();
            if !c_items_s.is_empty() || !l_items_s.is_empty() {
                vtree_set[t] = Some(binarize_edge_aligned(
                    &c_items_s,
                    &c_sets,
                    &l_items_s,
                    &vars_at[t],
                    &primal_adj,
                    &mut nodes_set,
                ));
                vtree_idx[t] = Some(binarize_edge_aligned_indexed(
                    &c_items_i,
                    &c_bags,
                    &l_items_i,
                    &vars_at[t],
                    &primal_adj,
                    &mut index,
                    &mut nodes_idx,
                ));
                let mut u = FxHashSet::default();
                for cs in c_sets {
                    u.extend(cs);
                }
                u.extend(td.bags()[t].vertices().iter().copied());
                bag_sets[t] = u;
            }
        }
        let vt_set = Vtree::covering(nodes_set.into_nodes(), vtree_set[root].unwrap(), num_vars);
        let vt_idx = Vtree::covering(nodes_idx.into_nodes(), vtree_idx[root].unwrap(), num_vars);
        assert_eq!(
            vt_idx.to_vtree_text(),
            vt_set.to_vtree_text(),
            "root={root}"
        );
    }
}
