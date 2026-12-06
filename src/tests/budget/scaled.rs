use crate::budget::arjun_budget_ms;

#[test]
fn arjun_budget_is_a_tenth_up_to_300s_then_a_quarter_up_to_900s() {
    let table = [
        (Some(12_000), 1_200),
        (Some(120_000), 12_000),
        (Some(300_000), 30_000),
        (Some(600_000), 150_000),
        (Some(1_800_000), 450_000),
        (Some(3_600_000), 900_000),
        (Some(7_200_000), 900_000),
        (None, 900_000),
    ];
    for (hint, expected) in table {
        assert_eq!(arjun_budget_ms(hint), expected, "{hint:?}");
    }
}

#[test]
fn derived_duration_is_the_derived_policy() {
    use crate::config::ArjunBudget;
    use std::time::Duration;
    for hint in [None, Some(12_000), Some(120_000), Some(3_600_000)] {
        assert_eq!(
            ArjunBudget::derived_duration(hint),
            Duration::from_millis(arjun_budget_ms(hint))
        );
    }
}

use crate::budget::vtree_effort_scale;

#[test]
fn effort_scale_is_the_baseline_without_a_hint() {
    assert_eq!(vtree_effort_scale(None), 1.0);
}

#[test]
fn effort_scale_grows_as_the_square_root_of_the_budget() {
    // The exponent is 1/2 against a 90s baseline, so the multiplier at budget t
    // is sqrt(t / 90 000).
    for t in [120_000u64, 600_000, 1_800_000, 3_600_000, 36_000_000] {
        let scale = vtree_effort_scale(Some(t));
        assert!(
            (scale - (t as f64 / 90_000.0).sqrt()).abs() < 1e-9,
            "{t}: {scale}"
        );
    }
}

#[test]
fn effort_scale_floors_at_the_baseline() {
    // Under the baseline the multiplier would shrink construction below what it
    // was calibrated at, so it floors at 1.
    assert_eq!(vtree_effort_scale(Some(30_000)), 1.0);
    assert_eq!(vtree_effort_scale(Some(0)), 1.0);
}
