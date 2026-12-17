//! Boundary and representative behaviour tests for
//! `ConstantProductPool::do_read_heavy_work`.

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let contract_id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &contract_id)
}

#[test]
fn do_read_heavy_work_zero_returns_zero() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.do_read_heavy_work(&0), 0);
}

#[test]
fn do_read_heavy_work_reads_back_written_payload_lengths() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.do_read_heavy_work(&1), 256);
    assert_eq!(client.do_read_heavy_work(&3), 3 * 256);
}
