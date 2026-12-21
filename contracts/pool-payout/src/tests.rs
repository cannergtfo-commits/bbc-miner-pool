//! Native unit, adversarial, and conservation tests for the payout contract.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use super::*;
use bbc_contract_sdk::mock::MockHost;

const ME: Addr = [0xC0; 32];
const CALLER: Addr = [0xA1; 32];
const ALICE: Addr = [0x11; 32];
const BOB: Addr = [0x22; 32];

fn host() -> MockHost {
    MockHost {
        this: ME,
        caller: CALLER,
        balance: 0,
        ..MockHost::default()
    }
}

fn encode(batch_id: u64, recs: &[(Addr, u128)]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + recs.len() * 48);
    v.extend_from_slice(&batch_id.to_le_bytes());
    for (a, amt) in recs {
        v.extend_from_slice(a);
        v.extend_from_slice(&amt.to_le_bytes());
    }
    v
}

fn run_distribute(h: &mut MockHost, value: u128, input: &[u8]) -> Result<()> {
    h.value = value;
    h.balance = value;
    h.run(CALLER, input, distribute).map(|_| ())
}

#[test]
fn pays_two_recipients_and_emits() {
    let mut h = host();
    let input = encode(7, &[(ALICE, 40), (BOB, 60)]);
    run_distribute(&mut h, 100, &input).unwrap();
    assert_eq!(h.transfers, vec![(ALICE, 40), (BOB, 60)]);
    assert_eq!(h.balance, 0);
    assert_eq!(h.events.len(), 1);
    assert_eq!(h.events[0].0, PAYOUT_BATCH);
    let data = &h.events[0].1;
    assert_eq!(&data[..8], &7u64.to_le_bytes());
    assert_eq!(&data[8..12], &2u32.to_le_bytes());
    assert_eq!(&data[12..], &100u128.to_le_bytes());
    assert!(h.storage.is_empty());
}

#[test]
fn rejects_trailing_bytes() {
    let mut h = host();
    let mut input = encode(1, &[(ALICE, 5)]);
    input.push(0xff);
    assert_eq!(run_distribute(&mut h, 5, &input), Err(Error::Decode));
    assert!(h.transfers.is_empty());
}

#[test]
fn rejects_truncated_record() {
    let mut h = host();
    let mut input = encode(1, &[(ALICE, 5)]);
    input.pop();
    assert_eq!(run_distribute(&mut h, 5, &input), Err(Error::Decode));
}

#[test]
fn rejects_empty_list() {
    let mut h = host();
    let input = 1u64.to_le_bytes().to_vec();
    assert_eq!(
        run_distribute(&mut h, 0, &input),
        Err(Error::InvalidArgument)
    );
}

#[test]
fn rejects_sum_mismatch() {
    let mut h = host();
    let input = encode(1, &[(ALICE, 5)]);
    assert_eq!(
        run_distribute(&mut h, 6, &input),
        Err(Error::InvalidArgument)
    );
    assert_eq!(
        run_distribute(&mut h, 4, &input),
        Err(Error::InvalidArgument)
    );
}

#[test]
fn rejects_zero_amount() {
    let mut h = host();
    let input = encode(1, &[(ALICE, 0)]);
    assert_eq!(
        run_distribute(&mut h, 0, &input),
        Err(Error::InvalidArgument)
    );
}

#[test]
fn rejects_zero_and_self_address() {
    let mut h = host();
    assert_eq!(
        run_distribute(&mut h, 1, &encode(1, &[([0u8; 32], 1)])),
        Err(Error::InvalidArgument)
    );
    assert_eq!(
        run_distribute(&mut h, 1, &encode(1, &[(ME, 1)])),
        Err(Error::InvalidArgument)
    );
}

#[test]
fn rejects_overflowing_sum() {
    let mut h = host();
    let input = encode(1, &[(ALICE, u128::MAX), (BOB, 1)]);
    assert_eq!(run_distribute(&mut h, 0, &input), Err(Error::Overflow));
}

#[test]
fn version_returns_ascii_and_rejects_value() {
    let mut h = host();
    h.value = 0;
    let out = h.run(CALLER, b"", version).unwrap();
    assert_eq!(out, VERSION);
    h.value = 1;
    assert_eq!(h.run(CALLER, b"", version), Err(Error::InvalidArgument));
    h.value = 0;
    assert_eq!(h.run(CALLER, b"x", version), Err(Error::Decode));
}

#[test]
fn failed_transfer_rolls_back() {
    let mut h = host();
    let input = encode(1, &[(ALICE, 10)]);
    h.value = 10;
    h.balance = 3; // less than the payout
    assert!(h.run(CALLER, &input, distribute).is_err());
    assert!(h.transfers.is_empty());
    assert!(h.events.is_empty());
}

#[test]
fn max_recipients_fits_arg_cap() {
    assert_eq!(MAX_RECIPIENTS, 1365);
    assert_eq!(BATCH_ID_LEN + MAX_RECIPIENTS * RECORD_LEN, 65528);
}

proptest::proptest! {
    #[test]
    fn conservation_of_valid_batches(
        batch_id in 0u64..,
        amounts in proptest::collection::vec(1u128..1_000_000, 1..16),
    ) {
        let recs: Vec<(Addr, u128)> = amounts
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let mut addr = [0u8; 32];
                addr[0] = (i as u8).saturating_add(1);
                (addr, *a)
            })
            .collect();
        let total: u128 = amounts.iter().copied().sum();
        let input = encode(batch_id, &recs);
        let mut h = host();
        run_distribute(&mut h, total, &input).unwrap();
        let paid: u128 = h.transfers.iter().map(|(_, a)| *a).sum();
        assert_eq!(paid, total);
        assert_eq!(h.transfers.len(), recs.len());
        assert_eq!(h.balance, 0);
    }

    #[test]
    fn mutated_payloads_never_pay(
        extra in proptest::collection::vec(0u8.., 1..8),
    ) {
        let mut input = encode(1, &[(ALICE, 9)]);
        input.extend_from_slice(&extra);
        let mut h = host();
        assert!(run_distribute(&mut h, 9, &input).is_err());
        assert!(h.transfers.is_empty());
    }
}
