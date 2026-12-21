//! Real `bbc-vm` validation and execution of the payout contract, when the wasm fixture
//! is present (produced by `scripts/build-contract.sh`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use bbc_contract_sdk::topic;
use bbc_types::{Address, Amount};
use bbc_vm::memory_host::MemoryHost;
use bbc_vm::{CallContext, CallRequest, GasMeter, Vm, VmError, VmLimits, WasmiVm, validate};
use std::path::PathBuf;

fn fixture() -> Option<Vec<u8>> {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("fixtures/pool_payout.wasm");
    std::fs::read(p).ok()
}

fn encode(batch_id: u64, recs: &[([u8; 32], u128)]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&batch_id.to_le_bytes());
    for (a, amt) in recs {
        v.extend_from_slice(a);
        v.extend_from_slice(&amt.to_le_bytes());
    }
    v
}

#[test]
fn wasm_validates_and_pays() {
    let Some(code) = fixture() else {
        eprintln!(
            "skipping bbc-vm test: fixtures/pool_payout.wasm missing (run scripts/build-contract.sh)"
        );
        return;
    };
    let limits = VmLimits::default();
    let info = validate(&code, &limits).expect("module must pass the BBC validator");
    assert!(info.entries.iter().any(|e| e == "distribute"));
    assert!(info.entries.iter().any(|e| e == "version"));
    assert!(info.initial_pages <= 64);

    let vm = WasmiVm::new(limits).unwrap();
    vm.validate(&code, &limits).unwrap();

    let contract = Address([0xC0; 32]);
    let alice = Address([0x11; 32]);
    let bob = Address([0x22; 32]);
    let caller = Address([0xA1; 32]);

    let mut host = MemoryHost::new();
    host.balances.insert(contract, 100);
    host.contracts.insert(contract, code.clone());

    let args = encode(9, &[(alice.0, 40), (bob.0, 60)]);
    let ctx = CallContext {
        caller,
        contract,
        value: Amount(100),
        height: 10,
        timestamp: 1,
        depth: 0,
    };
    let mut gas = GasMeter::new(5_000_000);
    let out = vm
        .call(
            &CallRequest {
                code: &code,
                entry: "distribute",
                args: &args,
            },
            &ctx,
            &mut host,
            &mut gas,
            &limits,
        )
        .expect("distribute");
    assert!(out.output.is_empty());
    assert_eq!(host.balances.get(&alice).copied().unwrap_or(0), 40);
    assert_eq!(host.balances.get(&bob).copied().unwrap_or(0), 60);
    assert_eq!(host.balances.get(&contract).copied().unwrap_or(0), 0);
    assert_eq!(host.events.len(), 1);
    assert_eq!(host.events[0].topic.0, topic("PayoutBatch"));
    assert!(gas.used() > 0);

    // View rejects attached value.
    let mut gas = GasMeter::new(1_000_000);
    let err = vm
        .call(
            &CallRequest {
                code: &code,
                entry: "version",
                args: &[],
            },
            &CallContext {
                value: Amount(1),
                ..ctx.clone()
            },
            &mut host,
            &mut gas,
            &limits,
        )
        .unwrap_err();
    assert!(matches!(err, VmError::Revert(_)));

    // Trailing bytes revert.
    let mut bad = args.clone();
    bad.push(1);
    host.balances.insert(contract, 100);
    let mut gas = GasMeter::new(5_000_000);
    let err = vm
        .call(
            &CallRequest {
                code: &code,
                entry: "distribute",
                args: &bad,
            },
            &ctx,
            &mut host,
            &mut gas,
            &limits,
        )
        .unwrap_err();
    assert!(matches!(err, VmError::Revert(_)));
}
