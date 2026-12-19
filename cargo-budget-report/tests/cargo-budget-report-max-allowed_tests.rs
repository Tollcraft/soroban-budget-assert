//! Tests for issue #1217: pin `max_allowed` boundary and representative
//! non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::max_allowed;

#[test]
fn max_allowed_zero_baseline_boundary() {
    for tol in [0.0, compare::DEFAULT_TOLERANCE, 1.0, 10.0] {
        assert_eq!(max_allowed(0, tol), 0, "tolerance {tol}");
    }
}

#[test]
fn max_allowed_representative_non_boundary_input() {
    assert_eq!(max_allowed(1_000, 0.10), 1_100);
    assert_eq!(max_allowed(100, 0.15), 115);
    assert_eq!(max_allowed(1_000, 0.0), 1_000);
}
