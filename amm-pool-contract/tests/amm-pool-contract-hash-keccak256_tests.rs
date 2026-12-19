//! Boundary and non-boundary coverage for `ConstantProductPool::hash_keccak256` (issue #1176).

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::{Bytes, BytesN, Env};

const KECCAK256_EMPTY: [u8; 32] = [
    0xc5, 0xd2, 0x46, 0x01, 0x86, 0xf7, 0x23, 0x3c, 0x92, 0x7e, 0x7d, 0xb2, 0xdc, 0xc7, 0x03, 0xc0,
    0xe5, 0x00, 0xb6, 0x53, 0xca, 0x82, 0x27, 0x3b, 0x7b, 0xfa, 0xd8, 0x04, 0x5d, 0x85, 0xa4, 0x70,
];

const KECCAK256_ABC: [u8; 32] = [
    0x4e, 0x03, 0x65, 0x7a, 0xea, 0x45, 0xa9, 0x4f, 0xc7, 0xd4, 0x7b, 0xa8, 0x26, 0xc8, 0xd6, 0x67,
    0xc0, 0xd1, 0xe6, 0xe3, 0x3a, 0x64, 0xa0, 0x36, 0xec, 0x44, 0xf5, 0x8f, 0xa1, 0x2d, 0x6c, 0x45,
];

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn hash_keccak256_empty_bytes_matches_known_digest() {
    let env = Env::default();
    let client = pool_client(&env);
    let data = Bytes::new(&env);

    let digest = client.hash_keccak256(&data);

    assert_eq!(digest, BytesN::from_array(&env, &KECCAK256_EMPTY));
}

#[test]
fn hash_keccak256_non_empty_bytes_matches_known_digest() {
    let env = Env::default();
    let client = pool_client(&env);
    let data = Bytes::from_slice(&env, b"abc");

    let digest = client.hash_keccak256(&data);

    assert_eq!(digest, BytesN::from_array(&env, &KECCAK256_ABC));
}
