//! CNF formula types.
//!
//! - `Literal`: a variable with a polarity
//! - `Clause`: a disjunction of literals
//! - `CnfFormula`: a conjunction of clauses
//!
//! plus the header metadata a competition instance declares (`Mode`,
//! `WeightTable`, `CnfMeta`). Reading those types out of DIMACS text, and
//! writing them back, is `dimacs`; splitting a formula at its independent
//! components is `components`.

mod components;
mod dimacs;
mod literal;
pub(crate) mod show_set;
pub(crate) mod space;
pub(crate) mod weights;

pub(crate) use literal::EquivFold;
/// A variable identifier and a literal over it — the two types every other CNF
/// type is built from.
pub use literal::{Literal, VarId};

/// The projection show set and the mask derived from it.
pub use show_set::{ShowMask, ShowSet};

/// The marker types that say which formula's variables a numbering is
/// expressed over.
pub use space::{Local, Original, Reduced, Space};

/// The literal weights a weighted instance declares, and the resolved
/// per-variable table every stage reads them through.
pub use weights::{WeightTable, Weights};

pub(crate) use dimacs::{DimacsHeader, parse_weight, rational_string, write_dimacs};

/// Parse a DIMACS weight token into an exact rational.
pub use dimacs::parse_rational_weight;

/// The independent components of a clause slice, for a caller holding clauses
/// it has not wrapped in a formula.
pub use components::detect_components_in;

/// A clause: a disjunction of literals.
///
/// Each variable must appear at most once. A variable carrying both polarities
/// makes the clause a tautology. [`CnfFormula::from_dimacs`] and
/// [`CnfFormula::new`] drop tautologies and repeated literals on the way in, so
/// every formula's clauses keep this rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clause {
    /// The disjuncts. Order matches the source DIMACS line after
    /// normalization (sorted by variable, deduplicated) once parsed via
    /// [`CnfFormula::from_dimacs`]; callers constructing a `Clause` directly
    /// are not required to sort.
    pub literals: Vec<Literal>,
}

impl Clause {
    /// Wraps `literals` as a `Clause`. Debug builds assert the
    /// at-most-once-per-variable invariant documented on [`Clause`]; release
    /// builds trust the caller and skip the O(k²) check.
    pub fn new(literals: Vec<Literal>) -> Self {
        debug_assert!(
            {
                let mut ok = true;
                for i in 0..literals.len() {
                    for j in (i + 1)..literals.len() {
                        if literals[i].var == literals[j].var {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        break;
                    }
                }
                ok
            },
            "Clause::new: duplicate variable in literals {literals:?}",
        );
        Clause { literals }
    }

    /// [`normalize_literals`] wrapped back up as a clause.
    pub(crate) fn normalized(literals: Vec<Literal>) -> Option<Clause> {
        // Normalization establishes the at-most-once-per-variable invariant
        // `new` asserts, so the literals go straight in.
        normalize_literals(literals).map(|literals| Clause { literals })
    }
}

/// Put a clause's literals in canonical form: sorted by variable, a positive
/// literal ahead of a negative one over the same variable, and exact duplicates
/// dropped. `None` when a variable occurs in both polarities, which makes the
/// clause a tautology every assignment satisfies, so dropping it leaves the
/// models unchanged.
///
/// Every pass that rewrites clause literals ends in this shape — here, or for a
/// resolvent in [`resolve_sorted`], which produces it directly — so a clause
/// coming out of parsing, resolution, substitution or elimination is in the
/// same shape.
pub(crate) fn normalize_literals(mut literals: Vec<Literal>) -> Option<Vec<Literal>> {
    literals.sort_by_key(|l| (l.var.get(), !l.positive));
    literals.dedup();
    if literals.windows(2).any(|w| w[0].var == w[1].var) {
        return None;
    }
    Some(literals)
}

/// The resolvent of two clauses on `pivot`: their literals merged, without
/// `pivot`'s. `None` when another variable occurs in them with both
/// polarities, which makes the resolvent a tautology.
///
/// Each input must be strictly increasing by variable, as
/// [`normalize_literals`] leaves a clause; the result is then exactly what
/// normalizing their concatenation without `pivot` gives. A two-pointer merge
/// rather than that concatenate-sort-dedup: linear, and it stops at the first
/// complementary pair. It would silently mis-merge unsorted input.
///
/// An input need not contain `pivot`, so a caller that has already stripped it
/// gets the plain merge.
pub(crate) fn resolve_sorted(a: &[Literal], b: &[Literal], pivot: VarId) -> Option<Vec<Literal>> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (x, y) = (a[i], b[j]);
        match x.var.cmp(&y.var) {
            std::cmp::Ordering::Less => {
                if x.var != pivot {
                    out.push(x);
                }
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                if y.var != pivot {
                    out.push(y);
                }
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                if x.var != pivot {
                    if x.positive != y.positive {
                        return None;
                    }
                    out.push(x);
                }
                i += 1;
                j += 1;
            }
        }
    }
    out.extend(
        a[i..]
            .iter()
            .chain(&b[j..])
            .copied()
            .filter(|l| l.var != pivot),
    );
    Some(out)
}

/// A `Clause` derefs to its literal slice, so `&Clause` coerces to `&[Literal]`
/// wherever a plain literal slice is expected — code that needs only the
/// literals takes no dependency on this type.
impl std::ops::Deref for Clause {
    type Target = [Literal];
    #[inline(always)]
    fn deref(&self) -> &[Literal] {
        &self.literals
    }
}

/// What preprocessing must preserve.
///
/// The first four are the MCC 2026 tracks and are the only tokens a `c t` line
/// may carry: `mc` (Track 1), `wmc` (weighted, Track 2 and the WMC sub-case of
/// Track 4), `pmc` (projected, Track 3), `pwmc` (projected weighted, Track 4).
/// Defaults to `Mc` when no `c t` line is present.
///
/// [`Compile`](Self::Compile) is a fifth mode that no header can declare — it is
/// reachable only by asking for it explicitly (`--mode compile`,
/// [`crate::config::RunConfig::mode`]).
///
/// `#[non_exhaustive]`: a caller matching on this must carry a `_` arm. A track
/// added to a later competition is a new variant here, and it should not break
/// a build that already handles the tracks it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Mode {
    /// Track 1: plain unweighted, unprojected model counting.
    #[default]
    Mc,
    /// Track 2 (and the weighted half of Track 4): counts are weighted by
    /// per-literal weights from `c p weight` lines.
    Wmc,
    /// Track 3: counting is projected onto the `c p show` variable set.
    Pmc,
    /// Track 4: both projected (onto `c p show`) and weighted (via
    /// `c p weight`).
    Pwmc,
    /// Preserve the original Boolean function through the reduced CNF and its
    /// reconstruction record. By default, the reduced CNF alone need not be
    /// logically equivalent to the input, even after renumbering its variables.
    ///
    /// Forced literals, equivalence partners and unused variables can disappear
    /// from the CNF; [`crate::bundle::PreprocessRecord::original_to_reduced_dimacs`]
    /// records their relationship to the remaining variables. For example,
    /// `(x ∨ y) ∧ (¬x ∨ ¬y)` can reduce to an unconstrained variable `r`:
    /// the record retains `x = r` and `y = ¬r`. Queries over original variables
    /// must account for these constraints.
    ///
    /// To recover the original function, rename the reduced variables through
    /// [`crate::bundle::PreprocessRecord::reduced_to_original_dimacs`], then
    /// conjoin the recorded backbone literals and equivalences. A consumer can
    /// add these constraints to its compiled circuit. Removed free variables
    /// remain unconstrained in the original variable space.
    ///
    /// [`crate::config::RunConfig::equivalent_cnf`] keeps the CNF itself logically
    /// equivalent in the original variable IDs, without requiring reconstruction.
    Compile,
}

impl Mode {
    /// Every mode, in the order a message or a `--help` line offers them.
    ///
    /// The vocabulary itself is [`Mode::token`]'s match, which the compiler
    /// keeps exhaustive; this fixes the ORDER and is what [`Mode::names`] and
    /// [`Mode::parse_mode`] read, so an offer, a rejection and a parse cannot
    /// disagree about which spellings exist.
    pub(crate) const ALL: &'static [Mode] =
        &[Mode::Mc, Mode::Wmc, Mode::Pmc, Mode::Pwmc, Mode::Compile];

    /// Every `--mode` token, in table order — for a shell over this crate that
    /// offers the vocabulary it will accept rather than keeping a copy.
    pub fn names() -> impl Iterator<Item = &'static str> {
        Mode::ALL.iter().map(|m| m.token())
    }

    /// Parses a `c t <type>` token: any [`Mode::names`] entry except
    /// `compile`, which `c t` cannot name — that header names a competition
    /// track, and [`Mode::Compile`] is not one.
    pub(crate) fn parse_track(s: &str) -> Option<Self> {
        Mode::parse_mode(s).filter(|m| *m != Mode::Compile)
    }
    /// Parses a `--mode` token: any [`Mode::names`] entry. The inverse of
    /// [`Mode::token`] by construction — it is that spelling looked up.
    pub fn parse_mode(s: &str) -> Option<Self> {
        Mode::ALL.iter().copied().find(|m| m.token() == s)
    }
    /// The token naming this mode, the exact inverse of
    /// [`Mode::parse_mode`].
    pub fn token(self) -> &'static str {
        match self {
            Mode::Mc => "mc",
            Mode::Wmc => "wmc",
            Mode::Pmc => "pmc",
            Mode::Pwmc => "pwmc",
            Mode::Compile => "compile",
        }
    }
    /// True for the two tracks whose count is weighted (`Wmc`, `Pwmc`).
    ///
    /// False for `Compile`, which carries any declared weights through untouched
    /// rather than counting under them — so a site asking "does this file declare
    /// weights" must read [`CnfMeta::declared_weights`], not this.
    pub fn is_weighted(self) -> bool {
        matches!(self, Mode::Wmc | Mode::Pwmc)
    }
    /// True for the two tracks whose count is projected onto a `show` variable
    /// set (`Pmc`, `Pwmc`). False for `Compile`, for the same reason as
    /// [`Self::is_weighted`].
    pub fn is_projected(self) -> bool {
        matches!(self, Mode::Pmc | Mode::Pwmc)
    }
}

/// CNF header metadata parsed from MCC `c t` / `c p show` / `c p weight`
/// meta-comment lines, returned alongside the [`CnfFormula`] by
/// [`CnfFormula::from_dimacs`]. All fields default to the Track-1
/// (plain MC) interpretation, so a file without these lines yields
/// `CnfMeta::default()`. The metadata is expressed over ORIGINAL DIMACS
/// variable ids and must be threaded and remapped explicitly by the caller as
/// preprocessing renumbers variables.
#[derive(Clone, Debug, Default)]
pub struct CnfMeta {
    /// The track a `c t` line named, read through [`CnfMeta::declared_track`],
    /// or resolved to `Mode::Mc` through [`CnfMeta::mode`]. `None` when no
    /// `c t` line is present.
    track: Option<Mode>,
    /// The show set for projected counting, read through
    /// [`CnfMeta::declared_show_vars`]; the projected-out set is
    /// `all_vars \ show_vars`. `None` when no `c p show` line is present.
    show_vars: Option<ShowSet<Original>>,
    /// Literal weights for weighted counting, read through
    /// [`CnfMeta::declared_weights`]; `None` when no `c p weight` line is
    /// present.
    pub(crate) weights: Option<WeightTable>,
}

impl CnfMeta {
    /// Builds metadata for a formula with `num_vars` declared variables.
    ///
    /// `show_vars` is typed in the formula's [`Original`] variable space.
    /// `weights` remains the sparse table of explicit signed DIMACS literal
    /// declarations; omitted literals
    /// are not materialized. `None` means the corresponding declaration was
    /// absent, for `track` as well as for the other two, while
    /// `Some(ShowSet::empty())` and `Some` of an empty [`WeightTable`] preserve
    /// explicit empty declarations.
    ///
    /// Passing the formula's declared count is mandatory: metadata assembled
    /// in-process is range-checked exactly as metadata read from DIMACS is.
    ///
    /// # Errors
    ///
    /// [`VitriError::Input`](crate::error::VitriError::Input) naming a shown
    /// variable or weight literal outside the formula's declared variable
    /// space.
    pub fn from_parts(
        num_vars: u32,
        track: Option<Mode>,
        show_vars: Option<ShowSet<Original>>,
        weights: Option<WeightTable>,
    ) -> Result<Self, crate::error::VitriError> {
        let meta = CnfMeta {
            track,
            show_vars,
            weights,
        };
        meta.validate_num_vars(num_vars)?;
        Ok(meta)
    }

    pub(crate) fn validate_num_vars(&self, num_vars: u32) -> Result<(), crate::error::VitriError> {
        validate_num_vars(num_vars)?;
        if let Some(var) = self
            .show_vars
            .as_ref()
            .and_then(|show| show.iter_vars().find(|var| var.get() > num_vars))
        {
            return Err(crate::error::VitriError::input(format!(
                "show variable {} exceeds declared variable count {num_vars}",
                var.to_dimacs()
            )));
        }
        if let Some(weights) = &self.weights {
            weights.validate_num_vars(num_vars)?;
        }
        Ok(())
    }

    /// The track this file's `c t` line named, or `None` when it carried no
    /// such line.
    ///
    /// Declaring a track and counting under one are different questions, as
    /// they are for the show set and the weights below. [`Self::mode`] answers
    /// the second, resolving an absent line to [`Mode::Mc`]; this answers the
    /// first, and is the only thing that tells `c t mc` apart from a file
    /// carrying no header at all. A consumer whose own defaults differ between
    /// a competition instance and a plain CNF reads this one, not `mode`.
    pub fn declared_track(&self) -> Option<Mode> {
        self.track
    }

    /// The counting track to read this file as: the one its `c t` line named,
    /// or [`Mode::Mc`] when it carried no such line.
    pub fn mode(&self) -> Mode {
        self.track.unwrap_or_default()
    }

    /// The show set this file declares, or `None` when it carried no
    /// `c p show` line.
    ///
    /// Declaring a show set and counting under one are different questions: a
    /// projected mode (`pmc`/`pwmc`) uses this set as the projection its
    /// preprocessing preserves; [`Mode::Compile`] carries a declared set through
    /// without projecting, keying on this rather than [`Mode::is_projected`];
    /// an unprojected mode ignores it (see
    /// [`ResolvedMode::notices`](crate::config::ResolvedMode::notices)).
    ///
    /// An empty set is still a declaration: `c p show 0` projects onto
    /// nothing (count is 1 or 0), unlike an unprojected count over the same
    /// clauses.
    pub fn declared_show_vars(&self) -> Option<&ShowSet<Original>> {
        self.show_vars.as_ref()
    }

    /// The literal weights this file declares, or `None` when it carried no
    /// `c p weight` line.
    ///
    /// Declaring weights and counting under them are different questions, as
    /// they are for the show set above: a weighted mode (`wmc`/`pwmc`) counts
    /// under this table, [`Mode::Compile`] renumbers it onto the reduced
    /// formula and carries it through rather than folding it into the lift,
    /// and an unweighted mode ignores it (see
    /// [`ResolvedMode::notices`](crate::config::ResolvedMode::notices)).
    pub fn declared_weights(&self) -> Option<&WeightTable> {
        self.weights.as_ref()
    }
}

/// A CNF formula: a conjunction of clauses.
///
/// No clause names a variable above [`num_vars`](Self::num_vars): the
/// constructors establish that and every pass preserves it, which is what lets
/// a walk index an array of `num_vars` entries by [`VarId::idx`] without a
/// bounds check.
///
/// `PartialEq`/`Eq` are structural (same declared `num_vars`, same clauses in
/// the same order) — an identity check, not semantic equivalence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CnfFormula {
    num_vars: u32,
    clauses: Vec<Clause>,
}

impl CnfFormula {
    /// The formula over `num_vars` variables with these clauses.
    ///
    /// A clause that names a variable twice is normalized as
    /// [`CnfFormula::from_dimacs`] normalizes a parsed one: a repeated literal
    /// is dropped, and so is the whole clause when it holds both polarities of
    /// a variable. Every other clause is kept as given, in the given order.
    ///
    /// # Errors
    ///
    /// [`VitriError::Input`](crate::error::VitriError::Input) naming the first
    /// variable a clause uses that `num_vars` does not cover, or a declared
    /// count above [`VarId::MAX`].
    pub fn new(num_vars: u32, clauses: Vec<Clause>) -> Result<Self, crate::error::VitriError> {
        validate_num_vars(num_vars)?;
        // The 1-based index of the last clause each variable was seen in.
        let mut last_seen = vec![0usize; num_vars as usize];
        let mut repeating = Vec::new();
        for (index, clause) in clauses.iter().enumerate() {
            let mut repeats = false;
            for var in clause.literals.iter().map(|literal| literal.var) {
                if var.get() > num_vars {
                    return Err(crate::error::VitriError::input(format!(
                        "variable {} is outside the declared space of {num_vars} variable(s)",
                        var.to_dimacs()
                    )));
                }
                repeats |= last_seen[var.idx()] == index + 1;
                last_seen[var.idx()] = index + 1;
            }
            if repeats {
                repeating.push(index);
            }
        }
        if repeating.is_empty() {
            return Ok(CnfFormula::from_parts(num_vars, clauses));
        }
        let mut repeating = repeating.into_iter().peekable();
        let clauses = clauses
            .into_iter()
            .enumerate()
            .filter_map(|(index, clause)| match repeating.next_if_eq(&index) {
                Some(_) => Clause::normalized(clause.literals),
                None => Some(clause),
            })
            .collect();
        Ok(CnfFormula::from_parts(num_vars, clauses))
    }

    /// The same without the walk, for the passes that build a formula from one
    /// whose variables are already known to fit. Debug builds check it anyway.
    pub(crate) fn from_parts(num_vars: u32, clauses: Vec<Clause>) -> Self {
        debug_assert!(num_vars <= VarId::MAX);
        debug_assert!(
            clauses
                .iter()
                .flat_map(|clause| clause.literals.iter())
                .all(|literal| literal.var.get() <= num_vars),
            "a clause names a variable outside the declared space of {num_vars} variable(s)"
        );
        CnfFormula { num_vars, clauses }
    }

    /// The variable space: the count the DIMACS `p cnf <vars> <clauses>` header
    /// declares, and an upper bound on every id in [`Self::clauses`].
    pub fn num_vars(&self) -> u32 {
        self.num_vars
    }

    /// The conjuncts. May exceed the header's advisory clause count — extra
    /// clauses beyond the declared total are accepted, not truncated.
    pub fn clauses(&self) -> &[Clause] {
        &self.clauses
    }

    /// The clauses to rewrite in place, for the passes that edit a formula
    /// rather than build one. [`Self::num_vars`] does not move, so a rewrite
    /// may narrow the variables a clause uses but never widen them past it.
    pub(crate) fn clauses_mut(&mut self) -> &mut Vec<Clause> {
        &mut self.clauses
    }

    /// The clauses, consuming the formula.
    pub fn into_clauses(self) -> Vec<Clause> {
        self.clauses
    }

    /// The refutation over `num_vars` variables: one empty clause, so nothing
    /// satisfies it, and the declared variable space intact, so a caller's
    /// numbering still reads over it.
    pub(crate) fn contradiction(num_vars: u32) -> Self {
        CnfFormula::from_parts(num_vars, vec![Clause::new(vec![])])
    }

    /// Whether this formula carries a refutation —
    /// [`contains_empty_clause`] over its own clauses.
    pub(crate) fn is_refuted(&self) -> bool {
        contains_empty_clause(&self.clauses)
    }
}

/// The result of equivalence-preserving unit propagation.
///
/// `residual` has every forced literal propagated to fixpoint and no longer
/// carries the unit clauses that established those assignments. The pair
/// `(residual, forced)` therefore describes the original function; the
/// residual alone does not. A contradiction is represented by one empty
/// clause in `residual`, as it is everywhere else in this crate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitPropagation {
    /// The clauses left after propagation.
    pub residual: CnfFormula,
    /// Every forced literal, including units derived during propagation.
    pub forced: Vec<Literal>,
}

/// Propagate every unit clause in `formula` to fixpoint.
///
/// This is the reusable CNF operation used by vitri's own preprocessing. It is
/// also useful to an embedding compiler that conditions a derived formula and
/// needs the residual plus the assignments it must account for.
pub fn propagate_units(formula: &CnfFormula) -> UnitPropagation {
    let (clauses, forced) =
        crate::preprocess::unit_propagation::propagate(&formula.clauses, formula.num_vars);
    UnitPropagation {
        residual: CnfFormula::from_parts(formula.num_vars, clauses),
        forced,
    }
}

/// Whether `clauses` contains the empty clause — the form in which every pass
/// that derives a contradiction reports one, and the one spelling of the
/// question, so that a clause slice and a whole formula cannot answer it
/// differently.
pub(crate) fn contains_empty_clause(clauses: &[Clause]) -> bool {
    clauses.iter().any(|c| c.literals.is_empty())
}

/// Derived per-variable views of a clause set: occurrence lists, appearance
/// mask, frequency tables. Here rather than under a consumer because both the
/// preprocessing passes and vtree construction read them, and they are
/// functions of the clauses alone.
pub(crate) mod occ;

/// Disjoint-set helper, used here to group the variables a clause set connects
/// into independent components.
mod union_find;

/// Whole-formula shape statistics and the `coloring_like` predicate over them,
/// read by the Arjun bounded-variable-addition policy and by the vtree
/// portfolio's candidate gates.
pub(crate) mod stats;
pub use stats::StructureProfile;

fn validate_num_vars(num_vars: u32) -> Result<(), crate::error::VitriError> {
    if num_vars > VarId::MAX {
        return Err(crate::error::VitriError::input(format!(
            "variable count {num_vars} exceeds DIMACS limit {}",
            VarId::MAX
        )));
    }
    Ok(())
}
