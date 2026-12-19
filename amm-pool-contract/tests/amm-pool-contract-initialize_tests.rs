//! Boundary and non-boundary coverage for `ConstantProductPool::initialize` (issue #1158).

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient, Error};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn initialize_second_call_returns_already_initialized() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.try_initialize(), Ok(Ok(())));
    assert_eq!(client.try_initialize(), Err(Ok(Error::AlreadyInitialized)));
}

#[test]
fn initialize_fresh_pool_returns_ok() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.try_initialize(), Ok(Ok(())));
}
