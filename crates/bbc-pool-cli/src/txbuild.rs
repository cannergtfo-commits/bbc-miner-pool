//! Unsigned body builders and deterministic contract-address derivation.

use bbc_crypto::hash::{tagged_hash, tags};
use bbc_crypto::sig::signing::MlDsa65Keypair;
use bbc_crypto::{Address, Hash32};
use bbc_pool_protocol::MAINNET_CHAIN_ID;
use bbc_sdk::sign;
use bbc_types::{Action, Amount, SignedTx, TxBody};

/// `H("BBC/v1/contract-code", wasm)` = SHA3-256(0x14 ‖ tag ‖ wasm).
pub fn code_hash(code: &[u8]) -> Hash32 {
    tagged_hash("BBC/v1/contract-code", &[code])
}

/// `H("BBC/v1/contract-address", deployer ‖ salt ‖ code_hash)`.
pub fn contract_address(deployer: &Address, salt: &[u8; 32], hash: &Hash32) -> Address {
    Address(tagged_hash(tags::CONTRACT_ADDRESS, &[&deployer.0, salt, &hash.0]).0)
}

/// Parse a 64-hex genesis id.
pub fn parse_genesis(s: &str) -> Result<Hash32, String> {
    let b = hex::decode(s).map_err(|_| "bad genesis hex")?;
    let arr: [u8; 32] = b.try_into().map_err(|_| "genesis must be 32 bytes")?;
    Ok(Hash32(arr))
}

/// Build a deploy body targeting beta mainnet.
#[allow(clippy::too_many_arguments)]
pub fn build_deploy(
    sender: Address,
    nonce: u64,
    valid_until: u64,
    gas_limit: u64,
    max_fee: u128,
    tip: u128,
    code: Vec<u8>,
    salt: [u8; 32],
    max_storage_deposit: u128,
) -> TxBody {
    TxBody {
        chain_id: MAINNET_CHAIN_ID,
        sender,
        nonce,
        valid_until,
        gas_limit,
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: tip,
        action: Action::DeployContract {
            code,
            init_args: Vec::new(),
            salt,
        },
        max_storage_deposit,
    }
}

/// Build a `CallContract` body.
#[allow(clippy::too_many_arguments)]
pub fn build_call(
    sender: Address,
    nonce: u64,
    valid_until: u64,
    gas_limit: u64,
    max_fee: u128,
    tip: u128,
    contract: Address,
    value: u128,
    entry: Vec<u8>,
    args: Vec<u8>,
    max_storage_deposit: u128,
) -> TxBody {
    TxBody {
        chain_id: MAINNET_CHAIN_ID,
        sender,
        nonce,
        valid_until,
        gas_limit,
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: tip,
        action: Action::CallContract {
            contract,
            value: Amount(value),
            entry,
            args,
        },
        max_storage_deposit,
    }
}

/// Sign a body for mainnet.
pub fn sign_tx(
    kp: &MlDsa65Keypair,
    body: TxBody,
    genesis: &Hash32,
    include_pk: bool,
) -> Result<SignedTx, String> {
    sign::sign(kp, body, genesis, include_pk).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbc_crypto::sig::SigScheme;
    use bbc_types::encode::Canonical;

    #[test]
    fn deploy_address_is_deterministic() {
        let kp = MlDsa65Keypair::from_seed(&[9; 32]);
        let sender = Address::from_public_key(SigScheme::MlDsa65, &kp.public_key());
        let code = b"\0asm";
        let salt = [3u8; 32];
        let h = code_hash(code);
        let a = contract_address(&sender, &salt, &h);
        let b = contract_address(&sender, &salt, &h);
        assert_eq!(a, b);
        assert_ne!(a, sender);
        // Tag length 0x14 is part of the BBC code hash.
        assert_eq!("BBC/v1/contract-code".len(), 0x14);
    }

    #[test]
    fn signed_deploy_roundtrips() {
        let kp = MlDsa65Keypair::from_seed(&[9; 32]);
        let sender = sign::address(&kp);
        let body = build_deploy(
            sender,
            0,
            100,
            1_000_000,
            10,
            1,
            b"\0asm".to_vec(),
            [1; 32],
            0,
        );
        let g = Hash32([2; 32]);
        let tx = sign_tx(&kp, body, &g, true).unwrap();
        let bytes = tx.to_canonical_bytes();
        let decoded = SignedTx::decode_untrusted(&bytes).unwrap();
        assert_eq!(decoded.body.chain_id, MAINNET_CHAIN_ID);
        decoded
            .verify_with_key(MAINNET_CHAIN_ID, &g, SigScheme::MlDsa65, &kp.public_key())
            .unwrap();
    }
}
