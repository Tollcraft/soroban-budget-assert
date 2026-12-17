//! Tests for issue #1228: pin `MetricComparison::max_allowed` boundary and
//! representative non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::{MetricComparison, MetricKind, Tolerance, Verdict};

fn comparison(metric: MetricKind, baseline: u64, tolerance: f64) -> MetricComparison {
    MetricComparison {
        metric,
        baseline,
        current: baseline,
        tolerance: Tolerance::new(tolerance),
        verdict: Verdict::Pass,
    }
}

#[test]
fn max_allowed_returns_zero_for_zero_baseline_boundary() {
    for metric in [
        MetricKind::CpuInstructions,
        MetricKind::ReadBytes,
        MetricKind::WriteBytes,
    ] {
        let default_tol = comparison(metric, 0, compare::DEFAULT_TOLERANCE);
        assert_eq!(default_tol.max_allowed(), 0, "metric {metric:?}");

        let zero_tol = comparison(metric, 0, 0.0);
        assert_eq!(zero_tol.max_allowed(), 0, "metric {metric:?}");

        let large_tol = comparison(metric, 0, 1.0);
        assert_eq!(large_tol.max_allowed(), 0, "metric {metric:?}");
    }
}

#[test]
fn max_allowed_computes_ceiling_for_nonzero_baseline_and_tolerance() {
    let ten_percent = comparison(MetricKind::CpuInstructions, 1_000, 0.10);
    assert_eq!(ten_percent.max_allowed(), 1_100);

    let fifteen_percent = comparison(MetricKind::ReadBytes, 100, 0.15);
    assert_eq!(fifteen_percent.max_allowed(), 115);

    let zero_tolerance = comparison(MetricKind::WriteBytes, 1_000, 0.0);
    assert_eq!(zero_tolerance.max_allowed(), 1_000);

    let fractional_floor = comparison(MetricKind::CpuInstructions, 105, 0.10);
    assert_eq!(fractional_floor.max_allowed(), 115);

    let saturating = comparison(MetricKind::CpuInstructions, u64::MAX, 0.10);
    assert_eq!(saturating.max_allowed(), u64::MAX);
}
