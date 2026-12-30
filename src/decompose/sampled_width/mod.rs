//! The width of a cut, measured on a sample of models.
//!
//! Split the variables into an inside set X and the rest Y. Models i and j of
//! the sample are compatible at that cut when the X half of i joined with the
//! Y half of j is again a model; only the clauses with literals on both sides
//! can fail. The sampled width of the cut is
//!
//! ```text
//! max(log2 max(min(R, N), 1), x)
//! ```
//!
//! with R and N the number of distinct rows and columns of the k-by-k
//! compatibility matrix (Chao1-extrapolated from the classes holding one and
//! two models, unless the sample is exhaustive) and x the surprisal of its
//! off-diagonal density. The interval matrix of a leaf order holds the width,
//! clipped at `2 log2 k - 3`, of every run of consecutive blocks of the order;
//! the interval dynamic programs build trees from it.
//!
//! The work is bit sets over the models. For a crossing clause c, `open_in(c)`
//! is the set of models whose X literals of c are all false and `open_out(c)`
//! the set whose Y literals are. Model i is incompatible with model j exactly
//! when some c has i in `open_in(c)` and j in `open_out(c)`, so the row of i is
//! the union of `open_out(c)` over the clauses with i in `open_in(c)`. Models
//! that leave the same clauses open have the same row, so a row is formed once
//! per distinct set of open clauses.

use rustc_hash::FxHashMap;

use crate::cnf::CnfFormula;
use crate::preprocess::models::ModelMatrix;

#[cfg(test)]
mod tests;

/// A sample of models of one CNF, one bit set over the models per literal.
pub(crate) struct ModelSample {
    k: usize,
    words: usize,
    /// Set when the sample is taken to be every model, so classes are counted
    /// rather than extrapolated.
    exact: bool,
    /// For literal `2v + positive`, the models where that literal is false.
    falses: Vec<u64>,
}

/// The CNF over `n` variables as flat occurrence lists.
pub(crate) struct ClauseList {
    var: Vec<u32>,
    /// Encoded literals `2v + positive`, indexing directly into
    /// `ModelSample::falses`.
    lit: Vec<u32>,
    start: Vec<usize>,
}

impl ClauseList {
    /// Clauses of `formula` as flat variable and encoded-literal lists.
    pub(crate) fn new(formula: &CnfFormula) -> Self {
        let clauses = formula.clauses();
        let total_lits: usize = clauses.iter().map(|c| c.literals.len()).sum();
        let mut var = Vec::with_capacity(total_lits);
        let mut lit = Vec::with_capacity(total_lits);
        let mut start = Vec::with_capacity(clauses.len() + 1);
        start.push(0);
        for clause in clauses {
            for l in &clause.literals {
                let v = l.var.idx() as u32;
                var.push(v);
                lit.push(2 * v + u32::from(l.positive));
            }
            start.push(var.len());
        }
        Self { var, lit, start }
    }

    pub(crate) fn len(&self) -> usize {
        self.start.len() - 1
    }

    /// The number of literal occurrences.
    pub(crate) fn occurrences(&self) -> usize {
        self.var.len()
    }

    /// The variables of clause `c`, from 0.
    pub(crate) fn vars(&self, c: usize) -> &[u32] {
        &self.var[self.start[c]..self.start[c + 1]]
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn satisfied_by_bits(&self, bits: &[u64]) -> bool {
        (0..self.len()).all(|c| {
            (self.start[c]..self.start[c + 1]).any(|o| {
                let l = self.lit[o];
                let v = (l >> 1) as usize;
                (((bits[v >> 6] >> (v & 63)) & 1) != 0) == ((l & 1) != 0)
            })
        })
    }
}

impl ModelSample {
    /// A draw of assignments over `draw.vars()` variables. A draw with fewer
    /// distinct assignments than half its size is replaced by its distinct
    /// ones; then assignments that are not models are dropped, and if fewer
    /// than half of the rest are distinct, the distinct ones are kept and the
    /// sample is exact.
    pub(crate) fn new(clauses: &ClauseList, draw: &ModelMatrix) -> Self {
        let mut rows: Vec<usize> = (0..draw.len()).collect();
        let distinct = distinct_indices(draw, &rows);
        if distinct.len() * 2 < rows.len() {
            rows = distinct;
        }
        rows.retain(|&r| clauses.satisfied_by_bits(draw.row(r)));
        let distinct = distinct_indices(draw, &rows);
        let exact = !rows.is_empty() && distinct.len() * 2 < rows.len();
        if exact {
            rows = distinct;
        }
        let n = draw.vars();
        let k = rows.len();
        let words = k.div_ceil(64).max(1);
        let mut falses = vec![0u64; 2 * n * words];
        for (i, &r) in rows.iter().enumerate() {
            let (w, bit) = (i / 64, 1u64 << (i % 64));
            let row = draw.row(r);
            for v in 0..n {
                let value = ((row[v >> 6] >> (v & 63)) & 1) != 0;
                // Literal 2v + 1 (positive) is false where v is false.
                falses[(2 * v + usize::from(!value)) * words + w] |= bit;
            }
        }
        Self {
            k,
            words,
            exact,
            falses,
        }
    }

    /// Words in a bit set over the models.
    pub(crate) fn words(&self) -> usize {
        self.words
    }

    /// The clip on a width: `2 log2 k - 3`.
    pub(crate) fn cap(&self) -> f64 {
        2.0 * (self.k.max(2) as f64).log2() - 3.0
    }

    #[inline]
    fn falses_lit(&self, lit: u32) -> &[u64] {
        let l = lit as usize;
        &self.falses[l * self.words..(l + 1) * self.words]
    }
}

fn distinct_indices(draw: &ModelMatrix, rows: &[usize]) -> Vec<usize> {
    let mut seen = rustc_hash::FxHashSet::default();
    rows.iter()
        .copied()
        .filter(|&r| seen.insert(draw.row(r)))
        .collect()
}

/// Class counts of the rows of one side of the compatibility matrix.
struct Classes {
    count: usize,
    singletons: usize,
    doubletons: usize,
}

#[derive(Clone, Copy, Default)]
struct TableSlot {
    stamp: u32,
    idx: u32,
    hash: u64,
}

/// Reusable open-addressed hash table, cleared in O(1) via a generation stamp.
struct ScratchTable {
    slots: Vec<TableSlot>,
    mask: usize,
    stamp: u32,
}

impl ScratchTable {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            mask: 0,
            stamp: 0,
        }
    }

    /// Prepares the table for at most `max_entries` distinct insertions,
    /// keeping load factor at most 0.5 and working within the smallest
    /// power-of-two prefix that fits.
    #[inline]
    fn reset(&mut self, max_entries: usize) {
        let cap = (max_entries.saturating_mul(2)).max(16).next_power_of_two();
        if self.slots.len() < cap {
            self.slots.resize(cap, TableSlot::default());
        }
        self.mask = cap - 1;
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.slots.fill(TableSlot::default());
            self.stamp = 1;
        }
    }
}

/// Measures cuts of one CNF against one sample, reusing its buffers.
pub(crate) struct Gauge<'a> {
    clauses: &'a ClauseList,
    sample: &'a ModelSample,
    /// Clauses of length at least 2 whose every literal is false in at least
    /// one sampled model; any other clause can never produce a non-empty
    /// `(open_in, open_out)` pair.
    live_lit: Vec<u32>,
    live_start: Vec<usize>,
    /// Crossing clauses with equal outside sets merged.
    merged_in: Vec<u64>,
    merged_out: Vec<u64>,
    /// Per model, its membership in the merged clauses, 64 to a word: bit b
    /// of word w is merged clause `64 w + b`.
    member: Vec<u64>,
    /// Words in a model's membership.
    member_words: usize,
    /// Models grouped by membership: the group of each model, one model and
    /// the size of each group.
    rep_of: Vec<u32>,
    rep_model: Vec<u32>,
    weight: Vec<u32>,
    /// The incompatible models of each group, then the groups incompatible
    /// with each model, its column; models of one group have one row, so two
    /// columns are equal over the models exactly when they are over the groups.
    rows: Vec<u64>,
    cols: Vec<u64>,
    table: Vec<u64>,
    /// Scratch for open-addressed hashing and distinct-row compaction.
    hash_table: ScratchTable,
    distinct_rows: Vec<u32>,
    class_weights: Vec<u32>,
    /// Overflow scratch for samples with more than 16 words (`k > 1024`).
    scratch_in: Vec<u64>,
    scratch_out: Vec<u64>,
    pub(crate) measured: u64,
}

impl<'a> Gauge<'a> {
    pub(crate) fn new(clauses: &'a ClauseList, sample: &'a ModelSample) -> Self {
        let num_lits = sample.falses.len() / sample.words;
        let lit_nonempty: Vec<bool> = (0..num_lits)
            .map(|l| sample.falses_lit(l as u32).iter().any(|&w| w != 0))
            .collect();
        let mut live_lit = Vec::new();
        let mut live_start = vec![0];
        if sample.k > 0 {
            for span in clauses.start.windows(2) {
                let lits = &clauses.lit[span[0]..span[1]];
                if lits.len() >= 2
                    && lits
                        .iter()
                        .all(|&l| lit_nonempty.get(l as usize).copied().unwrap_or(false))
                {
                    live_lit.extend_from_slice(lits);
                    live_start.push(live_lit.len());
                }
            }
        }
        Self {
            clauses,
            sample,
            live_lit,
            live_start,
            merged_in: Vec::new(),
            merged_out: Vec::new(),
            member: Vec::new(),
            member_words: 0,
            rep_of: Vec::new(),
            rep_model: Vec::new(),
            weight: Vec::new(),
            rows: Vec::new(),
            cols: Vec::new(),
            table: vec![0; 256 * sample.words],
            hash_table: ScratchTable::new(),
            distinct_rows: Vec::new(),
            class_weights: Vec::new(),
            scratch_in: Vec::new(),
            scratch_out: Vec::new(),
            measured: 0,
        }
    }

    /// The unclipped width of the cut with `inside` the inside variables.
    pub(crate) fn raw(&mut self, inside: &[bool]) -> f64 {
        self.measured += 1;
        if self.sample.k == 0 || self.clauses.is_empty() {
            return 0.0;
        }
        let n_inside = inside.iter().filter(|&&b| b).count();
        if n_inside == 0 || n_inside == inside.len() {
            return 0.0;
        }
        // Swapping inside and outside transposes the compatibility matrix,
        // leaving the width unchanged while bounding group count by the
        // smaller side.
        let swap = n_inside * 2 > inside.len();
        if !self.merged_open_sets(inside, swap) {
            return 0.0;
        }
        self.finish_from_merged()
    }

    /// Computes the width from `(merged_in, merged_out)` already populated for
    /// the current cut.
    fn finish_from_merged(&mut self) -> f64 {
        let (k, words) = (self.sample.k, self.sample.words);
        if self.merged_in.is_empty() {
            return 0.0;
        }
        self.group_models();
        self.form_rows();
        let rows = classes(
            &self.rows,
            words,
            Some(&self.weight),
            &mut self.hash_table,
            &mut self.distinct_rows,
            &mut self.class_weights,
        );
        let mut total_compat: u64 = 0;
        for (&r, &cw) in self.distinct_rows.iter().zip(&self.class_weights) {
            let row = &self.rows[r as usize * words..(r as usize + 1) * words];
            let mut ones = 0u32;
            for &word in row {
                ones += word.count_ones();
            }
            total_compat += u64::from(cw) * (k - ones as usize) as u64;
        }
        let mut diag_compat: u64 = 0;
        for (i, &r) in self.rep_of.iter().enumerate() {
            let bit = (self.rows[r as usize * words + (i >> 6)] >> (i & 63)) & 1;
            diag_compat += u64::from(bit == 0);
        }
        let estimate = |c: &Classes| {
            if self.sample.exact {
                c.count as f64
            } else {
                chao1(c.count, c.singletons, c.doubletons)
            }
        };
        let r_hat = estimate(&rows);
        let offmean = if k >= 2 {
            (total_compat as f64 - diag_compat as f64) / (k as f64 * (k - 1) as f64)
        } else {
            1.0
        };
        let x_hat = if offmean > 0.0 {
            -offmean.log2()
        } else {
            2.0 * (k.max(2) as f64).log2()
        };
        // Since `n_hat >= 1.0`, `min(r_hat, n_hat) <= r_hat`, so when `x_hat`
        // already dominates `log2(max(r_hat, 1.0))` (or `r_hat <= 1.0`), the
        // column classes cannot change the result.
        let r_log = r_hat.max(1.0).log2();
        if r_hat <= 1.0 {
            return r_log.max(x_hat);
        }
        if r_log <= x_hat && x_hat > 0.0 {
            return x_hat;
        }
        let group_words = self.transpose_rows(true);
        // Column classes only read `class_weights`, reusing `distinct_rows`
        // as temporary storage after `transpose_rows` has consumed it.
        let cols = classes(
            &self.cols,
            group_words,
            None,
            &mut self.hash_table,
            &mut self.distinct_rows,
            &mut self.class_weights,
        );
        let n_hat = estimate(&cols);
        r_hat.min(n_hat).max(1.0).log2().max(x_hat)
    }

    /// Computes the open sets of all crossing live clauses and merges clauses
    /// with equal outside sets directly into `(merged_in, merged_out)`.
    fn merged_open_sets(&mut self, inside: &[bool], swap: bool) -> bool {
        let words = self.sample.words;
        let n_live = self.live_start.len() - 1;
        self.merged_in.clear();
        self.merged_out.clear();
        if n_live == 0 {
            return false;
        }
        self.hash_table.reset(n_live);
        let mut in_arr = [0u64; 16];
        let mut out_arr = [0u64; 16];
        let (in_buf, out_buf): (&mut [u64], &mut [u64]) = if words <= 16 {
            (&mut in_arr[..words], &mut out_arr[..words])
        } else {
            self.scratch_in.resize(words, 0);
            self.scratch_out.resize(words, 0);
            (
                &mut self.scratch_in[..words],
                &mut self.scratch_out[..words],
            )
        };
        let mut crossing = false;
        let sample = self.sample;
        for span in self.live_start.windows(2) {
            let lits = &self.live_lit[span[0]..span[1]];
            let first_in = inside[(lits[0] >> 1) as usize] ^ swap;
            let Some(pos) = lits[1..]
                .iter()
                .position(|&l| (inside[(l >> 1) as usize] ^ swap) != first_in)
            else {
                continue;
            };
            crossing = true;
            if lits.len() == 2 {
                let (in_lit, out_lit) = if first_in {
                    (lits[0], lits[1])
                } else {
                    (lits[1], lits[0])
                };
                merge_pair(
                    words,
                    sample.falses_lit(in_lit),
                    sample.falses_lit(out_lit),
                    &mut self.hash_table,
                    &mut self.merged_in,
                    &mut self.merged_out,
                );
                continue;
            }
            let (first_buf, other_buf) = if first_in {
                (&mut *in_buf, &mut *out_buf)
            } else {
                (&mut *out_buf, &mut *in_buf)
            };
            first_buf.copy_from_slice(sample.falses_lit(lits[0]));
            let mut alive = true;
            for &l in &lits[1..=pos] {
                if !and_assign_nonempty(first_buf, sample.falses_lit(l)) {
                    alive = false;
                    break;
                }
            }
            if !alive {
                continue;
            }
            other_buf.copy_from_slice(sample.falses_lit(lits[pos + 1]));
            for &l in &lits[pos + 2..] {
                let dst = if (inside[(l >> 1) as usize] ^ swap) == first_in {
                    &mut *first_buf
                } else {
                    &mut *other_buf
                };
                if !and_assign_nonempty(dst, sample.falses_lit(l)) {
                    alive = false;
                    break;
                }
            }
            if alive {
                merge_pair(
                    words,
                    in_buf,
                    out_buf,
                    &mut self.hash_table,
                    &mut self.merged_in,
                    &mut self.merged_out,
                );
            }
        }
        crossing
    }

    /// Groups the models by the merged clauses they leave open inside: models
    /// of one group have the same row. The memberships are the transpose of
    /// the clause-by-model matrix of `merged_in`, in 64-by-64 blocks.
    fn group_models(&mut self) {
        let (k, words) = (self.sample.k, self.sample.words);
        let clauses = self.merged_in.len() / words;
        let mw = clauses.div_ceil(64);
        self.member_words = mw;
        let merged_in = &self.merged_in;
        transpose_bitmatrix(clauses, k, words, &mut self.member, |c, bm| {
            merged_in[c * words + bm]
        });
        self.rep_of.clear();
        self.rep_model.clear();
        self.weight.clear();
        if mw == 0 {
            if k > 0 {
                self.rep_model.push(0);
                self.weight.push(k as u32);
                self.rep_of.resize(k, 0);
            }
            return;
        }
        if mw == 1 {
            self.group_models_hash::<1>(k, 1);
        } else {
            self.group_models_hash::<0>(k, mw);
        }
    }

    fn group_models_hash<const MW: usize>(&mut self, k: usize, mw_dyn: usize) {
        let mw = if MW > 0 { MW } else { mw_dyn };
        self.hash_table.reset(k);
        let mask = self.hash_table.mask;
        let stamp = self.hash_table.stamp;
        let slots = &mut self.hash_table.slots;
        for (i, key) in self.member[..k * mw].chunks_exact(mw).enumerate() {
            let (tag, mut s) = if MW == 1 {
                let word = key[0];
                (word, (hash_u64(word) as usize) & mask)
            } else {
                let h = row_hash(key);
                (h, (h as usize) & mask)
            };
            loop {
                let slot = &mut slots[s];
                if slot.stamp != stamp {
                    let r = self.rep_model.len() as u32;
                    slot.stamp = stamp;
                    slot.idx = r;
                    slot.hash = tag;
                    self.rep_model.push(i as u32);
                    self.weight.push(1);
                    self.rep_of.push(r);
                    break;
                }
                if slot.hash == tag {
                    let r = slot.idx;
                    if MW == 1 || {
                        let m = self.rep_model[r as usize] as usize * mw;
                        &self.member[m..m + mw] == key
                    } {
                        self.weight[r as usize] += 1;
                        self.rep_of.push(r);
                        break;
                    }
                }
                s = (s + 1) & mask;
            }
        }
    }

    /// The row of each group: the union of the outside sets of its merged
    /// clauses, 64 clauses at a time through sixteen 4-bit union tables (or
    /// direct sparse OR when few groups exist).
    fn form_rows(&mut self) {
        match self.sample.words {
            1 => self.form_rows_impl::<1>(),
            2 => self.form_rows_impl::<2>(),
            4 => self.form_rows_impl::<4>(),
            8 => self.form_rows_impl::<8>(),
            16 => self.form_rows_impl::<16>(),
            _ => self.form_rows_impl::<0>(),
        }
    }

    fn form_rows_impl<const W: usize>(&mut self) {
        let words = if W > 0 { W } else { self.sample.words };
        let clauses = self.merged_out.len() / words;
        let mw = self.member_words;
        let reps = self.rep_model.len();
        self.rows.clear();
        self.rows.resize(reps * words, 0);
        if clauses == 0 {
            return;
        }
        if reps <= 12 {
            for (r, &m) in self.rep_model.iter().enumerate() {
                let m_base = m as usize * mw;
                let dst = &mut self.rows[r * words..(r + 1) * words];
                for (w_idx, &word) in self.member[m_base..m_base + mw].iter().enumerate() {
                    let mut bits = word;
                    let c_base = 64 * w_idx;
                    while bits != 0 {
                        let c = c_base + bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let src = &self.merged_out[c * words..(c + 1) * words];
                        for (d, &s) in dst.iter_mut().zip(src) {
                            *d |= s;
                        }
                    }
                }
            }
            return;
        }

        // Process 64 clauses per pass, building up to 16 four-bit union tables
        // inside `self.table` (entry `ni * 16` stays zero across all calls).
        for w_idx in 0..mw {
            let c_base = 64 * w_idx;
            let w_clauses = (clauses - c_base).min(64);
            let n_nibbles = w_clauses.div_ceil(4);
            for ni in 0..n_nibbles {
                let rem = (w_clauses - 4 * ni).min(4);
                let tab_base = ni * 16;
                for bit in 0..rem {
                    let src = &self.merged_out[(c_base + 4 * ni + bit) * words..][..words];
                    let step = 1usize << bit;
                    let dst_base = (tab_base + step) * words;
                    self.table[dst_base..dst_base + words].copy_from_slice(src);
                    for prev in 1..step {
                        let (lo, hi) = self.table.split_at_mut(dst_base + prev * words);
                        let p = &lo[(tab_base + prev) * words..][..words];
                        for ((d, &p), &s) in hi[..words].iter_mut().zip(p).zip(src) {
                            *d = p | s;
                        }
                    }
                }
            }
            for (r, &m) in self.rep_model.iter().enumerate() {
                let mut bits = self.member[m as usize * mw + w_idx];
                if bits == 0 {
                    continue;
                }
                if W > 0 {
                    let mut acc = [0u64; W];
                    let mut base = 0usize;
                    while bits != 0 {
                        let byte = (bits & 0xff) as usize;
                        if byte != 0 {
                            let s0 = &self.table[(base + (byte & 0xf)) * W..][..W];
                            let s1 = &self.table[(base + 16 + (byte >> 4)) * W..][..W];
                            for ((a, &x), &y) in acc.iter_mut().zip(s0).zip(s1) {
                                *a |= x | y;
                            }
                        }
                        bits >>= 8;
                        base += 32;
                    }
                    let dst = &mut self.rows[r * W..(r + 1) * W];
                    if w_idx == 0 {
                        dst.copy_from_slice(&acc);
                    } else {
                        for (d, &a) in dst.iter_mut().zip(&acc) {
                            *d |= a;
                        }
                    }
                } else {
                    let dst = &mut self.rows[r * words..(r + 1) * words];
                    let mut base = 0usize;
                    while bits != 0 {
                        let byte = (bits & 0xff) as usize;
                        if byte != 0 {
                            let s0 = &self.table[(base + (byte & 0xf)) * words..][..words];
                            let s1 = &self.table[(base + 16 + (byte >> 4)) * words..][..words];
                            for ((d, &x), &y) in dst.iter_mut().zip(s0).zip(s1) {
                                *d |= x | y;
                            }
                        }
                        bits >>= 8;
                        base += 32;
                    }
                }
            }
        }
    }

    /// The groups incompatible with each model: the transpose of the
    /// group-by-model row matrix, in 64-by-64 blocks. When `compact_distinct`
    /// is set, duplicate rows listed out by `distinct_rows` are dropped before
    /// transposing, which leaves column equivalence classes unchanged.
    fn transpose_rows(&mut self, compact_distinct: bool) -> usize {
        let (k, words) = (self.sample.k, self.sample.words);
        if compact_distinct && self.distinct_rows.len() < self.rep_model.len() {
            let rows = &self.rows;
            let indices = &self.distinct_rows;
            transpose_bitmatrix(indices.len(), k, words, &mut self.cols, |u, bj| {
                rows[indices[u] as usize * words + bj]
            });
            indices.len().div_ceil(64)
        } else {
            let groups = self.rep_model.len();
            let rows = &self.rows;
            transpose_bitmatrix(groups, k, words, &mut self.cols, |r, bj| {
                rows[r * words + bj]
            });
            groups.div_ceil(64)
        }
    }
}

/// Merges one crossing clause's `(in_set, out_set)` pair into
/// `(merged_in, merged_out)`, deduplicating by `out_set` via `table`.
#[inline]
fn merge_pair(
    words: usize,
    in_set: &[u64],
    out_set: &[u64],
    table: &mut ScratchTable,
    merged_in: &mut Vec<u64>,
    merged_out: &mut Vec<u64>,
) {
    match words {
        1 => merge_pair_impl::<1>(1, in_set, out_set, table, merged_in, merged_out),
        4 => merge_pair_impl::<4>(4, in_set, out_set, table, merged_in, merged_out),
        _ => merge_pair_impl::<0>(words, in_set, out_set, table, merged_in, merged_out),
    }
}

#[inline]
fn merge_pair_impl<const W: usize>(
    words_dyn: usize,
    in_set: &[u64],
    out_set: &[u64],
    table: &mut ScratchTable,
    merged_in: &mut Vec<u64>,
    merged_out: &mut Vec<u64>,
) {
    let words = if W > 0 { W } else { words_dyn };
    let mask = table.mask;
    let stamp = table.stamp;
    let slots = &mut table.slots;
    let (tag, mut s) = if W == 1 {
        let key = out_set[0];
        (key, (hash_u64(key) as usize) & mask)
    } else {
        let h = row_hash(out_set);
        (h, (h as usize) & mask)
    };
    loop {
        let slot = &mut slots[s];
        if slot.stamp != stamp {
            let m = (merged_out.len() / words) as u32;
            slot.stamp = stamp;
            slot.idx = m;
            slot.hash = tag;
            merged_out.extend_from_slice(&out_set[..words]);
            merged_in.extend_from_slice(&in_set[..words]);
            return;
        }
        if slot.hash == tag {
            let base = slot.idx as usize * words;
            if W == 1 || merged_out[base..base + words] == out_set[..words] {
                for (d, &v) in merged_in[base..base + words]
                    .iter_mut()
                    .zip(&in_set[..words])
                {
                    *d |= v;
                }
                return;
            }
        }
        s = (s + 1) & mask;
    }
}

#[inline]
fn and_assign_nonempty(dst: &mut [u64], src: &[u64]) -> bool {
    let mut nz = 0u64;
    for (d, &s) in dst.iter_mut().zip(src) {
        *d &= s;
        nz |= *d;
    }
    nz != 0
}

/// Transposes a `rows`-by-`cols` bit matrix into `dst`, resized to
/// `cols * rows.div_ceil(64)` words, reading word `(r, bc)` via `word`.
#[inline]
fn transpose_bitmatrix(
    rows: usize,
    cols: usize,
    col_words: usize,
    dst: &mut Vec<u64>,
    word: impl Fn(usize, usize) -> u64,
) {
    let row_words = rows.div_ceil(64);
    dst.clear();
    dst.resize(cols * row_words, 0);
    let mut block = [0u64; 64];
    for br in 0..row_words {
        let r_base = 64 * br;
        let r_len = (rows - r_base).min(64);
        for bc in 0..col_words {
            let mut nonzero = 0u64;
            for (t, slot) in block[..r_len].iter_mut().enumerate() {
                let v = word(r_base + t, bc);
                *slot = v;
                nonzero |= v;
            }
            if nonzero == 0 {
                continue;
            }
            block[r_len..].fill(0);
            transpose64(&mut block);
            let c_base = 64 * bc;
            let c_len = (cols - c_base).min(64);
            for (t, &w) in block[..c_len].iter().enumerate() {
                dst[(c_base + t) * row_words + br] = w;
            }
        }
    }
}

/// Distinct rows of `rows` (`words` each) weighted by `weight` (1 each when
/// none). Records one representative row index per distinct class in `rep`.
fn classes(
    rows: &[u64],
    words: usize,
    weight: Option<&[u32]>,
    table: &mut ScratchTable,
    rep: &mut Vec<u32>,
    acc: &mut Vec<u32>,
) -> Classes {
    match words {
        0 => {
            rep.clear();
            acc.clear();
            Classes {
                count: 0,
                singletons: 0,
                doubletons: 0,
            }
        }
        1 => classes_impl::<1>(rows, 1, weight, table, rep, acc),
        4 => classes_impl::<4>(rows, 4, weight, table, rep, acc),
        _ => classes_impl::<0>(rows, words, weight, table, rep, acc),
    }
}

fn classes_impl<const W: usize>(
    rows: &[u64],
    words_dyn: usize,
    weight: Option<&[u32]>,
    table: &mut ScratchTable,
    rep: &mut Vec<u32>,
    acc: &mut Vec<u32>,
) -> Classes {
    let words = if W > 0 { W } else { words_dyn };
    rep.clear();
    acc.clear();
    let n = rows.len() / words;
    if n == 0 {
        return Classes {
            count: 0,
            singletons: 0,
            doubletons: 0,
        };
    }
    table.reset(n);
    let mask = table.mask;
    let stamp = table.stamp;
    let slots = &mut table.slots;

    for (r, row) in rows.chunks_exact(words).enumerate() {
        let w = weight.map_or(1, |wt| wt[r]);
        let (tag, mut s) = if W == 1 {
            let key = row[0];
            (key, (hash_u64(key) as usize) & mask)
        } else {
            let h = row_hash(row);
            (h, (h as usize) & mask)
        };
        loop {
            let slot = &mut slots[s];
            if slot.stamp != stamp {
                let cid = acc.len() as u32;
                slot.stamp = stamp;
                slot.idx = cid;
                slot.hash = tag;
                rep.push(r as u32);
                acc.push(w);
                break;
            }
            if slot.hash == tag {
                let cid = slot.idx as usize;
                if W == 1 || {
                    let q = rep[cid] as usize * words;
                    &rows[q..q + words] == row
                } {
                    acc[cid] += w;
                    break;
                }
            }
            s = (s + 1) & mask;
        }
    }

    let mut singletons = 0;
    let mut doubletons = 0;
    for &w in acc.iter() {
        singletons += usize::from(w == 1);
        doubletons += usize::from(w == 2);
    }
    Classes {
        count: acc.len(),
        singletons,
        doubletons,
    }
}

#[inline]
fn transpose_stage<const J: usize, const M: u64>(a: &mut [u64; 64]) {
    let mut k = 0;
    while k < 64 {
        for i in 0..J {
            let t = ((a[k + i] >> J) ^ a[k + i + J]) & M;
            a[k + i] ^= t << J;
            a[k + i + J] ^= t;
        }
        k += 2 * J;
    }
}

/// Transposes a 64-by-64 bit matrix held as 64 rows, bit b of row t being
/// entry (t, b).
fn transpose64(a: &mut [u64; 64]) {
    transpose_stage::<32, 0x0000_0000_ffff_ffff>(a);
    transpose_stage::<16, 0x0000_ffff_0000_ffff>(a);
    transpose_stage::<8, 0x00ff_00ff_00ff_00ff>(a);
    transpose_stage::<4, 0x0f0f_0f0f_0f0f_0f0f>(a);
    transpose_stage::<2, 0x3333_3333_3333_3333>(a);
    transpose_stage::<1, 0x5555_5555_5555_5555>(a);
}

/// The widths of one sample by variable set. A set and its complement have
/// the same width (the compatibility matrix is transposed), so the pair is
/// measured once.
pub(crate) struct Widths<'a> {
    gauge: Gauge<'a>,
    /// Widths by the bits of the set or its complement, whichever leaves out
    /// variable 0.
    known: FxHashMap<Box<[u64]>, f64>,
    key: Vec<u64>,
}

impl<'a> Widths<'a> {
    pub(crate) fn new(clauses: &'a ClauseList, sample: &'a ModelSample) -> Self {
        Self {
            gauge: Gauge::new(clauses, sample),
            known: FxHashMap::default(),
            key: Vec::new(),
        }
    }

    pub(crate) fn sample(&self) -> &'a ModelSample {
        self.gauge.sample
    }

    /// The sets measured so far, each counted once with its complement.
    pub(crate) fn measured(&self) -> u64 {
        self.gauge.measured
    }

    /// The unclipped width of the cut with `inside` the inside variables,
    /// measured unless it is known; none when it is not known and `go_on`, asked
    /// before measuring, says to stop.
    pub(crate) fn get(&mut self, inside: &[bool], go_on: impl FnOnce() -> bool) -> Option<f64> {
        let flip = inside.first().copied().unwrap_or(false);
        self.key.clear();
        self.key.resize(inside.len().div_ceil(64), 0);
        for (i, &x) in inside.iter().enumerate() {
            if x != flip {
                self.key[i / 64] |= 1 << (i % 64);
            }
        }
        if let Some(&r) = self.known.get(self.key.as_slice()) {
            return Some(r);
        }
        if !go_on() {
            return None;
        }
        let r = self.gauge.raw(inside);
        self.known.insert(self.key.as_slice().into(), r);
        Some(r)
    }

    /// [`Widths::get`], measuring whatever is not known.
    pub(crate) fn width(&mut self, inside: &[bool]) -> f64 {
        self.get(inside, || true).unwrap_or_default()
    }

    /// Canonicalizes a raw variable bitset (bits `0..n`) into `self.key`,
    /// complementing when variable 0 is set.
    fn set_key_from_bits(&mut self, raw_bits: &[u64], n: usize) {
        self.key.clear();
        if raw_bits.is_empty() {
            return;
        }
        if (raw_bits[0] & 1) == 0 {
            self.key.extend_from_slice(raw_bits);
        } else {
            self.key.extend(raw_bits.iter().map(|&w| !w));
            if (n & 63) != 0
                && let Some(last) = self.key.last_mut()
            {
                *last &= (1u64 << (n & 63)) - 1;
            }
        }
    }
}

/// A live clause whose literals span exactly two distinct blocks `b0 < b1`.
struct PairClause {
    b0: u32,
    b1: u32,
    s0: u32,
    s1: u32,
}

/// A live clause whose literals span three or more distinct blocks, referencing
/// sorted `(block, set_idx)` entries in `multi_entries`.
struct MultiClause {
    start: u32,
    len: u32,
    hi: u32,
}

#[derive(Clone, Copy)]
struct ActivePair {
    in_s: u32,
    out_s: u32,
    leave: u32,
}

#[derive(Clone, Copy)]
struct ActiveMulti {
    clause: u32,
    k0: u32,
    leave: u32,
}

/// The interval matrix of a leaf order over `n` variables: blocks of
/// `max(4, n / 64)` consecutive variables (a last block of one variable joins
/// the one before), and entry `(s, t)`, `s <= t`, the clipped width of blocks
/// `s..=t` against the rest. The whole order's entry is left at 0, as are the
/// entries below the diagonal. Returns the block bounds and the matrix by rows,
/// or none when `go_on`, asked before each width not yet in `widths`, says
/// to stop.
pub(crate) fn interval_matrix(
    widths: &mut Widths<'_>,
    order: &[usize],
    mut go_on: impl FnMut() -> bool,
) -> Option<(Vec<usize>, Vec<f64>)> {
    let n = order.len();
    let bounds = block_bounds(n);
    let g = bounds.len() - 1;
    let cap = widths.sample().cap();
    let mut matrix = vec![0.0; g * g];
    if g == 0 {
        return Some((bounds, matrix));
    }

    let words = widths.sample().words;
    let k = widths.sample().k;
    let mut block_of = vec![g as u32; n];
    for (b, span) in bounds.windows(2).enumerate() {
        for &v in &order[span[0]..span[1]] {
            block_of[v] = b as u32;
        }
    }

    // Pre-filter single-block clauses and combine literals that share a block,
    // since literals in the same block always lie on the same side of every
    // block-aligned interval `[s..=t]`.
    let mut block_sets: Vec<u64> = Vec::new();
    let mut pair_clauses: Vec<PairClause> = Vec::new();
    let mut multi_clauses: Vec<MultiClause> = Vec::new();
    let mut multi_entries: Vec<(u32, u32)> = Vec::new();
    let mut tmp_lits: Vec<(u32, u32)> = Vec::new();
    let mut tmp_blocks: Vec<(u32, u32)> = Vec::new();
    let mut set_buf = vec![0u64; words];

    if k > 0 {
        let sample = widths.gauge.sample;
        let live_lit = &widths.gauge.live_lit;
        for span in widths.gauge.live_start.windows(2) {
            let lits = &live_lit[span[0]..span[1]];
            let b_first = block_of[(lits[0] >> 1) as usize];
            if lits[1..]
                .iter()
                .all(|&l| block_of[(l >> 1) as usize] == b_first)
            {
                continue;
            }
            tmp_lits.clear();
            for &l in lits {
                tmp_lits.push((block_of[(l >> 1) as usize], l));
            }
            tmp_lits.sort_unstable_by_key(|&(b, _)| b);

            let sets_before = block_sets.len();
            tmp_blocks.clear();
            let mut alive = true;
            let mut i = 0;
            while i < tmp_lits.len() {
                let b = tmp_lits[i].0;
                let mut j = i + 1;
                while j < tmp_lits.len() && tmp_lits[j].0 == b {
                    j += 1;
                }
                let set_idx = (block_sets.len() / words) as u32;
                if j == i + 1 {
                    block_sets.extend_from_slice(sample.falses_lit(tmp_lits[i].1));
                } else {
                    set_buf.copy_from_slice(sample.falses_lit(tmp_lits[i].1));
                    for &(_, l) in &tmp_lits[i + 1..j] {
                        if !and_assign_nonempty(&mut set_buf, sample.falses_lit(l)) {
                            alive = false;
                            break;
                        }
                    }
                    if !alive {
                        break;
                    }
                    block_sets.extend_from_slice(&set_buf);
                }
                tmp_blocks.push((b, set_idx));
                i = j;
            }
            if !alive {
                block_sets.truncate(sets_before);
                continue;
            }
            if tmp_blocks.len() == 2 {
                pair_clauses.push(PairClause {
                    b0: tmp_blocks[0].0,
                    b1: tmp_blocks[1].0,
                    s0: tmp_blocks[0].1,
                    s1: tmp_blocks[1].1,
                });
            } else {
                let start = multi_entries.len() as u32;
                let len = tmp_blocks.len() as u32;
                let hi = tmp_blocks[tmp_blocks.len() - 1].0;
                multi_entries.extend_from_slice(&tmp_blocks);
                multi_clauses.push(MultiClause { start, len, hi });
            }
        }
    }

    let mut enter_pair: Vec<Vec<ActivePair>> = vec![Vec::new(); g];
    let mut enter_multi: Vec<Vec<ActiveMulti>> = vec![Vec::new(); g];
    let mut active_pairs: Vec<ActivePair> = Vec::new();
    let mut active_multi: Vec<ActiveMulti> = Vec::new();
    let mut raw_bits = vec![0u64; n.div_ceil(64)];
    let mut in_arr = [0u64; 16];
    let mut out_arr = [0u64; 16];
    let mut dyn_in = Vec::new();
    let mut dyn_out = Vec::new();
    if words > 16 {
        dyn_in.resize(words, 0);
        dyn_out.resize(words, 0);
    }

    for s in 0..g {
        let s32 = s as u32;
        for bucket in &mut enter_pair[s..g] {
            bucket.clear();
        }
        for bucket in &mut enter_multi[s..g] {
            bucket.clear();
        }
        for pc in &pair_clauses {
            if pc.b1 < s32 {
                continue;
            }
            if pc.b0 >= s32 {
                if (pc.b0 as usize) < g {
                    enter_pair[pc.b0 as usize].push(ActivePair {
                        in_s: pc.s0,
                        out_s: pc.s1,
                        leave: pc.b1,
                    });
                }
            } else if (pc.b1 as usize) < g {
                enter_pair[pc.b1 as usize].push(ActivePair {
                    in_s: pc.s1,
                    out_s: pc.s0,
                    leave: g as u32,
                });
            }
        }
        for (ci, mc) in multi_clauses.iter().enumerate() {
            if mc.hi < s32 {
                continue;
            }
            let entries = &multi_entries[mc.start as usize..(mc.start + mc.len) as usize];
            let Some(k0) = entries.iter().position(|&(b, _)| b >= s32) else {
                continue;
            };
            let enter_t = entries[k0].0 as usize;
            if enter_t >= g {
                continue;
            }
            let leave = if k0 == 0 { mc.hi } else { g as u32 };
            enter_multi[enter_t].push(ActiveMulti {
                clause: ci as u32,
                k0: k0 as u32,
                leave,
            });
        }

        raw_bits.fill(0);
        active_pairs.clear();
        active_multi.clear();
        for t in s..g {
            for &v in &order[bounds[t]..bounds[t + 1]] {
                raw_bits[v >> 6] |= 1u64 << (v & 63);
            }
            let t32 = t as u32;
            active_pairs.retain(|p| p.leave > t32);
            active_pairs.extend_from_slice(&enter_pair[t]);
            active_multi.retain(|m| m.leave > t32);
            active_multi.extend_from_slice(&enter_multi[t]);

            if s == 0 && t == g - 1 {
                continue;
            }
            widths.set_key_from_bits(&raw_bits, n);
            if let Some(&r) = widths.known.get(widths.key.as_slice()) {
                matrix[s * g + t] = r.min(cap);
                continue;
            }
            if !go_on() {
                return None;
            }

            widths.gauge.measured += 1;
            let r = if k == 0 || (active_pairs.is_empty() && active_multi.is_empty()) {
                0.0
            } else {
                let swap = (bounds[t + 1] - bounds[s]) * 2 > n;
                widths
                    .gauge
                    .hash_table
                    .reset(active_pairs.len() + active_multi.len());
                widths.gauge.merged_in.clear();
                widths.gauge.merged_out.clear();

                for p in &active_pairs {
                    let (in_idx, out_idx) = if swap {
                        (p.out_s, p.in_s)
                    } else {
                        (p.in_s, p.out_s)
                    };
                    let in_off = in_idx as usize * words;
                    let out_off = out_idx as usize * words;
                    merge_pair(
                        words,
                        &block_sets[in_off..in_off + words],
                        &block_sets[out_off..out_off + words],
                        &mut widths.gauge.hash_table,
                        &mut widths.gauge.merged_in,
                        &mut widths.gauge.merged_out,
                    );
                }

                if !active_multi.is_empty() {
                    let (in_buf, out_buf): (&mut [u64], &mut [u64]) = if words <= 16 {
                        (&mut in_arr[..words], &mut out_arr[..words])
                    } else {
                        (&mut dyn_in[..words], &mut dyn_out[..words])
                    };
                    for m in &active_multi {
                        let mc = &multi_clauses[m.clause as usize];
                        let entries =
                            &multi_entries[mc.start as usize..(mc.start + mc.len) as usize];
                        let k0 = m.k0 as usize;
                        let s0 = entries[k0].1 as usize * words;
                        in_buf.copy_from_slice(&block_sets[s0..s0 + words]);
                        let mut alive = true;
                        let mut split = k0 + 1;
                        while split < entries.len() && entries[split].0 <= t32 {
                            let off = entries[split].1 as usize * words;
                            if !and_assign_nonempty(in_buf, &block_sets[off..off + words]) {
                                alive = false;
                                break;
                            }
                            split += 1;
                        }
                        if !alive {
                            continue;
                        }
                        let mut out_init = false;
                        for &(_, idx) in &entries[..k0] {
                            let off = idx as usize * words;
                            if !out_init {
                                out_buf.copy_from_slice(&block_sets[off..off + words]);
                                out_init = true;
                            } else if !and_assign_nonempty(out_buf, &block_sets[off..off + words]) {
                                alive = false;
                                break;
                            }
                        }
                        if !alive {
                            continue;
                        }
                        for &(_, idx) in &entries[split..] {
                            let off = idx as usize * words;
                            if !out_init {
                                out_buf.copy_from_slice(&block_sets[off..off + words]);
                                out_init = true;
                            } else if !and_assign_nonempty(out_buf, &block_sets[off..off + words]) {
                                alive = false;
                                break;
                            }
                        }
                        if alive {
                            let (a, b): (&[u64], &[u64]) = if swap {
                                (out_buf, in_buf)
                            } else {
                                (in_buf, out_buf)
                            };
                            merge_pair(
                                words,
                                a,
                                b,
                                &mut widths.gauge.hash_table,
                                &mut widths.gauge.merged_in,
                                &mut widths.gauge.merged_out,
                            );
                        }
                    }
                }
                widths.gauge.finish_from_merged()
            };
            widths.known.insert(widths.key.as_slice().into(), r);
            matrix[s * g + t] = r.min(cap);
        }
    }
    Some((bounds, matrix))
}

pub(crate) fn block_bounds(n: usize) -> Vec<usize> {
    let g = (n / 64).max(4);
    let mut bounds: Vec<usize> = (0..n).step_by(g).collect();
    bounds.push(n);
    let m = bounds.len();
    if m > 2 && bounds[m - 1] - bounds[m - 2] < 2 {
        bounds.remove(m - 2);
    }
    bounds
}

fn chao1(classes: usize, f1: usize, f2: usize) -> f64 {
    let f1 = f1 as f64;
    classes as f64 + f1 * (f1 - 1.0) / (2.0 * (f2 as f64 + 1.0))
}

#[inline]
fn hash_u64(x: u64) -> u64 {
    let h = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^ (h >> 32)
}

#[inline]
fn row_hash(row: &[u64]) -> u64 {
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    match row {
        [a] => hash_u64(*a),
        [a, b] => {
            let h = (a.wrapping_mul(K) ^ b.rotate_left(29)).wrapping_mul(K);
            h ^ (h >> 32)
        }
        [a, b, c] => {
            let mut h = a.wrapping_mul(K);
            h = (h ^ b).wrapping_mul(K).rotate_left(29);
            h = (h ^ c).wrapping_mul(K);
            h ^ (h >> 32)
        }
        [a, b, c, d] => {
            let h1 = (a.wrapping_mul(K) ^ b.rotate_left(29)).wrapping_mul(K);
            let h2 = (c.wrapping_mul(K) ^ d.rotate_left(29)).wrapping_mul(K);
            let h = h1 ^ h2.rotate_left(17);
            h ^ (h >> 32)
        }
        _ => {
            let mut h = 0x243f_6a88_85a3_08d3u64;
            for &w in row {
                h = (h ^ w).wrapping_mul(K).rotate_left(29);
            }
            h ^ (h >> 32)
        }
    }
}
