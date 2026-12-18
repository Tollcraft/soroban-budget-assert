//! Boundary and non-boundary coverage for `ConstantProductPool::do_vm_instruction_work`.

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn do_vm_instruction_work_zero_returns_zero() {
    let env = Env::default();
    let client = pool_client(&env);

    assert_eq!(client.do_vm_instruction_work(&0), 0);
}

#[test]
fn do_vm_instruction_work_nonzero_returns_sum_of_squares() {
    let env = Env::default();
    let client = pool_client(&env);

    // 0^2 + 1^2 + 2^2 + 3^2 + 4^2 = 30
    assert_eq!(client.do_vm_instruction_work(&5), 30);
}
