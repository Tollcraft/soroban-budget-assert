//! Boundary and representative-input tests for `DeployFailureClass::guidance`
//! in `cargo-budget-report/src/deploy_diagnostics.rs` (issue #1243).
//!
//! `cargo-budget-report` is a binary-only crate, so the module is compiled
//! into this test directly rather than through a library import.

#[path = "../src/deploy_diagnostics.rs"]
mod deploy_diagnostics;

use deploy_diagnostics::DeployFailureClass;

#[test]
fn guidance_empty_source_and_network_is_non_empty_for_every_class() {
    for class in [
        DeployFailureClass::RateLimited,
        DeployFailureClass::ServiceUnavailable,
        DeployFailureClass::NetworkUnreachable,
        DeployFailureClass::AccountUnfunded,
        DeployFailureClass::Unknown,
    ] {
        let guidance = class.guidance("", "");
        assert!(
            !guidance.is_empty(),
            "{class:?} guidance must not be blank for empty source and network: {guidance:?}"
        );
    }
}

#[test]
fn guidance_preserves_source_and_network_for_relevant_classes() {
    let source = "source-account";
    let network = "testnet-network";

    for class in [
        DeployFailureClass::RateLimited,
        DeployFailureClass::ServiceUnavailable,
        DeployFailureClass::NetworkUnreachable,
        DeployFailureClass::AccountUnfunded,
        DeployFailureClass::Unknown,
    ] {
        let guidance = class.guidance(source, network);
        assert!(
            !guidance.is_empty(),
            "{class:?} guidance must not be blank: {guidance:?}"
        );
    }

    for class in [
        DeployFailureClass::AccountUnfunded,
        DeployFailureClass::Unknown,
    ] {
        let guidance = class.guidance(source, network);
        assert!(
            guidance.contains(source),
            "{class:?} guidance must preserve the source account: {guidance}"
        );
        assert!(
            guidance.contains(network),
            "{class:?} guidance must preserve the network: {guidance}"
        );
    }
}
