//! Boundary and representative tests for `BloatContract::run_isqrt_newton`.

use bloat_contract::{BloatContract, BloatContractClient};
use soroban_sdk::Env;

fn client(env: &Env) -> BloatContractClient<'_> {
    let id = env.register(BloatContract, ());
    BloatContractClient::new(env, &id)
}

#[test]
fn run_isqrt_newton_zero_returns_zero() {
    let env = Env::default();
    let client = client(&env);

    assert_eq!(client.run_isqrt_newton(&0), 0);
}

#[test]
fn run_isqrt_newton_non_boundary_inputs() {
    let env = Env::default();
    let client = client(&env);

    assert_eq!(client.run_isqrt_newton(&1), 1);
    assert_eq!(client.run_isqrt_newton(&2), 1);
    assert_eq!(client.run_isqrt_newton(&10), 3);
    assert_eq!(client.run_isqrt_newton(&144), 12);
    assert_eq!(client.run_isqrt_newton(&u64::MAX), 4_294_967_295);
}
