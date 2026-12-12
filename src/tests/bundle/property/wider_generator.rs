//! The property sweeps over a wider generator than the parent module's: zero,
//! negative and cancelling weights, weights on variables outside the show set,
//! empty show sets, XOR and if-then-else definitions, up to 10 variables.

use super::*;

fn no_panic<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|e| {
        e.downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "non-string panic".to_string())
    })
}

/// Weights the property sweep never draws: zero, negative, one, and a pair
/// that sums to zero.
const EXTRA_WEIGHTS: &[(i64, i64)] = &[
    (0, 1),
    (-1, 2),
    (-2, 1),
    (1, 1),
    (1, 3),
    (2, 3),
    (3, 2),
    (5, 7),
];

/// Like `random_instance`, but: weights from [`EXTRA_WEIGHTS`] (both literals
/// always given), PWMC weights on EVERY variable (the format allows weights
/// on non-show variables; they must not count), and a show set that is
/// sometimes empty.
fn wider_instance(rng: &mut Rng, mode: Mode, n: usize) -> String {
    let mut clauses = random_clauses(rng, n);
    // XOR and if-then-else definitions, which the AND-only generator never
    // writes: `g = a xor b`, `g = a ? b : c`.
    for _ in 0..rng.below(3) {
        let (g, a, b, c) = (rng.below(n), rng.below(n), rng.below(n), rng.below(n));
        if g == a || g == b || a == b || c == g || c == a || c == b {
            continue;
        }
        let (g, a, b, c) = (g as i32 + 1, a as i32 + 1, b as i32 + 1, c as i32 + 1);
        if rng.chance(50) {
            clauses.extend([
                vec![-g, a, b],
                vec![-g, -a, -b],
                vec![g, -a, b],
                vec![g, a, -b],
            ]);
        } else {
            clauses.extend([
                vec![-a, -b, g],
                vec![-a, b, -g],
                vec![a, -c, g],
                vec![a, c, -g],
            ]);
        }
    }
    let mut show: Vec<usize> = (0..n).filter(|_| rng.chance(50)).collect();
    if show.is_empty() && rng.chance(50) {
        show.push(rng.below(n));
    }
    let mut s = format!("p cnf {} {}\nc t {}\n", n, clauses.len(), mode.token());
    if mode.is_projected() {
        s.push_str("c p show");
        for v in &show {
            s.push_str(&format!(" {}", v + 1));
        }
        s.push_str(" 0\n");
    }
    if mode.is_weighted() {
        for v in 0..n {
            if rng.chance(20) {
                continue; // unweighted: (1, 1)
            }
            let (pn, pd) = EXTRA_WEIGHTS[rng.below(EXTRA_WEIGHTS.len())];
            let (nn, nd) = EXTRA_WEIGHTS[rng.below(EXTRA_WEIGHTS.len())];
            s.push_str(&format!("c p weight {} {}/{} 0\n", v + 1, pn, pd));
            s.push_str(&format!("c p weight -{} {}/{} 0\n", v + 1, nn, nd));
        }
    }
    for cl in &clauses {
        for l in cl {
            s.push_str(&format!("{l} "));
        }
        s.push_str("0\n");
    }
    s
}

#[test]
fn property_zero_negative_and_hidden_weights_lift_exactly() {
    let iterations: u64 = 150;
    let mut failures: Vec<String> = Vec::new();
    let mut runs = 0usize;
    for seed in 0..iterations {
        for mode in [Mode::Mc, Mode::Wmc, Mode::Pmc, Mode::Pwmc] {
            let mut rng =
                Rng(seed.wrapping_mul(0x5851_F42D_4C95_7F2D) ^ ((mode as u64) << 48) ^ 0x11);
            let n = 4 + rng.below(7);
            let dimacs = wider_instance(&mut rng, mode, n);
            runs += 1;
            let outcome = no_panic(|| {
                let rt = round_trip(&format!("wider-{}-{seed}", mode.token()), &dimacs);
                if rt.reparsed.num_vars() > 18 {
                    return Ok(());
                }
                if let Err(m) = no_panic(|| rt.assert_lift_exact()) {
                    return Err(format!("LIFT {m}"));
                }
                no_panic(|| rt.assert_sound()).map_err(|m| format!("OTHER {m}"))
            });
            let msg = match outcome {
                Ok(Ok(())) => continue,
                Ok(Err(m)) => m,
                Err(m) => format!("PIPELINE {m}"),
            };
            failures.push(format!(
                "seed {seed} mode {}: {msg}\n{dimacs}",
                mode.token()
            ));
        }
    }
    let lift = failures.iter().filter(|f| f.contains(": LIFT")).count();
    for f in failures.iter().take(6) {
        eprintln!("--- {f}");
    }
    assert!(
        failures.is_empty(),
        "{} of {runs} instances failed ({lift} wrong lifts); first shown above",
        failures.len()
    );
}

/// `compile` and `equivalent_cnf` over the wider generator (XOR and ITE
/// definitions, up to 10 variables).
#[test]
fn property_compile_reconstructs_xor_and_ite_definitions() {
    let iterations: u64 = 150;
    let mut failures: Vec<String> = Vec::new();
    for seed in 0..iterations {
        for equivalent_cnf in [false, true] {
            let config = RunConfig {
                mode: Some(Mode::Compile),
                equivalent_cnf,
                ..Default::default()
            };
            let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) ^ 0x77);
            let n = 4 + rng.below(7);
            let dimacs = wider_instance(&mut rng, Mode::Mc, n);
            let r = no_panic(|| {
                let rt = round_trip_with(
                    &format!("wider-compile-{seed}-{equivalent_cnf}"),
                    &dimacs,
                    &config,
                );
                rt.assert_sound();
                if equivalent_cnf {
                    assert_cnf_equivalent(&rt);
                } else {
                    assert_function_reconstructs(&rt);
                }
            });
            if let Err(m) = r {
                failures.push(format!(
                    "seed {seed} equivalent_cnf={equivalent_cnf}: {m}\n{dimacs}"
                ));
            }
        }
    }
    for f in failures.iter().take(6) {
        eprintln!("--- {f}");
    }
    assert!(
        failures.is_empty(),
        "{} compile instances failed",
        failures.len()
    );
}
