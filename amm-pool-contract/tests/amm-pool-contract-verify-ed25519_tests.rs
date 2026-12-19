//! Boundary and non-boundary coverage for `ConstantProductPool::verify_ed25519` (issue #1177).

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::{Bytes, BytesN, Env};

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn verify_ed25519_empty_message_rejects_zero_signature() {
    let env = Env::default();
    let client = pool_client(&env);
    let public_key = BytesN::from_array(&env, &[0u8; 32]);
    let message = Bytes::new(&env);
    let signature = BytesN::from_array(&env, &[0u8; 64]);

    let result = client.try_verify_ed25519(&public_key, &message, &signature);

    assert!(result.is_err());
}

#[test]
fn verify_ed25519_non_empty_input_rejects_invalid_signature() {
    let env = Env::default();
    let client = pool_client(&env);
    let public_key = BytesN::from_array(&env, &[7u8; 32]);
    let message = Bytes::from_slice(&env, &[9u8; 32]);
    let signature = BytesN::from_array(&env, &[3u8; 64]);

    let result = client.try_verify_ed25519(&public_key, &message, &signature);

    assert!(result.is_err());
}
