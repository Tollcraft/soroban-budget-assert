//! Tests for issue #1235: pin `build_baseline` boundary and representative
//! non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::{build_baseline, function_key, Baseline, BaselineEntry, Measurement};
use std::collections::BTreeMap;

#[test]
fn build_baseline_with_empty_map_returns_empty_baseline() {
    let current = BTreeMap::new();
    let baseline = build_baseline(&current);

    assert_eq!(baseline, Baseline::default());
    assert!(baseline.entries.is_empty());
}

#[test]
fn build_baseline_maps_package_and_function_to_entry() {
    let mut functions = BTreeMap::new();
    functions.insert(
        "swap".to_string(),
        Measurement {
            cpu_instructions: 1_000,
            read_bytes: 200,
            write_bytes: 300,
        },
    );
    let mut current = BTreeMap::new();
    current.insert("amm-pool-contract".to_string(), functions);

    let baseline = build_baseline(&current);
    let key = function_key("amm-pool-contract", "swap");
    assert_eq!(
        baseline.entries.get(&key),
        Some(&BaselineEntry {
            cpu_instructions: 1_000,
            read_bytes: 200,
            write_bytes: 300,
        })
    );
    assert_eq!(baseline.entries.len(), 1);
}
