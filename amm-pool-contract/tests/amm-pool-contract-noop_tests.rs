//! Boundary and non-boundary coverage for `ConstantProductPool::noop` (issue #1160).

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn noop_on_fresh_pool_completes() {
    let env = Env::default();
    let client = pool_client(&env);

    client.noop();
}

#[test]
fn noop_on_initialized_pool_completes() {
    let env = Env::default();
    let client = pool_client(&env);
    client.initialize();

    client.noop();
}
