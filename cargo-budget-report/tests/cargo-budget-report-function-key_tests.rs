//! Tests for issue #1214: pin `function_key` boundary and representative
//! non-boundary behaviour.
//!
//! `function_key` always joins its parts with `KEY_SEPARATOR`, so the
//! empty-input boundary yields the bare separator (`"::"`), never an empty
//! string. That keeps every baseline key splittable back into its
//! `(package, function)` pair.

#[path = "../src/compare.rs"]
mod compare;

use compare::{function_key, KEY_SEPARATOR};

#[test]
fn function_key_with_empty_package_and_function_is_bare_separator() {
    let key = function_key("", "");

    assert_eq!(key, "::");
    assert_eq!(key, KEY_SEPARATOR);
    assert_eq!(key.split_once(KEY_SEPARATOR), Some(("", "")));
}

#[test]
fn function_key_joins_representative_package_and_function() {
    let key = function_key("amm-pool-contract", "swap");

    assert_eq!(key, "amm-pool-contract::swap");
    assert_eq!(
        key.split_once(KEY_SEPARATOR),
        Some(("amm-pool-contract", "swap"))
    );
}
