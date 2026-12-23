//! Tests for issue #1238: pin `not_a_cdylib_message` boundary and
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

use contract_exports::not_a_cdylib_message;

#[test]
fn not_a_cdylib_message_with_empty_package_still_names_cdylib() {
    let message = not_a_cdylib_message("");

    assert!(message.contains("Package ''"), "got: {message}");
    assert!(message.contains("cdylib"), "got: {message}");
}

#[test]
fn not_a_cdylib_message_with_named_package_is_actionable() {
    let message = not_a_cdylib_message("shared-types");

    assert!(message.contains("shared-types"), "got: {message}");
    assert!(message.contains("cdylib"), "got: {message}");
}
