// SPDX-License-Identifier: MIT OR Apache-2.0
//! Cross-checks of the consensus ML-DSA-44 code against two independent
//! implementations (RustCrypto `ml-dsa` and `libcrux-ml-dsa`) and the
//! Wycheproof vectors.
//!
//! The txid covers the signature, so a verifier that accepted a second encoding
//! of a valid signature would let anyone change a txid. These tests must keep
//! passing on every `aws-lc-rs` upgrade.

use ml_dsa::{EncodedVerifyingKey, Keypair, MlDsa44, Signer, Verifier};
use rand::{rngs::StdRng, Rng, SeedableRng};
use utxo::{verify_ml_dsa_44, SigningKey, ML_DSA_44_PUBKEY_BYTES, ML_DSA_44_SIGNATURE_BYTES};

/// FIPS 204 Table 2 for ML-DSA-44: the hint is `OMEGA` index bytes followed by
/// `K` running totals, at the end of the signature.
const OMEGA: usize = 80;
const K: usize = 4;
const HINT_START: usize = ML_DSA_44_SIGNATURE_BYTES - OMEGA - K;
/// Length of the commitment hash at the start of the signature.
const C_TILDE_BYTES: usize = 32;

fn rustcrypto_accepts(pk: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    let Ok(pk) = EncodedVerifyingKey::<MlDsa44>::try_from(pk) else {
        return false;
    };
    let Ok(sig) = ml_dsa::Signature::<MlDsa44>::try_from(sig) else {
        return false;
    };
    ml_dsa::VerifyingKey::<MlDsa44>::decode(&pk)
        .verify(msg, &sig)
        .is_ok()
}

fn libcrux_accepts(pk: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    use libcrux_ml_dsa::ml_dsa_44::{verify, MLDSA44Signature, MLDSA44VerificationKey};
    let (Ok(pk), Ok(sig)) = (pk.try_into(), sig.try_into()) else {
        return false;
    };
    verify(
        &MLDSA44VerificationKey::new(pk),
        msg,
        b"",
        &MLDSA44Signature::new(sig),
    )
    .is_ok()
}

/// The verdict all three implementations agree on.
fn verdict(pk: &[u8], msg: &[u8], sig: &[u8], what: &str) -> bool {
    let ours = verify_ml_dsa_44(pk, msg, sig).is_ok();
    assert_eq!(ours, rustcrypto_accepts(pk, msg, sig), "ml-dsa: {what}");
    assert_eq!(ours, libcrux_accepts(pk, msg, sig), "libcrux: {what}");
    ours
}

fn rustcrypto_key(seed: [u8; 32]) -> ml_dsa::SigningKey<MlDsa44> {
    ml_dsa::SigningKey::from_seed(&ml_dsa::Seed::from(seed))
}

/// A key and one of its signatures whose hint has at least two entries for the
/// first polynomial and at least one unused slot.
fn signed_with_hints(rng: &mut StdRng) -> (Vec<u8>, [u8; 32], Vec<u8>) {
    let key = SigningKey::from_seed(&rng.gen());
    loop {
        let msg: [u8; 32] = rng.gen();
        let sig = key.sign(&msg);
        let totals = &sig[HINT_START + OMEGA..];
        if totals[0] >= 2 && usize::from(totals[K - 1]) < OMEGA {
            return (key.public_key(), msg, sig);
        }
    }
}

#[test]
fn same_seed_gives_the_same_key_and_address() {
    let mut rng = StdRng::seed_from_u64(1);
    let edge = [[0u8; 32], [0xff; 32]];
    for seed in edge.into_iter().chain((0..64).map(|_| rng.gen())) {
        let ours = SigningKey::from_seed(&seed);
        let theirs = rustcrypto_key(seed).verifying_key().encode();
        assert_eq!(ours.public_key(), theirs.as_slice());
        assert_eq!(ours.address(), utxo::pubkey_hash(theirs.as_slice()));
        assert_eq!(ours.to_seed(), seed);
    }
    let generated = SigningKey::generate();
    let reloaded = SigningKey::from_seed(&generated.to_seed());
    assert_eq!(generated.address(), reloaded.address());
}

#[test]
fn signatures_verify_across_implementations() {
    let mut rng = StdRng::seed_from_u64(2);
    for _ in 0..64 {
        let seed: [u8; 32] = rng.gen();
        let msg: [u8; 32] = rng.gen();
        let ours = SigningKey::from_seed(&seed);
        let pk = ours.public_key();
        assert!(verdict(&pk, &msg, &ours.sign(&msg), "signed by aws-lc-rs"));

        // Deterministic RustCrypto signatures are the format of older wallets
        // and of every signature already on chain.
        let old = rustcrypto_key(seed).sign(&msg).encode();
        assert!(verdict(&pk, &msg, old.as_slice(), "signed by ml-dsa"));
    }
}

#[test]
fn altered_signatures_are_rejected_by_every_implementation() {
    let mut rng = StdRng::seed_from_u64(3);
    for _ in 0..16 {
        let (pk, msg, sig) = signed_with_hints(&mut rng);
        assert!(verdict(&pk, &msg, &sig, "original"));

        let reject = |pk: &[u8], msg: &[u8], sig: &[u8], what: &str| {
            assert!(!verdict(pk, msg, sig, what), "accepted: {what}");
        };

        // One flipped bit anywhere in the signature, the key or the message.
        for (range, what) in [
            (0..C_TILDE_BYTES, "commitment hash"),
            (C_TILDE_BYTES..HINT_START, "response"),
            (HINT_START..HINT_START + OMEGA, "hint index"),
            (HINT_START + OMEGA..ML_DSA_44_SIGNATURE_BYTES, "hint totals"),
        ] {
            for _ in 0..16 {
                let mut bad = sig.clone();
                bad[rng.gen_range(range.clone())] ^= 1 << rng.gen_range(0..8);
                reject(&pk, &msg, &bad, what);
            }
        }
        let mut bad_pk = pk.clone();
        bad_pk[rng.gen_range(0..ML_DSA_44_PUBKEY_BYTES)] ^= 1 << rng.gen_range(0..8);
        reject(&bad_pk, &msg, &sig, "altered key");
        let mut bad_msg = msg;
        bad_msg[rng.gen_range(0..32)] ^= 1;
        reject(&pk, &bad_msg, &sig, "altered message");
        let other = SigningKey::from_seed(&rng.gen()).public_key();
        reject(&other, &msg, &sig, "wrong key");

        // Other encodings of the same hint set.
        let mut swapped = sig.clone();
        swapped.swap(HINT_START, HINT_START + 1);
        reject(&pk, &msg, &swapped, "hint indices out of order");
        let mut repeated = sig.clone();
        repeated[HINT_START + 1] = repeated[HINT_START];
        reject(&pk, &msg, &repeated, "repeated hint index");
        let used = usize::from(sig[ML_DSA_44_SIGNATURE_BYTES - 1]);
        for slot in used..OMEGA {
            let mut padded = sig.clone();
            padded[HINT_START + slot] = 1;
            reject(&pk, &msg, &padded, "non-zero unused hint slot");
        }
        for total in 0..K {
            let mut too_many = sig.clone();
            too_many[HINT_START + OMEGA + total] = OMEGA as u8 + 1;
            reject(&pk, &msg, &too_many, "hint total over the limit");
        }

        // Wrong lengths, including empty input and trailing bytes.
        for len in [0, 1, ML_DSA_44_SIGNATURE_BYTES - 1] {
            reject(&pk, &msg, &sig[..len], "short signature");
        }
        for len in [0, 32, ML_DSA_44_PUBKEY_BYTES - 1] {
            reject(&pk[..len], &msg, &sig, "short key");
        }
        reject(&pk, &msg, &[&sig[..], &[0]].concat(), "long signature");
        reject(&[&pk[..], &[0]].concat(), &msg, &sig, "long key");
    }
}

#[test]
fn wycheproof_vectors() {
    let file: serde_json::Value =
        serde_json::from_str(include_str!("vectors/ml-dsa-44-wycheproof-verify.json")).unwrap();
    let bytes = |v: &serde_json::Value| hex::decode(v.as_str().unwrap()).unwrap();
    let (mut valid, mut invalid) = (0, 0);
    for group in file["testGroups"].as_array().unwrap() {
        let pk = bytes(&group["publicKey"]);
        for test in group["tests"].as_array().unwrap() {
            let what = format!("tcId {}: {}", test["tcId"], test["comment"]);
            let expected = test["result"] == "valid";
            let got = verdict(&pk, &bytes(&test["msg"]), &bytes(&test["sig"]), &what);
            assert_eq!(got, expected, "{what}");
            *(if expected { &mut valid } else { &mut invalid }) += 1;
        }
    }
    assert_eq!((valid, invalid), (30, 41));
}
