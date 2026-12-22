//! Boundary test for `summarize` in
//! `cargo-budget-report/src/deploy_diagnostics.rs` (issue #1245).
//!
//! `cargo-budget-report` is a binary-only crate, so the module is compiled
//! into this test directly rather than through a library import.

#[path = "../src/deploy_diagnostics.rs"]
mod deploy_diagnostics;

use deploy_diagnostics::summarize;

#[test]
fn summarize_empty_string_is_empty() {
    assert_eq!(summarize(""), "");
}

#[test]
fn summarize_representative_input_collapses_whitespace() {
    assert_eq!(
        summarize("line one\n   line two\n\tline three"),
        "line one line two line three"
    );
}
