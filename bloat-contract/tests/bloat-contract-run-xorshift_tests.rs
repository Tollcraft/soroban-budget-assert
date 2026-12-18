//! Boundary and representative tests for `BloatContract::run_xorshift`.

use bloat_contract::{BloatContract, BloatContractClient};
use soroban_sdk::Env;

fn client(env: &Env) -> BloatContractClient<'_> {
    let id = env.register(BloatContract, ());
    BloatContractClient::new(env, &id)
}

#[test]
fn run_xorshift_zero_seed_zero_steps_returns_zero() {
    let env = Env::default();
    let client = client(&env);

    assert_eq!(client.run_xorshift(&0, &0), 0);
}

#[test]
fn run_xorshift_non_boundary_inputs() {
    let env = Env::default();
    let client = client(&env);

    assert_eq!(client.run_xorshift(&42, &0), 42u32.rotate_right(7));
    assert_eq!(client.run_xorshift(&1, &1), 0x0200_0849);
    assert_eq!(client.run_xorshift(&1, &10), client.run_xorshift(&1, &10));
    assert_ne!(client.run_xorshift(&1, &10), client.run_xorshift(&2, &10));
}
