//! Boundary and non-boundary coverage for `ConstantProductPool::hash_sha256` (issue #1175).

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::{Bytes, BytesN, Env};

const SHA256_EMPTY: [u8; 32] = [
    0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9, 0x24,
    0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55,
];

const SHA256_ABC: [u8; 32] = [
    0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
    0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
];

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn hash_sha256_empty_bytes_matches_known_digest() {
    let env = Env::default();
    let client = pool_client(&env);
    let data = Bytes::new(&env);

    let digest = client.hash_sha256(&data);

    assert_eq!(digest, BytesN::from_array(&env, &SHA256_EMPTY));
}

#[test]
fn hash_sha256_non_empty_bytes_matches_known_digest() {
    let env = Env::default();
    let client = pool_client(&env);
    let data = Bytes::from_slice(&env, b"abc");

    let digest = client.hash_sha256(&data);

    assert_eq!(digest, BytesN::from_array(&env, &SHA256_ABC));
}
