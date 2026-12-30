use crate::cnf::CnfFormula;
use crate::cnf::{Clause, Literal};
use crate::cnf::{Local, Reduced, ShowMask, ShowSet};
use crate::component::*;
use crate::config::ComponentPolicy;
use crate::config::RunConfig;
use crate::decompose::BuildLimits;
use crate::decompose::SelectionCtx;
use crate::error::VitriError;
use crate::spec::{BuildRequest, Part, parse_vtree_spec};
use crate::tests::common::{assert_covers_all_vars, chain_components};
use crate::vtree::{VarId, VtreeNode};

/// The LOCAL show mask each component of `build` was selected under, in
/// component order.
///
/// Construction installs exactly this: it restricts the outer mask through
/// `local_view`, the same call the bundle writer uses for the `c p show` line
/// it writes beside each component's CNF. Reading it back here is reading the
/// one derivation, not a second copy of it.
fn component_show_masks(
    build: &VtreeBuild,
    formula: &CnfFormula,
    outer: &ShowMask,
) -> Vec<ShowMask> {
    build
        .components
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|cv| {
            let view = local_view(formula, &cv.clause_indices, Some(outer));
            view.show
                .map(|s| s.mask(view.formula.num_vars()))
                .unwrap_or_else(|| ShowSet::<Local>::empty().mask(view.formula.num_vars()))
        })
        .collect()
}

/// A formula with no variables has no vtree, and the constructors below say so
/// by panicking. The library entry above them is handed caller-supplied input,
/// so it reports instead — whatever construction was named.
#[test]
fn a_spec_the_grammar_cannot_build_over_no_variables_reports_instead_of_aborting() {
    let empty = CnfFormula::from_parts(0, Vec::new());
    for spec in [
        "balanced",
        "linear",
        "reverse-linear",
        "random",
        "portfolio",
        "minfill-primal",
    ] {
        let cfg = RunConfig {
            vtree_spec: spec.to_string(),
            ..Default::default()
        };
        match build_vtree(&empty, &cfg, &SelectionCtx::plain()) {
            Ok(_) => panic!("{spec} has no vtree to build over an empty variable space"),
            Err(err) => {
                assert!(
                    matches!(err, crate::error::VitriError::Input { .. }),
                    "{spec} over no variables must report the input, got {err:?}",
                );
                assert!(
                    err.to_string().contains('0'),
                    "the message must name the variable count, got: {err}",
                );
            }
        }
    }
}

/// Two independent 35-var chains over outer vars 0..=34 and 35..=69 — the
/// shared fixture for the per-component tests below (>30 vars each, so both
/// route through the full spec dispatch rather than the tiny minfill path).
fn two_chains() -> CnfFormula {
    chain_components(&[35, 35])
}

fn build_split_with_spec(formula: &CnfFormula, spec: &str) -> VtreeBuild {
    let cfg = RunConfig {
        vtree_spec: spec.to_string(),
        components: ComponentPolicy::Split,
        ..Default::default()
    };
    build_vtree(formula, &cfg, &SelectionCtx::plain()).expect("the vtree must build")
}

fn build_projected_portfolio(formula: &CnfFormula, outer_mask: &ShowMask) -> VtreeBuild {
    let parsed = parse_vtree_spec("portfolio").expect("the spec must parse");
    build_vtree_split(
        BuildRequest {
            formula,
            spec: &parsed,
            ctx: &SelectionCtx::projected(std::rc::Rc::new(outer_mask.clone())),
            limits: &BuildLimits::default(),
            part: Part::Whole,
        },
        ComponentPolicy::Split,
        None,
    )
    .expect("the vtree must build")
}

/// Regression: on a multi-component projected instance, each component's
/// show-aware vtree selection must read the OUTER show mask remapped into
/// that component's LOCAL var space — not the outer mask indexed by local
/// var id (which aliases arbitrary wrong variables). Constructs two >30-var
/// components whose local↔outer maps disagree on show-ness (local index i is
/// show for component A but the corresponding outer var of component B is
/// not) and asserts each component installs its own correctly-remapped mask.
/// Fails on unfixed `build_vtree` (no per-component scope → nothing recorded).
#[test]
fn projected_show_mask_remapped_per_component() {
    let formula = two_chains();

    // OUTER show mask: only outer vars {1,2,3} are show.
    let outer_mask = ShowSet::<Reduced>::from_vars([
        VarId::from_dimacs(1),
        VarId::from_dimacs(2),
        VarId::from_dimacs(3),
    ])
    .mask(70);

    let build = build_projected_portfolio(&formula, &outer_mask);
    let recorded = component_show_masks(&build, &formula, &outer_mask);

    assert!(
        build.components.is_some(),
        "expected a multi-component split"
    );
    assert_eq!(
        recorded.len(),
        2,
        "both >30-var components must install a per-component show scope"
    );

    // Components sort by (clause count, min var): A (min var 1) then B (36).
    // Component A: local i → outer i → show iff i in {1,2,3}.
    let expect_a = ShowSet::<Local>::from_vars([
        VarId::from_dimacs(1),
        VarId::from_dimacs(2),
        VarId::from_dimacs(3),
    ])
    .mask(35);
    assert_eq!(recorded[0], expect_a, "component A show set mis-remapped");

    // Component B: local i → outer 35+i → NEVER show.
    let expect_b = ShowSet::<Local>::empty().mask(35);
    assert_eq!(
        recorded[1], expect_b,
        "component B must see an all-hidden local show set, not aliased outer {{1,2,3}}"
    );
}

/// Within one `build_vtree`, two structurally-identical components (same
/// local CNF, same — here absent — show mask) build the vtree ONCE; the
/// second reuses the cached component-local structure. Deterministic spec
/// (`minfill`) so reuse is transparent.
#[test]
fn identical_components_build_their_vtree_once() {
    let formula = two_chains();

    let build = build_minfill(&formula, &SelectionCtx::plain());

    let comp = build.components.as_ref().expect("a multi-component split");
    assert_eq!(comp.len(), 2, "expected exactly two components");
    assert_eq!(
        build.cached_components, 1,
        "the second identical component must reuse the cached vtree (build once for the pair)"
    );
}

/// The cache's pitfall: identical clause structure but DIFFERENT component-local show
/// masks must NOT share a cache entry — the show scope changes portfolio's
/// selection, so each component must build independently.
#[test]
fn different_show_masks_do_not_share_a_cache_entry() {
    let formula = two_chains();

    // Only component A (outer vars 1..=35) has a show var; component B none.
    let outer_mask = ShowSet::<Reduced>::from_vars([VarId::from_dimacs(1)]).mask(70);

    let build = build_projected_portfolio(&formula, &outer_mask);
    let masks = component_show_masks(&build, &formula, &outer_mask);

    assert!(
        build.components.is_some(),
        "expected a multi-component split"
    );
    assert_eq!(
        build.cached_components, 0,
        "components with different local show masks must not share a cache entry"
    );
    assert_eq!(masks.len(), 2, "both components must have their own scope");
    assert_ne!(
        masks[0], masks[1],
        "the two components' show scopes are what keeps them out of one cache entry",
    );
}

/// The per-component descriptors must state a numbering a consumer can
/// actually follow: `local_to_outer` is dense (one entry per LOCAL var, in
/// the component vtree's leaf space), strictly increasing (extraction sorts),
/// and the components partition the clause list with no overlap.
#[test]
fn component_descriptors_state_a_consistent_numbering() {
    let formula = two_chains();
    let built = build_split_with_spec(&formula, "minfill-primal");
    let full = built.vtree;
    let comps = built.components.expect("expected a multi-component split");

    let mut seen_clauses = vec![false; formula.clauses().len()];
    let mut seen_outer = vec![false; formula.num_vars() as usize];
    for cv in &comps {
        assert_eq!(
            cv.vtree.num_leaves() as usize,
            cv.local_to_outer.len(),
            "one vtree leaf per LOCAL variable"
        );
        assert!(
            cv.local_to_outer
                .windows(2)
                .all(|w| w[0].get() < w[1].get()),
            "local_to_outer must be strictly increasing in the outer space"
        );
        for &ci in &cv.clause_indices {
            assert!(!seen_clauses[ci], "clause {ci} claimed by two components");
            seen_clauses[ci] = true;
        }
        for &outer in &cv.local_to_outer {
            assert!(
                !seen_outer[outer.idx()],
                "outer var {outer:?} claimed by two components"
            );
            seen_outer[outer.idx()] = true;
        }
    }
    assert!(
        seen_clauses.iter().all(|&b| b),
        "components must cover every clause"
    );
    assert_eq!(
        full.num_leaves(),
        formula.num_vars(),
        "graft covers the outer space"
    );
}

/// A formula with nothing to split still reports one selection and one
/// candidate set: the two lists carry one entry per vtree BUILT, whether or not
/// the build was per-component, so a consumer reads `components` to learn the
/// shape and never the lengths.
#[test]
fn a_single_component_formula_reports_no_split_but_one_selection() {
    let formula = chain_components(&[40]);
    let built = build_split_with_spec(&formula, "minfill-primal");
    assert!(
        built.components.is_none(),
        "a formula that does not split reports no components"
    );
    assert_eq!(built.selections.len(), 1, "one vtree built, one selection");
    assert_eq!(
        built.candidate_sets.len(),
        1,
        "one vtree built, one candidate set"
    );
    assert_eq!(built.vtree.num_leaves(), formula.num_vars());
}

/// Construction telemetry is part of every public build result: simple
/// constructions, a whole-formula portfolio, and a component graft all take
/// their value from the same entry clock. No elapsed magnitude is contractual.
#[test]
fn construction_time_is_present_on_simple_portfolio_and_component_results() {
    let simple_formula = chain_components(&[9]);
    for spec in ["linear", "portfolio"] {
        let config = RunConfig {
            vtree_spec: spec.to_string(),
            ..RunConfig::default()
        };
        let built = build_vtree(&simple_formula, &config, &SelectionCtx::plain())
            .unwrap_or_else(|e| panic!("{spec} must build: {e}"));
        let _: u64 = built.construction_ms;
    }

    let split_formula = chain_components(&[5, 6]);
    let split = build_split_with_spec(&split_formula, "portfolio");
    assert!(split.components.is_some());
    let _: u64 = split.construction_ms;
}

/// A variable no clause names belongs to no component, so the graft is the only
/// place it can get its leaf. Dropped there, the vtree would not span the
/// variable space the formula declares.
#[test]
fn a_variable_no_clause_names_still_gets_exactly_one_leaf() {
    let narrow = two_chains();
    let formula = CnfFormula::from_parts(narrow.num_vars() + 1, narrow.into_clauses());
    let free = VarId::new(formula.num_vars()).unwrap();

    let built = build_split_with_spec(&formula, "minfill-primal");
    let comps = built
        .components
        .as_ref()
        .expect("expected a multi-component split");
    assert!(
        comps.iter().all(|c| !c.local_to_outer.contains(&free)),
        "a variable no clause names joins no component",
    );

    assert_covers_all_vars(&built.vtree, formula.num_vars(), "the graft");
}

/// The tiny-component construction takes no deadline at all, so a build that
/// starts with none left still produces a vtree, and by the min-fill shortcut
/// rather than by the portfolio's fallback.
#[test]
fn a_tiny_component_builds_even_with_no_budget_left() {
    let formula = chain_components(&[5, 6]);
    let cfg = RunConfig {
        deadline: Some(std::time::Instant::now() - std::time::Duration::from_secs(1)),
        vtree_spec: "portfolio".to_string(),
        components: ComponentPolicy::Split,
        ..Default::default()
    };
    let built = build_vtree(&formula, &cfg, &SelectionCtx::plain())
        .expect("a component small enough to skip the portfolio has no deadline to be past");
    assert_eq!(
        built.components.as_ref().map(Vec::len),
        Some(2),
        "two independent chains are two components",
    );
    for sel in &built.selections {
        assert_eq!(
            sel.winning_spec.as_deref(),
            Some("minfill-primal"),
            "a component under the threshold is built by min-fill, whatever was asked for",
        );
    }
}

/// The construction budget at the layer a caller actually uses: a build handed
/// a deadline that has ALREADY passed still returns a vtree, on the
/// single-component path and on the split alike. The portfolio builds a
/// min-fill tree instead of failing, so a spent budget costs the caller the
/// catalog rather than the tree.
///
/// The single chain can be small, because the deadline is spent before
/// construction starts and nothing about the formula's shape is ever reached.
/// The pair has to be over 32 variables each: at or under the tiny threshold a
/// component takes the min-fill shortcut, which never consults the deadline and
/// so would not exercise this at all. The two differ in size so that neither is
/// served from the identical-component cache — both are constructed, which is
/// what makes the count below the number of attempts taken. The deadline is one
/// absolute budget shared across the split, so both start past it.
#[test]
fn an_expired_vtree_deadline_still_builds_a_vtree() {
    // An already-gone run deadline: the construction deadline the entry point
    // derives from it is gone too.
    let expired = RunConfig {
        deadline: Some(std::time::Instant::now() - std::time::Duration::from_secs(1)),
        ..RunConfig::default()
    };

    let formula = chain_components(&[9]);
    let built = build_vtree(&formula, &expired, &SelectionCtx::plain())
        .expect("a spent deadline must still hand back a vtree");
    assert_covers_all_vars(
        &built.vtree,
        formula.num_vars(),
        "the single-component build",
    );
    assert!(
        !built.limits.skipped.is_empty(),
        "the catalog entries must be reported as never started",
    );

    let two = chain_components(&[32, 33]);
    let grafted = build_vtree(&two, &expired, &SelectionCtx::plain())
        .expect("a spent deadline must still hand back a grafted vtree");
    assert_covers_all_vars(&grafted.vtree, two.num_vars(), "the graft");
    assert_eq!(
        grafted.components.as_ref().map(Vec::len),
        Some(2),
        "two independent chains are two components",
    );
    assert_eq!(
        grafted.limits.truncated_builds, 2,
        "each component's build takes its own attempt and leaves the rest of the catalog unstarted",
    );
}

/// The threshold is inclusive: a component of exactly that many variables takes
/// the shortcut, one variable more is built by the spec the caller typed.
#[test]
fn a_component_at_the_tiny_threshold_takes_the_shortcut_and_one_past_it_does_not() {
    for (size, built_by) in [(30u32, "minfill-primal"), (31, "hypergraph-bisect")] {
        let formula = chain_components(&[size, size]);
        let built = build_split_with_spec(&formula, "hypergraph-bisect");
        assert_eq!(
            built.selections.len(),
            2,
            "two {size}-variable chains are two components",
        );
        for sel in &built.selections {
            assert_eq!(
                sel.winning_spec.as_deref(),
                Some(built_by),
                "a component of {size} variables must be built by {built_by}",
            );
        }
    }
}

// ── The deterministic construction budget ────────────────────────────────────

/// The property the budget exists for: two constructions over the same formula
/// at the same unit budget do the same work, consider the same candidates and
/// select the same vtree.
///
/// Nothing asserted here is a duration, so nothing here depends on how fast or
/// how loaded the machine is — which is the whole claim. A wall-clock budget
/// cannot promise it: which candidates a loaded machine gets through is what
/// decides the tree.
#[test]
fn a_deterministic_budget_keeps_explicit_bounded_polishing_reproducible() {
    let formula = two_chains();
    let config = RunConfig {
        construction_budget: crate::config::ConstructionBudget::for_wall_ms(2_000),
        ..Default::default()
    };
    let mut selection = SelectionCtx::plain();
    selection.goatd.polishing = crate::decompose::GoatdPolishing::adaptive(8, 128)
        .with_work_limit(100)
        .unwrap();

    let runs: Vec<(u64, VtreeBuild)> = (0..3)
        .map(|_| {
            let before = crate::decompose::meter::units_spent();
            let built = build_vtree(&formula, &config, &selection).expect("the fixture builds");
            (crate::decompose::meter::units_spent() - before, built)
        })
        .collect();

    let (first_units, first) = &runs[0];
    for (i, (units, built)) in runs.iter().enumerate().skip(1) {
        assert_eq!(
            units, first_units,
            "run {i} charged a different amount of work"
        );
        assert!(
            built.vtree.same_tree(&first.vtree),
            "run {i} selected a different vtree",
        );
        let won: Vec<_> = built.selections.iter().map(|s| &s.winning_spec).collect();
        let won_first: Vec<_> = first.selections.iter().map(|s| &s.winning_spec).collect();
        assert_eq!(won, won_first, "run {i} selected a different construction");
    }
    assert!(
        *first_units > 0,
        "a construction that charged nothing is not being metered at all",
    );
}

/// The work a construction does is a function of its formula and its budget
/// and of nothing else — in particular not of what this process built before
/// it. A construction that inherited state from an earlier one would be
/// reproducible only in a process that had run the same things in the same
/// order, which is not reproducible at all.
#[test]
fn a_construction_carries_nothing_over_from_the_one_before_it() {
    let formula = two_chains();
    let spend = |ms: u64| {
        let config = RunConfig {
            construction_budget: crate::config::ConstructionBudget::for_wall_ms(ms),
            ..Default::default()
        };
        let before = crate::decompose::meter::units_spent();
        build_vtree(&formula, &config, &SelectionCtx::plain()).expect("the fixture builds");
        crate::decompose::meter::units_spent() - before
    };
    let first = spend(2_000);
    // A build at a different budget in between, so anything a construction
    // leaves behind for the next one has a different value to leave.
    spend(50);
    assert_eq!(
        spend(2_000),
        first,
        "the same construction charged differently after an unrelated build",
    );
}

/// What the wall bounds did is a property of the BUILDS, so a build that walked
/// its whole catalog says so — and says how long it took, which is the number a
/// caller reading a result file cannot otherwise recover.
#[test]
fn a_build_that_walked_its_whole_catalog_reports_no_truncation() {
    let build = build_vtree(
        &crate::tests::common::wide_component(),
        &RunConfig::default(),
        &SelectionCtx::plain(),
    )
    .expect("the fixture builds");
    assert_eq!(build.limits.complete_builds, 1);
    assert_eq!(build.limits.truncated_builds, 0);
    assert!(
        build.limits.skipped.is_empty(),
        "nothing was skipped: {:?}",
        build.limits.skipped,
    );
}

/// A component that took its vtree out of the cache was not constructed, and
/// counting it would report construction time nobody spent. Two identical
/// components, one build.
#[test]
fn the_wall_report_counts_the_components_that_were_actually_built() {
    let build = build_vtree(&two_chains(), &RunConfig::default(), &SelectionCtx::plain())
        .expect("the fixture builds");
    assert_eq!(
        build.components.as_ref().map(|c| c.len()),
        Some(2),
        "the fixture must split, or there is no reuse to report on",
    );
    assert_eq!(
        build.limits.complete_builds, 1,
        "the second component reused the first one's vtree, which spends no \
         construction wall",
    );
    assert_eq!(build.limits.truncated_builds, 0);
}

/// The per-component reports add up into one report for the construction, which
/// is what makes the returned counts answer "what did this build do" rather
/// than "what did its last component do".
#[test]
fn the_reports_of_several_builds_add_up_into_one() {
    use crate::decompose::BuildLimitsReport;
    let mut whole = BuildLimitsReport::default();
    whole.absorb(BuildLimitsReport {
        truncated_builds: 1,
        complete_builds: 0,
        spent_ms: 700,
        skipped: vec!["goatd-incidence".to_string()],
        backstop_reached: true,
    });
    whole.absorb(BuildLimitsReport {
        truncated_builds: 0,
        complete_builds: 2,
        spent_ms: 40,
        skipped: Vec::new(),
        backstop_reached: false,
    });
    assert_eq!(
        whole,
        BuildLimitsReport {
            truncated_builds: 1,
            complete_builds: 2,
            spent_ms: 740,
            skipped: vec!["goatd-incidence".to_string()],
            backstop_reached: true,
        },
    );
}

#[test]
fn invalid_goatd_candidate_counts_are_rejected_before_construction() {
    let formula = chain_components(&[35]);
    let config = RunConfig {
        components: ComponentPolicy::Whole,
        ..RunConfig::default()
    };
    for candidates in [0, 9, u32::MAX] {
        let mut selection = SelectionCtx::plain();
        selection.goatd.candidates = candidates;
        let err = build_vtree(&formula, &config, &selection)
            .expect_err("invalid candidate count must be rejected");
        assert!(matches!(err, VitriError::Config { .. }));
        assert!(err.to_string().contains("goatd.candidates"));
    }
}

/// One component per entry of `sizes`, of that many variables, every variable
/// in a binary clause with each of the next five of its component: five
/// clauses per variable.
fn dense_components(sizes: &[u32]) -> CnfFormula {
    let mut clauses = Vec::new();
    let mut start = 1;
    for &per in sizes {
        for a in start..start + per {
            for k in 1..=5 {
                let b = start + (a - start + k) % per;
                clauses.push(crate::cnf::Clause::new(vec![
                    crate::tests::common::lit(a, true),
                    crate::tests::common::lit(b, false),
                ]));
            }
        }
        start += per;
    }
    CnfFormula::new(sizes.iter().sum(), clauses)
        .expect("the fixture names no variable outside its space")
}

/// Two components of 500 variables each: five clauses per variable over a
/// thousand variables, just past the size and density at which a split
/// function-preserving formula is built with `force`.
fn two_dense_components() -> CnfFormula {
    dense_components(&[500, 500])
}

/// The spec each component of `built` was built with.
fn component_specs(built: &VtreeBuild) -> Vec<Option<String>> {
    built
        .selections
        .iter()
        .map(|s| s.winning_spec.clone())
        .collect()
}

fn build_split_portfolio(formula: &CnfFormula, preserves_function: bool) -> VtreeBuild {
    let config = RunConfig {
        vtree_spec: "portfolio".to_string(),
        components: ComponentPolicy::Split,
        budget_ms: Some(2_000),
        ..RunConfig::default()
    };
    let ctx = SelectionCtx {
        preserves_function,
        ..SelectionCtx::plain()
    };
    build_vtree(formula, &config, &ctx).expect("the vtree must build")
}

fn assert_keeps_portfolio(built: &VtreeBuild, why: &str) {
    let specs = component_specs(built);
    assert!(
        specs.iter().all(|spec| spec.as_deref() != Some("force")),
        "{why}: {specs:?}",
    );
}

#[test]
fn a_large_clause_dense_function_preserving_split_builds_force_on_every_component() {
    let formula = two_dense_components();
    let built = build_split_portfolio(&formula, true);
    assert_eq!(built.components.as_ref().map(Vec::len), Some(2));
    assert_eq!(
        component_specs(&built),
        vec![Some("force".to_string()); 2],
        "every component of a large, clause-dense function-preserving split is built with force",
    );
    assert_covers_all_vars(&built.vtree, formula.num_vars(), "force on every component");

    let counting = build_split_portfolio(&formula, false);
    assert_keeps_portfolio(
        &counting,
        "a formula not known to preserve the function keeps the portfolio",
    );
}

/// The same size and density, split into one component that holds nearly
/// every variable and one small one: no component of it is built with `force`.
#[test]
fn a_function_preserving_split_with_one_dominant_component_keeps_the_portfolio() {
    let formula = dense_components(&[990, 10]);
    let built = build_split_portfolio(&formula, true);
    assert_eq!(built.components.as_ref().map(Vec::len), Some(2));
    assert_keeps_portfolio(
        &built,
        "a split one component dominates is built by the portfolio",
    );
}

#[test]
fn a_function_preserving_formula_short_of_the_size_keeps_the_portfolio() {
    // The same density over one variable fewer than the size the rule needs:
    // drop the last variable's clauses and the variable itself.
    let full = two_dense_components();
    let n = full.num_vars() - 1;
    let clauses = full
        .into_clauses()
        .into_iter()
        .filter(|c| c.literals.iter().all(|l| l.var.get() <= n))
        .collect();
    let formula = CnfFormula::new(n, clauses).expect("the clauses kept name only kept variables");
    let built = build_split_portfolio(&formula, true);
    assert_keeps_portfolio(
        &built,
        "below the size the portfolio builds every component",
    );
}

/// Variables per component in the renamed-copy fixtures: past the tiny
/// threshold, so the requested spec rather than minfill-by-shortcut runs.
const COPY_VARS: usize = 40;

/// The base component's clauses over local variables `0..COPY_VARS`: a chain
/// with chords and a few mixed-sign triples, so no two variables are alike.
fn base_component() -> Vec<Vec<(usize, bool)>> {
    let mut clauses: Vec<Vec<(usize, bool)>> = Vec::new();
    for a in 0..COPY_VARS - 1 {
        clauses.push(vec![(a, true), (a + 1, false)]);
    }
    for a in (0..COPY_VARS - 7).step_by(3) {
        clauses.push(vec![(a, false), (a + 7, true)]);
    }
    for a in (0..COPY_VARS - 11).step_by(5) {
        clauses.push(vec![(a, true), (a + 4, true), (a + 11, false)]);
    }
    clauses
}

/// Where the permuted copy puts base variable `v`.
fn permuted(v: usize) -> usize {
    (7 * v + 3) % COPY_VARS
}

/// Two components in one formula: the base one on variables `1..=COPY_VARS`
/// and a copy on the next block with its variables permuted, its clauses
/// reversed and its literals reversed.
fn component_and_permuted_copy() -> CnfFormula {
    let lit =
        |block: usize, v: usize, p: bool| Literal::new(VarId::from_idx(block * COPY_VARS + v), p);
    let base = base_component();
    let mut clauses: Vec<Clause> = base
        .iter()
        .map(|c| Clause::new(c.iter().map(|&(v, p)| lit(0, v, p)).collect()))
        .collect();
    clauses.extend(base.iter().rev().map(|c| {
        Clause::new(
            c.iter()
                .rev()
                .map(|&(v, p)| lit(1, permuted(v), p))
                .collect(),
        )
    }));
    CnfFormula::new(2 * COPY_VARS as u32, clauses).expect("both blocks are inside the space")
}

/// A vtree as nested text with each leaf spelled by `name`.
fn shape(
    vtree: &crate::vtree::Vtree,
    at: crate::vtree::VtreeIdx,
    name: &dyn Fn(VarId) -> usize,
) -> String {
    match vtree.node(at) {
        VtreeNode::Leaf { var, .. } => name(*var).to_string(),
        VtreeNode::Internal { .. } => {
            let (l, r) = vtree.children(at);
            format!("({} {})", shape(vtree, l, name), shape(vtree, r, name))
        }
    }
}

fn build_minfill(formula: &CnfFormula, ctx: &SelectionCtx) -> VtreeBuild {
    let parsed = parse_vtree_spec("minfill-primal").expect("the spec must parse");
    build_vtree_split(
        BuildRequest {
            formula,
            spec: &parsed,
            ctx,
            limits: &BuildLimits::default(),
            part: Part::Whole,
        },
        ComponentPolicy::Split,
        None,
    )
    .expect("the vtree must build")
}

/// Names a component's local variable by the BASE variable it stands for, so
/// the two components' trees can be compared as one shape.
fn base_names(build: &VtreeBuild) -> Vec<String> {
    let comps = build.components.as_ref().expect("a multi-component split");
    comps
        .iter()
        .map(|cv| {
            let base_of = |local: VarId| {
                let outer = cv.local_to_outer[local.idx()].idx();
                if outer < COPY_VARS {
                    outer
                } else {
                    (0..COPY_VARS)
                        .find(|&v| permuted(v) == outer - COPY_VARS)
                        .expect("the copy block is a permutation")
                }
            };
            shape(&cv.vtree, cv.vtree.root(), &base_of)
        })
        .collect()
}

#[test]
fn a_renamed_copy_of_a_component_is_served_from_the_cache() {
    let formula = component_and_permuted_copy();
    let build = build_minfill(&formula, &SelectionCtx::plain());

    assert_eq!(
        build.cached_components, 1,
        "a component that is another's copy under a variable renaming must reuse its vtree"
    );
    let comps = build.components.as_ref().expect("a multi-component split");
    for cv in comps {
        assert_eq!(
            cv.vtree.num_leaves() as usize,
            COPY_VARS,
            "each component's vtree has one leaf per variable of its own"
        );
        assert_covers_all_vars(&cv.vtree, COPY_VARS as u32, "a component vtree");
    }
    let shapes = base_names(&build);
    assert_eq!(
        shapes[0], shapes[1],
        "the served vtree is the built one with its leaves renamed"
    );
}

fn build_renamed_copy_projected(first_base: usize, second_base: usize) -> VtreeBuild {
    let formula = component_and_permuted_copy();
    let outer = ShowSet::<Reduced>::from_vars([
        VarId::from_idx(first_base),
        VarId::from_idx(COPY_VARS + permuted(second_base)),
    ])
    .mask(2 * COPY_VARS as u32);
    build_minfill(&formula, &SelectionCtx::projected(std::rc::Rc::new(outer)))
}

#[test]
fn renamed_copies_whose_show_variables_correspond_share_an_entry() {
    // Base variable 5 in the first block, its image in the second.
    assert_eq!(build_renamed_copy_projected(5, 5).cached_components, 1);
}

#[test]
fn renamed_copies_whose_show_variables_differ_after_relabelling_do_not_share_an_entry() {
    // Base variable 5 in the first block, but the image of base variable 6 in
    // the second: the masks have the same size and are different shapes.
    assert_eq!(build_renamed_copy_projected(5, 6).cached_components, 0);
}

/// Two chains of implications, each `i → i+1`, as separate components: every
/// component has implied binary clauses for the pass to find.
fn two_implication_chains() -> CnfFormula {
    let imp = |a: i32, b: i32| Clause::new(vec![Literal::from(-a), Literal::from(b)]);
    let mut clauses: Vec<Clause> = (1..8).map(|i| imp(i, i + 1)).collect();
    clauses.extend((11..18).map(|i| imp(i, i + 1)));
    CnfFormula::new(18, clauses).expect("valid clauses")
}

#[test]
fn with_the_implicate_allowance_unset_no_component_gets_a_clause() {
    let formula = two_implication_chains();
    let build = build_vtree(&formula, &RunConfig::default(), &SelectionCtx::plain())
        .expect("the build succeeds");
    assert_eq!(build.implied_clauses.len(), build.selections.len());
    assert!(build.implied_clauses.iter().all(Vec::is_empty));
}

#[test]
fn implied_clauses_on_a_finished_build_are_the_ones_the_build_finds() {
    let formula = two_implication_chains();
    let config = RunConfig {
        implicates_ms: Some(10_000),
        ..RunConfig::default()
    };
    let bare = build_vtree(&formula, &RunConfig::default(), &SelectionCtx::plain())
        .expect("the build succeeds");
    let with = build_vtree(&formula, &config, &SelectionCtx::plain()).expect("the build succeeds");
    assert_eq!(
        implied_clauses(&formula, &bare, &config),
        with.implied_clauses
    );
    assert!(
        implied_clauses(&formula, &bare, &RunConfig::default())
            .iter()
            .all(Vec::is_empty)
    );
}

/// A 3-CNF over `n` variables with `m` clauses and a planted model, each
/// clause drawn from a window of `width` consecutive variables.
fn windowed(seed: u64, n: usize, m: usize, width: usize) -> CnfFormula {
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};
    let mut rng = StdRng::seed_from_u64(seed);
    let truth: Vec<bool> = (0..n).map(|_| rng.random()).collect();
    let mut text = format!("p cnf {n} {m}\n");
    for _ in 0..m {
        loop {
            let start = rng.random_range(0..n - width);
            let lits: Vec<i32> = (0..3)
                .map(|_| {
                    let v = (start + rng.random_range(0..width)) as i32 + 1;
                    if rng.random() { v } else { -v }
                })
                .collect();
            if lits
                .iter()
                .any(|&l| truth[l.unsigned_abs() as usize - 1] == (l > 0))
            {
                for l in lits {
                    text.push_str(&format!("{l} "));
                }
                text.push_str("0\n");
                break;
            }
        }
    }
    CnfFormula::from_dimacs(std::io::Cursor::new(text))
        .unwrap()
        .0
}

#[test]
fn the_build_names_the_learned_tree_where_it_is_taken() {
    let config = RunConfig {
        budget_ms: Some(60_000),
        model_order_percent: Some(50),
        ..RunConfig::default()
    };
    for seed in [0, 1] {
        let formula = windowed(seed, 120, 400, 20);
        let built =
            build_vtree(&formula, &config, &SelectionCtx::plain()).expect("the vtree must build");
        let winner = built.selections[0].winning_spec.clone();
        assert!(built.learned_ms.is_some(), "seed {seed}");
        if winner.as_deref() == Some("model-order") {
            assert_eq!(built.selections[0].scores, None, "seed {seed}");
        }
        if seed == 0 {
            assert_eq!(
                winner.as_deref(),
                Some("model-order"),
                "the learned tree is taken on this formula"
            );
        }
    }
}

#[test]
fn each_implied_clause_holds_in_every_model_of_its_component() {
    let formula = two_implication_chains();
    let config = RunConfig {
        implicates_ms: Some(10_000),
        ..RunConfig::default()
    };
    let build = build_vtree(&formula, &config, &SelectionCtx::plain()).expect("the build succeeds");
    let comps = build.components.as_ref().expect("two components");
    assert_eq!(build.implied_clauses.len(), comps.len());
    for (cv, implied) in comps.iter().zip(&build.implied_clauses) {
        let local = local_view(&formula, &cv.clause_indices, None).formula;
        for c in implied {
            let one = CnfFormula::new(local.num_vars(), vec![c.clone()]).expect("valid");
            for a in (0..1u64 << local.num_vars())
                .filter(|&a| crate::tests::pmc_oracle::satisfies(&local, a))
            {
                assert!(
                    crate::tests::pmc_oracle::satisfies(&one, a),
                    "{c:?} fails a model"
                );
            }
        }
    }
}

#[test]
fn build_vtree_handles_an_empty_clause_beside_nonempty_clauses() {
    let formula = CnfFormula::from_dimacs(&b"p cnf 2 2\n0\n1 2 0\n"[..])
        .expect("valid DIMACS")
        .0;
    let built = build_vtree(&formula, &RunConfig::default(), &SelectionCtx::plain())
        .expect("a refuted formula with variables still builds a whole-formula vtree");
    assert!(built.components.is_none());
    assert_eq!(built.vtree.num_leaves(), 2);
}
