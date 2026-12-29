//! Definability infrastructure: primal graph, dual-CNF construction, and candidate selection.

use crate::preprocess::cadical_ffi::{CaDiCal, note_solver_unavailable};

use crate::cnf::{Clause, VarId};

pub(super) struct PrimalGraph {
    adj_mat: Vec<Vec<u64>>,
    adj_list: Vec<Vec<u32>>,
}

impl PrimalGraph {
    pub(super) fn new(num_vars: usize, clauses: &[Clause]) -> Self {
        let words_per_row = num_vars.div_ceil(64);
        let mut adj_mat = vec![vec![0u64; words_per_row]; num_vars];
        let mut adj_list = vec![Vec::new(); num_vars];

        for clause in clauses {
            let lits = &clause.literals;
            for i in 0..lits.len() {
                for j in (i + 1)..lits.len() {
                    let v1 = lits[i].var.idx();
                    let v2 = lits[j].var.idx();
                    let (word, bit) = (v2 / 64, 1u64 << (v2 % 64));
                    if adj_mat[v1][word] & bit == 0 {
                        adj_mat[v1][word] |= bit;
                        adj_mat[v2][v1 / 64] |= 1u64 << (v1 % 64);
                        adj_list[v1].push(v2 as u32);
                        adj_list[v2].push(v1 as u32);
                    }
                }
            }
        }

        PrimalGraph { adj_mat, adj_list }
    }

    #[inline]
    fn has_edge(&self, v1: usize, v2: usize) -> bool {
        self.adj_mat[v1][v2 / 64] & (1u64 << (v2 % 64)) != 0
    }

    pub(super) fn is_simplicial(&self, v: usize) -> bool {
        let neighbors = &self.adj_list[v];
        for (i, &a) in neighbors.iter().enumerate() {
            for &b in &neighbors[i + 1..] {
                if !self.has_edge(a as usize, b as usize) {
                    return false;
                }
            }
        }
        true
    }
}

/// Above this variable count, skip the dense PrimalGraph (O(n²/64) bytes)
/// and the simplicial check. Use frequency-only candidate selection.
pub(super) const PRIMAL_GRAPH_MAX_VARS: usize = 10_000;

/// Largest rare-polarity occurrence count that still earns the simplicial
/// exemption below. Empirically chosen: raising it admits more variables whose
/// elimination grows the clause set, and spends more time in the O(d²)
/// simpliciality scan; lowering it loses eliminations that add no fill.
const SIMPLICIAL_RARE_POLARITY_MAX: u64 = 6;

/// Whether resolving `var` away is worth attempting.
///
/// Two ways to qualify. Either the resolvent count cannot exceed the number of
/// clauses that disappear — `pos·neg` bounds the resolvents from above and
/// `pos + neg` counts the occurrences resolution removes, so the clause set
/// does not grow. Or `var` is simplicial in the primal graph: its neighbours
/// already form a clique, so resolving it away adds no primal edge, and the
/// clause growth this permits is bounded by
/// [`SIMPLICIAL_RARE_POLARITY_MAX`].
///
/// A variable occurring in no clause is rejected up front: it would otherwise
/// satisfy the first test as `0 ≤ 0`.
///
/// `freq` is indexed `2·var` for positive and `2·var + 1` for negative
/// occurrences. `graph` is `None` when the formula was too large to build the
/// primal graph for, which leaves only the first test.
pub(super) fn is_ve_candidate(graph: Option<&PrimalGraph>, freq: &[u32], var: usize) -> bool {
    let pos_freq = freq[var * 2] as u64;
    let neg_freq = freq[var * 2 + 1] as u64;

    if pos_freq == 0 && neg_freq == 0 {
        return false;
    }

    if pos_freq * neg_freq <= pos_freq + neg_freq {
        return true;
    }

    if let Some(g) = graph
        && pos_freq.min(neg_freq) <= SIMPLICIAL_RARE_POLARITY_MAX
        && g.is_simplicial(var)
    {
        return true;
    }

    false
}

/// Where the three id families of the dual CNF live, 1-indexed DIMACS:
///
///   [1 .. num_vars]                          — original variables
///   [num_vars+1 .. num_vars+nc]              — primed copies of candidates
///   [num_vars+nc+1 .. num_vars+2·nc]         — XOR indicator per candidate
///
/// Every id the construction and the probe loop name comes from one of the
/// three methods below, so the layout cannot be spelled one way in the builder
/// and another way in the reader.
#[derive(Clone, Copy)]
pub(crate) struct DualLayout {
    num_vars: usize,
    num_candidates: usize,
}

impl DualLayout {
    /// Build a layout if every original, primed, and indicator DIMACS variable
    /// id fits in `1..=i32::MAX`.
    pub(crate) fn new(num_vars: usize, num_candidates: usize) -> Option<Self> {
        let total = num_candidates
            .checked_mul(2)
            .and_then(|extra| num_vars.checked_add(extra))?;
        i32::try_from(total).ok()?;
        Some(Self {
            num_vars,
            num_candidates,
        })
    }

    /// The original copy of the variable at index `v` ([`VarId::idx`]).
    #[inline]
    pub(crate) fn original_dimacs(self, v: u32) -> i32 {
        VarId::from_idx(v as usize).to_dimacs()
    }

    /// The primed copy of the `i`-th candidate.
    #[inline]
    pub(crate) fn primed_dimacs(self, i: usize) -> i32 {
        debug_assert!(i < self.num_candidates);
        i32::try_from(self.num_vars + i + 1).expect("DualLayout::new checked the ceiling")
    }

    /// The XOR indicator of the `i`-th candidate.
    #[inline]
    pub(crate) fn indicator_dimacs(self, i: usize) -> i32 {
        debug_assert!(i < self.num_candidates);
        i32::try_from(self.num_vars + self.num_candidates + i + 1)
            .expect("DualLayout::new checked the ceiling")
    }

    /// How many variables the dual formula spans.
    #[inline]
    pub(crate) fn total_vars(self) -> i32 {
        i32::try_from(self.num_vars + 2 * self.num_candidates)
            .expect("DualLayout::new checked the ceiling")
    }
}

/// Dual-CNF construction with XOR indicators for Padoa-style definability
/// probing. Non-candidate vars are shared between the original and primed
/// clauses; the indicator clauses enforce `indicator → (v ↔ v')`, so assuming
/// an indicator true makes a candidate and its primed copy agree. The ids are
/// [`DualLayout`]'s.
pub(crate) struct DualCnf {
    pub(crate) solver: CaDiCal,
    pub(crate) layout: DualLayout,
}

/// Largest input this crate will duplicate into a dual CNF.
///
/// Both the internal DVE pass and the public projection classifier use this
/// one ceiling. Above it, duplicating the clauses has caused allocation failure
/// or stack overflow before a SAT budget can take effect.
pub(crate) const MAX_DUAL_CNF_CLAUSES: usize = 500_000;

/// `None` when constructing the dual formula is unsafe at this size or no solver
/// could be allocated — there is no dual formula to probe in, and the caller
/// reads that as "nothing proven defined".
pub(crate) fn build_dual_cnf_with_indicators(
    clauses: &[Clause],
    num_vars: usize,
    candidates: &[u32],
) -> Option<DualCnf> {
    // This must precede every allocation in the builder. A caller's wall-clock
    // terminator can bound SAT search only after the complete encoding exists.
    if clauses.len() > MAX_DUAL_CNF_CLAUSES {
        return None;
    }

    let layout = DualLayout::new(num_vars, candidates.len())?;
    let mut solver = CaDiCal::new()?;
    solver.reserve(layout.total_vars());

    // Original clauses: every literal uses its native DIMACS var (1-indexed).
    for clause in clauses {
        for lit in &clause.literals {
            solver.add(lit.to_dimacs());
        }
        solver.add(0);
    }

    add_primed_clauses(&mut solver, clauses, candidates, &layout);
    add_indicator_clauses(&mut solver, candidates, &layout);

    Some(DualCnf { solver, layout })
}

fn add_primed_clauses(
    solver: &mut CaDiCal,
    clauses: &[Clause],
    candidates: &[u32],
    layout: &DualLayout,
) {
    let mut is_candidate = vec![false; layout.num_vars];
    let mut candidate_idx = vec![0usize; layout.num_vars];
    for (i, &v) in candidates.iter().enumerate() {
        is_candidate[v as usize] = true;
        candidate_idx[v as usize] = i;
    }
    let signed = |dimacs_var: i32, positive: bool| if positive { dimacs_var } else { -dimacs_var };

    for clause in clauses {
        let has_candidate = clause.literals.iter().any(|l| is_candidate[l.var.idx()]);
        if !has_candidate {
            continue;
        }
        for lit in &clause.literals {
            let v = lit.var.idx();
            let dimacs_var = if is_candidate[v] {
                layout.primed_dimacs(candidate_idx[v])
            } else {
                lit.var.to_dimacs()
            };
            solver.add(signed(dimacs_var, lit.positive));
        }
        solver.add(0);
    }
}

fn add_indicator_clauses(solver: &mut CaDiCal, candidates: &[u32], layout: &DualLayout) {
    for (i, &v) in candidates.iter().enumerate() {
        let v_dimacs = layout.original_dimacs(v);
        let v_prime_dimacs = layout.primed_dimacs(i);
        let indicator = layout.indicator_dimacs(i);

        solver.add(-indicator);
        solver.add(v_dimacs);
        solver.add(-v_prime_dimacs);
        solver.add(0);
        solver.add(-indicator);
        solver.add(-v_dimacs);
        solver.add(v_prime_dimacs);
        solver.add(0);
    }
}

/// Conflicts granted per clause of the input formula, so that the per-probe
/// budget below scales with instance size. Empirically chosen.
const CONFLICTS_PER_CLAUSE: usize = 5;

/// Ceiling on the per-probe conflict budget. Empirically chosen: a probe that
/// is going to answer "defined" answers quickly, so a long search is evidence
/// against definability rather than a reason to keep going, and every conflict
/// spent here comes out of `time_limit_ms` for the candidates not yet tried.
const MAX_CONFLICTS_PER_PROBE: usize = 5_000;

pub(super) fn pick_def_vars_with_meter(
    clauses: &[Clause],
    num_vars: usize,
    candidates: &[u32],
    time_limit_ms: u64,
    meter: &mut crate::preprocess::meter::PreprocessMeter,
) -> Vec<u32> {
    pick_def_vars_over_with_meter(clauses, num_vars, candidates, &[], time_limit_ms, meter)
}

/// [`pick_def_vars_with_meter`] with `unprobed` variables that get their own
/// copy in the dual formula but are never probed and never held equal across
/// the copies: a candidate is then proven defined by the variables outside
/// `candidates` and `unprobed`, so eliminating it stays sound whatever later
/// happens to the `unprobed` ones.
pub(super) fn pick_def_vars_over_with_meter(
    clauses: &[Clause],
    num_vars: usize,
    candidates: &[u32],
    unprobed: &[u32],
    time_limit_ms: u64,
    meter: &mut crate::preprocess::meter::PreprocessMeter,
) -> Vec<u32> {
    if candidates.is_empty() {
        return Vec::new();
    }

    let mark = meter.begin(
        crate::bundle::PreprocessPhase::Dve,
        std::time::Duration::from_millis(time_limit_ms),
    );
    let all: Vec<u32> = candidates.iter().chain(unprobed).copied().collect();
    let Some(mut dc) = build_dual_cnf_with_indicators(clauses, num_vars, &all) else {
        note_solver_unavailable("definability", "no variable is proven defined");
        return Vec::new();
    };

    let conflict_budget =
        (clauses.len() * CONFLICTS_PER_CLAUSE).min(MAX_CONFLICTS_PER_PROBE) as i32;

    let mut defined = Vec::new();
    let mut is_defined = vec![false; num_vars];
    for &u in unprobed {
        is_defined[u as usize] = true;
    }
    let candidates = &all;

    for (i, &v) in all[..all.len() - unprobed.len()].iter().enumerate() {
        if meter.elapsed_ms(mark) > time_limit_ms {
            break;
        }

        let v_dimacs = dc.layout.original_dimacs(v);
        let v_prime_dimacs = dc.layout.primed_dimacs(i);

        dc.solver.limit(c"conflicts", conflict_budget);

        dc.solver.assume(v_dimacs);
        dc.solver.assume(-v_prime_dimacs);

        for (j, &w) in candidates.iter().enumerate() {
            if j != i && !is_defined[w as usize] {
                let indicator = dc.layout.indicator_dimacs(j);
                dc.solver.assume(indicator);
            }
        }

        let result = meter.solve(crate::bundle::PreprocessPhase::Dve, &mut dc.solver);
        if result == crate::preprocess::cadical_ffi::Status::Unsatisfiable {
            is_defined[v as usize] = true;
            defined.push(v);
        }
    }

    defined
}
