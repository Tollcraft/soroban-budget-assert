//! Boundary and representative behaviour tests for
//! `ConstantProductPool::bytes_append_bench`.

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let contract_id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &contract_id)
}

#[test]
fn bytes_append_bench_zero_returns_zero() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.bytes_append_bench(&0), 0);
}

#[test]
fn bytes_append_bench_returns_requested_length() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.bytes_append_bench(&32), 32);
    assert_eq!(client.bytes_append_bench(&300), 300);
}
