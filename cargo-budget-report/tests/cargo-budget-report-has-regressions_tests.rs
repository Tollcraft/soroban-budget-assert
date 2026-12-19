//! Tests for issue #1230: pin `FunctionComparison::has_regressions` boundary and
//! representative non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::{
    FunctionComparison, MetricComparison, MetricKind, Tolerance, Verdict, DEFAULT_TOLERANCE,
};

fn comparison(metric: MetricKind, verdict: Verdict) -> MetricComparison {
    MetricComparison {
        metric,
        baseline: 1_000,
        current: 1_250,
        tolerance: Tolerance::new(DEFAULT_TOLERANCE),
        verdict,
    }
}

fn function_comparison(metrics: Vec<MetricComparison>) -> FunctionComparison {
    FunctionComparison {
        package: "amm-pool-contract".to_string(),
        function: "do_work".to_string(),
        metrics,
    }
}

#[test]
fn has_regressions_returns_false_for_empty_metrics_boundary() {
    let empty = function_comparison(Vec::new());
    assert!(!empty.has_regressions());

    let passing = function_comparison(vec![comparison(MetricKind::CpuInstructions, Verdict::Pass)]);
    assert!(!passing.has_regressions());
}

#[test]
fn has_regressions_returns_true_when_any_metric_regresses() {
    let regressed = function_comparison(vec![comparison(
        MetricKind::CpuInstructions,
        Verdict::Regression,
    )]);
    assert!(regressed.has_regressions());

    let mixed = function_comparison(vec![
        comparison(MetricKind::ReadBytes, Verdict::Pass),
        comparison(MetricKind::WriteBytes, Verdict::Regression),
    ]);
    assert!(mixed.has_regressions());
}
