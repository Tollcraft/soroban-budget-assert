//! Tests for issue #1225: pin `MetricComparison::pct_change` boundary and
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
fn pct_change_returns_none_for_zero_baseline_boundary() {
    for metric in [
        MetricKind::CpuInstructions,
        MetricKind::ReadBytes,
        MetricKind::WriteBytes,
    ] {
        let zero_to_zero = comparison(metric, 0, 0);
        assert_eq!(zero_to_zero.pct_change(), None, "metric {metric:?}");

        let zero_to_nonzero = comparison(metric, 0, 1_000);
        assert_eq!(zero_to_nonzero.pct_change(), None, "metric {metric:?}");
    }
}

#[test]
fn pct_change_returns_signed_percentage_for_nonzero_baseline() {
    let increased = comparison(MetricKind::CpuInstructions, 1_000, 1_250);
    assert_eq!(increased.pct_change(), Some(25.0));

    let decreased = comparison(MetricKind::ReadBytes, 1_000, 750);
    assert_eq!(decreased.pct_change(), Some(-25.0));

    let unchanged = comparison(MetricKind::WriteBytes, 1_000, 1_000);
    assert_eq!(unchanged.pct_change(), Some(0.0));

    let dropped_to_zero = comparison(MetricKind::CpuInstructions, 500, 0);
    assert_eq!(dropped_to_zero.pct_change(), Some(-100.0));
}
