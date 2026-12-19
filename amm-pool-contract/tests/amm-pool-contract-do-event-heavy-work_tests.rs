//! Boundary and non-boundary coverage for `ConstantProductPool::do_event_heavy_work` (issue #1174).

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::Env;

fn pool_client(env: &Env) -> ConstantProductPoolClient<'_> {
    let id = env.register(ConstantProductPool, ());
    ConstantProductPoolClient::new(env, &id)
}

#[test]
fn do_event_heavy_work_zero_completes() {
    let env = Env::default();
    let client = pool_client(&env);

    client.do_event_heavy_work(&0);
}

#[test]
fn do_event_heavy_work_nonzero_completes() {
    let env = Env::default();
    let client = pool_client(&env);

    client.do_event_heavy_work(&3);
}
