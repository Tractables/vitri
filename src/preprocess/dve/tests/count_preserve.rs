//! Every case enumerates both counts exhaustively with [`brute_force_mc`]
//! rather than comparing against a second implementation, so a bug shared by
//! both sides cannot hide.

use super::*;
use crate::tests::pmc_oracle::brute_force_mc;
use num_bigint::BigUint;

fn preknown_gate_dag_fixture() -> crate::cnf::CnfFormula {
    make_formula(
        12,
        vec![
            vec![3, 4, -5],
            vec![1, -3],
            vec![2, -3],
            vec![-3, 5],
            vec![-1, -2, 3],
            vec![1, -4],
            vec![-2, -4],
            vec![-4, 5],
            vec![-1, 2, 4],
            vec![5, -12],
            vec![-5, -10, -11, 12],
            vec![10, -12],
            vec![6, -10],
            vec![7, -10],
            vec![-6, -7, 10],
            vec![11, -12],
            vec![8, -11],
            vec![9, -11],
            vec![-8, -9, 11],
        ],
    )
}

fn count_after_dve_clauses(
    clauses: Vec<Clause>,
    mut fates: Vec<DveFate>,
    num_vars: usize,
) -> (BigUint, usize, BigUint) {
    let appears = appearance_mask(&clauses, num_vars);
    let mut num_free = 0;
    for v in 0..num_vars {
        if !fates[v].eliminated() && !appears[v] {
            fates[v] = DveFate::Free;
            num_free += 1;
        }
    }
    let (reduced, _) = renumber_formula(&fates, num_vars, clauses);
    let mc = brute_force_mc(&reduced);
    let total = mc.clone() * BigUint::from(1u128 << num_free);
    (mc, num_free, total)
}

/// Diagnostic: eliminating ONLY the gate DAG preknown must preserve MC.
/// Each gate output is individually functional in the original, so BVE on
/// each is count-preserving. This isolates the fix question: if this
/// passes but the full pipeline loses MC, the leak is in the SAT-probe /
/// aggressive-round interaction, not in preknown resolution itself.
#[test]
fn dve_preknown_only_preserves_mc() {
    let f = preknown_gate_dag_fixture();
    assert_eq!(brute_force_mc(&f), BigUint::from(64u32));

    let preknown: Vec<u32> = vec![2, 4, 9, 10, 11];
    let mut clauses = f.clauses().to_vec();
    let mut fates = vec![DveFate::Kept; 12];
    let orig_len = clauses.len();
    let _ = apply_elimination(
        &mut clauses,
        &preknown,
        &mut fates,
        orig_len,
        &Default::default(),
    );

    let (mc, num_free, total) = count_after_dve_clauses(clauses, fates, 12);
    assert_eq!(
        total,
        BigUint::from(64u32),
        "preknown-only elim should preserve MC: reduced_mc={} * 2^{} = {}",
        mc,
        num_free,
        total
    );
}

/// Diagnostic: preknown elimination followed by SAT-probe-detected
/// var elimination (split into two `apply_elimination` calls, no CaDiCaL
/// between). If this preserves MC, the two-phase DVE fix is sound in
/// isolation — any remaining bug comes from the pipeline (strengthening
/// or aggressive final round).
#[test]
fn dve_preknown_then_sat_defined_preserves_mc() {
    let f = preknown_gate_dag_fixture();

    let preknown: Vec<u32> = vec![2, 4, 9, 10, 11];
    let mut clauses = f.clauses().to_vec();
    let mut fates = vec![DveFate::Kept; 12];
    let orig_len = clauses.len();
    let _ = apply_elimination(
        &mut clauses,
        &preknown,
        &mut fates,
        orig_len,
        &Default::default(),
    );

    // Now test the remaining SAT probe candidate (var 3 = 1-indexed 4).
    // Without preknown-pinning, re-probe to see if still deemed defined.
    let sat_candidates: Vec<u32> = vec![3];
    let defined =
        pick_def_vars_with_meter(&clauses, 12, &sat_candidates, 10_000, &mut wall_meter());
    if !defined.is_empty() {
        let orig_len2 = clauses.len();
        let _ = apply_elimination(
            &mut clauses,
            &defined,
            &mut fates,
            orig_len2,
            &Default::default(),
        );
    }

    let (mc, num_free, total) = count_after_dve_clauses(clauses, fates, 12);
    assert_eq!(
        total,
        BigUint::from(64u32),
        "two-phase preknown+sat elim should preserve MC: reduced_mc={} * 2^{} = {} (defined_set={:?})",
        mc,
        num_free,
        total,
        defined
    );
}

/// Regression: SAT-probe shares preknown vars between dual-CNF copies, so
/// candidates can appear "defined" only because preknown gate clauses are
/// still present to pin the shared state. If preknown and those spurious
/// candidates are eliminated together, the resulting BVE doesn't preserve
/// model count (CNF can't encode the projected multiplicities).
///
/// Fix: eliminate preknown first, then re-probe candidates on the reduced
/// formula. A candidate that was only defined "through preknown" will
/// correctly fail the second probe and remain in the formula.
///
/// Minimal scenario (from benchmark bug hunt): 12 vars, 19 clauses. Var 4
/// has the hidden pattern 4 ↔ 1 ∧ ¬2 (AND-with-negation, not syntactically
/// detected because binary clauses have negative inputs). Gates 3, 5, 10,
/// 11, 12 form a detectable DAG. Original MC = 64; combined elimination
/// before the fix produced 48 (factor 4/3 lost).
#[test]
fn dve_preknown_first_preserves_mc() {
    let f = preknown_gate_dag_fixture();
    assert_eq!(brute_force_mc(&f), BigUint::from(64u32));

    // Gate preknown: variables 3, 5, 10, 11, 12.
    let mut known: rustc_hash::FxHashSet<VarId> = rustc_hash::FxHashSet::default();
    for v in [3u32, 5, 10, 11, 12] {
        known.insert(VarId::new(v).unwrap());
    }

    let result = preprocess_dve(
        &f,
        DveConfig {
            max_rounds: 10,
            time_limit_ms: 10_000,
            keep_original_vars: false,
            known_defined: &known,
            frozen: &rustc_hash::FxHashSet::default(),
            frozen_equiv: FrozenEquiv::Ignore,
        },
    );

    let reduced_mc = brute_force_mc(&result.formula);
    let total = reduced_mc.clone() * BigUint::from(1u128 << result.num_free());
    assert_eq!(
        total,
        BigUint::from(64u32),
        "MC not preserved: reduced_mc={} * 2^{} = {}, expected 64 (defined={}, equiv={}, free={}, reduced_vars={})",
        reduced_mc,
        result.num_free(),
        total,
        result.num_defined(),
        result.num_equiv(),
        result.num_free(),
        result.formula.num_vars(),
    );
}

/// Regression: pure-literal elimination is sound for SAT but UNSOUND
/// for #SAT. When a var in `known_defined` has only one polarity
/// present in the residual clauses (either originally, or after
/// earlier in-batch resolutions strip the other), `elim_vars` must
/// NOT force it and drop its clauses — that undercounts models.
///
/// Direct scenario: φ = (V ∨ A). V is preknown-defined; V appears
/// only positive. Buggy code: pure-literal branch forces V=true,
/// drops (V ∨ A), eliminates V (counted as ×1 defined), leaves A
/// as a free var (×2). Total = 2. True count = 3 (the V=0, A=1
/// model is lost). Sound behavior: skip V entirely (one polarity
/// missing → resolution can't preserve its multiplicity).
#[test]
fn dve_pure_literal_on_defined_var_preserves_mc() {
    // 1-indexed: V=1, A=2. φ = (V ∨ A). V only positive.
    let f = make_formula(2, vec![vec![1, 2]]);
    // Models (V,A): (0,1), (1,0), (1,1) → count = 3.
    assert_eq!(brute_force_mc(&f), BigUint::from(3u32));

    let mut known: rustc_hash::FxHashSet<VarId> = rustc_hash::FxHashSet::default();
    known.insert(VarId::from_dimacs(1)); // V

    let result = preprocess_dve(
        &f,
        DveConfig {
            max_rounds: 10,
            time_limit_ms: 10_000,
            keep_original_vars: false,
            known_defined: &known,
            frozen: &rustc_hash::FxHashSet::default(),
            frozen_equiv: FrozenEquiv::Ignore,
        },
    );
    let reduced_mc = brute_force_mc(&result.formula);
    let total = reduced_mc.clone() * BigUint::from(1u128 << result.num_free());
    assert_eq!(
        total,
        BigUint::from(3u32),
        "Pure-literal corrupted MC: reduced={} * 2^{} = {}, \
         expected 3 (defined={}, equiv={}, free={}, reduced_vars={})",
        reduced_mc,
        result.num_free(),
        total,
        result.num_defined(),
        result.num_equiv(),
        result.num_free(),
        result.formula.num_vars(),
    );
}

#[test]
fn dve_equiv_followed_by_gate_elim_preserves_mc() {
    // 1-indexed: Y=1, X=2, A=3. OR gate Y = A ∨ X + extra (¬Y ∨ X).
    let f = make_formula(
        3,
        vec![
            vec![1, -3],    // Y ∨ ¬A       (A → Y)
            vec![1, -2],    // Y ∨ ¬X       (X → Y, gate)
            vec![-1, 3, 2], // ¬Y ∨ A ∨ X   (Y → A ∨ X, gate)
            vec![-1, 2],    // ¬Y ∨ X       (Y → X, creates Y ≡ X)
        ],
    );
    // Ground-truth: satisfying (Y,X,A) are (0,0,0), (1,1,0), (1,1,1).
    assert_eq!(brute_force_mc(&f), BigUint::from(3u32));

    // Preknown: Y is detected as a gate output on the original formula.
    let mut known: rustc_hash::FxHashSet<VarId> = rustc_hash::FxHashSet::default();
    known.insert(VarId::from_dimacs(1));

    let result = preprocess_dve(
        &f,
        DveConfig {
            max_rounds: 10,
            time_limit_ms: 10_000,
            keep_original_vars: false,
            known_defined: &known,
            frozen: &rustc_hash::FxHashSet::default(),
            frozen_equiv: FrozenEquiv::Ignore,
        },
    );
    let reduced_mc = brute_force_mc(&result.formula);
    let total = reduced_mc.clone() * BigUint::from(1u128 << result.num_free());
    assert_eq!(
        total,
        BigUint::from(3u32),
        "MC not preserved: reduced_mc={} * 2^{} = {}, expected 3 (defined={}, equiv={}, free={}, reduced_vars={})",
        reduced_mc,
        result.num_free(),
        total,
        result.num_defined(),
        result.num_equiv(),
        result.num_free(),
        result.formula.num_vars(),
    );
}

/// The full pass over `f` with `known` as the preknown gate outputs, counted
/// back up: the residual's models times two per free variable.
fn count_after_dve(f: &crate::cnf::CnfFormula, known: &[i32]) -> BigUint {
    let known: rustc_hash::FxHashSet<VarId> =
        known.iter().map(|&g| VarId::from_dimacs(g)).collect();
    let result = preprocess_dve(
        f,
        DveConfig {
            max_rounds: 10,
            time_limit_ms: 10_000,
            keep_original_vars: false,
            known_defined: &known,
            frozen: &rustc_hash::FxHashSet::default(),
            frozen_equiv: FrozenEquiv::Ignore,
        },
    );
    brute_force_mc(&result.formula) * BigUint::from(1u128 << result.num_free())
}

/// Eliminating x2 from (x1 ∨ x2)(¬x2) leaves the unit resolvent (x1), which is
/// propagated away. x1 is forced, so it counts once, not twice as a variable no
/// clause mentions would.
#[test]
fn dve_unit_resolvent_var_counts_once() {
    let f = make_formula(4, vec![vec![1, 2], vec![-2]]);
    assert_eq!(brute_force_mc(&f), BigUint::from(4u32));
    assert_eq!(count_after_dve(&f, &[]), BigUint::from(4u32));
}

/// Unit clauses in DVE's input, without a propagation pass before it: a
/// forced variable counts once, and units that conflict leave no models.
#[test]
fn dve_input_units_keep_the_count() {
    for (clauses, models) in [
        (vec![vec![1], vec![1, 2]], 4u32),
        (vec![vec![1], vec![-1, 2], vec![2, 3]], 2),
        (vec![vec![1], vec![-1]], 0),
        (vec![vec![1], vec![2], vec![-1, -2]], 0),
        (vec![vec![1], vec![-1, 2], vec![-2]], 0),
    ] {
        let f = make_formula(3, clauses);
        assert_eq!(brute_force_mc(&f), BigUint::from(models));
        assert_eq!(count_after_dve(&f, &[]), BigUint::from(models), "{f:?}");
    }
}

/// x3 is forced true by eliminating x1 and false by eliminating x2. Both unit
/// resolvents are propagated in one batch, and the conflict between them has
/// to leave the residual unsatisfiable.
#[test]
fn dve_conflicting_unit_resolvents_stay_unsat() {
    let f = make_formula(3, vec![vec![1, 3], vec![-1, 3], vec![2, -3], vec![-2, -3]]);
    assert_eq!(brute_force_mc(&f), BigUint::ZERO);
    let mut clauses = f.clauses().to_vec();
    let mut fates = vec![DveFate::Kept; 3];
    let max_clauses = clauses.len();
    apply_elimination(
        &mut clauses,
        &[0, 1],
        &mut fates,
        max_clauses,
        &Default::default(),
    );
    let (_, _, total) = count_after_dve_clauses(clauses, fates, 3);
    assert_eq!(total, BigUint::ZERO);
}

/// Random gate formulas whose gate outputs are all preknown, plus random
/// clauses over distinct variables, by brute force. Clauses of width 3 leave
/// gates the profitability guard refuses next to the SAT probe; clauses of
/// width 1 to 3 force variables, so elimination derives unit resolvents.
#[test]
fn dve_random_gate_formulas_preserve_mc() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    for mixed_widths in [false, true] {
        for _ in 0..300 {
            let inputs = 5 + next(3) as i32;
            let gates = 3 + next(4) as i32;
            let num_vars = inputs + gates;
            let mut clauses = Vec::new();
            let mut known = Vec::new();
            for g in inputs + 1..=num_vars {
                let a = 1 + next((g - 1) as u64) as i32;
                let b = 1 + next((g - 1) as u64) as i32;
                let (a, b) = (
                    if next(2) == 0 { a } else { -a },
                    if next(2) == 0 { b } else { -b },
                );
                if a.abs() == b.abs() {
                    continue;
                }
                clauses.push(vec![-g, a]);
                clauses.push(vec![-g, b]);
                clauses.push(vec![g, -a, -b]);
                known.push(g);
            }
            for _ in 0..2 + next(4) {
                let width = if mixed_widths {
                    1 + next(3) as usize
                } else {
                    3
                };
                let mut c: Vec<i32> = Vec::new();
                while c.len() < width {
                    let v = 1 + next(num_vars as u64) as i32;
                    if !c.iter().any(|l: &i32| l.abs() == v) {
                        c.push(if next(2) == 0 { v } else { -v });
                    }
                }
                clauses.push(c);
            }
            let f = make_formula(num_vars as u32, clauses);
            assert_eq!(
                count_after_dve(&f, &known),
                brute_force_mc(&f),
                "count changed on {:?} with preknown {known:?}",
                f.clauses(),
            );
        }
    }
}
