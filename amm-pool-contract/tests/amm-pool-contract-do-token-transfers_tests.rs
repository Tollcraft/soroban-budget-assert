//! Boundary and non-boundary coverage for `ConstantProductPool::do_token_transfers`.

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::{testutils::Address as _, token, token::StellarAssetClient, Address, Env};

fn pool_client(env: &Env) -> (Address, ConstantProductPoolClient<'_>) {
    let id = env.register(ConstantProductPool, ());
    let client = ConstantProductPoolClient::new(env, &id);
    (id, client)
}

#[test]
fn do_token_transfers_zero_count_performs_no_transfers() {
    let env = Env::default();
    let (_pool_id, client) = pool_client(&env);
    let token = Address::generate(&env);
    let recipient = Address::generate(&env);

    client.do_token_transfers(&token, &recipient, &0, &0);
}

#[test]
fn do_token_transfers_nonzero_count_transfers_tokens() {
    let env = Env::default();
    env.mock_all_auths();
    let (pool_id, client) = pool_client(&env);
    let admin = Address::generate(&env);
    let token = env.register_stellar_asset_contract_v2(admin).address();
    let recipient = Address::generate(&env);
    let token_admin = StellarAssetClient::new(&env, &token);
    let token_client = token::Client::new(&env, &token);

    token_admin.mint(&pool_id, &10);
    client.do_token_transfers(&token, &recipient, &2, &3);

    assert_eq!(token_client.balance(&recipient), 6);
    assert_eq!(token_client.balance(&pool_id), 4);
}
