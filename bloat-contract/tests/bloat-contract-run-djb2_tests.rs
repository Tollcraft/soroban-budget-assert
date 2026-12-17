//! Boundary and representative input tests for `BloatContract::run_djb2`.

use bloat_contract::{BloatContract, BloatContractClient};
use soroban_sdk::{Bytes, Env};

fn client(env: &Env) -> BloatContractClient<'_> {
    let id = env.register(BloatContract, ());
    BloatContractClient::new(env, &id)
}

#[test]
fn run_djb2_empty_bytes_returns_initial_seed() {
    let env = Env::default();
    let client = client(&env);
    let empty = Bytes::new(&env);

    // djb2 starts with seed 5381 and returns it unchanged when no bytes are processed.
    assert_eq!(client.run_djb2(&empty), 5381);
}

#[test]
fn run_djb2_non_boundary_input_matches_djb2_hash() {
    let env = Env::default();
    let client = client(&env);
    let input = Bytes::from_slice(&env, b"ab");

    // Step 1 ('a' = 97): 5381 * 33 + 97 = 177670 (0x0002_B606).
    // Step 2 ('b' = 98): 177670 * 33 + 98 = 5863208 (0x0059_7728).
    assert_eq!(client.run_djb2(&input), 0x0059_7728);
}
