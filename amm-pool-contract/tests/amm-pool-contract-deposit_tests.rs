//! Boundary coverage for `ConstantProductPool::deposit` (issue #1159).

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::{testutils::Address as _, Address, Env};

fn setup<'a>(env: &'a Env) -> (ConstantProductPoolClient<'a>, Address) {
    let id = env.register(ConstantProductPool, ());
    let client = ConstantProductPoolClient::new(env, &id);
    client.initialize();
    let user = Address::generate(env);
    env.mock_all_auths();
    (client, user)
}

#[test]
fn deposit_zero_amounts_returns_zero_shares() {
    let env = Env::default();
    let (client, user) = setup(&env);

    assert_eq!(client.deposit(&user, &0, &0), 0);
}

#[test]
fn deposit_non_boundary_amounts_mints_geometric_mean_shares() {
    let env = Env::default();
    let (client, user) = setup(&env);

    // First deposit: shares = isqrt(1_000 * 1_000) = 1_000.
    assert_eq!(client.deposit(&user, &1_000, &1_000), 1_000);
}
