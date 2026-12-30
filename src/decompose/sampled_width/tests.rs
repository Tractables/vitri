use std::collections::HashMap;

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

use super::*;
use crate::cnf::{Clause, Literal};

fn formula_of(n: usize, clauses: &[Vec<i32>]) -> CnfFormula {
    CnfFormula::from_parts(
        n as u32,
        clauses
            .iter()
            .map(|c| Clause::new(c.iter().copied().map(Literal::from).collect()))
            .collect(),
    )
}

fn matrix_of(n: usize, draw: &[Vec<bool>]) -> ModelMatrix {
    let mut mat = ModelMatrix::new(n);
    for row in draw {
        mat.push(row.iter().copied());
    }
    mat
}

fn distinct_rows(x: &[Vec<bool>]) -> Vec<Vec<bool>> {
    let mut seen = rustc_hash::FxHashSet::default();
    x.iter()
        .filter(|m| seen.insert(m.as_slice()))
        .cloned()
        .collect()
}

fn satisfied_by(list: &ClauseList, model: &[bool]) -> bool {
    (0..list.len()).all(|c| {
        (list.start[c]..list.start[c + 1]).any(|o| {
            let l = list.lit[o];
            model[(l >> 1) as usize] == ((l & 1) != 0)
        })
    })
}

/// The width straight from its definition: the full k-by-k matrix, each
/// entry by evaluating the CNF on the joined assignment.
fn brute_force(
    n: usize,
    clauses: &[Vec<i32>],
    sample: &[Vec<bool>],
    exact: bool,
    inside: &[bool],
) -> f64 {
    let k = sample.len();
    let crossing = clauses.iter().any(|c| {
        let n_in = c
            .iter()
            .filter(|l| inside[l.unsigned_abs() as usize - 1])
            .count();
        n_in > 0 && n_in < c.len()
    });
    if k == 0 || clauses.is_empty() || !crossing {
        return 0.0;
    }
    let sat = |m: &[bool]| {
        clauses.iter().all(|c| {
            c.iter()
                .any(|&l| m[l.unsigned_abs() as usize - 1] == (l > 0))
        })
    };
    let joined = |i: usize, j: usize| -> Vec<bool> {
        (0..n)
            .map(|v| {
                if inside[v] {
                    sample[i][v]
                } else {
                    sample[j][v]
                }
            })
            .collect()
    };
    let m: Vec<Vec<bool>> = (0..k)
        .map(|i| (0..k).map(|j| sat(&joined(i, j))).collect())
        .collect();
    let classes = |row: &dyn Fn(usize) -> Vec<bool>| {
        let mut w: HashMap<Vec<bool>, usize> = HashMap::new();
        for i in 0..k {
            *w.entry(row(i)).or_default() += 1;
        }
        let f1 = w.values().filter(|&&c| c == 1).count();
        let f2 = w.values().filter(|&&c| c == 2).count();
        if exact {
            w.len() as f64
        } else {
            chao1(w.len(), f1, f2)
        }
    };
    let r = classes(&|i| m[i].clone());
    let c = classes(&|j| (0..k).map(|i| m[i][j]).collect());
    let total = m.iter().flatten().filter(|&&b| b).count() as f64;
    let diag = (0..k).filter(|&i| m[i][i]).count() as f64;
    let off = if k >= 2 {
        (total - diag) / (k * (k - 1)) as f64
    } else {
        1.0
    };
    let x = if off > 0.0 {
        -off.log2()
    } else {
        2.0 * (k.max(2) as f64).log2()
    };
    r.min(c).max(1.0).log2().max(x)
}

fn random_cnf(rng: &mut StdRng, n: usize, m: usize) -> Vec<Vec<i32>> {
    (0..m)
        .map(|_| {
            let len = rng.random_range(1..=4);
            (0..len)
                .map(|_| {
                    let v = rng.random_range(1..=n as i32);
                    if rng.random_bool(0.5) { v } else { -v }
                })
                .collect()
        })
        .collect()
}

#[test]
fn widths_match_the_definition() {
    let mut rng = StdRng::seed_from_u64(7);
    let mut checked = 0;
    for case in 0..300 {
        let n = rng.random_range(2..=9);
        let m = rng.random_range(1..=2 * n);
        let clauses = random_cnf(&mut rng, n, m);
        // A draw of random assignments, some repeated, some not models; up to
        // 130 so the sets span more than two words.
        let size = if case % 3 == 0 {
            rng.random_range(1..=8)
        } else {
            rng.random_range(60..=130)
        };
        let draw: Vec<Vec<bool>> = (0..size)
            .map(|_| (0..n).map(|_| rng.random_bool(0.5)).collect())
            .collect();
        let list = ClauseList::new(&formula_of(n, &clauses));
        let sample = ModelSample::new(&list, &matrix_of(n, &draw));
        // The same preparation, spelled out, for the brute force.
        let mut x = draw;
        let d = distinct_rows(&x);
        if d.len() * 2 < x.len() {
            x = d;
        }
        x.retain(|m| satisfied_by(&list, m));
        let d = distinct_rows(&x);
        let exact = !x.is_empty() && d.len() * 2 < x.len();
        if exact {
            x = d;
        }
        assert_eq!(sample.k, x.len());
        let mut gauge = Gauge::new(&list, &sample);
        for _ in 0..6 {
            let inside: Vec<bool> = (0..n).map(|_| rng.random_bool(0.5)).collect();
            let want = brute_force(n, &clauses, &x, exact, &inside);
            let got = gauge.raw(&inside);
            assert!(
                (want - got).abs() < 1e-9,
                "case {case}: {got} against {want}"
            );
            let outside: Vec<bool> = inside.iter().map(|&x| !x).collect();
            assert_eq!(
                gauge.raw(&outside),
                got,
                "case {case}: the complement has the same width"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 1800);
}

#[test]
fn blocks_follow_the_order_length() {
    assert_eq!(block_bounds(9), vec![0, 4, 9]);
    assert_eq!(block_bounds(8), vec![0, 4, 8]);
    assert_eq!(block_bounds(2), vec![0, 2]);
    let b = block_bounds(300);
    assert_eq!(b.len() - 1, 75);
    assert!(b.windows(2).all(|w| w[1] - w[0] >= 2));
}

/// The group of each model, one model and the size of each group, and the
/// row of each group.
type Grouped = (Vec<u32>, Vec<u32>, Vec<u32>, Vec<u64>);

/// The groups and rows of the gauge's merged clauses built the plain way:
/// memberships one model at a time, eight clauses to a byte, and every union
/// of each byte's clauses.
fn plain_rows(r: &Gauge<'_>) -> Grouped {
    let (k, words) = (r.sample.k, r.sample.words);
    let clauses = r.merged_in.len() / words;
    let groups = clauses.div_ceil(8);
    let mut bytes = vec![0u8; k * groups];
    for (j, set) in r.merged_in.chunks_exact(words).enumerate() {
        for i in 0..k {
            if (set[i / 64] >> (i % 64)) & 1 == 1 {
                bytes[i * groups + j / 8] |= 1 << (j % 8);
            }
        }
    }
    let (mut rep_of, mut rep_model, mut weight) = (Vec::new(), Vec::new(), Vec::new());
    let mut first: HashMap<&[u8], u32> = HashMap::new();
    for i in 0..k {
        let next = first.len() as u32;
        let g = *first
            .entry(&bytes[i * groups..(i + 1) * groups])
            .or_insert(next);
        if g == next {
            rep_model.push(i as u32);
            weight.push(0);
        }
        weight[g as usize] += 1;
        rep_of.push(g);
    }
    let mut rows = vec![0u64; rep_model.len() * words];
    for g in 0..groups {
        let q = (clauses - 8 * g).min(8);
        let mut table = vec![0u64; (1 << q) * words];
        for b in 1..1usize << q {
            for c in (0..q).filter(|c| (b >> c) & 1 == 1) {
                let set = &r.merged_out[(8 * g + c) * words..(8 * g + c + 1) * words];
                for (d, s) in table[b * words..(b + 1) * words].iter_mut().zip(set) {
                    *d |= s;
                }
            }
        }
        for (rep, &m) in rep_model.iter().enumerate() {
            let b = bytes[m as usize * groups + g] as usize;
            for (d, s) in rows[rep * words..(rep + 1) * words]
                .iter_mut()
                .zip(&table[b * words..(b + 1) * words])
            {
                *d |= s;
            }
        }
    }
    (rep_of, rep_model, weight, rows)
}

#[test]
fn groups_and_rows_match_the_plain_build() {
    let mut rng = StdRng::seed_from_u64(11);
    let (mut cuts, mut wide) = (0, 0);
    for _ in 0..60 {
        let n = rng.random_range(20..=80);
        let m = rng.random_range(50..=400);
        let clauses = random_cnf(&mut rng, n, m);
        let list = ClauseList::new(&formula_of(n, &clauses));
        // Assignments rather than models: groups and rows are defined for any
        // sample.
        let size = rng.random_range(1..=300);
        let draw: Vec<Vec<bool>> = (0..size)
            .map(|_| (0..n).map(|_| rng.random_bool(0.5)).collect())
            .collect();
        let sample = ModelSample::new(&ClauseList::new(&formula_of(n, &[])), &matrix_of(n, &draw));
        let mut gauge = Gauge::new(&list, &sample);
        for _ in 0..4 {
            let inside: Vec<bool> = (0..n).map(|_| rng.random_bool(0.5)).collect();
            if !gauge.merged_open_sets(&inside, false) {
                continue;
            }
            gauge.group_models();
            gauge.form_rows();
            let (rep_of, rep_model, weight, rows) = plain_rows(&gauge);
            assert_eq!(gauge.rep_of, rep_of);
            assert_eq!(gauge.rep_model, rep_model);
            assert_eq!(gauge.weight, weight);
            assert_eq!(gauge.rows, rows);
            // The column classes from the groups' columns against the models'.
            let gw = gauge.transpose_rows(false);
            assert_eq!(gw, rep_model.len().div_ceil(64));
            let got = classes(
                &gauge.cols,
                gw,
                None,
                &mut gauge.hash_table,
                &mut gauge.distinct_rows,
                &mut gauge.class_weights,
            );
            let (k, words) = (sample.k, sample.words);
            let mut seen: HashMap<Vec<bool>, usize> = HashMap::new();
            for j in 0..k {
                let col = (0..k)
                    .map(|i| (rows[rep_of[i] as usize * words + j / 64] >> (j % 64)) & 1 == 1)
                    .collect();
                *seen.entry(col).or_default() += 1;
            }
            let count = |c: usize| seen.values().filter(|&&w| w == c).count();
            assert_eq!(
                (got.count, got.singletons, got.doubletons),
                (seen.len(), count(1), count(2))
            );
            cuts += 1;
            wide += usize::from(gauge.merged_in.len() / sample.words > 64);
        }
    }
    assert!(
        cuts >= 200 && wide >= 50,
        "{cuts} cuts, {wide} past 64 clauses"
    );
}

/// Simple reference interval matrix that walks every `(s, t)` interval and
/// queries `Widths::get` directly with `inside: Vec<bool>`.
fn reference_interval_matrix(
    widths: &mut Widths<'_>,
    order: &[usize],
    mut go_on: impl FnMut() -> bool,
) -> Option<(Vec<usize>, Vec<f64>)> {
    let n = order.len();
    let bounds = block_bounds(n);
    let g = bounds.len() - 1;
    let cap = widths.sample().cap();
    let mut matrix = vec![0.0; g * g];
    let mut inside = vec![false; n];
    for s in 0..g {
        inside.fill(false);
        for t in s..g {
            for &v in &order[bounds[t]..bounds[t + 1]] {
                inside[v] = true;
            }
            if !(s == 0 && t == g - 1) {
                matrix[s * g + t] = widths.get(&inside, &mut go_on)?.min(cap);
            }
        }
    }
    Some((bounds, matrix))
}

fn shuffled_order(rng: &mut StdRng, n: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        let j = rng.random_range(0..=i);
        order.swap(i, j);
    }
    order
}

#[test]
fn interval_matrix_and_widths_match_reference_bit_for_bit() {
    let mut rng = StdRng::seed_from_u64(42);
    // Cover edge counts (0, 2, 8, 9), 64-bit word boundaries (64, 65, 128, 129),
    // and sample sizes crossing words = 1, 2, 4, 5, and >16 (k = 1050).
    let cases: &[(usize, usize, usize)] = &[
        (0, 0, 10),
        (2, 4, 8),
        (8, 20, 0),
        (9, 25, 1),
        (12, 40, 70),
        (24, 90, 130),
        (64, 180, 250),
        (65, 190, 256),
        (96, 260, 260),
        (128, 300, 64),
        (129, 320, 1050),
    ];

    for &(n, m, draw_size) in cases {
        let mut clauses = if n == 0 {
            Vec::new()
        } else {
            random_cnf(&mut rng, n, m)
        };
        if n >= 4 {
            // Mix in duplicate literals, tautologies, and unit clauses.
            clauses.push(vec![1, 1, 2]);
            clauses.push(vec![1, -1, 3]);
            clauses.push(vec![2]);
        }
        let list = ClauseList::new(&formula_of(n, &clauses));
        // Force variable 0 true in every sampled assignment on half the cases
        // so dead clauses (all-zero falses) are also exercised.
        let fix_var0 = n > 0 && draw_size % 2 == 0;
        let draw: Vec<Vec<bool>> = (0..draw_size)
            .map(|_| {
                (0..n)
                    .map(|v| (fix_var0 && v == 0) || rng.random_bool(0.5))
                    .collect()
            })
            .collect();
        // Use an empty filter clause list so medium CNFs keep the full draw size
        // while small CNFs also get checked against brute force below.
        let filter = ClauseList::new(&formula_of(n, &[]));
        let sample = ModelSample::new(&filter, &matrix_of(n, &draw));
        let mut fast = Widths::new(&list, &sample);
        let mut reference = Widths::new(&list, &sample);

        // Two orders sharing the same Widths cache test both misses and hits.
        for pass in 0..2 {
            let order = shuffled_order(&mut rng, n);
            let mut fast_calls = 0usize;
            let mut ref_calls = 0usize;
            let got = interval_matrix(&mut fast, &order, || {
                fast_calls += 1;
                true
            })
            .expect("unbounded go_on returns Some");
            let want = reference_interval_matrix(&mut reference, &order, || {
                ref_calls += 1;
                true
            })
            .expect("unbounded go_on returns Some");
            assert_eq!(got.0, want.0, "bounds mismatch n={n} pass={pass}");
            assert_eq!(
                got.1.len(),
                want.1.len(),
                "matrix len mismatch n={n} pass={pass}"
            );
            for (idx, (&g, &w)) in got.1.iter().zip(&want.1).enumerate() {
                assert_eq!(
                    g.to_bits(),
                    w.to_bits(),
                    "matrix[{idx}] mismatch n={n} pass={pass}: {g} vs {w}"
                );
            }
            assert_eq!(fast_calls, ref_calls, "go_on calls mismatch n={n}");
            assert_eq!(
                fast.measured(),
                reference.measured(),
                "measured mismatch n={n}"
            );
        }

        // Verify early stopping via `go_on` stops at the exact same cut.
        if n >= 8 {
            let order = shuffled_order(&mut rng, n);
            let mut fast_left = 5usize;
            let mut ref_left = 5usize;
            let got = interval_matrix(&mut fast, &order, || {
                if fast_left == 0 {
                    return false;
                }
                fast_left -= 1;
                true
            });
            let want = reference_interval_matrix(&mut reference, &order, || {
                if ref_left == 0 {
                    return false;
                }
                ref_left -= 1;
                true
            });
            assert_eq!(got.is_some(), want.is_some(), "early stop n={n}");
            assert_eq!(fast_left, ref_left, "early stop budget left n={n}");
            assert_eq!(fast.measured(), reference.measured(), "early stop measured");
        }

        // Verify direct `Widths::width` calls (including complements) match
        // bit-for-bit after interval_matrix populated the cache.
        for _ in 0..8 {
            let inside: Vec<bool> = (0..n).map(|_| rng.random_bool(0.5)).collect();
            let g = fast.width(&inside);
            let w = reference.width(&inside);
            assert_eq!(
                g.to_bits(),
                w.to_bits(),
                "Widths::width mismatch n={n}: {g} vs {w}"
            );
            let outside: Vec<bool> = inside.iter().map(|&b| !b).collect();
            assert_eq!(fast.width(&outside).to_bits(), g.to_bits());
            assert_eq!(fast.measured(), reference.measured());
        }

        // On small cases, also verify every interval entry against brute_force
        // on a real model sample (where non-crossing clauses always hold).
        if n > 0 && n <= 12 && draw_size <= 80 {
            let small_clauses = random_cnf(&mut rng, n, n);
            let small_list = ClauseList::new(&formula_of(n, &small_clauses));
            let real_sample = ModelSample::new(&small_list, &matrix_of(n, &draw));
            let mut x = draw;
            let d = distinct_rows(&x);
            if d.len() * 2 < x.len() {
                x = d;
            }
            x.retain(|m| satisfied_by(&small_list, m));
            let d = distinct_rows(&x);
            let exact = !x.is_empty() && d.len() * 2 < x.len();
            if exact {
                x = d;
            }
            let order = shuffled_order(&mut rng, n);
            let mut fresh = Widths::new(&small_list, &real_sample);
            let (bounds, mat) = interval_matrix(&mut fresh, &order, || true).unwrap();
            let g_blocks = bounds.len() - 1;
            let cap = real_sample.cap();
            let mut inside = vec![false; n];
            for s in 0..g_blocks {
                inside.fill(false);
                for t in s..g_blocks {
                    for &v in &order[bounds[t]..bounds[t + 1]] {
                        inside[v] = true;
                    }
                    if !(s == 0 && t == g_blocks - 1) {
                        let want = brute_force(n, &small_clauses, &x, exact, &inside).min(cap);
                        let got = mat[s * g_blocks + t];
                        assert!(
                            (got - want).abs() < 1e-9,
                            "brute_force mismatch n={n} ({s},{t}): {got} vs {want}"
                        );
                    }
                }
            }
        }
    }
}
