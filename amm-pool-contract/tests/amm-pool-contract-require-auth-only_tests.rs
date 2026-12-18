//! Boundary and non-boundary coverage for `ConstantProductPool::require_auth_only`.

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::{testutils::Address as _, Address, Env};

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
#[should_panic]
fn require_auth_only_without_authorization_panics() {
    let env = Env::default();
    let client = pool_client(&env);
    let address = Address::generate(&env);

    client.require_auth_only(&address);
}

#[test]
fn require_auth_only_with_authorization_succeeds() {
    let env = Env::default();
    let client = pool_client(&env);
    let address = Address::generate(&env);
    env.mock_all_auths();

    client.require_auth_only(&address);
}
