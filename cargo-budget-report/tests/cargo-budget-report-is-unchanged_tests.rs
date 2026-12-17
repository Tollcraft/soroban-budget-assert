//! Tests for issue #1226: pin `MetricComparison::is_unchanged` boundary and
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
fn is_unchanged_returns_true_when_current_equals_baseline() {
    for metric in [
        MetricKind::CpuInstructions,
        MetricKind::ReadBytes,
        MetricKind::WriteBytes,
    ] {
        let zero = comparison(metric, 0, 0);
        assert!(zero.is_unchanged(), "zero boundary for {metric:?}");

        let equal = comparison(metric, 1_000, 1_000);
        assert!(equal.is_unchanged(), "equal values for {metric:?}");

        let max = comparison(metric, u64::MAX, u64::MAX);
        assert!(max.is_unchanged(), "u64::MAX boundary for {metric:?}");
    }
}

#[test]
fn is_unchanged_returns_false_when_current_differs_from_baseline() {
    let increased = comparison(MetricKind::CpuInstructions, 1_000, 1_001);
    assert!(!increased.is_unchanged());

    let decreased = comparison(MetricKind::ReadBytes, 1_000, 999);
    assert!(!decreased.is_unchanged());

    let from_zero = comparison(MetricKind::WriteBytes, 0, 1);
    assert!(!from_zero.is_unchanged());

    let to_zero = comparison(MetricKind::CpuInstructions, 1, 0);
    assert!(!to_zero.is_unchanged());
}
