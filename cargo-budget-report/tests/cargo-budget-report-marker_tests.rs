//! Tests for issue #1229: pin `Direction::marker` boundary and representative
//! non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::Direction;

#[test]
fn marker_returns_equals_for_flat_boundary() {
    assert_eq!(Direction::Flat.marker(), "=");
}

#[test]
fn marker_returns_direction_arrows_for_non_boundary_directions() {
    assert_eq!(Direction::Up.marker(), "^");
    assert_eq!(Direction::Down.marker(), "v");
}
