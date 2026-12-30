//! From a layout to a tree.
//!
//! Two ways of turning placed points into a vtree: agglomerating them
//! along a Euclidean minimum spanning tree, and cutting them
//! recursively at the median of their principal axis.

use super::*;

// ---------------------------------------------------------------------------
// Euclidean MST → single-linkage merge tree
// ---------------------------------------------------------------------------

/// Exact Euclidean MST via Prim, O(d·n²) time and O(n) memory. Edges are
/// `(length, a, b)`.
pub(super) fn emst_prim(pts: &[f64], d: usize) -> Vec<(f64, u32, u32)> {
    let n = pts.len() / d;
    // Each of the n rounds scans every point twice: once for the nearest one
    // outside the tree, once to update the distances to it.
    charge_steps(2 * (n as u64) * (n as u64));
    if n <= 1 {
        return Vec::new();
    }
    let mut edges = Vec::with_capacity(n - 1);
    if d == 2 {
        struct Node2 {
            idx: u32,
            parent: u32,
            dist: f64,
            x: f64,
            y: f64,
        }
        let mut rem: Vec<Node2> = (1..n)
            .map(|i| Node2 {
                idx: i as u32,
                parent: u32::MAX,
                dist: f64::INFINITY,
                x: pts[2 * i],
                y: pts[2 * i + 1],
            })
            .collect();
        let mut u: u32 = 0;
        let mut ux = pts[0];
        let mut uy = pts[1];
        while !rem.is_empty() {
            let mut best = f64::INFINITY;
            let mut next_u = usize::MAX;
            let mut next_pos = 0usize;
            for (pos, node) in rem.iter_mut().enumerate() {
                let dx = node.x - ux;
                let dy = node.y - uy;
                let dd = (dx * dx + dy * dy).sqrt();
                if dd < node.dist {
                    node.dist = dd;
                    node.parent = u;
                }
                let d_i = node.dist;
                if d_i < best
                    || (d_i == best && next_u != usize::MAX && (node.idx as usize) < next_u)
                {
                    best = d_i;
                    next_u = node.idx as usize;
                    next_pos = pos;
                }
            }
            if next_u == usize::MAX {
                break; // no reachable frontier (only on non-finite coordinates)
            }
            let chosen = rem.swap_remove(next_pos);
            edges.push((chosen.dist, chosen.parent, chosen.idx));
            u = chosen.idx;
            ux = chosen.x;
            uy = chosen.y;
        }
        return edges;
    }

    struct Node {
        idx: u32,
        parent: u32,
        dist: f64,
    }
    let mut rem: Vec<Node> = (1..n)
        .map(|i| Node {
            idx: i as u32,
            parent: u32::MAX,
            dist: f64::INFINITY,
        })
        .collect();
    let mut u: u32 = 0;
    while !rem.is_empty() {
        let pu = &pts[u as usize * d..(u as usize + 1) * d];
        let mut best = f64::INFINITY;
        let mut next_u = usize::MAX;
        let mut next_pos = 0usize;
        for (pos, node) in rem.iter_mut().enumerate() {
            let i = node.idx as usize;
            let dd = dist(&pts[i * d..(i + 1) * d], pu);
            if dd < node.dist {
                node.dist = dd;
                node.parent = u;
            }
            let d_i = node.dist;
            if d_i < best || (d_i == best && next_u != usize::MAX && i < next_u) {
                best = d_i;
                next_u = i;
                next_pos = pos;
            }
        }
        if next_u == usize::MAX {
            break; // no reachable frontier (only on non-finite coordinates)
        }
        let chosen = rem.swap_remove(next_pos);
        edges.push((chosen.dist, chosen.parent, chosen.idx));
        u = chosen.idx;
    }
    edges
}

/// Deterministic grid-bucketed k-NN candidate graph for large `n`. Each point
/// gathers roughly `k` nearest neighbours through expanding cell rings. The
/// candidate set need not contain the true Euclidean MST — the union-find fold in
/// [`mst_tree`] closes any leftover components into one spanning structure — so
/// this affects vtree QUALITY only, never validity. Memory is O(n + incidence).
///
/// Above `d = 2` the spatial buckets use the FIRST TWO whitened axes, which carry
/// the most variance, while candidate edge lengths use the full `d`-dimensional
/// distance. That keeps the complexity class sub-quadratic at any dimension.
pub(super) fn emst_grid_candidates(pts: &[f64], d: usize) -> Vec<(f64, u32, u32)> {
    let n = pts.len() / d;
    let grid = SpatialGrid::new(pts, d);
    let mut edges = Vec::with_capacity(n * KNN_K);
    let mut cand: Vec<(f64, u32)> = Vec::new();
    for (i, pi) in pts.chunks_exact(d).enumerate() {
        cand.clear();
        let (cx, cy) = grid.cell_coords(pi[0], pi[1]);
        let mut ring: i64 = 0;
        let mut rings_after_hit = 0;
        loop {
            grid.visit_ring(pts, d, i, cx, cy, ring, &mut cand);
            if cand.len() >= KNN_K {
                // One extra ring after first reaching k, for better edges.
                rings_after_hit += 1;
                if rings_after_hit >= 2 {
                    break;
                }
            }
            ring += 1;
            if ring > grid.max_ring {
                break;
            }
        }
        charge_steps(1 + cand.len() as u64);
        cand.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        cand.truncate(KNN_K);
        for &(len, j) in &cand {
            edges.push((len, i as u32, j));
        }
    }
    edges
}

struct SpatialGrid {
    minx: f64,
    miny: f64,
    cell: f64,
    max_ring: i64,
    buckets: FxHashMap<(i64, i64), Vec<u32>>,
}

impl SpatialGrid {
    fn new(pts: &[f64], d: usize) -> Self {
        let n = pts.len() / d;
        let (mut minx, mut miny) = (f64::INFINITY, f64::INFINITY);
        let (mut maxx, mut maxy) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for q in pts.chunks_exact(d) {
            minx = minx.min(q[0]);
            miny = miny.min(q[1]);
            maxx = maxx.max(q[0]);
            maxy = maxy.max(q[1]);
        }
        let w = (maxx - minx).max(EPS);
        let h = (maxy - miny).max(EPS);
        let area = w * h;
        let mut cell = (2.0 * area / n as f64).sqrt();
        if !cell.is_finite() || cell <= EPS {
            cell = (w.max(h)).max(EPS); // all-coincident guard: one bucket
        }
        let cellx = |x: f64| ((x - minx) / cell).floor() as i64;
        let celly = |y: f64| ((y - miny) / cell).floor() as i64;

        let mut buckets: FxHashMap<(i64, i64), Vec<u32>> = FxHashMap::default();
        for (i, q) in pts.chunks_exact(d).enumerate() {
            buckets
                .entry((cellx(q[0]), celly(q[1])))
                .or_default()
                .push(i as u32);
        }
        let ncols = cellx(maxx) + 1;
        let nrows = celly(maxy) + 1;
        Self {
            minx,
            miny,
            cell,
            max_ring: ncols.max(nrows).max(1),
            buckets,
        }
    }

    fn cell_coords(&self, x: f64, y: f64) -> (i64, i64) {
        (
            ((x - self.minx) / self.cell).floor() as i64,
            ((y - self.miny) / self.cell).floor() as i64,
        )
    }

    /// Cells at Chebyshev distance exactly `ring` from `(cx, cy)`.
    #[allow(clippy::too_many_arguments)]
    fn visit_ring(
        &self,
        pts: &[f64],
        d: usize,
        i: usize,
        cx: i64,
        cy: i64,
        ring: i64,
        cand: &mut Vec<(f64, u32)>,
    ) {
        let pi = &pts[i * d..(i + 1) * d];
        let mut visit = |gx: i64, gy: i64| {
            if let Some(bucket) = self.buckets.get(&(gx, gy)) {
                for &j in bucket {
                    if j as usize != i {
                        let pj = &pts[j as usize * d..(j as usize + 1) * d];
                        cand.push((dist(pj, pi), j));
                    }
                }
            }
        };
        if ring == 0 {
            visit(cx, cy);
        } else {
            for dx in -ring..=ring {
                visit(cx + dx, cy - ring);
                visit(cx + dx, cy + ring);
            }
            for dy in (-ring + 1)..ring {
                visit(cx - ring, cy + dy);
                visit(cx + ring, cy + dy);
            }
        }
    }
}

/// Candidate edge set for `w = co`, used at every size: grid-kNN Euclidean edges
/// together with all co-occurring variable pairs (per clause, for clauses no wider
/// than [`CO_CLAUSE_CAP`]), each Euclidean length divided by `1 + #clauses containing
/// both`. Member lists are reconstructed from the clause-contiguous incidence
/// layout. Memory is O(incidence + candidate pairs) — no quadratic hash probing
/// inside Prim.
pub(super) fn cooccurrence_candidates(
    pts: &[f64],
    d: usize,
    inc: &Incidence,
) -> Vec<(f64, u32, u32)> {
    let mut cooc: FxHashMap<(u32, u32), u32> = FxHashMap::default();
    let mut start = 0usize;
    for &size in &inc.sizes {
        let sz = size as usize;
        let members = &inc.var_of[start..start + sz];
        start += sz;
        if sz <= CO_CLAUSE_CAP {
            // Members are sorted by `build_incidence`, so every pair comes out
            // oriented `u < v`, which is how `cooc` is keyed.
            super::super::td_parse::for_each_pair(members, |u, v| {
                *cooc.entry((u, v)).or_insert(0) += 1;
            });
        }
    }
    let mut edges = emst_grid_candidates(pts, d);
    for &(u, v) in cooc.keys() {
        let pu = &pts[u as usize * d..(u as usize + 1) * d];
        let pv = &pts[v as usize * d..(v as usize + 1) * d];
        edges.push((dist(pu, pv), u, v));
    }
    for e in edges.iter_mut() {
        let key = if e.1 < e.2 { (e.1, e.2) } else { (e.2, e.1) };
        let co = cooc.get(&key).copied().unwrap_or(0);
        e.0 /= 1.0 + co as f64;
    }
    edges
}

/// Per-side aggregate carried up the top-down build: variable count, minimum
/// variable index (the tie-break), and Σx, from which the centroid-x is Σx / count.
#[derive(Clone, Copy)]
pub(super) struct SideStat {
    count: u32,
    min_var: u32,
    sum_x: f64,
}

/// Is side `a` the LEFT child relative to side `b` under the orientation rule?
/// `min_var` is unique per side, so every rule is a strict total order.
pub(super) fn side_is_left(orient: OrientRule, a: &SideStat, b: &SideStat) -> bool {
    match orient {
        OrientRule::X => {
            let ca = a.sum_x / a.count as f64;
            let cb = b.sum_x / b.count as f64;
            ca < cb || (ca == cb && a.min_var < b.min_var)
        }
        OrientRule::Small => a.count < b.count || (a.count == b.count && a.min_var < b.min_var),
        OrientRule::Big => a.count > b.count || (a.count == b.count && a.min_var < b.min_var),
    }
}

/// Total order on sides under `orient`, matching [`side_is_left`] for distinct
/// sides and returning [`std::cmp::Ordering::Equal`] when `a.min_var == b.min_var`.
pub(super) fn side_cmp(orient: OrientRule, a: &SideStat, b: &SideStat) -> std::cmp::Ordering {
    if a.min_var == b.min_var {
        std::cmp::Ordering::Equal
    } else if side_is_left(orient, a, b) {
        std::cmp::Ordering::Less
    } else {
        std::cmp::Ordering::Greater
    }
}

pub(super) fn side_stat(pts: &[f64], d: usize, verts: &[u32]) -> SideStat {
    let mut min_var = u32::MAX;
    let mut sum_x = 0.0;
    for &v in verts {
        min_var = min_var.min(v);
        sum_x += pts[v as usize * d];
    }
    SideStat {
        count: verts.len() as u32,
        min_var,
        sum_x,
    }
}

/// O(n) scratch shared by the whole top-down build, written only for the vertices of
/// the subset currently being split. Grouped so the recursion carries one borrow
/// rather than three.
pub(super) struct SplitScratch {
    /// Membership flag for the subset currently being split.
    in_subset: Vec<bool>,
    /// Parent pointer within the subset tree, for the size-based root rules.
    parent: Vec<u32>,
    /// Subtree size within the subset tree, for the size-based root rules.
    size: Vec<u32>,
}

impl SplitScratch {
    fn new(n: usize) -> Self {
        SplitScratch {
            in_subset: vec![false; n],
            parent: vec![0u32; n],
            size: vec![0u32; n],
        }
    }
}

/// The spanning structure the top-down build splits: the selected tree edges and the
/// adjacency over them (`adj[v]` lists `(neighbour, edge index)`).
pub(super) struct SpanTree {
    edges: Vec<(f64, u32, u32)>,
    adj: Vec<Vec<(u32, u32)>>,
}

/// Top-down MST tree-ifier: build a spanning tree over the candidate edges (Kruskal,
/// i.e. single-linkage merge order), then recursively SPLIT it per [`RootRule`],
/// orienting each internal node per [`OrientRule`]. `root = merge` splits at the
/// longest edge, which reproduces the union-find merge hierarchy exactly;
/// `balance` and `hybrid` pick a different split edge. Any leftover forest — the
/// grid-kNN and co-occurrence candidate sets need not span — is folded with the
/// same rule.
pub(super) fn mst_tree(
    pts: &[f64],
    cfg: &ForceConfig,
    inc: &Incidence,
    nodes: &mut VtreeArena,
) -> VtreeIdx {
    let d = cfg.dim;
    let n = pts.len() / d;

    // 1. Candidate edges. `w=co` routes through the candidate graph at all sizes.
    let mut edges = match cfg.weight {
        WeightRule::Euclid => {
            if n <= PRIM_LIMIT {
                emst_prim(pts, d)
            } else {
                emst_grid_candidates(pts, d)
            }
        }
        WeightRule::Co => cooccurrence_candidates(pts, d, inc),
    };
    edges.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    // 2. Kruskal selects the spanning-tree edges and groups vertices by component.
    let (span, comp_verts) = kruskal_forest(n, edges);

    // 3. Build each component top-down. Scratch is O(n), touched only per subset.
    let mut scratch = SplitScratch::new(n);
    let mut comps: Vec<(VtreeIdx, SideStat)> = Vec::with_capacity(comp_verts.len());
    for verts in comp_verts.into_values() {
        comps.push(build_component(pts, cfg, &span, verts, nodes, &mut scratch));
    }

    // 4. Fold components into one root under the same orientation rule, accumulator
    // LEFT. A single component — always the case on the Prim path — returns directly
    // and adds no fold node.
    comps.sort_by(|x, y| side_cmp(cfg.orient, &x.1, &y.1));
    let mut node = comps[0].0;
    for &(cidx, _) in &comps[1..] {
        let idx = nodes.internal(node, cidx);
        node = idx; // pre-sorted, so the accumulator stays LEFT
    }
    node
}

fn kruskal_forest(n: usize, edges: Vec<(f64, u32, u32)>) -> (SpanTree, FxHashMap<u32, Vec<u32>>) {
    // Each selected edge keeps its ORIGINAL (len, a, b) orientation so the `merge`
    // rule's max-(len, a, b) split matches the last merge exactly.
    let mut uf: Vec<u32> = (0..n as u32).collect();
    let mut span = SpanTree {
        edges: Vec::with_capacity(n.saturating_sub(1)),
        adj: vec![Vec::new(); n],
    };
    for (len, a, b) in edges {
        let ra = find(&mut uf, a);
        let rb = find(&mut uf, b);
        if ra == rb {
            continue;
        }
        uf[rb as usize] = ra;
        let eidx = span.edges.len() as u32;
        span.edges.push((len, a, b));
        span.adj[a as usize].push((b, eidx));
        span.adj[b as usize].push((a, eidx));
    }
    let mut comp_verts: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for v in 0..n as u32 {
        comp_verts.entry(find(&mut uf, v)).or_default().push(v);
    }
    (span, comp_verts)
}

/// Union-find root of `x` with path halving.
pub(super) fn find(uf: &mut [u32], mut x: u32) -> u32 {
    while uf[x as usize] != x {
        uf[x as usize] = uf[uf[x as usize] as usize];
        x = uf[x as usize];
    }
    x
}

/// Build one connected component's subtree top-down, iteratively over an explicit
/// stack — safe for the O(depth) recursion a merge-order chain can reach. Returns
/// its root [`VtreeIdx`] and aggregate.
pub(super) fn build_component(
    pts: &[f64],
    cfg: &ForceConfig,
    span: &SpanTree,
    verts0: Vec<u32>,
    nodes: &mut VtreeArena,
    scratch: &mut SplitScratch,
) -> (VtreeIdx, SideStat) {
    let d = cfg.dim;
    enum Task {
        Enter(Vec<u32>),
        Combine,
    }
    let mut task = vec![Task::Enter(verts0)];
    let mut done: Vec<(VtreeIdx, SideStat)> = Vec::new();
    while let Some(t) = task.pop() {
        match t {
            Task::Enter(verts) => {
                if verts.len() == 1 {
                    let v = verts[0];
                    let idx = nodes.leaf(VarId::from_idx(v as usize));
                    done.push((
                        idx,
                        SideStat {
                            count: 1,
                            min_var: v,
                            sum_x: pts[v as usize * d],
                        },
                    ));
                } else {
                    let (left, right) = split_subset(pts, cfg, span, &verts, scratch);
                    // Combine runs after both child subproblems resolve (LIFO):
                    // Enter(left) is pushed last, so its result lands below
                    // Enter(right)'s.
                    task.push(Task::Combine);
                    task.push(Task::Enter(right));
                    task.push(Task::Enter(left));
                }
            }
            Task::Combine => {
                let (ri, rs) = done.pop().unwrap();
                let (li, ls) = done.pop().unwrap();
                let idx = nodes.internal(li, ri);
                done.push((
                    idx,
                    SideStat {
                        count: ls.count + rs.count,
                        min_var: ls.min_var.min(rs.min_var),
                        sum_x: ls.sum_x + rs.sum_x,
                    },
                ));
            }
        }
    }
    done.pop().unwrap()
}

/// Pick a split edge for `verts` per [`RootRule`], partition the subtree into its two
/// sides, and return them oriented (LEFT, RIGHT) per [`OrientRule`]. O(subset).
pub(super) fn split_subset(
    pts: &[f64],
    cfg: &ForceConfig,
    span: &SpanTree,
    verts: &[u32],
    scratch: &mut SplitScratch,
) -> (Vec<u32>, Vec<u32>) {
    let tree_edges = &span.edges;
    let adj = &span.adj;
    for &v in verts {
        scratch.in_subset[v as usize] = true;
    }
    // Subset edges, deduplicated by counting each once at its smaller endpoint.
    let mut sub_edges: Vec<u32> = Vec::with_capacity(verts.len().saturating_sub(1));
    for &v in verts {
        for &(u, eidx) in &adj[v as usize] {
            if scratch.in_subset[u as usize] && v < u {
                sub_edges.push(eidx);
            }
        }
    }

    let split_eidx = match cfg.root {
        RootRule::Merge => {
            // Longest edge = max by (len, a, b) = the last-merged edge.
            *sub_edges
                .iter()
                .max_by(|&&x, &&y| {
                    let (lx, ax, bx) = tree_edges[x as usize];
                    let (ly, ay, by) = tree_edges[y as usize];
                    lx.total_cmp(&ly).then(ax.cmp(&ay)).then(bx.cmp(&by))
                })
                .unwrap()
        }
        RootRule::Balance | RootRule::Hybrid => {
            choose_balanced_split_edge(cfg.root, tree_edges, adj, verts, &sub_edges, scratch)
        }
    };

    let (side_a, side_b) = partition_at_edge(
        adj,
        verts,
        tree_edges[split_eidx as usize].1,
        split_eidx,
        &mut scratch.in_subset,
    );

    let stat_a = side_stat(pts, cfg.dim, &side_a);
    let stat_b = side_stat(pts, cfg.dim, &side_b);
    if side_is_left(cfg.orient, &stat_a, &stat_b) {
        (side_a, side_b)
    } else {
        (side_b, side_a)
    }
}

fn choose_balanced_split_edge(
    rule: RootRule,
    tree_edges: &[(f64, u32, u32)],
    adj: &[Vec<(u32, u32)>],
    verts: &[u32],
    sub_edges: &[u32],
    scratch: &mut SplitScratch,
) -> u32 {
    let m = verts.len() as u32;
    compute_subtree_sizes(verts[0], verts.len(), adj, scratch);
    // Cost of splitting at edge e: max(|A|, |B|), where |A| is the child-side
    // size.
    let parent = &scratch.parent;
    let size = &scratch.size;
    let max_side = |eidx: u32| -> u32 {
        let (_, a, b) = tree_edges[eidx as usize];
        let child = if parent[a as usize] == b { a } else { b };
        let sc = size[child as usize];
        sc.max(m - sc)
    };
    // Hybrid restricts to edges at least half the component's longest.
    let len_of = |eidx: u32| tree_edges[eidx as usize].0;
    let max_len = sub_edges.iter().map(|&e| len_of(e)).fold(0.0f64, f64::max);
    let threshold = 0.5 * max_len;
    // Tie: min max_side, then longer edge, then smaller endpoint (a, b) key.
    let endpoint_key = |eidx: u32| {
        let (_, a, b) = tree_edges[eidx as usize];
        (a.min(b), a.max(b))
    };
    *sub_edges
        .iter()
        .filter(|&&e| rule == RootRule::Balance || len_of(e) >= threshold)
        .min_by(|&&x, &&y| {
            max_side(x)
                .cmp(&max_side(y))
                .then(len_of(y).total_cmp(&len_of(x)))
                .then(endpoint_key(x).cmp(&endpoint_key(y)))
        })
        .unwrap()
}

/// Subtree sizes: root the subset tree at `root0`, iterative DFS.
fn compute_subtree_sizes(
    root0: u32,
    verts_len: usize,
    adj: &[Vec<(u32, u32)>],
    scratch: &mut SplitScratch,
) {
    let mut order: Vec<u32> = Vec::with_capacity(verts_len);
    let mut stack = vec![root0];
    scratch.parent[root0 as usize] = root0;
    while let Some(v) = stack.pop() {
        order.push(v);
        for &(u, _) in &adj[v as usize] {
            if scratch.in_subset[u as usize] && u != scratch.parent[v as usize] {
                scratch.parent[u as usize] = v;
                stack.push(u);
            }
        }
    }
    for &v in &order {
        scratch.size[v as usize] = 1;
    }
    for &v in order.iter().rev() {
        let pv = scratch.parent[v as usize];
        if pv != v {
            scratch.size[pv as usize] += scratch.size[v as usize];
        }
    }
}

/// Partition: walk from the split edge's `ea` endpoint without crossing the
/// split edge. Membership flags flip back to false as side A is collected,
/// which also clears the scratch for the next call.
fn partition_at_edge(
    adj: &[Vec<(u32, u32)>],
    verts: &[u32],
    ea: u32,
    split_eidx: u32,
    in_subset: &mut [bool],
) -> (Vec<u32>, Vec<u32>) {
    let mut side_a: Vec<u32> = Vec::new();
    let mut stack = vec![ea];
    in_subset[ea as usize] = false;
    side_a.push(ea);
    while let Some(v) = stack.pop() {
        for &(u, eidx) in &adj[v as usize] {
            if eidx != split_eidx && in_subset[u as usize] {
                in_subset[u as usize] = false;
                side_a.push(u);
                stack.push(u);
            }
        }
    }
    let mut side_b: Vec<u32> = Vec::new();
    for &v in verts {
        if in_subset[v as usize] {
            in_subset[v as usize] = false;
            side_b.push(v);
        }
    }
    (side_a, side_b)
}

// ---------------------------------------------------------------------------
// Recursive principal-axis median cut
// ---------------------------------------------------------------------------

/// Recursive principal-axis median cut. Split each subset at the median of its
/// projection onto the top principal axis; LEFT is the smaller-projection half, ties
/// broken by (projection, variable index). A median split halves the subset, which
/// bounds recursion depth at O(log n) even on all-coincident points.
pub(super) fn cut_tree(pts: &[f64], d: usize, subset: &[u32], nodes: &mut VtreeArena) -> VtreeIdx {
    if subset.len() == 1 {
        return nodes.leaf(VarId::from_idx(subset[0] as usize));
    }
    let (mean, axis) = subset_top_axis(pts, d, subset);
    // Stable order by (projection, variable index).
    let mut centered = [0.0f64; MAX_DIM];
    let centered = &mut centered[..d];
    let mut keyed: Vec<(f64, u32)> = subset
        .iter()
        .map(|&v| {
            let pv = &pts[v as usize * d..(v as usize + 1) * d];
            for (c, (&q, &m)) in centered.iter_mut().zip(pv.iter().zip(mean.iter())) {
                *c = q - m;
            }
            (dot(centered, &axis), v)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let ordered: Vec<u32> = keyed.into_iter().map(|(_, v)| v).collect();

    let half = subset.len() / 2; // both halves non-empty for m ≥ 2
    let left = cut_tree(pts, d, &ordered[..half], nodes);
    let right = cut_tree(pts, d, &ordered[half..], nodes);
    nodes.internal(left, right)
}

fn subset_top_axis(pts: &[f64], d: usize, subset: &[u32]) -> (Vec<f64>, Vec<f64>) {
    let mf = subset.len() as f64;
    let mut mean = vec![0.0f64; d];
    for &v in subset {
        let pv = &pts[v as usize * d..(v as usize + 1) * d];
        for (x, &q) in mean.iter_mut().zip(pv.iter()) {
            *x += q;
        }
    }
    for x in mean.iter_mut() {
        *x /= mf;
    }
    let denom = (mf - 1.0).max(1.0);
    let mut covn = vec![vec![0.0f64; d]; d];
    for &v in subset {
        let q = &pts[v as usize * d..(v as usize + 1) * d];
        for (i, row) in covn.iter_mut().enumerate() {
            let qi = q[i] - mean[i];
            for (j, x) in row.iter_mut().enumerate() {
                *x += qi * (q[j] - mean[j]);
            }
        }
    }
    for row in covn.iter_mut() {
        for x in row.iter_mut() {
            *x /= denom;
        }
    }
    let mut axes = principal_axes(&covn);
    let axis = axes.pop().unwrap();
    (mean, axis)
}
