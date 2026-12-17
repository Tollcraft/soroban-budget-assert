//! Boundary and representative behaviour tests for
//! `ConstantProductPool::bytes_slice_bench`.

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let contract_id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &contract_id)
}

#[test]
fn bytes_slice_bench_zero_returns_zero() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.bytes_slice_bench(&0), 0);
}

#[test]
fn bytes_slice_bench_returns_half_length_truncated() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.bytes_slice_bench(&1), 0);
    assert_eq!(client.bytes_slice_bench(&9), 4);
    assert_eq!(client.bytes_slice_bench(&64), 32);
}
