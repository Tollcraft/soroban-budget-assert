//! Boundary and non-boundary coverage for `ConstantProductPool::burn_resources`.

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn burn_resources_zero_returns_zero() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.burn_resources(&0), 0);
}

#[test]
fn burn_resources_nonzero_returns_expected_accumulator() {
    let env = Env::default();
    let client = pool_client(&env);

    // For n = 5: sum_{i=0..5} (i^2 + 1) = 35, plus 5 * sum_{j=0..5} j^2 = 5 * 30 = 150 -> 185.
    assert_eq!(client.burn_resources(&5), 185);
}
