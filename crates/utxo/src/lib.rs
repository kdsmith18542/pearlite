use anyhow::{bail, ensure, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub type Hash = [u8; 32];

/// Challenge window (in blocks) before a claimed job reward becomes spendable.
pub const CHALLENGE_WINDOW: u64 = 10;

/// Compute BLAKE3 hash of an Ed25519 public key.
pub fn pubkey_hash(pubkey: &[u8; 32]) -> Hash {
    *blake3::hash(pubkey).as_bytes()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutPoint {
    pub txid: Hash,
    pub vout: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxInput {
    pub prev_out: OutPoint,
    pub pubkey: [u8; 32],
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputLock {
    /// Standard single-signature P2PKH-style lock.
    PubKeyHash(Hash),
    /// Native compute job escrow locked until claimed by a miner or refunded after expiry.
    JobEscrow {
        model_hash: Hash,
        input_hash: Hash,
        work_units: u64,
        expiry_height: u64,
        buyer_pubkey_hash: Hash,
    },
    /// Job reward locked for `CHALLENGE_WINDOW` blocks so fraud proofs can slash invalid work.
    ChallengeLocked {
        miner_pubkey_hash: Hash,
        unlock_height: u64,
        job_txid: Hash,
        claimed_output_hash: Hash,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxOutput {
    pub amount: u64,
    pub lock: OutputLock,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxKind {
    Coinbase { height: u64 },
    Transfer,
    JobEscrow,
    JobClaim { output_hash: Hash },
    JobRefund,
    Challenge { actual_output_hash: Hash },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transaction {
    pub kind: TxKind,
    pub inputs: Vec<TxInput>,
    pub outputs: Vec<TxOutput>,
}

impl Transaction {
    /// Deterministic transaction ID (BLAKE3 over JSON-serialized tx).
    pub fn txid(&self) -> Hash {
        let bytes = serde_json::to_vec(self).expect("tx serialization cannot fail");
        *blake3::hash(&bytes).as_bytes()
    }

    /// Canonical signing message covering `kind`, `inputs[*].prev_out`, and `outputs`.
    pub fn signing_digest(&self) -> Hash {
        #[derive(Serialize)]
        struct SigningView<'a> {
            kind: &'a TxKind,
            prev_outs: Vec<&'a OutPoint>,
            outputs: &'a [TxOutput],
        }
        let view = SigningView {
            kind: &self.kind,
            prev_outs: self.inputs.iter().map(|i| &i.prev_out).collect(),
            outputs: &self.outputs,
        };
        let bytes = serde_json::to_vec(&view).expect("signing view serialization cannot fail");
        *blake3::hash(&bytes).as_bytes()
    }

    /// Sign all inputs with the given Ed25519 signing key.
    pub fn sign_all(&mut self, key: &SigningKey) {
        let digest = self.signing_digest();
        let sig = key.sign(&digest).to_bytes().to_vec();
        let pk = key.verifying_key().to_bytes();
        for input in &mut self.inputs {
            input.pubkey = pk;
            input.signature = sig.clone();
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UtxoSet {
    pub entries: HashMap<OutPoint, TxOutput>,
}

impl UtxoSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn balance_of(&self, addr: &Hash) -> u64 {
        self.entries
            .values()
            .filter_map(|out| match &out.lock {
                OutputLock::PubKeyHash(h) if h == addr => Some(out.amount),
                OutputLock::ChallengeLocked {
                    miner_pubkey_hash, ..
                } if miner_pubkey_hash == addr => Some(out.amount),
                _ => None,
            })
            .sum()
    }

    /// Validate and apply a transaction at `block_height`. Returns total fees paid (0 for Coinbase).
    pub fn apply_tx(
        &mut self,
        tx: &Transaction,
        block_height: u64,
        max_coinbase: u64,
    ) -> Result<u64> {
        let txid = tx.txid();

        if let TxKind::Coinbase { height } = tx.kind {
            ensure!(height == block_height, "coinbase height mismatch");
            ensure!(tx.inputs.is_empty(), "coinbase must have no inputs");
            let total_out: u64 = tx.outputs.iter().map(|o| o.amount).sum();
            ensure!(
                total_out <= max_coinbase,
                "coinbase output {total_out} exceeds allowed {max_coinbase}"
            );
            for (vout, out) in tx.outputs.iter().enumerate() {
                self.entries.insert(
                    OutPoint {
                        txid,
                        vout: vout as u32,
                    },
                    out.clone(),
                );
            }
            return Ok(0);
        }

        ensure!(!tx.inputs.is_empty(), "non-coinbase tx must have inputs");
        ensure!(!tx.outputs.is_empty(), "tx must have outputs");

        let digest = tx.signing_digest();
        let mut total_in: u64 = 0;

        for input in &tx.inputs {
            let prev = self
                .entries
                .get(&input.prev_out)
                .ok_or_else(|| anyhow::anyhow!("missing UTXO {:?}", input.prev_out))?;

            match (&tx.kind, &prev.lock) {
                (TxKind::Transfer | TxKind::JobEscrow, OutputLock::PubKeyHash(expected)) => {
                    ensure!(
                        pubkey_hash(&input.pubkey) == *expected,
                        "pubkey hash mismatch"
                    );
                    verify_sig(&input.pubkey, &digest, &input.signature)?;
                }
                (
                    TxKind::Transfer | TxKind::JobEscrow,
                    OutputLock::ChallengeLocked {
                        miner_pubkey_hash,
                        unlock_height,
                        ..
                    },
                ) => {
                    ensure!(
                        block_height >= *unlock_height,
                        "challenge-locked UTXO not yet unlocked"
                    );
                    ensure!(
                        pubkey_hash(&input.pubkey) == *miner_pubkey_hash,
                        "miner pubkey hash mismatch"
                    );
                    verify_sig(&input.pubkey, &digest, &input.signature)?;
                }
                (TxKind::JobClaim { output_hash }, OutputLock::JobEscrow { .. }) => {
                    // Miner claims job into a ChallengeLocked output.
                    ensure!(
                        tx.outputs.iter().all(|o| matches!(
                            o.lock,
                            OutputLock::ChallengeLocked { claimed_output_hash, .. }
                            if claimed_output_hash == *output_hash
                        )),
                        "JobClaim outputs must be ChallengeLocked with matching output_hash"
                    );
                    verify_sig(&input.pubkey, &digest, &input.signature)?;
                }
                (
                    TxKind::JobRefund,
                    OutputLock::JobEscrow {
                        expiry_height,
                        buyer_pubkey_hash,
                        ..
                    },
                ) => {
                    ensure!(
                        block_height > *expiry_height,
                        "job escrow has not expired yet"
                    );
                    ensure!(
                        pubkey_hash(&input.pubkey) == *buyer_pubkey_hash,
                        "only buyer can refund expired job"
                    );
                    verify_sig(&input.pubkey, &digest, &input.signature)?;
                }
                (
                    TxKind::Challenge { actual_output_hash },
                    OutputLock::ChallengeLocked {
                        unlock_height,
                        claimed_output_hash,
                        ..
                    },
                ) => {
                    ensure!(
                        block_height < *unlock_height,
                        "challenge window already closed"
                    );
                    ensure!(
                        actual_output_hash != claimed_output_hash,
                        "cannot challenge valid output"
                    );
                    verify_sig(&input.pubkey, &digest, &input.signature)?;
                }
                _ => bail!("invalid input lock type for tx kind {:?}", tx.kind),
            }

            total_in = total_in
                .checked_add(prev.amount)
                .ok_or_else(|| anyhow::anyhow!("input overflow"))?;
        }

        let total_out: u64 = tx
            .outputs
            .iter()
            .try_fold(0u64, |acc, o| acc.checked_add(o.amount))
            .ok_or_else(|| anyhow::anyhow!("output overflow"))?;

        ensure!(total_in >= total_out, "insufficient input amount");

        for input in &tx.inputs {
            self.entries.remove(&input.prev_out);
        }
        for (vout, out) in tx.outputs.iter().enumerate() {
            self.entries.insert(
                OutPoint {
                    txid,
                    vout: vout as u32,
                },
                out.clone(),
            );
        }

        Ok(total_in - total_out)
    }
}

fn verify_sig(pubkey_bytes: &[u8; 32], digest: &Hash, sig_bytes: &[u8]) -> Result<()> {
    let vk = VerifyingKey::from_bytes(pubkey_bytes)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid signature length"))?;
    let sig = Signature::from_bytes(&sig_arr);
    vk.verify(digest, &sig)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::OsRng;

    #[test]
    fn test_transfer_and_job_escrow_claim_lifecycle() {
        let mut utxos = UtxoSet::new();
        let buyer = SigningKey::generate(&mut OsRng);
        let miner = SigningKey::generate(&mut OsRng);
        let buyer_addr = pubkey_hash(&buyer.verifying_key().to_bytes());
        let miner_addr = pubkey_hash(&miner.verifying_key().to_bytes());

        // 1. Coinbase to buyer
        let cb = Transaction {
            kind: TxKind::Coinbase { height: 1 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 1000,
                lock: OutputLock::PubKeyHash(buyer_addr),
            }],
        };
        utxos.apply_tx(&cb, 1, 1000).unwrap();
        assert_eq!(utxos.balance_of(&buyer_addr), 1000);

        // 2. Buyer creates JobEscrow
        let mut escrow_tx = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: cb.txid(),
                    vout: 0,
                },
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![
                TxOutput {
                    amount: 300,
                    lock: OutputLock::JobEscrow {
                        model_hash: [1; 32],
                        input_hash: [2; 32],
                        work_units: 10_000,
                        expiry_height: 20,
                        buyer_pubkey_hash: buyer_addr,
                    },
                },
                TxOutput {
                    amount: 690,
                    lock: OutputLock::PubKeyHash(buyer_addr),
                },
            ],
        };
        escrow_tx.sign_all(&buyer);
        let fee = utxos.apply_tx(&escrow_tx, 2, 1000).unwrap();
        assert_eq!(fee, 10);

        // 3. Miner claims JobEscrow
        let out_hash = [9; 32];
        let mut claim_tx = Transaction {
            kind: TxKind::JobClaim {
                output_hash: out_hash,
            },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: escrow_tx.txid(),
                    vout: 0,
                },
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 300,
                lock: OutputLock::ChallengeLocked {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: 3 + CHALLENGE_WINDOW,
                    job_txid: escrow_tx.txid(),
                    claimed_output_hash: out_hash,
                },
            }],
        };
        claim_tx.sign_all(&miner);
        utxos.apply_tx(&claim_tx, 3, 1000).unwrap();
        assert_eq!(utxos.balance_of(&miner_addr), 300);
    }

    #[test]
    fn test_challenge_slashes_fraudulent_claim() {
        let mut utxos = UtxoSet::new();
        let miner = SigningKey::generate(&mut OsRng);
        let verifier = SigningKey::generate(&mut OsRng);
        let miner_addr = pubkey_hash(&miner.verifying_key().to_bytes());
        let verifier_addr = pubkey_hash(&verifier.verifying_key().to_bytes());

        let claim_tx = Transaction {
            kind: TxKind::Coinbase { height: 1 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 500,
                lock: OutputLock::ChallengeLocked {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: 15,
                    job_txid: [4u8; 32],
                    claimed_output_hash: [0x11; 32],
                },
            }],
        };
        utxos.apply_tx(&claim_tx, 1, 500).unwrap();

        let mut challenge = Transaction {
            kind: TxKind::Challenge {
                actual_output_hash: [0x22; 32],
            },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: claim_tx.txid(),
                    vout: 0,
                },
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 500,
                lock: OutputLock::PubKeyHash(verifier_addr),
            }],
        };
        challenge.sign_all(&verifier);
        utxos.apply_tx(&challenge, 5, 0).unwrap();
        assert_eq!(utxos.balance_of(&miner_addr), 0);
        assert_eq!(utxos.balance_of(&verifier_addr), 500);
    }

    #[test]
    fn test_job_refund_after_expiry() {
        let mut utxos = UtxoSet::new();
        let buyer = SigningKey::generate(&mut OsRng);
        let buyer_addr = pubkey_hash(&buyer.verifying_key().to_bytes());

        let escrow = Transaction {
            kind: TxKind::Coinbase { height: 1 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 250,
                lock: OutputLock::JobEscrow {
                    model_hash: [1; 32],
                    input_hash: [2; 32],
                    work_units: 1000,
                    expiry_height: 10,
                    buyer_pubkey_hash: buyer_addr,
                },
            }],
        };
        utxos.apply_tx(&escrow, 1, 250).unwrap();

        let mut refund = Transaction {
            kind: TxKind::JobRefund,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: escrow.txid(),
                    vout: 0,
                },
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 250,
                lock: OutputLock::PubKeyHash(buyer_addr),
            }],
        };
        refund.sign_all(&buyer);
        // Before expiry must fail
        assert!(utxos.apply_tx(&refund, 10, 0).is_err());
        // After expiry succeeds
        utxos.apply_tx(&refund, 11, 0).unwrap();
        assert_eq!(utxos.balance_of(&buyer_addr), 250);
    }
}
