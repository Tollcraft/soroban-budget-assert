//! Boundary and representative input tests for `BloatContract::run_prime_count`.
//!
//! The contract sieves the primes strictly below `min(limit, 4096)`. These
//! tests go through the registered contract client, so they pin the entry
//! point itself rather than the reference copy in the crate's unit tests.

use bloat_contract::{BloatContract, BloatContractClient};
use soroban_sdk::Env;

fn client(env: &Env) -> BloatContractClient<'_> {
    let id = env.register(BloatContract, ());
    BloatContractClient::new(env, &id)
}

#[test]
fn run_prime_count_zero_limit_returns_zero() {
    let env = Env::default();
    let client = client(&env);

    // The `n < 2` early return: no sieve runs and there is nothing to count.
    assert_eq!(client.run_prime_count(&0), 0);
}

#[test]
fn run_prime_count_limit_is_an_exclusive_bound() {
    let env = Env::default();
    let client = client(&env);

    // 1 still takes the early return; 2 sieves an empty range because the
    // bound is exclusive, so 2 itself is only counted from limit 3 on.
    assert_eq!(client.run_prime_count(&1), 0);
    assert_eq!(client.run_prime_count(&2), 0);
    assert_eq!(client.run_prime_count(&3), 1);
    assert_eq!(client.run_prime_count(&4), 2);
}

#[test]
fn run_prime_count_non_boundary_input_counts_primes_below_limit() {
    let env = Env::default();
    let client = client(&env);

    // 2, 3, 5, 7 are the primes below 10; there are 25 below 100.
    assert_eq!(client.run_prime_count(&10), 4);
    assert_eq!(client.run_prime_count(&100), 25);
}

#[test]
fn run_prime_count_caps_the_limit_at_4096() {
    let env = Env::default();
    let client = client(&env);

    // There are 564 primes below 4096. Without the cap, 5000 would give 669.
    assert_eq!(client.run_prime_count(&4096), 564);
    assert_eq!(client.run_prime_count(&5000), 564);
    assert_eq!(client.run_prime_count(&u32::MAX), 564);
}
