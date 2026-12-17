//! Boundary coverage for `RelayContract::relay` (issue #1157).

use amm_pool_contract::{RelayContract, RelayContractClient};
use soroban_sdk::{vec, Env};

#[test]
fn relay_empty_chain_returns_acc_unchanged() {
    let env = Env::default();
    let id = env.register(RelayContract, ());
    let client = RelayContractClient::new(&env, &id);

    assert_eq!(client.relay(&vec![&env], &0), 0);
}

#[test]
fn relay_single_hop_increments_acc() {
    let env = Env::default();
    let head_id = env.register(RelayContract, ());
    let next_id = env.register(RelayContract, ());
    let head = RelayContractClient::new(&env, &head_id);

    let chain = vec![&env, next_id];
    assert_eq!(head.relay(&chain, &0), 1);
    assert_eq!(head.relay(&chain, &5), 6);
}
