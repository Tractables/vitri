//! `VITRI_PORTFOLIO_SKIP`: parsing the variable, and the catalog it shrinks.

use crate::decompose::portfolio::catalog::{CATALOG, catalog_with_knobs};
use crate::decompose::portfolio::{PortfolioKnobs, parse_skip_names};

/// The default builds the whole catalog, and so does an empty variable.
#[test]
fn the_default_and_an_empty_list_leave_out_nothing() {
    assert!(PortfolioKnobs::default().skip.is_empty());
    assert_eq!(catalog_with_knobs(&[]).len(), CATALOG.len());
    assert_eq!(
        parse_skip_names("").expect("empty is allowed"),
        Vec::<&str>::new()
    );
}

#[test]
fn names_parse_in_writing_order_without_repeats() {
    let names = parse_skip_names(" force ; goatd-incidence ;; force ").expect("both are entries");
    assert_eq!(names, vec!["force", "goatd-incidence"]);
}

#[test]
fn a_name_the_catalog_does_not_have_is_refused() {
    let err = parse_skip_names("force;minfill-incidence").expect_err("not a built-in entry");
    let text = err.to_string();
    assert!(text.contains("VITRI_PORTFOLIO_SKIP"), "{text}");
    assert!(text.contains("minfill-incidence"), "{text}");
}

#[test]
fn skipping_every_entry_is_refused() {
    let all: Vec<&str> = CATALOG.iter().map(|c| c.name).collect();
    let err = parse_skip_names(&all.join(";")).expect_err("nothing left to build");
    assert!(err.to_string().contains("nothing to build"), "{err}");
}

#[test]
fn skipped_entries_leave_the_catalog_and_the_rest_keep_their_order() {
    let full: Vec<&str> = CATALOG.iter().map(|c| c.name).collect();
    let kept: Vec<&str> = catalog_with_knobs(&["force", "goatd-incidence"])
        .iter()
        .map(|c| c.name)
        .collect();
    let expected: Vec<&str> = full
        .iter()
        .copied()
        .filter(|n| *n != "force" && *n != "goatd-incidence")
        .collect();
    assert_eq!(kept, expected);
    assert_eq!(kept.len(), full.len() - 2);
}
