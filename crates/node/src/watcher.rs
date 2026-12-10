use crate::state::NodeState;
use ed25519_dalek::SigningKey;
use pouw_miner::{execute_compute_job, ComputeBackend};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use utxo::{pubkey_hash, OutputLock, Transaction, TxInput, TxKind, TxOutput};

/// Background verifier that monitors bonded rewards, re-executes known jobs and
/// blocks, and publishes `Challenge` / `BlockChallenge` fraud proofs on mismatch.
pub fn start_challenge_watcher(
    state: Arc<NodeState>,
    backend: Arc<ComputeBackend>,
    verifier_key: SigningKey,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        // Heights already full-verified, so steady-state work stays near zero.
        let mut checked_blocks: HashSet<u64> = HashSet::new();
        loop {
            interval.tick().await;

            for challenge in detect_fraudulent_claims(&state, &backend, &verifier_key) {
                let txid = challenge.txid();
                match state.add_to_mempool(challenge) {
                    Ok(_) => println!(
                        "ChallengeWatcher: broadcast Challenge tx {}",
                        hex::encode(txid)
                    ),
                    Err(e) => eprintln!("ChallengeWatcher: rejected challenge: {e}"),
                }
            }

            for challenge in detect_block_challenges(&state, &verifier_key, &mut checked_blocks) {
                let txid = challenge.txid();
                match state.add_to_mempool(challenge) {
                    Ok(_) => println!(
                        "ChallengeWatcher: broadcast BlockChallenge tx {}",
                        hex::encode(txid)
                    ),
                    Err(e) => eprintln!("ChallengeWatcher: rejected block challenge: {e}"),
                }
            }
        }
    });
}

/// Scan bonded block rewards for blocks whose full GEMM commitment is forged and
/// return signed `BlockChallenge` txs. Heights already audited are skipped.
pub fn detect_block_challenges(
    state: &NodeState,
    verifier_key: &SigningKey,
    checked: &mut HashSet<u64>,
) -> Vec<Transaction> {
    let verifier_addr = pubkey_hash(&verifier_key.verifying_key().to_bytes());
    let Ok(Some((tip_h, _, _))) = state.store.tip() else {
        return vec![];
    };
    let Ok(utxos) = state.store.load_utxo_set() else {
        return vec![];
    };

    let mut challenges = Vec::new();
    for (op, out) in utxos.entries {
        let OutputLock::BlockReward {
            unlock_height,
            block_height,
            ..
        } = out.lock
        else {
            continue;
        };
        if tip_h >= unlock_height || checked.contains(&block_height) {
            continue;
        }
        checked.insert(block_height);

        let Ok(Some(block)) = state.store.get_block(block_height) else {
            continue;
        };
        if !consensus::commitment_is_forged(&block.header).unwrap_or(false) {
            continue;
        }

        let mut challenge = Transaction {
            kind: TxKind::BlockChallenge { block_height },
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
        challenge.sign_all(verifier_key);
        challenges.push(challenge);
    }
    challenges
}

/// Scan the UTXO set for unexpired `ChallengeLocked` claims whose output hash does not
/// match a locally re-executed job. Returns signed `Challenge` txs ready for the mempool.
pub fn detect_fraudulent_claims(
    state: &NodeState,
    backend: &ComputeBackend,
    verifier_key: &SigningKey,
) -> Vec<Transaction> {
    let verifier_addr = pubkey_hash(&verifier_key.verifying_key().to_bytes());
    let Ok(Some((tip_h, _, _))) = state.store.tip() else {
        return vec![];
    };
    let Ok(utxos) = state.store.load_utxo_set() else {
        return vec![];
    };

    let mut challenges = Vec::new();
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

        // Match the job's escrow parameters against registered payloads.
        let Some(payload) = find_payload_for_job(state, job_txid) else {
            continue;
        };

        let (actual_output_hash, _) = execute_compute_job(backend, &payload);
        if actual_output_hash == claimed_output_hash {
            continue;
        }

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
        challenge.sign_all(verifier_key);
        challenges.push(challenge);
    }
    challenges
}

fn find_payload_for_job(
    state: &NodeState,
    job_txid: utxo::Hash,
) -> Option<pouw_miner::ComputeJobPayload> {
    let tip_h = state.store.tip().ok().flatten()?.0;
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
                        if let Some(p) = state.get_job_payload(&model_hash, &input_hash) {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use consensus::{
        block_reward, compute_merkle_root, compute_spot_check_dot, compute_work_hash,
        derive_spot_check_indices, generate_matrices, Block, SpotCheck, SPOT_CHECK_COUNT,
    };
    use pouw_miner::{mine_header, ComputeJobPayload, MineParams};
    use storage::{blobs::BlobStore, ChainStore};
    use utxo::{
        pubkey_hash, OutPoint, OutputLock, Transaction, TxInput, TxKind, TxOutput, CHALLENGE_WINDOW,
    };

    /// Helper: mine and commit a block at `height` on top of the current tip.
    fn mine_block(
        state: &NodeState,
        backend: &ComputeBackend,
        txs: Vec<Transaction>,
        miner_addr: utxo::Hash,
    ) {
        let (tip_h, tip_hash, _) = state.store.tip().unwrap().unwrap();
        let height = tip_h + 1;
        let target = state.next_difficulty_target().unwrap();
        let mut all = vec![Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height),
                lock: OutputLock::PubKeyHash(miner_addr),
            }],
        }];
        all.extend(txs);
        let merkle_root = compute_merkle_root(&all);
        let header = mine_header(
            backend,
            MineParams {
                height,
                prev_hash: tip_hash,
                merkle_root,
                timestamp: 1_700_000_000 + height,
                difficulty_target: target,
                mode: consensus::PouwMode::FallbackGemm,
                matrix_dim: consensus::POUW_MATRIX_DIM,
                accept_target: None,
                nonce_start: 0,
            },
        );
        state
            .store
            .commit_block(&Block { header, txs: all })
            .unwrap();
    }

    #[test]
    fn test_watcher_detects_forged_block_commitment() {
        use utxo::{OutputLock, Transaction, TxKind, TxOutput};

        let dir = std::env::temp_dir().join(format!("pearlite_blockwatch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let store = ChainStore::open(dir.join("chain.redb")).unwrap();
        let blobs = BlobStore::open(dir.join("blobs")).unwrap();
        let backend = ComputeBackend::new_auto();
        let miner_addr = [4u8; 32];
        let verifier = SigningKey::generate(&mut rand::rngs::OsRng);
        let verifier_addr = pubkey_hash(&verifier.verifying_key().to_bytes());

        let state = NodeState::new(store, blobs, 60);
        state.ensure_genesis(miner_addr).unwrap();
        // Light mode so the forged block can enter; the challenge game is the backstop.
        state.store.set_full_verification(false).unwrap();

        let genesis = state.store.get_block(0).unwrap().unwrap();
        let height = 1u64;
        let target = state.next_difficulty_target().unwrap();
        let coinbase = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height),
                lock: OutputLock::BlockReward {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: height + CHALLENGE_WINDOW,
                    block_height: height,
                },
            }],
        };
        let merkle_root = compute_merkle_root(std::slice::from_ref(&coinbase));
        let mut block = Block {
            header: mine_header(
                &backend,
                MineParams {
                    height,
                    prev_hash: genesis.header.block_hash(),
                    merkle_root,
                    timestamp: genesis.header.timestamp + 60,
                    difficulty_target: target,
                    mode: consensus::PouwMode::FallbackGemm,
                    matrix_dim: consensus::POUW_MATRIX_DIM,
                    accept_target: None,
                    nonce_start: 0,
                },
            ),
            txs: vec![coinbase],
        };

        // Forge the commitment and recompute spot checks for the fake commitment,
        // grinding the nonce until the forged work_hash clears the difficulty target.
        let dim = consensus::POUW_MATRIX_DIM;
        let fake = [0x33u8; 32];
        loop {
            let seed = block.header.work_seed();
            let (a, b) = generate_matrices(&seed, dim);
            let work_hash = compute_work_hash(&seed, &fake);
            if work_hash > target {
                block.header.nonce += 1;
                continue;
            }
            block.header.pouw_cert.spot_checks =
                derive_spot_check_indices(&seed, &fake, dim, SPOT_CHECK_COUNT)
                    .into_iter()
                    .map(|(row, col)| SpotCheck {
                        row,
                        col,
                        value: compute_spot_check_dot(&a, &b, dim, row, col),
                    })
                    .collect();
            block.header.pouw_cert.output_commitment = fake;
            block.header.pouw_cert.work_hash = work_hash;
            break;
        }
        state.store.commit_block(&block).unwrap();

        let mut checked = std::collections::HashSet::new();
        let challenges = detect_block_challenges(&state, &verifier, &mut checked);
        assert_eq!(challenges.len(), 1, "expected a block challenge");
        assert!(matches!(
            challenges[0].kind,
            TxKind::BlockChallenge { block_height } if block_height == 1
        ));
        assert_eq!(challenges[0].outputs[0].amount, block_reward(1));
        assert_eq!(
            challenges[0].outputs[0].lock,
            OutputLock::PubKeyHash(verifier_addr)
        );

        // Already-audited heights are skipped on later ticks.
        assert!(detect_block_challenges(&state, &verifier, &mut checked).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_watcher_detects_and_slashes_fraudulent_claim() {
        let dir = std::env::temp_dir().join(format!("pearlite_watcher_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let store = ChainStore::open(dir.join("chain.redb")).unwrap();
        let blobs = BlobStore::open(dir.join("blobs")).unwrap();
        let backend = ComputeBackend::new_auto();

        let buyer = SigningKey::generate(&mut rand::rngs::OsRng);
        let miner = SigningKey::generate(&mut rand::rngs::OsRng);
        let verifier = SigningKey::generate(&mut rand::rngs::OsRng);
        let buyer_addr = pubkey_hash(&buyer.verifying_key().to_bytes());
        let miner_addr = pubkey_hash(&miner.verifying_key().to_bytes());

        let state = NodeState::new(store, blobs, 60);
        state.ensure_genesis(buyer_addr).unwrap();

        // A real job payload, registered so the watcher can re-execute it.
        let payload = ComputeJobPayload {
            dim: 4,
            layers: 1,
            weights_a: (0..16).map(|v| v as i8 - 8).collect(),
            input_b: (0..16).map(|v| 8 - v as i8).collect(),
        };
        let (model_hash, input_hash) = state.register_job_payload(payload.clone(), false).unwrap();
        let (real_hash, _) = execute_compute_job(&backend, &payload);

        // Buyer escrows funds for two jobs: one will be claimed honestly, one fraudulently.
        let genesis_cb = state.store.get_block(0).unwrap().unwrap().txs[0].clone();
        let start_balance = genesis_cb.outputs[0].amount;
        let job_amount = 1_000_000;

        // Split into two sequential blocks so each escrow has a distinct funding output.
        let mut escrow_a = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: genesis_cb.txid(),
                    vout: 0,
                },
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![
                TxOutput {
                    amount: job_amount,
                    lock: OutputLock::JobEscrow {
                        model_hash,
                        input_hash,
                        work_units: 32,
                        expiry_height: 100,
                        buyer_pubkey_hash: buyer_addr,
                    },
                },
                TxOutput {
                    amount: start_balance - job_amount - 2,
                    lock: OutputLock::PubKeyHash(buyer_addr),
                },
            ],
        };
        escrow_a.sign_all(&buyer);
        mine_block(&state, &backend, vec![escrow_a.clone()], miner_addr);

        let change_a = start_balance - job_amount - 2;
        let mut escrow_b = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: escrow_a.txid(),
                    vout: 1,
                },
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![
                TxOutput {
                    amount: job_amount,
                    lock: OutputLock::JobEscrow {
                        model_hash,
                        input_hash,
                        work_units: 32,
                        expiry_height: 100,
                        buyer_pubkey_hash: buyer_addr,
                    },
                },
                TxOutput {
                    amount: change_a - job_amount - 2,
                    lock: OutputLock::PubKeyHash(buyer_addr),
                },
            ],
        };
        escrow_b.sign_all(&buyer);
        mine_block(&state, &backend, vec![escrow_b.clone()], miner_addr);

        // Job A: honest claim. Job B: miner lies about the output hash.
        let mut lie = real_hash;
        lie[0] ^= 0xff;
        let claim_height = state.store.tip().unwrap().unwrap().0 + 1;

        let make_claim = |escrow: &Transaction,
                          output_hash: utxo::Hash,
                          miner: &SigningKey,
                          height: u64|
         -> Transaction {
            let mut claim = Transaction {
                kind: TxKind::JobClaim { output_hash },
                inputs: vec![TxInput {
                    prev_out: OutPoint {
                        txid: escrow.txid(),
                        vout: 0,
                    },
                    pubkey: [0; 32],
                    signature: vec![],
                }],
                outputs: vec![TxOutput {
                    amount: job_amount,
                    lock: OutputLock::ChallengeLocked {
                        miner_pubkey_hash: miner_addr,
                        unlock_height: height + CHALLENGE_WINDOW,
                        job_txid: escrow.txid(),
                        claimed_output_hash: output_hash,
                    },
                }],
            };
            claim.sign_all(miner);
            claim
        };

        let honest_claim = make_claim(&escrow_a, real_hash, &miner, claim_height);
        mine_block(&state, &backend, vec![honest_claim.clone()], miner_addr);
        let fraudulent_claim = make_claim(&escrow_b, lie, &miner, claim_height + 1);
        mine_block(&state, &backend, vec![fraudulent_claim.clone()], miner_addr);

        // Only the dishonest claim is challenged.
        let challenges = detect_fraudulent_claims(&state, &backend, &verifier);
        assert_eq!(challenges.len(), 1, "expected exactly one fraud proof");
        let challenge = &challenges[0];
        assert!(matches!(challenge.kind, TxKind::Challenge { .. }));
        assert_eq!(
            challenge.inputs[0].prev_out,
            OutPoint {
                txid: fraudulent_claim.txid(),
                vout: 0,
            },
            "challenge must target the fraudulent claim, not the honest one"
        );
        assert_eq!(challenge.outputs[0].amount, job_amount);
        assert_eq!(
            challenge.outputs[0].lock,
            OutputLock::PubKeyHash(pubkey_hash(&verifier.verifying_key().to_bytes()))
        );

        // Executing the challenge removes the liar's claim and pays the verifier.
        let mut utxos = state.store.load_utxo_set().unwrap();
        let height = state.store.tip().unwrap().unwrap().0 + 1;
        utxos.apply_tx(challenge, height, 0).unwrap();
        assert_eq!(
            utxos.balance_of(&pubkey_hash(&verifier.verifying_key().to_bytes())),
            job_amount
        );
        assert!(
            !utxos.entries.contains_key(&OutPoint {
                txid: fraudulent_claim.txid(),
                vout: 0,
            }),
            "slashed claim must be removed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
