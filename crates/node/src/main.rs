use anyhow::Result;
use clap::{Parser, Subcommand};
use consensus::{block_reward, compute_merkle_root, verify_pouw_certificate, Block, PouwMode};
use ed25519_dalek::SigningKey;
use pouw_miner::{mine_header, run_benchmark, ComputeBackend, MineParams};
use rand::rngs::OsRng;
use std::time::{SystemTime, UNIX_EPOCH};
use utxo::{
    pubkey_hash, OutPoint, OutputLock, Transaction, TxInput, TxKind, TxOutput, UtxoSet,
    CHALLENGE_WINDOW,
};

#[derive(Parser)]
#[command(name = "node", about = "PoUW L1 Node & Devnet Runner")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run cross-vendor wgpu INT8 GEMM benchmark and verify bit-exact CPU match.
    Bench {
        #[arg(long, default_value_t = 128)]
        dim: u32,
        #[arg(long, default_value_t = 5)]
        iters: u32,
    },
    /// Run a local PoUW devnet demonstrating Coinbase, JobEscrow, JobClaim, and FallbackGemm.
    Devnet {
        #[arg(long, default_value_t = 4)]
        blocks: u64,
        #[arg(long, default_value_t = 64)]
        dim: u32,
    },
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let backend = ComputeBackend::new_auto();

    match cli.command {
        Commands::Bench { dim, iters } => {
            println!("Backend: {}", backend.description());
            let r = run_benchmark(&backend, dim, iters);
            println!(
                "INT8 GEMM ({}x{}, {} iters): {:.4}s | {:.3} GOPS | Bit-exact CPU match: {}",
                r.dim, r.dim, r.iters, r.total_secs, r.gops, r.bit_exact_cpu_match
            );
        }
        Commands::Devnet { blocks, dim } => {
            println!("=== Starting Local PoUW Devnet ===");
            println!("Compute Backend: {}", backend.description());

            let miner_key = SigningKey::generate(&mut OsRng);
            let buyer_key = SigningKey::generate(&mut OsRng);
            let miner_addr = pubkey_hash(&miner_key.verifying_key().to_bytes());
            let buyer_addr = pubkey_hash(&buyer_key.verifying_key().to_bytes());

            // Easy devnet target (~1/16 hash difficulty for fast local demo)
            let mut target = [0xffu8; 32];
            target[0] = 0x1f;

            let mut utxos = UtxoSet::new();
            let mut prev_hash = [0u8; 32];
            let mut buyer_utxo: Option<OutPoint> = None;
            let mut escrow_utxo: Option<(OutPoint, [u8; 32])> = None;

            for height in 1..=blocks {
                let reward = block_reward(height);
                let mut txs = Vec::new();
                let mut mode = PouwMode::FallbackGemm;

                if height == 1 {
                    // Split block 1 coinbase to fund buyer & miner for the demo
                    let cb = Transaction {
                        kind: TxKind::Coinbase { height },
                        inputs: vec![],
                        outputs: vec![
                            TxOutput {
                                amount: reward / 2,
                                lock: OutputLock::PubKeyHash(miner_addr),
                            },
                            TxOutput {
                                amount: reward - reward / 2,
                                lock: OutputLock::PubKeyHash(buyer_addr),
                            },
                        ],
                    };
                    buyer_utxo = Some(OutPoint {
                        txid: cb.txid(),
                        vout: 1,
                    });
                    txs.push(cb);
                } else if height == 2 {
                    let cb = Transaction {
                        kind: TxKind::Coinbase { height },
                        inputs: vec![],
                        outputs: vec![TxOutput {
                            amount: reward,
                            lock: OutputLock::PubKeyHash(miner_addr),
                        }],
                    };
                    txs.push(cb);

                    if let Some(prev_out) = buyer_utxo.take() {
                        let available = utxos.entries[&prev_out].amount;
                        let job_fee = 1_000_000;
                        let mut escrow_tx = Transaction {
                            kind: TxKind::JobEscrow,
                            inputs: vec![TxInput {
                                prev_out,
                                pubkey: [0; 32],
                                signature: vec![],
                            }],
                            outputs: vec![
                                TxOutput {
                                    amount: job_fee,
                                    lock: OutputLock::JobEscrow {
                                        model_hash: [0xaa; 32],
                                        input_hash: [0xbb; 32],
                                        work_units: 50_000,
                                        expiry_height: height + 50,
                                        buyer_pubkey_hash: buyer_addr,
                                    },
                                },
                                TxOutput {
                                    amount: available - job_fee - 1000,
                                    lock: OutputLock::PubKeyHash(buyer_addr),
                                },
                            ],
                        };
                        escrow_tx.sign_all(&buyer_key);
                        escrow_utxo = Some((
                            OutPoint {
                                txid: escrow_tx.txid(),
                                vout: 0,
                            },
                            escrow_tx.txid(),
                        ));
                        txs.push(escrow_tx);
                    }
                } else {
                    let cb = Transaction {
                        kind: TxKind::Coinbase { height },
                        inputs: vec![],
                        outputs: vec![TxOutput {
                            amount: reward,
                            lock: OutputLock::PubKeyHash(miner_addr),
                        }],
                    };
                    txs.push(cb);

                    if let Some((prev_out, job_txid)) = escrow_utxo.take() {
                        let amount = utxos.entries[&prev_out].amount;
                        let out_hash = *blake3::hash(b"verified_ai_inference_output").as_bytes();
                        let mut claim_tx = Transaction {
                            kind: TxKind::JobClaim {
                                output_hash: out_hash,
                            },
                            inputs: vec![TxInput {
                                prev_out,
                                pubkey: [0; 32],
                                signature: vec![],
                            }],
                            outputs: vec![TxOutput {
                                amount,
                                lock: OutputLock::ChallengeLocked {
                                    miner_pubkey_hash: miner_addr,
                                    unlock_height: height + CHALLENGE_WINDOW,
                                    job_txid,
                                    claimed_output_hash: out_hash,
                                },
                            }],
                        };
                        claim_tx.sign_all(&miner_key);
                        mode = PouwMode::PaidJob {
                            job_txid,
                            output_hash: out_hash,
                        };
                        txs.push(claim_tx);
                    }
                }

                let merkle_root = compute_merkle_root(&txs);
                let header = mine_header(
                    &backend,
                    MineParams {
                        height,
                        prev_hash,
                        merkle_root,
                        timestamp: now_secs(),
                        difficulty_target: target,
                        mode: mode.clone(),
                        matrix_dim: dim,
                    },
                );
                let block = Block { header, txs };

                // Full node verification
                verify_pouw_certificate(&block.header)?;
                let mut total_fees = 0u64;
                for (idx, tx) in block.txs.iter().enumerate() {
                    let max_cb = if idx == 0 { reward + total_fees } else { 0 };
                    total_fees += utxos.apply_tx(tx, height, max_cb)?;
                }

                prev_hash = block.header.block_hash();
                println!(
                    "Block #{height} | hash={}.. | nonce={} | txs={} | mode={:?}",
                    hex::encode(&prev_hash[..6]),
                    block.header.nonce,
                    block.txs.len(),
                    mode
                );
            }

            println!(
                "Devnet complete! Miner balance: {} | Buyer balance: {}",
                utxos.balance_of(&miner_addr),
                utxos.balance_of(&buyer_addr)
            );
        }
    }

    Ok(())
}
