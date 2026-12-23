//! Integration tests verifying the cost and behaviour of cross-contract invocations.
//!
//! Cross-contract calls can significantly inflate the CPU instruction and memory budget
//! limits in Soroban. This module explicitly compares the raw Rust measurement vs WASM limits.
#![cfg(test)]

mod common;

use amm_pool_contract::{ConstantProductPool, ConstantProductPoolClient, HelperContract};
use budget_macros::budget_cpu_lt;
use soroban_sdk::{Address, Env};

/// Measures the local raw-Rust CPU and memory cost of 10,000 cross-contract
/// calls. Prints figures only and asserts nothing.
///
/// Run it deliberately with:
/// ```bash
/// cargo test -p amm-pool-contract --test cross_contract_test test_cross_contract_raw_rust -- --ignored --nocapture
/// ```
#[test]
#[ignore]
fn test_cross_contract_raw_rust() {
    let env = Env::default();
    let helper_address: Address = env.register(HelperContract, ());
    let contract_address: Address = env.register(ConstantProductPool, ());
    let client = ConstantProductPoolClient::new(&env, &contract_address);

    env.cost_estimate().budget().reset_unlimited();

    client.do_cross_contract_work(&helper_address, &10_000);

    let budget = env.cost_estimate().budget();
    println!("=== CROSS-CONTRACT RAW RUST ===");
    println!("CPU instructions: {}", budget.cpu_instruction_cost());
    println!("Memory bytes: {}", budget.memory_bytes_cost());
}

#[test]
fn test_cross_contract_wasm() {
    let env = Env::default();

    let wasm = common::load_contract_wasm("wasm32v1-none");
    let helper_address: Address = env.register(wasm.as_slice(), ());
    let contract_address: Address = env.register(wasm.as_slice(), ());
    let client = ConstantProductPoolClient::new(&env, &contract_address);

    env.cost_estimate().budget().reset_unlimited();
    env.cost_estimate().disable_resource_limits();

    client.do_cross_contract_work(&helper_address, &100);

    let budget = env.cost_estimate().budget();
    println!("=== CROSS-CONTRACT WASM ===");
    println!("CPU instructions: {}", budget.cpu_instruction_cost());
    println!("Memory bytes: {}", budget.memory_bytes_cost());
}

/// Local regression guard on the *total* cost of 100 cross-contract calls.
///
/// Deliberately not converted to a marginal (baseline-subtracted) assertion
/// like the ones in `budget_test.rs`. Each iteration of
/// `do_cross_contract_work` re-instantiates the callee module, so the
/// per-invocation instantiation floor is not overhead *around* the work here —
/// it is ~99% of the work being measured. Subtracting 100 floors would leave a
/// near-zero remainder and an assertion that could never fail. The limit is
/// also a hand-picked local figure, not a Tier B network value, so there is no
/// network quantity for a marginal number to correspond to.
///
/// The ceiling was raised 300M -> 350M because the old one was stale: this
/// measured 313,884,035 before the `noop` export existed and 314,972,209
/// after, so it was already ~4.6% over. 350M restored roughly the headroom the
/// original bound was chosen with. It moves again, 350M -> 420M, for the same
/// reason: each iteration re-instantiates the module, so this figure tracks
/// module *size*, and the crypto / token-transfer / call-depth fixtures
/// (issues #414-#416) grew it 25,380 -> 29,906 bytes, taking the measurement
/// 314,972,209 -> 364,044,978.
#[test]
#[budget_cpu_lt(420_000_000)]
fn test_cross_contract_macro_gated() {
    let env = Env::default();

    let wasm = common::load_contract_wasm("wasm32v1-none");
    let helper_address: Address = env.register(wasm.as_slice(), ());
    let contract_address: Address = env.register(wasm.as_slice(), ());
    let client = ConstantProductPoolClient::new(&env, &contract_address);

    env.cost_estimate().budget().reset_unlimited();
    env.cost_estimate().disable_resource_limits();

    client.do_cross_contract_work(&helper_address, &100);
}

/// Measures the local raw-Rust CPU and memory cost of 5,000 cross-contract
/// calls. Prints figures only and asserts nothing.
///
/// Run it deliberately with:
/// ```bash
/// cargo test -p amm-pool-contract --test cross_contract_test test_cross_contract_address_raw_rust -- --ignored --nocapture
/// ```
#[test]
#[ignore]
fn test_cross_contract_address_raw_rust() {
    let env = Env::default();
    let contract_address: Address = env.register(ConstantProductPool, ());
    let helper_address: Address = env.register(HelperContract, ());
    let client = ConstantProductPoolClient::new(&env, &contract_address);

    env.cost_estimate().budget().reset_unlimited();

    client.do_cross_contract_work(&helper_address, &5_000);

    let budget = env.cost_estimate().budget();
    println!("=== CROSS-CONTRACT SMALL N ===");
    println!("CPU instructions: {}", budget.cpu_instruction_cost());
    println!("Memory bytes: {}", budget.memory_bytes_cost());
}

#[test]
fn do_cross_contract_work_zero_iterations_returns_zero() {
    let env = Env::default();
    let contract_address: Address = env.register(ConstantProductPool, ());
    let helper_address: Address = env.register(HelperContract, ());
    let client = ConstantProductPoolClient::new(&env, &contract_address);

    assert_eq!(client.do_cross_contract_work(&helper_address, &0), 0);
}

#[test]
fn do_cross_contract_work_sums_squares_for_non_zero_n() {
    let env = Env::default();
    let contract_address: Address = env.register(ConstantProductPool, ());
    let helper_address: Address = env.register(HelperContract, ());
    let client = ConstantProductPoolClient::new(&env, &contract_address);

    // 0*0 + 1*1 + 2*2 + 3*3 = 14
    assert_eq!(client.do_cross_contract_work(&helper_address, &4), 14);
}
