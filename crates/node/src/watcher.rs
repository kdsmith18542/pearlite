use crate::state::NodeState;
use ed25519_dalek::SigningKey;
use pouw_miner::{execute_compute_job, ComputeBackend};
use std::sync::Arc;
use std::time::Duration;
use utxo::{pubkey_hash, OutputLock, Transaction, TxInput, TxKind, TxOutput};

/// Background verifier that monitors `ChallengeLocked` outputs, re-executes known jobs,
/// and submits a `Challenge` fraud proof if a miner's claimed output hash is invalid.
pub fn start_challenge_watcher(
    state: Arc<NodeState>,
    backend: Arc<ComputeBackend>,
    verifier_key: SigningKey,
) {
    let verifier_addr = pubkey_hash(&verifier_key.verifying_key().to_bytes());
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        loop {
            interval.tick().await;
            let Ok(Some((tip_h, _, _))) = state.store.tip() else {
                continue;
            };
            let Ok(utxos) = state.store.load_utxo_set() else {
                continue;
            };

            for (op, out) in utxos.entries {
                let OutputLock::ChallengeLocked {
                    unlock_height,
                    job_txid,
                    claimed_output_hash,
                    ..
                } = out.lock
                else {
                    continue;
                };
                if tip_h >= unlock_height {
                    continue;
                }

                // Look up matching payload if we have it registered
                let maybe_payload = {
                    let payloads = state.job_payloads.lock().unwrap();
                    payloads
                        .values()
                        .find(|_| {
                            // In Phase 2, any matching registered payload for this job can be verified.
                            // Check if we can match job_txid via block scan if needed.
                            let _ = job_txid;
                            false
                        })
                        .cloned()
                };

                // Also check if the job_txid's JobEscrow transaction is in our chain history
                let payload = maybe_payload.or_else(|| find_payload_for_job(&state, job_txid));
                let Some(payload) = payload else {
                    continue;
                };

                let (actual_output_hash, _) = execute_compute_job(&backend, &payload);
                if actual_output_hash != claimed_output_hash {
                    let mut challenge = Transaction {
                        kind: TxKind::Challenge { actual_output_hash },
                        inputs: vec![TxInput {
                            prev_out: op,
                            pubkey: [0; 32],
                            signature: vec![],
                        }],
                        outputs: vec![TxOutput {
                            amount: out.amount,
                            lock: OutputLock::PubKeyHash(verifier_addr),
                        }],
                    };
                    challenge.sign_all(&verifier_key);
                    if let Ok(txid) = state.add_to_mempool(challenge) {
                        println!(
                            "ChallengeWatcher: slashed invalid JobClaim {} with Challenge tx {}",
                            hex::encode(op.txid),
                            hex::encode(txid)
                        );
                    }
                }
            }
        }
    });
}

fn find_payload_for_job(
    state: &NodeState,
    job_txid: utxo::Hash,
) -> Option<pouw_miner::ComputeJobPayload> {
    let tip_h = state.store.tip().ok().flatten()?.0;
    let payloads = state.job_payloads.lock().unwrap();
    for h in 0..=tip_h {
        let Ok(Some(blk)) = state.store.get_block(h) else {
            continue;
        };
        for tx in blk.txs {
            if tx.txid() == job_txid {
                for out in tx.outputs {
                    if let OutputLock::JobEscrow {
                        model_hash,
                        input_hash,
                        ..
                    } = out.lock
                    {
                        if let Some(p) = payloads.get(&(model_hash, input_hash)) {
                            return Some(p.clone());
                        }
                    }
                }
            }
        }
    }
    None
}
