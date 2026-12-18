//! Tests for issue #1227: pin `MetricComparison::direction` boundary and
//! representative non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::{Direction, MetricComparison, MetricKind, Tolerance, Verdict};

fn comparison(metric: MetricKind, baseline: u64, current: u64) -> MetricComparison {
    MetricComparison {
        metric,
        baseline,
        current,
        tolerance: Tolerance::new(compare::DEFAULT_TOLERANCE),
        verdict: Verdict::Pass,
    }
}

#[test]
fn direction_returns_flat_for_unchanged_boundary() {
    for metric in [
        MetricKind::CpuInstructions,
        MetricKind::ReadBytes,
        MetricKind::WriteBytes,
    ] {
        let zero = comparison(metric, 0, 0);
        assert_eq!(zero.direction(), Direction::Flat, "metric {metric:?}");

        let equal = comparison(metric, 1_000, 1_000);
        assert_eq!(equal.direction(), Direction::Flat, "metric {metric:?}");
    }
}

#[test]
fn direction_returns_up_and_down_for_non_boundary_changes() {
    let up = comparison(MetricKind::CpuInstructions, 1_000, 1_250);
    assert_eq!(up.direction(), Direction::Up);
    assert_eq!(up.direction().marker(), "^");

    let up_from_zero = comparison(MetricKind::ReadBytes, 0, 1);
    assert_eq!(up_from_zero.direction(), Direction::Up);

    let down = comparison(MetricKind::WriteBytes, 1_000, 750);
    assert_eq!(down.direction(), Direction::Down);
    assert_eq!(down.direction().marker(), "v");

    let down_to_zero = comparison(MetricKind::CpuInstructions, 1, 0);
    assert_eq!(down_to_zero.direction(), Direction::Down);
}
