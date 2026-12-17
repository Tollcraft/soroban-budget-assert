//! Boundary and representative tests for `BloatContract::run_adler32`.

use bloat_contract::{BloatContract, BloatContractClient};
use soroban_sdk::{Bytes, Env};

fn client(env: &Env) -> BloatContractClient<'_> {
    let id = env.register(BloatContract, ());
    BloatContractClient::new(env, &id)
}

#[test]
fn run_adler32_empty_bytes_returns_initial_checksum() {
    let env = Env::default();
    let client = client(&env);
    let empty = Bytes::new(&env);

    // Per RFC 1950, Adler-32 initializes a = 1 and b = 0, so the checksum
    // of empty input is (0 << 16) | 1 == 1.
    assert_eq!(client.run_adler32(&empty), 1);
}

#[test]
fn run_adler32_non_boundary_inputs() {
    let env = Env::default();
    let client = client(&env);

    let wiki = Bytes::from_slice(&env, b"Wikipedia");
    assert_eq!(client.run_adler32(&wiki), 0x11E6_0398);

    let single = Bytes::from_slice(&env, b"a");
    assert_eq!(client.run_adler32(&single), 0x0062_0062);
}
