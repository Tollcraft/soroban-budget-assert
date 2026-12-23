//! Tests for issue #1236: pin `scan_wasm_exports` boundary and representative
//! non-boundary behaviour.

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

use contract_exports::{scan_wasm_exports, ExportScan};
use std::collections::BTreeSet;

fn minimal_wasm_exporting(name: &str) -> Vec<u8> {
    let mut module = b"\0asm".to_vec();
    module.extend_from_slice(&1u32.to_le_bytes());

    // Type section: one `() -> ()` type.
    section(&mut module, 1, &[0x01, 0x60, 0x00, 0x00]);
    // Function section: one function of type 0.
    section(&mut module, 3, &[0x01, 0x00]);
    // Export section: one function export pointing at function 0.
    let mut export = vec![0x01, name.len() as u8];
    export.extend_from_slice(name.as_bytes());
    export.extend_from_slice(&[0x00, 0x00]);
    section(&mut module, 7, &export);
    // Code section: one empty function body (just `end`).
    section(&mut module, 10, &[0x01, 0x02, 0x00, 0x0b]);

    module
}

fn section(module: &mut Vec<u8>, id: u8, body: &[u8]) {
    module.push(id);
    module.push(body.len() as u8);
    module.extend_from_slice(body);
}

#[test]
fn scan_wasm_exports_with_empty_input_returns_error() {
    assert!(
        scan_wasm_exports(&[]).is_err(),
        "an empty slice is not a valid WASM module"
    );
}

#[test]
fn scan_wasm_exports_finds_contract_function_export() {
    let wasm = minimal_wasm_exporting("swap");
    let scan = scan_wasm_exports(&wasm).expect("the synthesized WASM must parse");
    let expected = ExportScan::Functions(BTreeSet::from(["swap".to_string()]));

    assert_eq!(scan, expected);
}
