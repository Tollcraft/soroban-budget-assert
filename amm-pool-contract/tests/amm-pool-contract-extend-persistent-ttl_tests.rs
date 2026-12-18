//! Boundary and non-boundary coverage for `ConstantProductPool::extend_persistent_ttl`.

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn extend_persistent_ttl_zero_values_completes() {
    let env = Env::default();
    let client = pool_client(&env);

    client.extend_persistent_ttl(&0, &0);
}

#[test]
fn extend_persistent_ttl_nonzero_values_completes() {
    let env = Env::default();
    let client = pool_client(&env);

    client.extend_persistent_ttl(&100, &10_000);
}
