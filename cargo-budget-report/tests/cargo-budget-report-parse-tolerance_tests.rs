//! Tests for issue #1216: pin `parse_tolerance` boundary and
//! representative non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::parse_tolerance;

#[test]
fn parse_tolerance_rejects_empty_string_boundary() {
    let err = parse_tolerance("");
    assert!(err.is_err(), "empty input must be rejected");
}

#[test]
fn parse_tolerance_accepts_representative_inputs() {
    let fraction = parse_tolerance("0.05").expect("fraction must parse");
    assert!((fraction.value - 0.05).abs() < 1e-9);

    let percent = parse_tolerance("15%").expect("percentage must parse");
    assert!((percent.value - 0.15).abs() < 1e-9);

    let zero = parse_tolerance("0").expect("zero must parse");
    assert!(zero.value.abs() < 1e-9);
}
