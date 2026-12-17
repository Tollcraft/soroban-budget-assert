//! Boundary and representative input tests for `BloatContract::run_fnv1a`.

use bloat_contract::{BloatContract, BloatContractClient};
use soroban_sdk::{Bytes, Env};

fn client(env: &Env) -> BloatContractClient<'_> {
    let id = env.register(BloatContract, ());
    BloatContractClient::new(env, &id)
}

#[test]
fn run_fnv1a_empty_bytes_returns_folded_offset_basis() {
    let env = Env::default();
    let client = client(&env);
    let empty = Bytes::new(&env);

    // FNV-1a 64-bit offset basis 0xcbf29ce484222325 folded to u32 via
    // `(hash ^ (hash >> 32)) as u32` yields 0x4FD0_BFC1.
    let expected = (0xcbf2_9ce4_8422_2325_u64 ^ (0xcbf2_9ce4_8422_2325_u64 >> 32)) as u32;
    assert_eq!(expected, 0x4FD0_BFC1);
    assert_eq!(client.run_fnv1a(&empty), 0x4FD0_BFC1);
}

#[test]
fn run_fnv1a_non_boundary_input_matches_folded_64_bit_fnv1a() {
    let env = Env::default();
    let client = client(&env);
    let input = Bytes::from_slice(&env, b"123456789");

    assert_eq!(client.run_fnv1a(&input), 0x2513_9AC5);
}
