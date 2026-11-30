use num_bigint::BigUint;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

use crate::cnf::{Clause, CnfFormula, Literal};
use crate::preprocess::enumerate::*;
use crate::tests::pmc_oracle::brute_force_mc;

const WIDE: EnumerationLimits = EnumerationLimits {
    max_models: u64::MAX,
    max_blocking_literals: u64::MAX,
};

fn cnf(num_vars: u32, clauses: &[&[i32]]) -> CnfFormula {
    let clauses = clauses
        .iter()
        .map(|c| Clause::new(c.iter().map(|&l| Literal::from(l)).collect()))
        .collect();
    CnfFormula::new(num_vars, clauses).expect("a well-formed formula")
}

fn exact(formula: &CnfFormula) -> BigUint {
    match count_models(formula, WIDE, |_| false) {
        Enumeration::Exact(n) => n,
        other => panic!("not exact: {other:?}"),
    }
}

#[test]
fn counts_known_formulas() {
    let cases: &[(u32, &[&[i32]], u64)] = &[
        (3, &[&[1, 2]], 6),
        (4, &[&[1, 2], &[-1, -2]], 8),
        (2, &[&[1], &[-1]], 0),
        (2, &[&[1], &[2]], 1),
        (5, &[], 32),
        (3, &[&[]], 0),
        // Variable 2 is in no clause, below the largest that is.
        (3, &[&[1, 3]], 6),
        // Exactly one of four.
        (
            4,
            &[
                &[1, 2, 3, 4],
                &[-1, -2],
                &[-1, -3],
                &[-1, -4],
                &[-2, -3],
                &[-2, -4],
                &[-3, -4],
            ],
            4,
        ),
    ];
    for &(n, clauses, want) in cases {
        assert_eq!(
            exact(&cnf(n, clauses)),
            BigUint::from(want),
            "{clauses:?} over {n}"
        );
    }
}

#[test]
fn matches_brute_force_on_random_formulas() {
    let mut rng = StdRng::seed_from_u64(188);
    for _ in 0..300 {
        let n = rng.random_range(1..=12u32);
        let m = rng.random_range(0..=3 * n as usize);
        // A clause names a variable at most once, so a repeated draw is dropped.
        let clauses: Vec<Vec<i32>> = (0..m)
            .map(|_| {
                let mut clause: Vec<i32> = Vec::new();
                for _ in 0..rng.random_range(1..=3) {
                    let v = rng.random_range(1..=n as i32);
                    let lit = if rng.random_bool(0.5) { v } else { -v };
                    if !clause.iter().any(|l| l.abs() == v) {
                        clause.push(lit);
                    }
                }
                clause
            })
            .collect();
        let refs: Vec<&[i32]> = clauses.iter().map(Vec::as_slice).collect();
        let formula = cnf(n, &refs);
        assert_eq!(
            exact(&formula),
            brute_force_mc(&formula),
            "{clauses:?} over {n}"
        );
    }
}

/// Ten independent pairs `x ∨ y`: 3^10 = 59,049 models.
fn pairs() -> CnfFormula {
    let clauses: Vec<[i32; 2]> = (0..10).map(|i| [2 * i + 1, 2 * i + 2]).collect();
    let refs: Vec<&[i32]> = clauses.iter().map(|c| c.as_slice()).collect();
    cnf(20, &refs)
}

#[test]
fn counts_many_models() {
    assert_eq!(exact(&pairs()), BigUint::from(59_049u32));
}

#[test]
fn stops_at_the_model_cap() {
    let limits = EnumerationLimits {
        max_models: 100,
        ..WIDE
    };
    let got = count_models(&pairs(), limits, |_| false);
    let Enumeration::Stopped { why, progress } = got else {
        panic!("{got:?}")
    };
    assert_eq!(why, EnumerationStop::ModelCap);
    assert_eq!(progress.models, 100);
}

#[test]
fn stops_at_the_literal_cap() {
    let limits = EnumerationLimits {
        max_blocking_literals: 500,
        ..WIDE
    };
    let got = count_models(&pairs(), limits, |_| false);
    let Enumeration::Stopped { why, progress } = got else {
        panic!("{got:?}")
    };
    assert_eq!(why, EnumerationStop::LiteralCap);
    assert!(progress.blocking_literals >= 500 && progress.models < 59_049);
}

#[test]
fn stops_when_asked() {
    let mut polls = 0u64;
    let got = count_models(&pairs(), WIDE, |p| {
        polls += 1;
        p.models >= 1_000
    });
    let Enumeration::Stopped { why, progress } = got else {
        panic!("{got:?}")
    };
    assert_eq!(why, EnumerationStop::Stopped);
    assert!(progress.models >= 1_000 && progress.models < 59_049);
    assert!(polls > 0);
}
