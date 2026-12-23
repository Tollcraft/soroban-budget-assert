//! Tests for issue #1237: pin `ExportScan::diagnostic` boundary and
//! representative non-boundary behaviour.

mod error {
    #[derive(Debug)]
    pub struct Error(String);

    pub type Result<T> = std::result::Result<T, Error>;

    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl From<wasmparser::BinaryReaderError> for Error {
        fn from(error: wasmparser::BinaryReaderError) -> Self {
            Self(error.message().to_string())
        }
    }
}

#[path = "../src/contract_exports.rs"]
mod contract_exports;

use contract_exports::ExportScan;
use std::collections::BTreeSet;

#[test]
fn diagnostic_with_empty_package_on_functions_returns_none() {
    let scan = ExportScan::Functions(BTreeSet::new());
    assert!(scan.diagnostic("").is_none());
}

#[test]
fn diagnostic_with_named_package_on_no_exports_names_the_package() {
    let scan = ExportScan::NoFunctionExports;
    let message = scan
        .diagnostic("my-contract")
        .expect("a non-Functions scan must produce a diagnostic");

    assert!(message.contains("my-contract"), "got: {message}");
    assert!(message.contains("#[contractimpl]"), "got: {message}");
}
