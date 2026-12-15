use crate::state::NodeState;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use utxo::{
    Hash, OutputLock, SigningKey, Transaction, TxInput, TxKind, TxOutput, MIN_CHALLENGE_BOND,
};

/// Background verifier that monitors bonded rewards, re-executes known jobs and
/// blocks, and publishes `Challenge` / `BlockChallenge` fraud proofs on mismatch.
pub fn start_challenge_watcher(state: Arc<NodeState>, verifier_key: SigningKey) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        // Block hashes already full-verified, so steady-state work stays near zero.
        // Keyed by hash, not height: a reorg replaces the block at a height and the
        // replacement must be audited too.
        let mut checked_blocks: HashSet<utxo::Hash> = HashSet::new();
        // Claim outputs verified honest, so each is re-executed once, not every tick.
        let mut checked_claims: HashSet<Hash> = HashSet::new();
        // Whether the "cannot afford a bond" warning was already printed, so a
        // permanently unfunded verifier logs once instead of every tick.
        let mut bond_warned = false;
        loop {
            interval.tick().await;

            for challenge in detect_fraudulent_claims(
                &state,
                &verifier_key,
                &mut checked_claims,
                &mut bond_warned,
            ) {
                let txid = challenge.txid();
                match state.add_verified_job_challenge(challenge) {
                    Ok(_) => println!(
                        "ChallengeWatcher: broadcast Challenge tx {}",
                        hex::encode(txid)
                    ),
                    Err(e) => eprintln!("ChallengeWatcher: rejected challenge: {e}"),
                }
            }

            for challenge in detect_block_challenges(&state, &verifier_key, &mut checked_blocks) {
                let txid = challenge.txid();
                match state.add_verified_block_challenge(challenge) {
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

/// Sign `tx` while leaving enough value in its single output for the node's
/// relay fee floor (`MIN_RELAY_FEE_PER_BYTE` times the signed canonical size).
/// Returns false when the input is too small to pay the fee. A transaction is
/// re-signed because the fee changes the output amount covered by the digest.
fn sign_challenge_with_relay_fee(
    tx: &mut Transaction,
    key: &SigningKey,
    spent: &[TxOutput],
    chain_id: &Hash,
) -> bool {
    let Some(full_amount) = tx.outputs.first().map(|o| o.amount) else {
        return false;
    };
    let mut amount = full_amount;
    for _ in 0..4 {
        tx.outputs[0].amount = amount;
        tx.sign_all(key, spent, chain_id);
        let fee = (tx.canonical_size() as u64).saturating_mul(consensus::MIN_RELAY_FEE_PER_BYTE);
        let Some(next) = full_amount.checked_sub(fee) else {
            return false;
        };
        if next == amount {
            return next > 0;
        }
        if next == 0 {
            return false;
        }
        amount = next;
    }
    false
}

/// Scan bonded block rewards for blocks whose full GEMM commitment is forged and
/// return signed `BlockChallenge` txs. Heights already audited are skipped.
pub fn detect_block_challenges(
    state: &NodeState,
    verifier_key: &SigningKey,
    checked: &mut HashSet<utxo::Hash>,
) -> Vec<Transaction> {
    let verifier_addr = verifier_key.address();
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
        if tip_h >= unlock_height {
            continue;
        }

        let Ok(Some(block)) = state.store.get_block(block_height) else {
            continue;
        };
        let block_hash = block.header.block_hash();
        if checked.contains(&block_hash) {
            continue;
        }
        let forged = consensus::commitment_is_forged(&block.header).unwrap_or(false);
        // Recorded only after the audit finished: a transient store error must not
        // mark a height as checked for the life of the process.
        checked.insert(block_hash);
        if !forged {
            continue;
        }

        let mut challenge = Transaction {
            kind: TxKind::BlockChallenge { block_height },
            inputs: vec![TxInput {
                prev_out: op,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: out.amount,
                lock: OutputLock::PqcHash(verifier_addr),
            }],
        };
        if sign_challenge_with_relay_fee(
            &mut challenge,
            verifier_key,
            std::slice::from_ref(&out),
            &utxos.chain_id,
        ) {
            challenges.push(challenge);
        }
    }
    challenges
}

/// Scan the UTXO set for unexpired `ChallengeLocked` claims whose output hash does not
/// match a locally re-executed job. Returns signed `Challenge` txs ready for the mempool.
pub fn detect_fraudulent_claims(
    state: &NodeState,
    verifier_key: &SigningKey,
    checked: &mut HashSet<Hash>,
    bond_warned: &mut bool,
) -> Vec<Transaction> {
    let verifier_addr = verifier_key.address();
    let Ok(Some((tip_h, _, _))) = state.store.tip() else {
        return vec![];
    };
    let Ok(utxos) = state.store.load_utxo_set() else {
        return vec![];
    };

    // A challenge must put a bond at risk. Pick one spendable verifier UTXO.
    let bond = utxos.entries.iter().find_map(|(op, out)| {
        let owned = matches!(&out.lock, OutputLock::PubKeyHash(h) | OutputLock::PqcHash(h) if *h == verifier_addr);
        (owned && out.amount >= MIN_CHALLENGE_BOND).then_some((*op, out.clone()))
    });

    let mut challenges = Vec::new();
    let mut unexpired_claims = 0usize;
    for (op, out) in &utxos.entries {
        let OutputLock::ChallengeLocked {
            unlock_height,
            claimed_output_hash,
            ..
        } = &out.lock
        else {
            continue;
        };
        if tip_h >= *unlock_height {
            continue;
        }
        unexpired_claims += 1;
        let Some((bond_op, bond_out)) = bond.clone() else {
            continue;
        };
        // Re-executing every unexpired claim every tick is minutes of GEMM work
        // for a busy chain. Verify each claim once; claims that are honest stay
        // honest (a fraudulent one is challenged and its output is then spent).
        if checked.contains(&op.txid) {
            continue;
        }
        let bond_amount = bond_out.amount;

        // The claim carries its payload, so the watcher does not depend on the
        // local blob registry.
        let Ok(Some((_, claim))) = state.store.get_transaction(&op.txid) else {
            continue;
        };
        let TxKind::JobClaim {
            layer_roots,
            payload,
            ..
        } = &claim.kind
        else {
            continue;
        };
        let Some(layer) = layer_roots.len().checked_sub(1) else {
            continue;
        };

        // Consensus re-executes claims on the CPU. Judging with the GPU would let
        // a non-bit-exact backend file a challenge that consensus then rejects,
        // which wedges block production.
        let Ok(execution) = consensus::execute_compute_job_cpu(payload) else {
            continue;
        };
        let Some(actual_output_hash) = execution.layer_roots.last().copied() else {
            continue;
        };
        if actual_output_hash == *claimed_output_hash {
            // Honest: remember it so the next tick does not re-execute it.
            checked.insert(op.txid);
            continue;
        }

        let mut challenge = Transaction {
            kind: TxKind::Challenge {
                layer: layer as u32,
                actual_output_hash,
            },
            inputs: vec![
                TxInput {
                    prev_out: *op,
                    sig_type: utxo::SigType::MlDsa44,
                    pubkey: Vec::new(),
                    signature: Vec::new(),
                },
                TxInput {
                    prev_out: bond_op,
                    sig_type: utxo::SigType::MlDsa44,
                    pubkey: Vec::new(),
                    signature: Vec::new(),
                },
            ],
            outputs: vec![TxOutput {
                amount: out.amount + bond_amount,
                lock: OutputLock::PqcHash(verifier_addr),
            }],
        };
        if sign_challenge_with_relay_fee(
            &mut challenge,
            verifier_key,
            &[out.clone(), bond_out],
            &utxos.chain_id,
        ) {
            challenges.push(challenge);
        }
    }
    // Say why nothing is being challenged: a verifier without a spendable bond
    // used to sit silent while work went unreported.
    if bond.is_some() {
        *bond_warned = false;
    } else if unexpired_claims > 0 && !*bond_warned {
        eprintln!(
            "ChallengeWatcher: {unexpired_claims} claim(s) to audit but {} holds no spendable {} nacre bond; fund it to police paid work",
            hex::encode(verifier_addr),
            MIN_CHALLENGE_BOND
        );
        *bond_warned = true;
    }
    challenges
}

#[cfg(test)]
mod tests {
    use super::*;
    use consensus::{
        block_reward, compute_merkle_root, compute_spot_check_dot, compute_work_hash,
        derive_spot_check_indices, generate_matrices, Block, SpotCheck, SPOT_CHECK_COUNT,
    };
    use pouw_miner::{execute_compute_job, ComputeBackend};
    use pouw_miner::{mine_header, ComputeJobPayload, MineParams};
    use storage::{blobs::BlobStore, ChainStore};
    use utxo::{
        FraudVerified, OutPoint, OutputLock, SigningKey, Transaction, TxInput, TxKind, TxOutput,
        CHALLENGE_WINDOW, MIN_CHALLENGE_BOND,
    };

    /// Helper: mine and commit a block at `height` on top of the current tip.
    fn mine_block(
        state: &NodeState,
        backend: &ComputeBackend,
        txs: Vec<Transaction>,
        miner_addr: utxo::Hash,
    ) {
        mine_block_in_mode(
            state,
            backend,
            txs,
            miner_addr,
            consensus::PouwMode::FallbackGemm,
        )
        .unwrap();
    }

    fn mine_block_in_mode(
        state: &NodeState,
        backend: &ComputeBackend,
        txs: Vec<Transaction>,
        miner_addr: utxo::Hash,
        mode: consensus::PouwMode,
    ) -> anyhow::Result<()> {
        let (tip_h, tip_hash, _) = state.store.tip().unwrap().unwrap();
        let height = tip_h + 1;
        let target = state.next_difficulty_target().unwrap();
        let mut all = vec![Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height),
                lock: OutputLock::PqcHash(miner_addr),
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
                mode,
                matrix_dim: consensus::POUW_MATRIX_DIM,
                accept_target: None,
                nonce_start: 0,
            },
        );
        state.store.commit_block(&Block { header, txs: all })
    }

    /// The claim solo miners and the pool put in their blocks: valid against
    /// consensus re-execution, bonded to the claiming key, and mined in the
    /// `PaidJob` mode the pool derives from its template.
    #[test]
    fn test_built_job_claim_is_accepted_and_bonds_the_claimer() {
        let dir = std::env::temp_dir().join(format!("pearlite_built_claim_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ChainStore::open(dir.join("chain.redb")).unwrap();
        let blobs = BlobStore::open(dir.join("blobs")).unwrap();
        let backend = ComputeBackend::new_auto();
        let buyer = SigningKey::generate();
        let pool = SigningKey::generate();
        let buyer_addr = buyer.address();

        let state = NodeState::new(store, blobs, 60);
        state.store.set_coinbase_bond_required(false).unwrap();
        state.ensure_genesis(buyer_addr).unwrap();
        mine_block(&state, &backend, vec![], buyer_addr);
        mine_block(&state, &backend, vec![], buyer_addr);

        let payload = ComputeJobPayload {
            dim: 4,
            layers: 2,
            weights_a: (0..16).map(|v| v as i8 - 8).collect(),
            input_b: (0..16).map(|v| 8 - v as i8).collect(),
        };
        let utxos = state.store.load_utxo_set().unwrap();
        let (funding_op, funding_amount) = utxos
            .entries
            .iter()
            .filter(|(_, out)| matches!(out.lock, OutputLock::PqcHash(h) if h == buyer_addr))
            .map(|(op, out)| (*op, out.amount))
            .max_by_key(|(_, amount)| *amount)
            .unwrap();
        let job_amount = 20_000;
        let mut escrow = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![TxInput {
                prev_out: funding_op,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: vec![],
            }],
            outputs: vec![
                TxOutput {
                    amount: job_amount,
                    lock: OutputLock::JobEscrow {
                        model_hash: payload.model_hash(),
                        input_hash: payload.input_hash(),
                        work_units: 32,
                        expiry_height: 1_000,
                        buyer_pubkey_hash: buyer_addr,
                        min_vram_mb: utxo::DEFAULT_MIN_VRAM_MB,
                    },
                },
                TxOutput {
                    amount: funding_amount - job_amount - 1,
                    lock: OutputLock::PqcHash(buyer_addr),
                },
            ],
        };
        escrow.sign_all(
            &buyer,
            &utxos.spent_outputs(&escrow).unwrap(),
            &state.store.chain_id().unwrap(),
        );
        mine_block(&state, &backend, vec![escrow.clone()], buyer_addr);
        state.register_peer_job_payload(payload).unwrap();

        let height = state.store.tip().unwrap().unwrap().0 + 1;
        let mut utxos = state.store.load_utxo_set().unwrap();
        let (claim, _fee, mode) = state
            .build_job_claim(&mut utxos, height, &pool)
            .expect("an open, paid-for job is claimable");
        assert_eq!(
            crate::pool::template_mode(std::slice::from_ref(&claim)),
            mode
        );
        let consensus::PouwMode::PaidJob { job_txid, .. } = mode else {
            panic!("a claim block is mined in PaidJob mode");
        };
        assert_eq!(job_txid, escrow.txid());
        assert!(matches!(
            claim.outputs[0].lock,
            OutputLock::ChallengeLocked { miner_pubkey_hash, unlock_height, .. }
                if miner_pubkey_hash == pool.address()
                    && unlock_height == height + utxo::CHALLENGE_WINDOW
        ));
        assert_eq!(
            claim.outputs[0].amount,
            job_amount - job_amount * 500 / 10_000
        );

        // Consensus re-executes the claim and checks the PaidJob header against it.
        mine_block_in_mode(&state, &backend, vec![claim], buyer_addr, mode).unwrap();
        assert!(state.open_escrows().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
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
        let verifier = SigningKey::generate();
        let verifier_addr = verifier.address();

        let state = NodeState::new(store, blobs, 60);
        state.store.set_coinbase_bond_required(false).unwrap();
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
        state
            .add_verified_block_challenge(challenges[0].clone())
            .expect("verified block challenge must enter the mempool");
        assert!(matches!(
            challenges[0].kind,
            TxKind::BlockChallenge { block_height } if block_height == 1
        ));
        let block_challenge_fee =
            challenges[0].canonical_size() as u64 * consensus::MIN_RELAY_FEE_PER_BYTE;
        assert_eq!(
            challenges[0].outputs[0].amount,
            block_reward(1) - block_challenge_fee
        );
        assert_eq!(
            challenges[0].outputs[0].lock,
            OutputLock::PqcHash(verifier_addr)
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

        let buyer = SigningKey::generate();
        let miner = SigningKey::generate();
        let verifier = SigningKey::generate();
        let buyer_addr = buyer.address();
        let miner_addr = miner.address();
        let verifier_addr = verifier.address();

        let state = NodeState::new(store, blobs, 60);
        state.store.set_coinbase_bond_required(false).unwrap();
        state.ensure_genesis(buyer_addr).unwrap();
        // Light mode lets the fraudulent claim enter so the watcher can prove it;
        // full nodes would reject it at commit time.
        state.store.set_full_verification(false).unwrap();

        // A real job payload, registered so the watcher can re-execute it.
        let payload = ComputeJobPayload {
            dim: 4,
            layers: 1,
            weights_a: (0..16).map(|v| v as i8 - 8).collect(),
            input_b: (0..16).map(|v| 8 - v as i8).collect(),
        };
        let (model_hash, input_hash) = state.register_job_payload(payload.clone(), false).unwrap();
        let (real_hash, _, real_roots) = execute_compute_job(&backend, &payload).unwrap();

        // Genesis has a zero subsidy (the launch ramp starts at zero). Mine one
        // block to the buyer so the test has real coins to escrow.
        mine_block(&state, &backend, vec![], buyer_addr);
        let (funding_op, funding_amount) = state
            .store
            .load_utxo_set()
            .unwrap()
            .entries
            .into_iter()
            .find(|(_, out)| {
                out.amount > 1_000 && matches!(out.lock, OutputLock::PqcHash(h) if h == buyer_addr)
            })
            .map(|(op, out)| (op, out.amount))
            .unwrap();
        let job_amount = 1_000;

        // Split into two sequential blocks so each escrow has a distinct funding output.
        let mut escrow_a = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![TxInput {
                prev_out: funding_op,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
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
                        min_vram_mb: utxo::DEFAULT_MIN_VRAM_MB,
                    },
                },
                TxOutput {
                    amount: funding_amount - job_amount - 1,
                    lock: OutputLock::PqcHash(buyer_addr),
                },
            ],
        };
        escrow_a.sign_all(
            &buyer,
            &state
                .store
                .load_utxo_set()
                .unwrap()
                .spent_outputs(&escrow_a)
                .unwrap(),
            &state.store.chain_id().unwrap(),
        );
        mine_block(&state, &backend, vec![escrow_a.clone()], miner_addr);

        let change_a = funding_amount - job_amount - 1;
        let mut escrow_b = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: escrow_a.txid(),
                    vout: 1,
                },
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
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
                        min_vram_mb: utxo::DEFAULT_MIN_VRAM_MB,
                    },
                },
                TxOutput {
                    amount: change_a - job_amount - 1,
                    lock: OutputLock::PqcHash(buyer_addr),
                },
            ],
        };
        escrow_b.sign_all(
            &buyer,
            &state
                .store
                .load_utxo_set()
                .unwrap()
                .spent_outputs(&escrow_b)
                .unwrap(),
            &state.store.chain_id().unwrap(),
        );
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
                kind: TxKind::JobClaim {
                    output_hash,
                    layer_roots: if output_hash == real_hash {
                        real_roots.clone()
                    } else {
                        vec![output_hash]
                    },
                    payload: payload.clone(),
                },
                inputs: vec![TxInput {
                    prev_out: OutPoint {
                        txid: escrow.txid(),
                        vout: 0,
                    },
                    sig_type: utxo::SigType::MlDsa44,
                    pubkey: Vec::new(),
                    signature: vec![],
                }],
                outputs: vec![TxOutput {
                    amount: job_amount - job_amount * 500 / 10_000,
                    lock: OutputLock::ChallengeLocked {
                        miner_pubkey_hash: miner_addr,
                        unlock_height: height + CHALLENGE_WINDOW,
                        job_txid: escrow.txid(),
                        claimed_output_hash: output_hash,
                    },
                }],
            };
            claim.sign_all(
                miner,
                &state
                    .store
                    .load_utxo_set()
                    .unwrap()
                    .spent_outputs(&claim)
                    .unwrap(),
                &state.store.chain_id().unwrap(),
            );
            claim
        };

        let honest_claim = make_claim(&escrow_a, real_hash, &miner, claim_height);
        mine_block(&state, &backend, vec![honest_claim.clone()], miner_addr);
        let fraudulent_claim = make_claim(&escrow_b, lie, &miner, claim_height + 1);
        mine_block(&state, &backend, vec![fraudulent_claim.clone()], miner_addr);

        // Fund the verifier's challenge bond with a spendable coinbase.
        mine_block(&state, &backend, vec![], verifier_addr);

        // Only the dishonest claim is challenged.
        let mut checked_claims = HashSet::new();
        let mut bond_warned = false;
        let challenges =
            detect_fraudulent_claims(&state, &verifier, &mut checked_claims, &mut bond_warned);
        assert_eq!(challenges.len(), 1, "expected exactly one fraud proof");
        state
            .add_verified_job_challenge(challenges[0].clone())
            .expect("verified job challenge must enter the mempool");
        // The honest claim was re-executed once and remembered; a second scan
        // must not charge for it again.
        assert!(
            checked_claims.contains(&honest_claim.txid()),
            "an honest claim must be cached as checked"
        );
        assert!(
            !checked_claims.contains(&fraudulent_claim.txid()),
            "a fraudulent claim stays out of the cache so it is re-reported"
        );
        // M6: a proof relayed by a peer is proved at admission, so a watcher that
        // does not mine can still get its proof into someone else's block.
        // A second state (standing in for the peer) accepts the same proof through
        // the peer path rather than the watcher-only path.
        assert!(
            state.fraud_proof_is_valid(&challenges[0]),
            "the watcher's proof must satisfy admission-time re-proof"
        );
        // A forged job challenge must not pass that same check.
        let mut bogus = challenges[0].clone();
        if let TxKind::Challenge {
            actual_output_hash, ..
        } = &mut bogus.kind
        {
            *actual_output_hash = [0xabu8; 32];
        }
        assert!(
            !state.fraud_proof_is_valid(&bogus),
            "a challenge carrying garbage must not be relayable"
        );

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
        let claim_amount = job_amount - job_amount * 500 / 10_000;
        let bond_amount = state
            .store
            .load_utxo_set()
            .unwrap()
            .entries
            .values()
            .find(|out| {
                out.amount >= MIN_CHALLENGE_BOND
                    && matches!(&out.lock, OutputLock::PqcHash(h) if *h == verifier_addr)
            })
            .unwrap()
            .amount;
        let challenge_fee = challenge.canonical_size() as u64 * consensus::MIN_RELAY_FEE_PER_BYTE;
        assert_eq!(
            challenge.outputs[0].amount,
            claim_amount + bond_amount - challenge_fee
        );
        assert_eq!(
            challenge.outputs[0].lock,
            OutputLock::PqcHash(verifier.address())
        );

        // Executing the challenge removes the liar's claim and pays the verifier.
        let mut utxos = state.store.load_utxo_set().unwrap();
        let height = state.store.tip().unwrap().unwrap().0 + 1;
        utxos
            .apply_tx_with_fraud(challenge, height, 0, FraudVerified::job())
            .unwrap();
        assert_eq!(
            utxos.balance_of(&verifier.address()),
            claim_amount + bond_amount - challenge_fee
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

    #[test]
    fn test_mempool_proves_job_claims_and_rejects_coinbase() {
        let dir =
            std::env::temp_dir().join(format!("pearlite_mempool_claim_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ChainStore::open(dir.join("chain.redb")).unwrap();
        let blobs = BlobStore::open(dir.join("blobs")).unwrap();
        let backend = ComputeBackend::new_auto();
        let buyer = SigningKey::generate();
        let miner = SigningKey::generate();
        let buyer_addr = buyer.address();
        let miner_addr = miner.address();

        let state = NodeState::new(store, blobs, 60);
        state.store.set_coinbase_bond_required(false).unwrap();
        state.ensure_genesis(buyer_addr).unwrap();
        // Launch-ramp rewards are small; two blocks fund a fee-paying escrow.
        mine_block(&state, &backend, vec![], buyer_addr);
        mine_block(&state, &backend, vec![], buyer_addr);

        let payload = ComputeJobPayload {
            dim: 4,
            layers: 2,
            weights_a: (0..16).map(|v| v as i8 - 8).collect(),
            input_b: (0..16).map(|v| 8 - v as i8).collect(),
        };
        let (funding_op, funding_amount) = state
            .store
            .load_utxo_set()
            .unwrap()
            .entries
            .into_iter()
            .filter(|(_, out)| matches!(out.lock, OutputLock::PqcHash(h) if h == buyer_addr))
            .map(|(op, out)| (op, out.amount))
            .max_by_key(|(_, amount)| *amount)
            .unwrap();
        let job_amount = 20_000;
        assert!(funding_amount > job_amount + 1);
        let mut escrow = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![TxInput {
                prev_out: funding_op,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: vec![],
            }],
            outputs: vec![
                TxOutput {
                    amount: job_amount,
                    lock: OutputLock::JobEscrow {
                        model_hash: payload.model_hash(),
                        input_hash: payload.input_hash(),
                        work_units: 32,
                        expiry_height: 1_000,
                        buyer_pubkey_hash: buyer_addr,
                        min_vram_mb: utxo::DEFAULT_MIN_VRAM_MB,
                    },
                },
                TxOutput {
                    amount: funding_amount - job_amount - 1,
                    lock: OutputLock::PqcHash(buyer_addr),
                },
            ],
        };
        escrow.sign_all(
            &buyer,
            &state
                .store
                .load_utxo_set()
                .unwrap()
                .spent_outputs(&escrow)
                .unwrap(),
            &state.store.chain_id().unwrap(),
        );

        // A peer's payload is refused until an escrow pays for it.
        let err = state
            .register_peer_job_payload(payload.clone())
            .unwrap_err()
            .to_string();
        assert!(err.contains("no open JobEscrow"), "unexpected error: {err}");
        mine_block(&state, &backend, vec![escrow.clone()], miner_addr);
        state
            .register_peer_job_payload(payload.clone())
            .expect("payload with a confirmed escrow is accepted");
        assert_eq!(state.open_escrows().unwrap().len(), 1);
        assert_eq!(
            state.prune_job_payloads().unwrap(),
            0,
            "escrow is still open"
        );

        let height = state.store.tip().unwrap().unwrap().0 + 1;
        let (real_hash, _, real_roots) = execute_compute_job(&backend, &payload).unwrap();
        let claim = |output_hash: utxo::Hash, roots: Vec<utxo::Hash>| {
            let mut tx = Transaction {
                kind: TxKind::JobClaim {
                    output_hash,
                    layer_roots: roots,
                    payload: payload.clone(),
                },
                inputs: vec![TxInput {
                    prev_out: OutPoint {
                        txid: escrow.txid(),
                        vout: 0,
                    },
                    sig_type: utxo::SigType::MlDsa44,
                    pubkey: Vec::new(),
                    signature: vec![],
                }],
                outputs: vec![TxOutput {
                    // Leaves a relay fee (1 nacre/byte) on top of the 5% burn.
                    amount: job_amount / 4,
                    lock: OutputLock::ChallengeLocked {
                        miner_pubkey_hash: miner_addr,
                        unlock_height: height + CHALLENGE_WINDOW,
                        job_txid: escrow.txid(),
                        claimed_output_hash: output_hash,
                    },
                }],
            };
            tx.sign_all(
                &miner,
                &state
                    .store
                    .load_utxo_set()
                    .unwrap()
                    .spent_outputs(&tx)
                    .unwrap(),
                &state.store.chain_id().unwrap(),
            );
            tx
        };

        // A claim with a fabricated output passes plain UTXO checks and pays a
        // fee, so without proof it would poison every block template.
        let mut lie = real_hash;
        lie[0] ^= 0xff;
        let mut lying_roots = real_roots.clone();
        *lying_roots.last_mut().unwrap() = lie;
        let err = state
            .add_to_mempool(claim(lie, lying_roots))
            .unwrap_err()
            .to_string();
        assert!(err.contains("re-execution"), "unexpected error: {err}");
        assert!(state.mempool_snapshot().is_empty());

        // Peers may not relay claims (anyone could copy one and re-sign it).
        let honest = claim(real_hash, real_roots);
        let err = state.add_peer_tx(honest.clone()).unwrap_err().to_string();
        assert!(err.contains("not relayed"), "unexpected error: {err}");

        // A local claim is accepted, kept off the gossip channel, and can be put
        // in a valid template.
        let mut gossip = state.gossip_tx.subscribe();
        state
            .add_to_mempool(honest)
            .expect("honest claim must enter the mempool");
        assert!(gossip.try_recv().is_err(), "claims must not be broadcast");
        let mut utxos = state.store.load_utxo_set().unwrap();
        let (txs, fees) = state.select_template_txs(&mut utxos, height, 0, 0);
        assert_eq!(txs.len(), 1);
        assert!(fees > 0);

        // Once the claim is mined the escrow is gone and its payload can be pruned.
        mine_block(&state, &backend, txs, miner_addr);
        assert!(state.open_escrows().unwrap().is_empty());
        assert_eq!(state.prune_job_payloads().unwrap(), 1);
        assert!(state
            .get_job_payload(&payload.model_hash(), &payload.input_hash())
            .is_none());

        // A zero-value coinbase must never be relayed into templates.
        let coinbase = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![],
        };
        let err = state.add_to_mempool(coinbase).unwrap_err().to_string();
        assert!(err.contains("coinbase"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
