//! Additional classification precedence test for
//! `cargo-budget-report/src/deploy_diagnostics.rs` (issue #1244).
//!
//! `cargo-budget-report` is a binary-only crate, so the module is compiled
//! into this test directly rather than through a library import.

#[path = "../src/deploy_diagnostics.rs"]
mod deploy_diagnostics;

use deploy_diagnostics::{classify, DeployFailureClass};

#[test]
fn account_unfunded_takes_precedence_over_all_retryable_signals() {
    let text =
        "account not found: friendbot rate limit 429, connection refused, 503 service unavailable";
    assert_eq!(classify(text), DeployFailureClass::AccountUnfunded);
}
