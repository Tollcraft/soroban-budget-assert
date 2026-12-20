//! Tests for issue #1239: pin `wasm_hash` boundary and representative
//! non-boundary behaviour in `cargo-budget-report/src/deploy_cache.rs`.
//!
//! `wasm_hash` returns the hex SHA-256 of a compiled wasm file. The empty
//! path is the boundary input: it cannot be read and must return the
//! documented error with its read context. A representative existing wasm
//! file must hash to its exact lowercase hex digest.
//!
//! `cargo-budget-report` is a binary-only crate, so the module is compiled
//! into this test directly rather than through a library import.

#[path = "../src/deploy_cache.rs"]
mod deploy_cache;

use deploy_cache::wasm_hash;
use std::path::Path;

#[test]
fn wasm_hash_with_empty_path_returns_error() {
    let err = wasm_hash(Path::new("")).expect_err("an empty wasm path must return an error");

    assert!(
        err.to_string().contains("failed to read wasm for hashing"),
        "got: {err:#}"
    );
}

#[test]
fn wasm_hash_hashes_representative_wasm_file() {
    let dir = tempfile::tempdir().expect("failed to create tempdir");
    let wasm_path = dir.path().join("contract.wasm");
    // The 8-byte wasm binary header: magic `\0asm` and version 1.
    std::fs::write(&wasm_path, b"\0asm\x01\0\0\0").expect("failed to write the wasm fixture");

    let hash = wasm_hash(&wasm_path).expect("hashing an existing wasm file should succeed");

    assert_eq!(
        hash,
        "93a44bbb96c751218e4c00d479e4c14358122a389acca16205b1e4d0dc5f9476"
    );
}
