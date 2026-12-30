//! The layout itself: the 1D pre-pass that seeds dimension zero, the
//! iterated force placement, and the cost it is measured by.

use super::*;

// ---------------------------------------------------------------------------
// 1D FORCE pre-pass (the `init=force1d` seed for dimension 0)
// ---------------------------------------------------------------------------

/// Classic 1D FORCE pre-pass. Always uses uniform clause weighting, independent of
/// `cfg.clause_weight` — the main layout iteration honors that axis, this pre-pass
/// does not. Returns each variable's final integer rank as an unscaled `f64`.
pub(super) fn force1d_ranks(n: usize, inc: &Incidence, rng: &mut Rng) -> Vec<f64> {
    // Random permutation (Fisher–Yates) → initial integer positions per variable.
    let mut perm: Vec<u32> = (0..n as u32).collect();
    for i in (1..n).rev() {
        let j = (rng.next_u64() % (i as u64 + 1)) as usize;
        perm.swap(i, j);
    }
    let mut pos = vec![0.0f64; n];
    for (rank, &v) in perm.iter().enumerate() {
        pos[v as usize] = rank as f64;
    }
    if inc.var_of.is_empty() || inc.nc == 0 {
        return pos; // no clauses → the random permutation is the layout
    }
    // Per-variable clause count (uniform weighting).
    let mut deg = vec![0.0f64; n];
    for &v in &inc.var_of {
        deg[v as usize] += 1.0;
    }
    let mut prev_order = perm; // current rank order (perm is order-by-rank)
    let mut cog = vec![0.0f64; inc.nc];
    let mut npos = vec![0.0f64; n];
    let mut order: Vec<u32> = Vec::with_capacity(n);
    for _ in 0..FORCE1D_ROUNDS {
        // Clause centre of gravity (mean member position).
        cog.fill(0.0);
        for (&v, &c) in inc.var_of.iter().zip(inc.clause_of.iter()) {
            cog[c as usize] += pos[v as usize];
        }
        for (g, &sz) in cog.iter_mut().zip(inc.sizes.iter()) {
            *g /= sz;
        }
        // New variable position = mean centre of gravity over its clauses; a
        // clause-free variable keeps its position.
        npos.fill(0.0);
        for (&v, &c) in inc.var_of.iter().zip(inc.clause_of.iter()) {
            npos[v as usize] += cog[c as usize];
        }
        for (v, pv) in pos.iter_mut().enumerate() {
            if deg[v] > 0.0 {
                *pv = npos[v] / deg[v];
            }
        }
        // Re-rank to integer positions 0..n-1 (stable tie-break on variable index).
        order.clear();
        order.extend(0..n as u32);
        order.sort_by(|&a, &b| pos[a as usize].total_cmp(&pos[b as usize]).then(a.cmp(&b)));
        for (rank, &v) in order.iter().enumerate() {
            pos[v as usize] = rank as f64;
        }
        if order == prev_order {
            break; // ranking converged
        }
        std::mem::swap(&mut prev_order, &mut order);
    }
    pos
}

// ---------------------------------------------------------------------------
// The layout
// ---------------------------------------------------------------------------

/// `d`-dimensional FORCE embedding with per-round whitening. Returns the best-cost
/// layout as flat row-major coordinates (`n * cfg.dim`).
///
/// `extra_w` is an optional per-clause multiplier folded into the layout weight (the
/// `fb` metric feedback); `None` leaves the weights at the base [`ClauseWeight`]
/// rule. `warm` optionally seeds the point cloud from a previous round's positions
/// (the `fb` warm start) instead of the fresh initialization `cfg.init` otherwise
/// selects.
pub(super) fn force_layout(
    n: usize,
    inc: &Incidence,
    seed: u64,
    cfg: &ForceConfig,
    extra_w: Option<&[f64]>,
    warm: Option<&[f64]>,
) -> Vec<f64> {
    let d = cfg.dim;
    let mut rng = Rng::new(seed);
    let mut p = init_points(n, d, inc, cfg.init, warm, &mut rng);

    let has_edges = !inc.var_of.is_empty() && inc.nc > 0;
    if !has_edges {
        whiten(&mut p, d, &mut rng);
        return p;
    }

    let nc = inc.nc;
    let (eff_w, wsum) = effective_clause_weights(inc, cfg.clause_weight, extra_w, n);
    let mut best_p = p.clone();
    let mut best_cost = f64::INFINITY;
    let mut no_improve = 0;
    // Scratch reused across rounds: flat row-major clause COGs (`nc * d`),
    // weighted variable accumulators (`n * d`), and per-clause distances (`nc`).
    let mut g = vec![0.0f64; nc * d];
    let mut npos = vec![0.0f64; n * d];
    let mut per_clause = vec![0.0f64; nc];
    // A round reads every incidence three times and every variable and clause
    // twice, once per axis.
    let round_steps = ((3 * inc.var_of.len() + 2 * (n + nc)) * d) as u64;

    // Seed `g` from the initial positions once; each round below recomputes
    // `g` for the updated `p` to measure cost and carries it straight into the
    // next round's step without recomputing it on identical `p`.
    clause_cogs(&p, d, inc, &mut g);
    for _ in 0..200 {
        charge_steps(round_steps);
        step_variable_positions(&mut p, d, inc, &g, &eff_w, &wsum, &mut npos, &mut rng);

        clause_cogs(&p, d, inc, &mut g);
        let c = layout_cost_from_cogs(&p, d, inc, &g, &mut per_clause);
        if c < best_cost - 1e-12 {
            best_cost = c;
            best_p.copy_from_slice(&p);
            no_improve = 0;
        } else {
            no_improve += 1;
            if no_improve >= 10 {
                break;
            }
        }
    }
    best_p
}

/// New variable position = clause-weighted mean COG over its clauses; a
/// variable of weight 0 keeps its position. Updates `p` in place.
#[allow(clippy::too_many_arguments)]
fn step_variable_positions(
    p: &mut [f64],
    d: usize,
    inc: &Incidence,
    g: &[f64],
    eff_w: &[f64],
    wsum: &[f64],
    npos: &mut [f64],
    rng: &mut Rng,
) {
    npos.fill(0.0);
    for (&v, &c) in inc.var_of.iter().zip(inc.clause_of.iter()) {
        let (v, c) = (v as usize, c as usize);
        let w = eff_w[c];
        let dst = &mut npos[v * d..(v + 1) * d];
        let gc = &g[c * d..(c + 1) * d];
        for (nx, &gx) in dst.iter_mut().zip(gc) {
            *nx += w * gx;
        }
    }
    for (v, (pv, nv)) in p.chunks_exact_mut(d).zip(npos.chunks_exact(d)).enumerate() {
        if wsum[v] > 0.0 {
            for (x, &nx) in pv.iter_mut().zip(nv) {
                *x = nx / wsum[v];
            }
        }
    }
    whiten(p, d, rng);
}

fn effective_clause_weights(
    inc: &Incidence,
    clause_weight: ClauseWeight,
    extra_w: Option<&[f64]>,
    n: usize,
) -> (Vec<f64>, Vec<f64>) {
    // Base per-clause layout weight, before `extra_w` (the fb feedback) multiplies
    // in.
    let base_w = |c: usize| -> f64 {
        match clause_weight {
            ClauseWeight::Uniform => 1.0,
            ClauseWeight::Short => 1.0 / (inc.sizes[c] - 1.0).max(1.0),
        }
    };
    let eff_w: Vec<f64> = match extra_w {
        None => (0..inc.nc).map(base_w).collect(),
        Some(ew) => (0..inc.nc).map(|c| base_w(c) * ew[c]).collect(),
    };
    // The per-variable weight sum is fixed across rounds (membership and weights are).
    let mut wsum = vec![0.0f64; n];
    for (&v, &c) in inc.var_of.iter().zip(inc.clause_of.iter()) {
        wsum[v as usize] += eff_w[c as usize];
    }
    (eff_w, wsum)
}

/// Fresh init (`n * d` row-major coordinates, in rng order) unless warm-started.
fn init_points(
    n: usize,
    d: usize,
    inc: &Incidence,
    init: InitMode,
    warm: Option<&[f64]>,
    rng: &mut Rng,
) -> Vec<f64> {
    match warm {
        Some(prev) => prev.to_vec(),
        None => match init {
            InitMode::Rand => (0..n * d).map(|_| rng.next_f64()).collect(),
            InitMode::Force1d => {
                // The 1D FORCE pre-pass consumes rng first (the permutation), then
                // dimensions 1.. draw uniform random. Dimension 0 is the rank scaled
                // to unit variance.
                let ranks = force1d_ranks(n, inc, rng);
                let nf = n as f64;
                let mean = ranks.iter().sum::<f64>() / nf;
                let var = ranks.iter().map(|r| (r - mean) * (r - mean)).sum::<f64>() / nf;
                let std = var.sqrt().max(EPS);
                let mut coords = Vec::with_capacity(n * d);
                for &rank in &ranks {
                    coords.push((rank - mean) / std);
                    for _ in 1..d {
                        coords.push(rng.next_f64());
                    }
                }
                coords
            }
        },
    }
}

/// Fill `g[c * d + axis]` with clause `c`'s centre of gravity along `axis`. `g`
/// is the caller's reused flat `[nc * d]` scratch buffer.
pub(super) fn clause_cogs(p: &[f64], d: usize, inc: &Incidence, g: &mut [f64]) {
    g.fill(0.0);
    for (&v, &c) in inc.var_of.iter().zip(inc.clause_of.iter()) {
        let (v, c) = (v as usize, c as usize);
        let pv = &p[v * d..(v + 1) * d];
        let gc = &mut g[c * d..(c + 1) * d];
        for (gx, &px) in gc.iter_mut().zip(pv) {
            *gx += px;
        }
    }
    for (gc, &sz) in g.chunks_exact_mut(d).zip(inc.sizes.iter()) {
        for gx in gc {
            *gx /= sz;
        }
    }
}

/// Sum over clauses of the mean member-to-COG distance from precomputed `g`.
fn layout_cost_from_cogs(
    p: &[f64],
    d: usize,
    inc: &Incidence,
    g: &[f64],
    per_clause: &mut [f64],
) -> f64 {
    per_clause.fill(0.0);
    for (&v, &c) in inc.var_of.iter().zip(inc.clause_of.iter()) {
        let (v, c) = (v as usize, c as usize);
        let pv = &p[v * d..(v + 1) * d];
        let gc = &g[c * d..(c + 1) * d];
        let mut dd = 0.0;
        for (&px, &gx) in pv.iter().zip(gc) {
            let e = px - gx;
            dd += e * e;
        }
        per_clause[c] += dd.sqrt();
    }
    let mut total = 0.0;
    for (&pc, &sz) in per_clause.iter().zip(inc.sizes.iter()) {
        total += pc / sz;
    }
    total
}
