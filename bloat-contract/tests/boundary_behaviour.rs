//! Boundary and representative non-boundary behaviour tests for exported
//! `bloat-contract` entry points (#1197, #1198, #1199, #1204).

use bloat_contract::{BloatContract, BloatContractClient};
use soroban_sdk::{Bytes, Env};

fn client(env: &Env) -> BloatContractClient<'_> {
    let id = env.register(BloatContract, ());
    BloatContractClient::new(env, &id)
}

// ── #1197: run_collatz_steps ───────────────────────────────────────────

#[test]
fn run_collatz_steps_boundary_zero_returns_zero() {
    let env = Env::default();
    let client = client(&env);

    // start = 0 is clamped to 1, which requires 0 steps.
    assert_eq!(client.run_collatz_steps(&0), 0);
    assert_eq!(client.run_collatz_steps(&1), 0);
}

#[test]
fn run_collatz_steps_non_boundary_inputs() {
    let env = Env::default();
    let client = client(&env);

    assert_eq!(client.run_collatz_steps(&2), 1);
    assert_eq!(client.run_collatz_steps(&6), 8);
    assert_eq!(client.run_collatz_steps(&27), 111);
}

// ── #1198: run_popcount ────────────────────────────────────────────────

#[test]
fn run_popcount_boundary_empty_bytes_returns_zero() {
    let env = Env::default();
    let client = client(&env);
    let empty = Bytes::new(&env);

    assert_eq!(client.run_popcount(&empty), 0);
}

#[test]
fn run_popcount_non_boundary_inputs() {
    let env = Env::default();
    let client = client(&env);

    let sample = Bytes::from_slice(&env, &[0xFF, 0x0F, 0b1010_1010]);
    assert_eq!(client.run_popcount(&sample), 16);

    let sparse = Bytes::from_slice(&env, &[0x00, 0x01, 0x80]);
    assert_eq!(client.run_popcount(&sparse), 2);
}

// ── #1199: run_reverse_rehash ──────────────────────────────────────────

#[test]
fn run_reverse_rehash_boundary_empty_bytes_returns_fnv1a_offset_basis_fold() {
    let env = Env::default();
    let client = client(&env);
    let empty = Bytes::new(&env);

    // Reversing empty bytes yields empty bytes; FNV-1a over empty bytes folds
    // the 64-bit offset basis 0xcbf29ce484222325 to 0x4fd0bfc1.
    assert_eq!(client.run_reverse_rehash(&empty), 0x4FD0_BFC1);
    assert_eq!(client.run_reverse_rehash(&empty), client.run_fnv1a(&empty));
}

#[test]
fn run_reverse_rehash_non_boundary_matches_fnv1a_of_reversed_input() {
    let env = Env::default();
    let client = client(&env);

    // Reversing "987654321" produces "123456789", whose folded FNV-1a vector
    // is 0x2513_9AC5.
    let reversed_digits = Bytes::from_slice(&env, b"987654321");
    let forward_digits = Bytes::from_slice(&env, b"123456789");

    assert_eq!(client.run_reverse_rehash(&reversed_digits), 0x2513_9AC5);
    assert_eq!(
        client.run_reverse_rehash(&reversed_digits),
        client.run_fnv1a(&forward_digits)
    );
    assert_ne!(
        client.run_reverse_rehash(&reversed_digits),
        client.run_reverse_rehash(&forward_digits)
    );
}

// ── #1204: run_dct8_energy ─────────────────────────────────────────────

#[test]
fn run_dct8_energy_boundary_zero_seed_normalizes_to_odd_state() {
    let env = Env::default();
    let client = client(&env);

    // The LCG state is initialized as `seed as u64 | 1`, so seed = 0 produces
    // the same deterministic non-zero energy as seed = 1.
    let energy_zero = client.run_dct8_energy(&0);
    assert_eq!(energy_zero, 992_458_148_438_032);
    assert_eq!(energy_zero, client.run_dct8_energy(&1));
}

#[test]
fn run_dct8_energy_non_boundary_seed() {
    let env = Env::default();
    let client = client(&env);

    let energy_42 = client.run_dct8_energy(&42);
    assert_eq!(energy_42, 1_041_422_250_935_827);
    assert_ne!(energy_42, client.run_dct8_energy(&0));
}
