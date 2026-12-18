//! Boundary and non-boundary coverage for `ConstantProductPool::allocate_vec`.

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn allocate_vec_zero_returns_zero() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.allocate_vec(&0), 0);
}

#[test]
fn allocate_vec_nonzero_returns_allocated_length() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.allocate_vec(&5), 5);
}
