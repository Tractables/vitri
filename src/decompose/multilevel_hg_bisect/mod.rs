//! Recursive hypergraph-bisection vtree construction and goatd's hypergraph
//! partitioner adapter.
//!
//! [`vtree_from_hg_bisect`] builds a vtree top-down by splitting the formula's
//! clause hypergraph recursively, falling back to a local min-fill elimination
//! order on subsets at or below [`SOLVER_FALLBACK_VARS`] (or unsplit subsets
//! up to [`UNSPLIT_MINFILL_VARS`], and a midpoint split above that).
//! [`multilevel_hg_bisect`] and [`BisectionMemo`] expose the underlying
//! partitioner to [`td_to_vtree`](super::td_to_vtree)'s hypergraph
//! binarization.

#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Instant;

use rustc_hash::FxHashMap;

use crate::budget::expired;
use crate::cnf::CnfFormula;
use crate::vtree::{VarId, Vtree, VtreeArena, VtreeIdx};

use super::td_parse::{ClausePinScanner, clause_occurrences, for_each_pair};

/// The imbalance a bare `hypergraph-bisect` spec means.
pub(crate) const IMBALANCE_BALANCED: f64 = 0.03;

/// The partitioner's effort in the `hypergraph-bisect` spec, which scales its
/// restarts and V-cycles by the square root. Other bisections run at `1.0`.
const CLAUSE_BISECTION_EFFORT: f64 = 2.6;

/// At or below this many variables, recursive bisection stops calling the
/// partitioner and builds the subtree from a local min-fill elimination order
/// instead. Tuned against partitioner call overhead — min-fill runs in
/// microseconds on 32 variables, so paying for a multilevel bisection there is
/// wasted work.
const SOLVER_FALLBACK_VARS: usize = 32;

/// The largest subset a min-fill order is built over when the partitioner found
/// no split in it at all. Above this, an unsplit subset falls back to a
/// balanced midpoint split because min-fill is cubic on a dense graph.
const UNSPLIT_MINFILL_VARS: usize = 256;

/// How many pins a [`BisectionMemo`] keeps, summed over the canonical
/// hypergraphs it holds. Past it, hypergraphs already kept still answer and new
/// ones are bisected without being kept.
const MEMO_PIN_CAP: usize = 1 << 23;

/// Words in the fixed header of a flat [`BisectionMemo`] key:
/// `(num_vertices, imbalance_bits, base_seed)`, two `u32` words each.
const KEY_HEADER_WORDS: usize = 6;

/// The dials a recursive bisection runs at, fixed for the whole of one
/// construction and passed down every level of it.
#[derive(Clone, Copy)]
pub(crate) struct BisectDials {
    /// How far a split may deviate from an even half/half; see
    /// [`IMBALANCE_BALANCED`].
    pub(crate) imbalance: f64,
    /// The RNG stream every bisection below draws from. `0` for an entry with
    /// no schedule seed of its own, which freezes that construction onto one
    /// fixed stream.
    pub(crate) base_seed: u64,
    /// The construction's absolute deadline, checked once per recursion node.
    /// `None` is an unbounded construction.
    pub(crate) deadline: Option<Instant>,
}

/// One half of a subset of variables and the other, each non-empty.
///
/// The only way to make one is [`Bisection::from_side_bits`], so a split with
/// an empty side does not exist and the recursion that consumes one can descend
/// into both without a check.
pub(crate) struct Bisection {
    /// The variables on side 0, in the order the subset listed them.
    pub(crate) left: Vec<u32>,
    /// The variables on side 1, in the order the subset listed them.
    pub(crate) right: Vec<u32>,
}

impl Bisection {
    /// The split `bits` describes over `vars`: entry `0` puts a variable left,
    /// anything else puts it right, position by position.
    ///
    /// `None` when what came back is not a split of `vars` at all — no bits, a
    /// side for every variable but all on one side, or a bit vector whose
    /// length disagrees with the subset.
    pub(crate) fn from_side_bits(vars: &[u32], bits: &[u8]) -> Option<Bisection> {
        // A short bit vector says nothing about the variables past its end, and
        // pairing off what it does cover would silently drop them from the
        // vtree the split is built into.
        if bits.len() != vars.len() {
            return None;
        }
        let mut left = Vec::new();
        let mut right = Vec::new();
        for (&var, &side) in vars.iter().zip(bits) {
            if side == 0 {
                left.push(var);
            } else {
                right.push(var);
            }
        }
        (!left.is_empty() && !right.is_empty()).then_some(Bisection { left, right })
    }
}

/// One cut of a hypergraph under goatd's multilevel partitioner: the side bit
/// of each vertex, with as few hyperedges as possible spanning both sides.
///
/// # Errors
///
/// The partitioner's own message when it refuses the hypergraph, and a vertex
/// count that does not fit goatd's `u32` vertex ids.
pub(crate) fn multilevel_hg_bisect(
    num_vertices: usize,
    hyperedges: &[Vec<u32>],
    hyperedge_weights: Option<&[u32]>,
    dials: BisectDials,
    effort: f64,
) -> Result<Vec<u8>, String> {
    let num_vertices = u32::try_from(num_vertices)
        .map_err(|_| "hypergraph vertex count does not fit in u32".to_string())?;
    let hypergraph =
        ::goatd::partition::Hypergraph::new(num_vertices, hyperedges, hyperedge_weights)
            .map_err(|error| error.to_string())?;
    let config =
        ::goatd::partition::HypergraphBisectionConfig::new(dials.imbalance, dials.base_seed)
            .with_effort(effort);
    ::goatd::partition::multilevel_hypergraph_bisect(&hypergraph, config)
        .map(::goatd::partition::Bisection::into_parts)
        .map_err(|error| error.to_string())
}

/// Canonical flat key for [`BisectionMemo`].
type CanonicalKey = Box<[u32]>;
/// Cached `(partition_sides, meter_units)` pair.
type KeptBisection = (Vec<u8>, u64);
/// Unique sorted 2-pin hyperedge `(a, b, weight)` with `a < b`.
type WeightedPair = (u32, u32, u32);
/// Unique sorted hyperedge of length `>= 3` paired with its merged weight.
type WeightedMulti = (Vec<u32>, u32);

/// Bisections already made at effort `1.0`, keyed by canonical weighted
/// hypergraph so a hypergraph met again is not bisected again.
///
/// A bisection is a function of the canonical hypergraph and the dials alone:
/// the partitioner merges identical hyperedges by summing their weights, reads
/// no clock, and draws from the stream `base_seed` names. A hypergraph met
/// again under the same dials is therefore answered with the partition the
/// first call returned, and the construction meter is charged what that call
/// charged, so a metered build spends the same work either way.
#[derive(Default)]
pub(crate) struct BisectionMemo {
    kept: RefCell<FxHashMap<CanonicalKey, KeptBisection>>,
    /// Pins summed over the canonical hypergraphs in `kept`, checked against
    /// [`MEMO_PIN_CAP`].
    pins: Cell<usize>,
}

/// Encode `(num_vertices, dials)` followed by the lexicographically merged
/// canonical hyperedges `(pairs, multi)` into `buf`.
///
/// Every entry in `pairs` is a unique sorted 2-pin edge `(a, b, weight)` with
/// `a < b`, sorted ascending by `(a, b)`. Every entry in `multi` is a unique
/// sorted edge of length `>= 3` with positive weight, sorted ascending by pin
/// list. Each record is `[len, weight, pin_0, ..., pin_{len-1}]`, so the
/// encoding is injective.
fn encode_canonical_key(
    buf: &mut Vec<u32>,
    num_vertices: usize,
    dials: BisectDials,
    pairs: &[WeightedPair],
    multi: &[WeightedMulti],
) {
    buf.clear();
    let nv = num_vertices as u64;
    let imb = dials.imbalance.to_bits();
    let seed = dials.base_seed;
    buf.extend_from_slice(&[
        nv as u32,
        (nv >> 32) as u32,
        imb as u32,
        (imb >> 32) as u32,
        seed as u32,
        (seed >> 32) as u32,
    ]);

    let mut pi = 0;
    let mut mi = 0;
    while pi < pairs.len() && mi < multi.len() {
        let (a, b, pw) = pairs[pi];
        let (ref mp, mw) = multi[mi];
        debug_assert!(mp.len() >= 3);
        let pair_pins = [a, b];
        if pair_pins.as_slice().cmp(mp.as_slice()) == Ordering::Less {
            buf.extend_from_slice(&[2, pw, a, b]);
            pi += 1;
        } else {
            buf.push(mp.len() as u32);
            buf.push(mw);
            buf.extend_from_slice(mp);
            mi += 1;
        }
    }
    for &(a, b, pw) in &pairs[pi..] {
        buf.extend_from_slice(&[2, pw, a, b]);
    }
    for (mp, mw) in &multi[mi..] {
        debug_assert!(mp.len() >= 3);
        buf.push(mp.len() as u32);
        buf.push(*mw);
        buf.extend_from_slice(mp);
    }
}

fn decode_key_hyperedges(key: &[u32]) -> (Vec<Vec<u32>>, Vec<u32>, usize) {
    let mut hyperedges = Vec::new();
    let mut weights = Vec::new();
    let mut total_pins = 0usize;
    let mut i = KEY_HEADER_WORDS;
    while i < key.len() {
        let len = key[i] as usize;
        let weight = key[i + 1];
        let start = i + 2;
        let end = start + len;
        hyperedges.push(key[start..end].to_vec());
        weights.push(weight);
        total_pins += len;
        i = end;
    }
    (hyperedges, weights, total_pins)
}

#[cfg(test)]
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

impl BisectionMemo {
    /// [`multilevel_hg_bisect`] of a canonical weighted hypergraph split into
    /// sorted unique 2-pin `pairs` and sorted unique `>= 3`-pin `multi` edges,
    /// using caller-owned `key_buf` so cache hits allocate nothing for the key.
    ///
    /// # Errors
    ///
    /// Whatever [`multilevel_hg_bisect`] returns, which is never kept.
    pub(crate) fn bisect_canonical_weighted(
        &self,
        num_vertices: usize,
        pairs: &[WeightedPair],
        multi: &[WeightedMulti],
        dials: BisectDials,
        key_buf: &mut Vec<u32>,
    ) -> Result<Vec<u8>, String> {
        encode_canonical_key(key_buf, num_vertices, dials, pairs, multi);
        if let Some((part, units)) = self.kept.borrow().get(key_buf.as_slice()) {
            super::meter::charge(*units);
            return Ok(part.clone());
        }
        let (hyperedges, weights, edge_pins) = decode_key_hyperedges(key_buf);
        let before = super::meter::units_spent();
        let part = multilevel_hg_bisect(num_vertices, &hyperedges, Some(&weights), dials, 1.0)?;
        let units = super::meter::units_spent() - before;
        let pins = self.pins.get() + edge_pins;
        if pins <= MEMO_PIN_CAP {
            self.pins.set(pins);
            self.kept
                .borrow_mut()
                .insert(key_buf.as_slice().into(), (part.clone(), units));
        }
        Ok(part)
    }

    /// [`multilevel_hg_bisect`] of the unweighted hypergraph `hyperedges`
    /// over `num_vertices` vertices: the kept partition when this hypergraph
    /// was bisected before under the same dials, a fresh one otherwise.
    ///
    /// # Errors
    ///
    /// Whatever [`multilevel_hg_bisect`] returns, which is never kept.
    #[cfg(test)]
    pub(crate) fn bisect(
        &self,
        num_vertices: usize,
        hyperedges: Vec<Vec<u32>>,
        dials: BisectDials,
    ) -> Result<Vec<u8>, String> {
        if let Some((pairs, multi)) = try_canonicalize_unweighted(num_vertices, &hyperedges) {
            let mut key_buf = Vec::new();
            return self.bisect_canonical_weighted(
                num_vertices,
                &pairs,
                &multi,
                dials,
                &mut key_buf,
            );
        }
        multilevel_hg_bisect(num_vertices, &hyperedges, None, dials, 1.0)
    }
}

/// Top-down recursive clause-hypergraph bisector carrying precomputed clause
/// occurrence lists and dense scratch arrays reused across every recursion
/// node and small-subset min-fill base case.
struct HypergraphBisector<'a> {
    dials: BisectDials,
    scanner: ClausePinScanner<'a>,
    pairs: FxHashMap<u64, u32>,
    edges: Vec<(u32, u32)>,
}

impl<'a> HypergraphBisector<'a> {
    fn new(formula: &'a CnfFormula, occurrences: &'a [Vec<u32>], dials: BisectDials) -> Self {
        Self {
            dials,
            scanner: ClausePinScanner::new(formula, occurrences),
            pairs: FxHashMap::default(),
            edges: Vec::new(),
        }
    }

    fn bisect_recursive(
        &mut self,
        vars: &[u32],
        nodes: &mut VtreeArena,
    ) -> Result<VtreeIdx, String> {
        if expired(self.dials.deadline) {
            return Err(super::CONSTRUCTION_TIMED_OUT.to_string());
        }

        if vars.len() == 1 {
            return Ok(nodes.leaf(VarId::from_idx(vars[0] as usize)));
        }
        if vars.len() == 2 {
            let l_idx = nodes.leaf(VarId::from_idx(vars[0] as usize));
            let r_idx = nodes.leaf(VarId::from_idx(vars[1] as usize));
            return Ok(nodes.internal(l_idx, r_idx));
        }

        // Small-subtree fallback: min-fill is structure-aware and runs in microseconds.
        if vars.len() <= SOLVER_FALLBACK_VARS {
            return Ok(self.minfill_subtree(vars, nodes));
        }

        let Some(split) = self.partition(vars)? else {
            // No useful partition: use min-fill if the subset is small enough,
            // and a balanced midpoint split above that.
            if vars.len() <= UNSPLIT_MINFILL_VARS {
                return Ok(self.minfill_subtree(vars, nodes));
            }
            let mid = vars.len() / 2;
            let l = self.bisect_recursive(&vars[..mid], nodes)?;
            let r = self.bisect_recursive(&vars[mid..], nodes)?;
            return Ok(nodes.internal(l, r));
        };

        let l = self.bisect_recursive(&split.left, nodes)?;
        let r = self.bisect_recursive(&split.right, nodes)?;
        Ok(nodes.internal(l, r))
    }

    fn partition(&mut self, vars: &[u32]) -> Result<Option<Bisection>, String> {
        self.pairs.clear();
        let pairs = &mut self.pairs;
        let mut hyperedges: Vec<Vec<u32>> = Vec::new();
        let mut weights: Vec<u32> = Vec::new();
        self.scanner.for_each_subset_clause(vars, |pins| {
            if pins.len() == 2 {
                let (a, b) = if pins[0] < pins[1] {
                    (pins[0], pins[1])
                } else {
                    (pins[1], pins[0])
                };
                let key = (u64::from(a) << 32) | u64::from(b);
                *pairs.entry(key).or_insert(0) += 1;
            } else {
                pins.sort_unstable();
                weights.push((pins.len() - 1) as u32);
                hyperedges.push(pins.clone());
            }
        });
        hyperedges.reserve(self.pairs.len());
        weights.reserve(self.pairs.len());
        for (key, weight) in self.pairs.drain() {
            hyperedges.push(vec![(key >> 32) as u32, key as u32]);
            weights.push(weight);
        }
        if hyperedges.is_empty() {
            return Ok(None);
        }
        let parts = multilevel_hg_bisect(
            vars.len(),
            &hyperedges,
            Some(&weights),
            self.dials,
            CLAUSE_BISECTION_EFFORT,
        )?;
        Ok(Bisection::from_side_bits(vars, &parts))
    }

    /// Build a vtree subtree for a small variable subset via min-fill
    /// elimination order on its induced primal graph.
    fn minfill_subtree(&mut self, vars: &[u32], nodes: &mut VtreeArena) -> VtreeIdx {
        self.edges.clear();
        let edges = &mut self.edges;
        self.scanner.for_each_subset_clause(vars, |pins| {
            for_each_pair(pins, |u, v| edges.push((u.min(v), u.max(v))));
        });
        self.edges.sort_unstable();
        self.edges.dedup();
        let n = vars.len() as u32;
        let td =
            super::goatd::minfill_td_from_edges(n, &self.edges, super::INTERNAL_ELIMINATION_SEED);
        let sub_vtree = super::td_to_vtree::td_to_vtree(&td, n)
            .expect("min-fill decomposes the subset it is given");
        nodes.graft(&sub_vtree, |local| {
            VarId::from_idx(vars[local.idx()] as usize)
        })
    }
}

/// Build a vtree by bisecting the clause hypergraph recursively.
///
/// The `hypergraph-bisect` spec. Unlike the decomposition-derived families this
/// builds the tree top down and reads no [`Reading`](super::Reading).
///
/// # Errors
///
/// The partitioner's message, or the bisection's own once it gives up.
pub(crate) fn vtree_from_hg_bisect(
    formula: &CnfFormula,
    dials: BisectDials,
) -> Result<Arc<Vtree>, String> {
    if expired(dials.deadline) {
        return Err(super::CONSTRUCTION_TIMED_OUT.to_string());
    }
    let num_vars = formula.num_vars();
    let all_vars: Vec<u32> = (0..num_vars).collect();
    let occurrences = if num_vars > 2 {
        clause_occurrences(formula)
    } else {
        Vec::new()
    };
    let mut bisector = HypergraphBisector::new(formula, &occurrences, dials);
    let mut nodes = VtreeArena::new();
    let root = bisector.bisect_recursive(&all_vars, &mut nodes)?;
    Ok(Arc::new(Vtree::covering(
        nodes.into_nodes(),
        root,
        num_vars,
    )))
}
