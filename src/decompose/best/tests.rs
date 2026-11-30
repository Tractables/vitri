use super::select_first_min;

/// The position `select_first_min` picks among `keys`.
fn pick(keys: &[f64]) -> Option<usize> {
    select_first_min(keys.iter().copied().enumerate(), |&(_, key)| key).map(|(at, _)| at)
}

/// A NaN key is never picked over a comparable one, wherever it stands, and
/// stands in only when no key compares.
#[test]
fn a_nan_key_is_picked_only_when_no_key_compares() {
    let nan = f64::NAN;
    assert_eq!(pick(&[nan, 2.0, 1.0]), Some(2));
    assert_eq!(pick(&[nan, 2.0, 2.0]), Some(1));
    assert_eq!(pick(&[1.0, nan, 0.5]), Some(2));
    assert_eq!(pick(&[1.0, nan]), Some(0));
    assert_eq!(pick(&[nan, nan]), Some(0));
    assert_eq!(pick(&[]), None);
}

/// In a tuple key a NaN behind a field that already decides changes nothing:
/// that field still orders the candidates.
#[test]
fn a_nan_behind_a_deciding_field_leaves_the_tuple_order_alone() {
    let pick = |keys: &[(u64, f64)]| {
        select_first_min(keys.iter().copied().enumerate(), |&(_, key)| key).map(|(at, _)| at)
    };
    assert_eq!(pick(&[(1, f64::NAN), (2, 0.0)]), Some(0));
    assert_eq!(pick(&[(2, 0.0), (1, f64::NAN)]), Some(1));
    assert_eq!(pick(&[(1, f64::NAN), (1, 0.0)]), Some(1));
}
