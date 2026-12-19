//! Boundary and non-boundary coverage for `ConstantProductPool::do_write_temporary` (issue #1180).

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient};
use soroban_sdk::{symbol_short, Env};

fn pool(env: &Env) -> (soroban_sdk::Address, ConstantProductPoolClient<'_>) {
    let id = env.register(ConstantProductPool, ());
    let client = ConstantProductPoolClient::new(env, &id);
    (id, client)
}

#[test]
fn do_write_temporary_zero_writes_nothing() {
    let env = Env::default();
    let (id, client) = pool(&env);

    client.do_write_temporary(&0);

    env.as_contract(&id, || {
        let value: Option<i128> = env
            .storage()
            .temporary()
            .get(&(symbol_short!("wt"), 0u32));
        assert_eq!(value, None);
    });
}

#[test]
fn do_write_temporary_nonzero_writes_each_entry() {
    let env = Env::default();
    let (id, client) = pool(&env);

    client.do_write_temporary(&3);

    env.as_contract(&id, || {
        for i in 0..3u32 {
            let value: Option<i128> = env
                .storage()
                .temporary()
                .get(&(symbol_short!("wt"), i));
            assert_eq!(value, Some(i as i128));
        }
        let beyond: Option<i128> = env
            .storage()
            .temporary()
            .get(&(symbol_short!("wt"), 3u32));
        assert_eq!(beyond, None);
    });
}
