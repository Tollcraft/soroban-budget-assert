//! Tests for issue #1241: pin `DeployCache::get` boundary and
//! representative non-boundary behaviour.
//!
//! `cargo-budget-report` is a binary-only crate, so the module is compiled
//! into this test directly rather than through a library import.

#[path = "../src/deploy_cache.rs"]
mod deploy_cache;

use deploy_cache::DeployCache;
use std::path::Path;

/// SHA-256 of `b"hello world"`, in the lowercase hex form `wasm_hash` returns.
const WASM_SHA256: &str = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
const CONTRACT_ID: &str = "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// An unsaved cache holding one deployment of `amm-pool-contract` on
/// `testnet` by `alice`.
fn cache_with_one_entry(dir: &Path) -> DeployCache {
    let mut cache = DeployCache::load(dir);
    cache.put(
        "amm-pool-contract",
        WASM_SHA256,
        "testnet",
        "alice",
        CONTRACT_ID,
    );
    cache
}

#[test]
fn get_empty_key_boundary_behaviour_is_pinned() {
    let dir = tempfile::tempdir().expect("failed to create tempdir");

    let cold = DeployCache::load(dir.path());
    assert_eq!(cold.get("", "", ""), None);

    // Empty key parts do not match an entry whose parts are non-empty.
    let cache = cache_with_one_entry(dir.path());
    assert_eq!(cache.get("", "", ""), None);
}

#[test]
fn get_returns_contract_id_for_representative_key() {
    let dir = tempfile::tempdir().expect("failed to create tempdir");
    let cache = cache_with_one_entry(dir.path());

    assert_eq!(
        cache.get(WASM_SHA256, "testnet", "alice"),
        Some(CONTRACT_ID)
    );
}
