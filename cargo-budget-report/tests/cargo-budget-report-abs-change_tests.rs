//! Tests for issue #1224: pin `MetricComparison::abs_change` boundary and
//! representative non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::{MetricComparison, MetricKind, Tolerance, Verdict};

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
fn abs_change_returns_zero_when_current_equals_baseline() {
    for metric in [
        MetricKind::CpuInstructions,
        MetricKind::ReadBytes,
        MetricKind::WriteBytes,
    ] {
        let zero = comparison(metric, 0, 0);
        assert_eq!(zero.abs_change(), 0, "metric {metric:?}");

        let equal = comparison(metric, 1_000, 1_000);
        assert_eq!(equal.abs_change(), 0, "metric {metric:?}");
    }
}

#[test]
fn abs_change_returns_signed_delta_for_changed_values() {
    let increased = comparison(MetricKind::CpuInstructions, 1_000, 1_250);
    assert_eq!(increased.abs_change(), 250);

    let decreased = comparison(MetricKind::ReadBytes, 1_000, 750);
    assert_eq!(decreased.abs_change(), -250);

    let from_zero = comparison(MetricKind::WriteBytes, 0, 4_096);
    assert_eq!(from_zero.abs_change(), 4_096);
}
