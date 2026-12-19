//! Boundary and non-boundary coverage for `HelperContract::multiply` (issue #1156).

use amm_pool_contract::{HelperContract, HelperContractClient};
use soroban_sdk::Env;

fn helper_client(env: &Env) -> HelperContractClient<'_> {
    let id = env.register(HelperContract, ());
    HelperContractClient::new(env, &id)
}

#[test]
fn multiply_zero_inputs_returns_zero() {
    let env = Env::default();
    let client = helper_client(&env);

    assert_eq!(client.multiply(&0, &0), 0);
}

#[test]
fn multiply_nonzero_inputs_returns_product() {
    let env = Env::default();
    let client = helper_client(&env);

    assert_eq!(client.multiply(&6, &7), 42);
}
