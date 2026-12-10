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
