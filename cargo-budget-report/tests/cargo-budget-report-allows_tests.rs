//! Tests for issue #1215: pin `Tolerance::allows` boundary and
//! representative non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::Tolerance;

#[test]
fn allows_zero_baseline_zero_current_boundary() {
    // A zero baseline has zero ceiling, and `0 <= 0` is within tolerance.
    for tol in [0.0, compare::DEFAULT_TOLERANCE, 1.0, 10.0] {
        let t = Tolerance::new(tol);
        assert!(
            t.allows(0, 0),
            "tolerance {tol} must allow zero against a zero baseline"
        );
        assert!(
            !t.allows(0, 1),
            "tolerance {tol} must reject +1 against a zero baseline"
        );
    }
}

#[test]
fn allows_representative_non_boundary_input() {
    let t = Tolerance::new(0.10);
    assert!(t.allows(1_000, 1_100), "exact ceiling must pass");
    assert!(t.allows(1_000, 1_099), "below ceiling must pass");
    assert!(!t.allows(1_000, 1_101), "above ceiling must fail");
}
