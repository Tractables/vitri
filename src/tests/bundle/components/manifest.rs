//! What a component bundle writes, and how it numbers what it writes.
//!
//! Each component is renumbered into its own local space, so the manifest
//! has to state the local-to-reduced map — and everything keyed by a
//! variable id, the show set included, has to be remapped with it.
//! Anything written per vtree, such as a picture, has to appear for every
//! vtree rather than only the first.

use super::*;

use crate::tests::common::chain_components;

/// Two independent chains plus one variable that occurs in no clause: the
/// middle run of length one contributes no clause, only its variable.
/// Component A owns reduced vars 1..=5, component B owns 7..=11, and reduced
/// var 6 is free — so LOCAL and REDUCED ids DISAGREE for component B, which
/// is exactly the case a consumer gets wrong.
fn two_chains_with_a_free_var() -> CnfFormula {
    chain_components(&[5, 1, 5])
}

/// A single-component formula still gets a manifest — one identity entry
/// pointing at the top-level files, so the consumer has one code path.
///
/// The show set travels that path too. It is the branch that has nothing to
/// remap, which is exactly why it is worth pinning: "the local set is the
/// reduced set" is true here and false one branch over, so a change that made
/// the two branches share a derivation has to keep this one an identity rather
/// than quietly reindexing it.
#[test]
fn single_component_manifest_is_the_identity() {
    let formula = CnfFormula::from_parts(
        3,
        vec![Clause::new(vec![
            Literal::new(VarId::from_dimacs(1), true),
            Literal::new(VarId::from_dimacs(2), false),
            Literal::new(VarId::from_dimacs(3), true),
        ])],
    );
    let dir = Scratch::new("single");
    let built = VtreeBuild {
        vtree: Arc::new(Vtree::balanced(formula.num_vars())),
        components: None,
        selections: vec![crate::spec::SelectionRecord::default()],
        candidate_sets: Vec::new(),
        limits: Default::default(),
        cached_components: 0,
        construction_ms: 0,
        learned_ms: None,
        implied_clauses: Vec::new(),
    };
    let ComponentFiles { manifest: m, paths } = write_components(
        dir.path(),
        &formula,
        &built,
        Some(&ShowSet::from_dimacs_ids(&[1, 3]).expect("valid ids")),
        ComponentWriteOptions::default(),
    )
    .expect("manifest must write");

    assert_eq!(m.components.len(), 1);
    let c = &m.components[0];
    assert_eq!(c.local_to_reduced_dimacs, vec![1, 2, 3]);
    assert_eq!(
        c.show_vars_local_dimacs
            .as_ref()
            .map(|s| s.as_dimacs().to_vec()),
        Some(vec![1, 3]),
        "one component means local numbering IS reduced numbering",
    );
    // ...and the entry points at the top-level file, so a consumer following the
    // manifest reads the same CNF the show set is written over.
    assert_eq!(c.cnf, crate::bundle::REDUCED_CNF_NAME);
    assert_eq!(c.vtree, crate::bundle::VTREE_NAME);
    assert!(
        paths.files.is_empty(),
        "no duplicate per-component files are written"
    );
    assert!(m.free_vars_reduced_dimacs.is_empty());
}

/// The dot option is per-VTREE, not per-component: every `.vtree` this
/// writer emits gets its picture beside it, reported in the same path list,
/// and the default emits none at all.
#[test]
fn a_dot_sits_beside_every_written_vtree() {
    let formula = two_chains_with_a_free_var();
    let cfg = RunConfig {
        vtree_spec: "minfill-primal".to_string(),
        ..Default::default()
    };
    let built = build_vtree(&formula, &cfg, &SelectionCtx::plain()).expect("the vtree must build");

    let dir = Scratch::new("dot");
    let ComponentFiles { paths, .. } = write_components(
        dir.path(),
        &formula,
        &built,
        None,
        ComponentWriteOptions { dot: true },
    )
    .expect("components must write");

    let vtrees: Vec<PathBuf> = paths
        .files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "vtree"))
        .cloned()
        .collect();
    assert_eq!(vtrees.len(), 2, "one vtree per component");
    for v in &vtrees {
        let dot = v.with_extension("dot");
        assert!(dot.exists(), "{} has no .dot beside it", v.display());
        assert!(
            paths.files.contains(&dot),
            "a written file must be reported"
        );
        let text = std::fs::read_to_string(&dot).unwrap();
        assert!(text.starts_with("graph vtree {"), "{text}");
        // Annotated against the component's own CNF, not left as bare structure.
        assert!(text.contains("c="), "{text}");
    }

    let plain_dir = Scratch::new("no-dot");
    let ComponentFiles { paths: plain, .. } = write_components(
        plain_dir.path(),
        &formula,
        &built,
        None,
        ComponentWriteOptions::default(),
    )
    .expect("components must write");
    assert!(
        !plain
            .files
            .iter()
            .any(|p| p.extension().is_some_and(|e| e == "dot")),
        "the default writes no picture",
    );
}

/// A projected instance's show set is remapped into each component's LOCAL
/// space — the same trap as `local_to_reduced_dimacs`, one level down.
#[test]
fn show_set_is_remapped_per_component() {
    let formula = two_chains_with_a_free_var();
    let cfg = RunConfig {
        vtree_spec: "minfill-primal".to_string(),
        components: ComponentPolicy::Split,
        ..Default::default()
    };
    let built = build_vtree(&formula, &cfg, &SelectionCtx::plain()).expect("the vtree must build");
    assert!(built.components.is_some(), "two chains must split");

    // REDUCED show set {1, 8, 11}: local 1 of A, and locals 2 and 5 of B.
    let dir = Scratch::new("show");
    let ComponentFiles { manifest: m, .. } = write_components(
        dir.path(),
        &formula,
        &built,
        Some(&ShowSet::from_dimacs_ids(&[1, 8, 11]).expect("valid ids")),
        ComponentWriteOptions::default(),
    )
    .expect("components must write");
    assert_eq!(
        m.components[0]
            .show_vars_local_dimacs
            .as_ref()
            .map(|s| s.as_dimacs().to_vec()),
        Some(vec![1]),
    );
    assert_eq!(
        m.components[1]
            .show_vars_local_dimacs
            .as_ref()
            .map(|s| s.as_dimacs().to_vec()),
        Some(vec![2, 5]),
    );

    // ...and it is carried into the component's own DIMACS file.
    let cnf = std::fs::read_to_string(dir.path().join(&m.components[1].cnf)).unwrap();
    assert!(
        cnf.contains("c p show 2 5 0"),
        "component CNF must carry its local show line:\n{cnf}"
    );
}

/// Two chains: the manifest has to say which reduced variable each component's
/// local variable is, and which reduced variable belongs to no component.
///
/// Component A owns reduced 1..=5 and component B reduced 7..=11, so B's local
/// ids and its reduced ids disagree, which is the case a consumer gets wrong.
/// The component CNF is written in the local space, so its largest literal has
/// to fit inside the map.
#[test]
fn a_component_states_the_local_to_reduced_numbering() {
    let formula = two_chains_with_a_free_var();
    let cfg = RunConfig {
        vtree_spec: "minfill-primal".to_string(),
        ..Default::default()
    };
    let built = build_vtree(&formula, &cfg, &SelectionCtx::plain()).expect("the vtree must build");
    assert!(built.components.is_some(), "two chains must split");

    let dir = Scratch::new("numbering");
    let ComponentFiles { manifest: m, paths } = write_components(
        dir.path(),
        &formula,
        &built,
        None,
        ComponentWriteOptions::default(),
    )
    .expect("components must write");

    assert_eq!(m.components.len(), 2);
    // Reduced var 6 (1-based) occurs in no clause.
    assert_eq!(m.free_vars_reduced_dimacs, vec![6]);

    // Components sort by (clause count, min var): A first.
    let a = &m.components[0];
    let b = &m.components[1];
    assert_eq!(a.local_to_reduced_dimacs, vec![1, 2, 3, 4, 5]);
    assert_eq!(b.local_to_reduced_dimacs, vec![7, 8, 9, 10, 11]);

    let cnf = std::fs::read_to_string(dir.path().join(&b.cnf)).unwrap();
    let (parsed, _) =
        CnfFormula::from_dimacs(std::io::Cursor::new(&cnf)).expect("component CNF parses");
    assert_eq!(parsed.num_vars() as usize, b.local_to_reduced_dimacs.len());
    let max_lit = parsed
        .clauses()
        .iter()
        .flat_map(|c| c.literals.iter())
        .map(|l| l.var.get())
        .max()
        .unwrap();
    assert!(
        max_lit as usize <= b.local_to_reduced_dimacs.len(),
        "component CNF must be renumbered into a dense local space",
    );
    assert_eq!(paths.files.len(), 4, "two files per component");
}

/// A component with implied clauses gets its `implied` file and the path in
/// its entry; one without gets neither.
#[test]
fn only_a_component_with_implied_clauses_gets_an_implied_file() {
    let formula = two_chains_with_a_free_var();
    let mut built = crate::component::build_vtree(
        &formula,
        &crate::config::RunConfig::default(),
        &crate::decompose::SelectionCtx::plain(),
    )
    .expect("the build succeeds");
    assert!(built.components.as_ref().is_some_and(|c| c.len() == 2));
    built.implied_clauses = vec![
        vec![Clause::new(vec![
            Literal::new(VarId::from_dimacs(1), false),
            Literal::new(VarId::from_dimacs(3), true),
        ])],
        Vec::new(),
    ];
    let dir = Scratch::new("implied");
    let ComponentFiles { manifest: m, .. } = write_components(
        dir.path(),
        &formula,
        &built,
        None,
        ComponentWriteOptions::default(),
    )
    .expect("manifest must write");
    assert_eq!(
        m.components[0].implied.as_deref(),
        Some("components/comp000.implied.cnf")
    );
    assert_eq!(m.components[1].implied, None);
    let text = std::fs::read_to_string(dir.path().join("components/comp000.implied.cnf"))
        .expect("the file is written");
    assert!(text.lines().any(|l| l.trim() == "-1 3 0"), "got {text}");
    assert!(!dir.path().join("components/comp001.implied.cnf").exists());
}

/// Regression: a single-component manifest pointing directly at `reduced.cnf`
/// and `vtree.vtree` must keep the identity map `1..=reduced.num_vars()`, leave
/// `free_vars_reduced_dimacs` empty, and preserve `show_vars_local_dimacs`
/// unshifted — otherwise consumers applying `2^|free| * count(entry.cnf)`
/// double-count free variables and read shifted show sets contradicting
/// `reduced.cnf`.
#[test]
fn single_component_manifest_with_free_var_keeps_identity_and_preserves_counts() {
    use crate::cnf::Mode;
    use crate::config::PreprocessStages;
    use crate::tests::common::parse;
    use crate::tests::pmc_oracle::{brute_force_mc, brute_force_pmc};

    // Plain MC: var 1 is free, clause is (2 3 0).
    let (mc_formula, mc_meta) = parse("p cnf 3 1\n2 3 0\n");
    let mc_cfg = RunConfig {
        mode: Some(Mode::Mc),
        stages: PreprocessStages {
            simplify: false,
            arjun: false,
        },
        ..Default::default()
    };
    let mc_run = crate::bundle::run(&mc_formula, &mc_meta, &mc_cfg, &SelectionCtx::plain())
        .expect("mc run succeeds");
    let mc_dir = Scratch::new("single-free-mc");
    let mc_paths = mc_run
        .write_to_dir(mc_dir.path(), ComponentWriteOptions::default())
        .expect("mc bundle writes");
    let m = &mc_paths.vtree.expect("vtree").components.manifest;
    assert_eq!(m.components.len(), 1);
    assert!(
        m.free_vars_reduced_dimacs.is_empty(),
        "single-component manifest must not strip free vars while pointing at reduced.cnf: {:?}",
        m.free_vars_reduced_dimacs,
    );
    let entry = &m.components[0];
    assert_eq!(entry.local_to_reduced_dimacs, vec![1, 2, 3]);
    let (entry_cnf, _) = parse(&std::fs::read_to_string(mc_dir.path().join(&entry.cnf)).unwrap());
    let (reduced_cnf, _) = parse(&std::fs::read_to_string(&mc_paths.bundle.reduced_cnf).unwrap());
    let composed = brute_force_mc(&entry_cnf) << m.free_vars_reduced_dimacs.len();
    assert_eq!(composed, brute_force_mc(&reduced_cnf));

    // Projected MC: var 1 is free, show set is {2, 3}, clause is (2 3 0).
    let (pmc_formula, pmc_meta) = parse("c t pmc\np cnf 3 1\nc p show 2 3 0\n2 3 0\n");
    let pmc_cfg = RunConfig {
        mode: Some(Mode::Pmc),
        stages: PreprocessStages {
            arjun: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let pmc_run = crate::bundle::run(&pmc_formula, &pmc_meta, &pmc_cfg, &SelectionCtx::plain())
        .expect("pmc run succeeds");
    let pmc_dir = Scratch::new("single-free-pmc");
    let pmc_paths = pmc_run
        .write_to_dir(pmc_dir.path(), ComponentWriteOptions::default())
        .expect("pmc bundle writes");
    let pm = &pmc_paths.vtree.expect("vtree").components.manifest;
    assert_eq!(pm.components.len(), 1);
    assert!(pm.free_vars_reduced_dimacs.is_empty());
    let pe = &pm.components[0];
    assert_eq!(pe.local_to_reduced_dimacs, vec![1, 2, 3]);
    assert_eq!(
        pe.show_vars_local_dimacs
            .as_ref()
            .map(|s| s.as_dimacs().to_vec()),
        Some(vec![2, 3]),
        "show_vars_local_dimacs must match reduced.cnf's numbering",
    );
    let (p_entry_cnf, _) = parse(&std::fs::read_to_string(pmc_dir.path().join(&pe.cnf)).unwrap());
    let (p_reduced_cnf, p_reduced_meta) =
        parse(&std::fs::read_to_string(&pmc_paths.bundle.reduced_cnf).unwrap());
    let entry_show: Vec<u32> = pe
        .show_vars_local_dimacs
        .as_ref()
        .unwrap()
        .iter_vars()
        .map(|v| v.idx() as u32)
        .collect();
    let reduced_show: Vec<u32> = p_reduced_meta
        .declared_show_vars()
        .unwrap()
        .iter_vars()
        .map(|v| v.idx() as u32)
        .collect();
    assert_eq!(
        brute_force_pmc(&p_entry_cnf, &entry_show),
        brute_force_pmc(&p_reduced_cnf, &reduced_show),
    );
}

#[test]
fn write_components_refuses_a_mismatched_build_before_writing_anything() {
    let original = two_chains_with_a_free_var();
    let built = crate::component::build_vtree(
        &original,
        &crate::config::RunConfig::default(),
        &crate::decompose::SelectionCtx::plain(),
    )
    .expect("the build succeeds");
    assert!(built.components.is_some());

    let wrong_formula = chain_components(&[3]);
    let dir = Scratch::new("mismatched-write-components");
    let target = dir.path().join("out");
    let err = write_components(
        &target,
        &wrong_formula,
        &built,
        None,
        ComponentWriteOptions::default(),
    )
    .expect_err("a build from a different formula must be refused");
    assert!(
        matches!(err, crate::error::VitriError::Mismatch { .. }),
        "expected Mismatch, got {err:?}",
    );
    assert!(
        !target.exists(),
        "a mismatched write_components call must not create files or directories",
    );
}
