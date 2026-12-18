//! Boundary and representative tests for `BloatContract::run_crc32`.

use bloat_contract::{BloatContract, BloatContractClient};
use soroban_sdk::{Bytes, Env};

fn client(env: &Env) -> BloatContractClient<'_> {
    let id = env.register(BloatContract, ());
    BloatContractClient::new(env, &id)
}

#[test]
fn run_crc32_empty_bytes_returns_zero() {
    let env = Env::default();
    let client = client(&env);
    let empty = Bytes::new(&env);

    assert_eq!(client.run_crc32(&empty), 0);
}

#[test]
fn run_crc32_non_boundary_inputs() {
    let env = Env::default();
    let client = client(&env);

    let check = Bytes::from_slice(&env, b"123456789");
    assert_eq!(client.run_crc32(&check), 0xCBF4_3926);

    let hello = Bytes::from_slice(&env, b"hello");
    assert_eq!(client.run_crc32(&hello), 0x3610_A686);
}
