use rand::rngs::StdRng;
use rand::seq::index::sample;
use rand::{RngExt, SeedableRng};

use crate::cnf::{Clause, CnfFormula, Literal, VarId};
use crate::preprocess::backbone_pipeline::preprocess_backbone_eq_iter_with_meter;
use crate::preprocess::equivalence::extract_equivalences_with_mapping;
use crate::preprocess::parity::add_implied;
use crate::preprocess::tests::wall_meter;
use crate::tests::pmc_oracle::satisfies;
use std::time::Duration;

const VARS: u32 = 9;

/// The clauses of "the variables `vars` sum to `odd`": each excludes one
/// assignment of the other sum.
fn xor(vars: &[usize], odd: bool) -> Vec<Clause> {
    (0..1u32 << vars.len())
        .filter(|values| (values.count_ones() % 2 == 1) != odd)
        .map(|values| {
            let excluded =
                |(i, &v): (usize, &usize)| Literal::new(VarId::from_idx(v), values >> i & 1 == 0);
            Clause::new(vars.iter().enumerate().map(excluded).collect())
        })
        .collect()
}

/// Random XORs over three to six of [`VARS`] variables, some with a unit.
fn random_systems(seed: u64, count: usize) -> impl Iterator<Item = CnfFormula> {
    let mut rng = StdRng::seed_from_u64(seed);
    (0..count).map(move |_| {
        let mut clauses = Vec::new();
        for _ in 0..rng.random_range(1..10) {
            let len = rng.random_range(3..=6);
            let vars = sample(&mut rng, VARS as usize, len).into_vec();
            clauses.extend(xor(&vars, rng.random_bool(0.5)));
        }
        if rng.random_bool(0.3) {
            let v = rng.random_range(0..VARS as usize);
            clauses.extend(xor(&[v], rng.random_bool(0.5)));
        }
        CnfFormula::from_parts(VARS, clauses)
    })
}

fn models(formula: &CnfFormula) -> Vec<u64> {
    (0..1 << VARS).filter(|&a| satisfies(formula, a)).collect()
}

/// The literals true in every one of `models`, by variable.
fn forced(models: &[u64]) -> Vec<Literal> {
    let holds = |l: &Literal| {
        models
            .iter()
            .all(|a| (a >> l.var.idx() & 1 == 1) == l.positive)
    };
    VarId::all(VARS)
        .flat_map(|v| [Literal::pos(v), Literal::neg(v)])
        .filter(holds)
        .collect()
}

/// The literals `formula` has as unit clauses, by variable.
fn units(formula: &CnfFormula) -> Vec<Literal> {
    let clauses = formula.clauses().iter();
    let mut units: Vec<Literal> = clauses
        .filter(|c| c.literals.len() == 1)
        .map(|c| c.literals[0])
        .collect();
    units.sort_unstable_by_key(|l| (l.var, !l.positive));
    units.dedup();
    units
}

/// The pairs of unforced variables that are equal, or opposite, in every model.
fn equivalent_pairs(models: &[u64]) -> Vec<(VarId, Literal)> {
    let fixed = forced(models);
    let free: Vec<VarId> = VarId::all(VARS)
        .filter(|&v| fixed.iter().all(|l| l.var != v))
        .collect();
    let mut pairs = Vec::new();
    for (i, &a) in free.iter().enumerate() {
        for &b in &free[..i] {
            let differ = |m: &u64| (m >> a.idx() ^ m >> b.idx()) & 1 == 1;
            let differing = models.iter().filter(|m| differ(m)).count();
            if differing == 0 || differing == models.len() {
                pairs.push((a, Literal::new(b, differing == 0)));
            }
        }
    }
    pairs
}

#[test]
fn a_formula_of_xors_gains_exactly_what_its_truth_table_implies() {
    let (mut gained, mut unchanged, mut refuted) = (0, 0, 0);
    for formula in random_systems(7, 400) {
        let models = models(&formula);
        let Some(out) = add_implied(&formula) else {
            assert_eq!(units(&formula), forced(&models));
            assert_eq!(equivalent_pairs(&models), []);
            unchanged += 1;
            continue;
        };
        assert_eq!(out.is_refuted(), models.is_empty());
        if models.is_empty() {
            refuted += 1;
            continue;
        }
        assert_eq!(self::models(&out), models);
        assert_eq!(units(&out), forced(&models));
        let mapping = extract_equivalences_with_mapping(&out).1;
        for (a, b) in equivalent_pairs(&models) {
            let mapping = mapping.as_ref().expect("an equivalence");
            assert_eq!(mapping.map_lit(Literal::pos(a)), mapping.map_lit(b));
        }
        gained += 1;
    }
    assert!(gained > 50 && unchanged > 50 && refuted > 20);
}

#[test]
fn a_formula_with_a_clause_of_no_xor_gains_nothing() {
    // Two XORs that differ in one variable, so 3 and 4 are equal.
    let mut clauses = xor(&[0, 1, 2], true);
    clauses.extend(xor(&[0, 1, 3], true));
    assert!(add_implied(&CnfFormula::from_parts(5, clauses.clone())).is_some());

    let mut with_binary = clauses.clone();
    with_binary.push(crate::tests::common::clause(&[(4, true), (5, true)]));
    assert_eq!(add_implied(&CnfFormula::from_parts(5, with_binary)), None);

    clauses.pop();
    assert_eq!(add_implied(&CnfFormula::from_parts(5, clauses)), None);
}

#[test]
fn the_backbone_pipeline_keeps_the_models_of_a_formula_of_xors() {
    for formula in random_systems(11, 100) {
        let models = models(&formula);
        let budget = Duration::from_secs(300);
        let out = preprocess_backbone_eq_iter_with_meter(
            &formula,
            budget,
            Some(budget),
            None,
            &mut wall_meter(),
        );
        assert_eq!(out.formula.is_refuted(), models.is_empty());
        if !models.is_empty() {
            assert_eq!(self::models(&out.formula), models);
            assert_eq!(units(&out.formula), forced(&models));
        }
    }
}
