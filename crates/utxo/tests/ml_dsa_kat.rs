// SPDX-License-Identifier: MIT OR Apache-2.0
//! Known-answer test for ML-DSA-44 key derivation.
//!
//! A Pearlite key file holds the 32-byte FIPS 204 seed, and the address is the
//! BLAKE3 hash of the public key derived from it. If a dependency upgrade ever
//! changed that derivation, every existing key would silently map to a new
//! address. This pins it to an external vector: the ML-DSA-44 example key of
//! the IETF LAMPS draft "Internet X.509 Public Key Infrastructure: Algorithm
//! Identifiers for ML-DSA" (seed 0x00..0x1f), whose public key is stored in
//! `vectors/ml-dsa-44-ietf-example.pub.hex`.

use utxo::{
    pubkey_hash, OutPoint, OutputLock, SigningKey, Transaction, TxInput, TxKind, TxOutput, UtxoSet,
    ML_DSA_44_PUBKEY_BYTES, ML_DSA_44_SIGNATURE_BYTES,
};

/// Chain id of `UtxoSet::new()`.
const TEST_CHAIN: [u8; 32] = [0u8; 32];

fn example_seed() -> [u8; 32] {
    std::array::from_fn(|i| i as u8)
}

#[test]
fn seed_derives_the_published_public_key() {
    let expected =
        hex::decode(include_str!("vectors/ml-dsa-44-ietf-example.pub.hex").trim()).unwrap();
    assert_eq!(expected.len(), ML_DSA_44_PUBKEY_BYTES);
    let key = SigningKey::from_seed(&example_seed());
    assert_eq!(
        key.public_key(),
        expected,
        "ML-DSA-44 key derivation changed"
    );
    assert_eq!(key.address(), pubkey_hash(&expected));
    assert_eq!(key.to_seed(), example_seed());
}

#[test]
fn example_key_spends_a_pqc_output() {
    let key = SigningKey::from_seed(&example_seed());
    let prev = OutPoint {
        txid: [7u8; 32],
        vout: 0,
    };
    let spent = TxOutput {
        amount: 1_000_000,
        lock: OutputLock::PqcHash(key.address()),
    };
    let mut utxos = UtxoSet::new();
    utxos.entries.insert(prev, spent.clone());
    let mut tx = Transaction {
        kind: TxKind::Transfer,
        inputs: vec![TxInput {
            prev_out: prev,
            sig_type: Default::default(),
            pubkey: Vec::new(),
            signature: Vec::new(),
        }],
        outputs: vec![TxOutput {
            amount: 990_000,
            lock: OutputLock::PqcHash([9u8; 32]),
        }],
    };
    tx.sign_all(&key, std::slice::from_ref(&spent), &TEST_CHAIN);
    assert_eq!(tx.inputs[0].signature.len(), ML_DSA_44_SIGNATURE_BYTES);
    // Signing is randomized: a second signature is also valid, but the txid
    // covers it and changes. Resending must reuse the signed transaction.
    let mut again = tx.clone();
    again.sign_all(&key, std::slice::from_ref(&spent), &TEST_CHAIN);
    assert_ne!(again.txid(), tx.txid());
    assert_eq!(utxos.clone().apply_tx(&again, 10, 0).unwrap(), 10_000);

    // Any change to a signature byte is rejected.
    let mut forged = tx.clone();
    forged.inputs[0].signature[100] ^= 1;
    assert!(utxos.clone().apply_tx(&forged, 10, 0).is_err());
    assert_eq!(utxos.apply_tx(&tx, 10, 0).unwrap(), 10_000);
}
