use rustc_hash::FxHashMap;

use super::super::BisectDials;
use super::{Bisection, BisectionMemo, WeightedMulti, WeightedPair, multilevel_hg_bisect};

/// A partitioner answers with one side bit per variable. A vector of some other
/// length is not an answer about this subset: read pairwise, it drops every
/// variable past its end, and the vtree built from the split would be missing
/// them — reported as no split at all, which the framework already recovers
/// from.
#[test]
fn a_side_bit_vector_shorter_than_the_subset_is_not_a_split() {
    let vars = [10u32, 11, 12, 13];

    assert!(
        Bisection::from_side_bits(&vars, &[0, 1]).is_none(),
        "two bits say nothing about the last two variables",
    );
    assert!(
        Bisection::from_side_bits(&vars, &[0, 1, 0, 1, 0]).is_none(),
        "a bit past the end of the subset belongs to another question",
    );
    assert!(
        Bisection::from_side_bits(&vars, &[]).is_none(),
        "no bits at all is no split",
    );

    // One bit per variable, both sides used: the answer, with each side in the
    // order the subset listed them.
    let split = Bisection::from_side_bits(&vars, &[0, 1, 1, 0]).expect("one bit per variable");
    assert_eq!(split.left, vec![10, 13]);
    assert_eq!(split.right, vec![11, 12]);
}

/// The type exists so the recursion can descend into both sides without
/// checking either: a partition putting everything on one side is not a split.
#[test]
fn every_variable_on_one_side_is_not_a_split() {
    let vars = [10u32, 11, 12];
    assert!(Bisection::from_side_bits(&vars, &[0, 0, 0]).is_none());
    assert!(Bisection::from_side_bits(&vars, &[1, 1, 1]).is_none());
    assert!(Bisection::from_side_bits(&vars, &[0, 0, 1]).is_some());
}

fn try_canonicalize_unweighted(
    num_vertices: usize,
    hyperedges: &[Vec<u32>],
) -> Option<(Vec<WeightedPair>, Vec<WeightedMulti>)> {
    if u32::try_from(num_vertices).is_err() {
        return None;
    }
    let mut pairs_map: FxHashMap<u64, u32> = FxHashMap::default();
    let mut multi_map: FxHashMap<Vec<u32>, u32> = FxHashMap::default();
    let mut scratch: Vec<u32> = Vec::new();
    for pins in hyperedges {
        if pins.is_empty() {
            return None;
        }
        scratch.clear();
        scratch.extend_from_slice(pins);
        scratch.sort_unstable();
        if scratch.iter().any(|&v| v as usize >= num_vertices)
            || scratch.windows(2).any(|w| w[0] == w[1])
        {
            return None;
        }
        if scratch.len() < 2 {
            continue;
        }
        if scratch.len() == 2 {
            let key = (u64::from(scratch[0]) << 32) | u64::from(scratch[1]);
            let entry = pairs_map.entry(key).or_insert(0);
            *entry = entry.checked_add(1)?;
        } else if let Some(w) = multi_map.get_mut(scratch.as_slice()) {
            *w = w.checked_add(1)?;
        } else {
            multi_map.insert(scratch.clone(), 1);
        }
    }
    let mut pairs: Vec<(u32, u32, u32)> = pairs_map
        .into_iter()
        .map(|(key, w)| ((key >> 32) as u32, key as u32, w))
        .collect();
    pairs.sort_unstable_by_key(|&(a, b, _)| (a, b));
    let mut multi: Vec<(Vec<u32>, u32)> = multi_map.into_iter().collect();
    multi.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Some((pairs, multi))
}

fn bisect_unweighted(
    memo: &BisectionMemo,
    num_vertices: usize,
    hyperedges: &[Vec<u32>],
    dials: BisectDials,
) -> Result<Vec<u8>, String> {
    if let Some((pairs, multi)) = try_canonicalize_unweighted(num_vertices, hyperedges) {
        let mut key_buf = Vec::new();
        return memo.bisect_canonical_weighted(num_vertices, &pairs, &multi, dials, &mut key_buf);
    }
    multilevel_hg_bisect(num_vertices, hyperedges, None, dials, 1.0)
}

#[test]
fn an_invalid_hypergraph_imbalance_returns_the_backend_error() {
    let error = multilevel_hg_bisect(
        3,
        &[vec![0, 1], vec![1, 2]],
        None,
        BisectDials {
            imbalance: 0.51,
            base_seed: 0,
            deadline: None,
        },
        1.0,
    )
    .expect_err("the imbalance exceeds one half");

    assert!(error.contains("imbalance") && error.contains("0.0..=0.5"));
}

/// A bisection memo answers each hypergraph with the partition a direct call
/// gives it, and charges the construction meter what that call charges,
/// whether it bisects the hypergraph or recalls it.
#[test]
fn a_bisection_memo_returns_and_charges_what_a_direct_bisection_does() {
    use crate::decompose::meter;
    use crate::tests::common::Lcg;
    let dials = BisectDials {
        imbalance: super::IMBALANCE_BALANCED,
        base_seed: 0,
        deadline: None,
    };
    let charged = |bisect: &dyn Fn() -> Vec<u8>| {
        let before = meter::units_spent();
        let part = bisect();
        (part, meter::units_spent() - before)
    };
    let mut rng = Lcg::new(5);
    let hypergraphs: Vec<(usize, Vec<Vec<u32>>)> = (0..12)
        .map(|_| {
            let n = 4 + rng.below(36) as usize;
            let edges = (0..1 + rng.below(60))
                .map(|_| {
                    let mut pins: Vec<u32> = (0..2 + rng.below(4))
                        .map(|_| rng.below(n as u64) as u32)
                        .collect();
                    pins.sort_unstable();
                    pins.dedup();
                    pins
                })
                .filter(|pins| pins.len() >= 2)
                .collect();
            (n, edges)
        })
        .collect();
    let memo = BisectionMemo::default();
    for round in 0..2 {
        for (index, (n, edges)) in hypergraphs.iter().enumerate() {
            let direct = charged(&|| multilevel_hg_bisect(*n, edges, None, dials, 1.0).unwrap());
            let kept = charged(&|| bisect_unweighted(&memo, *n, edges, dials).unwrap());
            assert_eq!(kept, direct, "hypergraph {index}, round {round}");
        }
    }
}

/// Canonical weighted memo lookup agrees with direct unweighted bisection on
/// both partition and meter charge, even when many duplicate 2-pin and >=3-pin
/// hyperedges collapse into higher weights.
#[test]
fn canonical_weighted_memo_matches_direct_unweighted_bisection() {
    use super::BisectionMemo;
    use crate::decompose::meter;
    let dials = BisectDials {
        imbalance: super::IMBALANCE_BALANCED,
        base_seed: 0,
        deadline: None,
    };
    let raw = vec![
        vec![0, 1],
        vec![0, 1],
        vec![0, 1],
        vec![1, 2, 3],
        vec![2, 3],
        vec![1, 2, 3],
        vec![0, 3, 4, 5],
        vec![4, 5],
        vec![4, 5],
    ];
    let pairs = vec![(0, 1, 3), (2, 3, 1), (4, 5, 2)];
    let multi = vec![(vec![0, 3, 4, 5], 1), (vec![1, 2, 3], 2)];

    let before = meter::units_spent();
    let direct_part = multilevel_hg_bisect(6, &raw, None, dials, 1.0).unwrap();
    let direct_units = meter::units_spent() - before;

    let memo = BisectionMemo::default();
    let mut key_buf = Vec::new();
    for round in 0..2 {
        let before = meter::units_spent();
        let part = memo
            .bisect_canonical_weighted(6, &pairs, &multi, dials, &mut key_buf)
            .unwrap();
        let units = meter::units_spent() - before;
        assert_eq!(
            (part, units),
            (direct_part.clone(), direct_units),
            "round {round}"
        );
    }
}
