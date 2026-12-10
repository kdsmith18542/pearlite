use crate::p2p::read_line_max;
use crate::state::{NodeState, P2pMessage};
use anyhow::{anyhow, ensure, Result};
use consensus::{
    block_reward, compute_merkle_root, median_time_past, verify_pouw_full_work, Block, BlockHeader,
    PouwMode, MEDIAN_TIME_PAST_WINDOW, POUW_MATRIX_DIM,
};
use pouw_miner::{mine_header, ComputeBackend, MineParams};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream as AsyncTcpStream};
use tokio::sync::Semaphore;
use utxo::{
    Hash, OutputLock, SigningKey, Transaction, TxInput, TxKind, TxOutput, CHALLENGE_WINDOW,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PoolMessage {
    Authorize {
        worker_addr_hex: String,
    },
    WorkTemplate {
        height: u64,
        prev_hash: Hash,
        merkle_root: Hash,
        timestamp: u64,
        difficulty_target: Hash,
        share_target: Hash,
        matrix_dim: u32,
        mode: PouwMode,
    },
    SubmitShare {
        worker_addr_hex: String,
        header: BlockHeader,
    },
    ShareResult {
        accepted: bool,
        reason: String,
        worker_shares: u64,
        total_shares: u64,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolAccounting {
    pub shares: HashMap<String, u64>,
    pub total_shares: u64,
    pub blocks_found: u64,
}

impl PoolAccounting {
    /// Load share accounting from disk, or start empty.
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Atomically persist share accounting (write temp file, then rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Flush share accounting at most this often, so a busy pool doesn't rewrite the
/// file on every share (SSD endurance on long-running hosts).
const SHARE_FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// Maximum accepted pool message length.
const MAX_POOL_LINE: usize = 256 * 1024;
/// Maximum concurrent pool worker connections.
const MAX_POOL_CONNECTIONS: usize = 128;

/// Returns true the first time a work hash is seen; false for replays.
pub fn is_new_share(seen: &mut HashSet<Hash>, work_hash: Hash) -> bool {
    seen.insert(work_hash)
}

/// Global (cross-connection) replay check. A worker can reconnect, but the pool
/// must not credit the same header twice.
pub fn is_new_global_share(seen: &Arc<Mutex<HashSet<Hash>>>, work_hash: Hash) -> bool {
    let mut seen = seen.lock().unwrap();
    is_new_share(&mut seen, work_hash)
}

/// Pro-rata payout split: `distributable` is shared by weight, dropping dust below `min_payout`.
pub fn split_payouts(
    shares: &HashMap<String, u64>,
    total_shares: u64,
    distributable: u64,
    min_payout: u64,
) -> Vec<(String, u64)> {
    if total_shares == 0 {
        return vec![];
    }
    let mut out: Vec<(String, u64)> = shares
        .iter()
        .map(|(addr, weight)| {
            let amount =
                ((distributable as u128) * (*weight as u128) / (total_shares as u128)) as u64;
            (addr.clone(), amount)
        })
        .filter(|(_, amount)| *amount >= min_payout.max(1))
        .collect();
    out.sort();
    out
}

/// Fully verify a submitted share: spot checks plus the complete GEMM
/// commitment, then the easier share target. Spot checks alone are not proof.
pub fn verify_share(header: &BlockHeader, share_target: &Hash) -> Result<Hash> {
    let work_hash = verify_pouw_full_work(header)?;
    ensure!(
        work_hash <= *share_target,
        "share does not meet share target"
    );
    Ok(work_hash)
}

type TemplateReply = (String, Vec<Transaction>, Hash, u64, Hash, Hash, u64);

pub fn make_share_target(network_target: &Hash) -> Hash {
    let prefix = u64::from_be_bytes(network_target[..8].try_into().unwrap()).max(1);
    let easier = prefix.saturating_mul(4);
    let mut out = [0xffu8; 32];
    out[..8].copy_from_slice(&easier.to_be_bytes());
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A template timestamp that is strictly greater than median-time-past even when
/// several shares/blocks are found in the same wall-clock second.
fn template_timestamp(recent: &[BlockHeader], now: u64) -> u64 {
    let mtp = median_time_past(recent).unwrap_or(0);
    now.max(mtp.saturating_add(1))
}

pub async fn start_pool_server(
    listen_addr: String,
    state: Arc<NodeState>,
    pool_addr: Hash,
    shares_path: PathBuf,
) -> Result<()> {
    let listener = TcpListener::bind(&listen_addr).await?;
    let accounting = Arc::new(Mutex::new(PoolAccounting::load(&shares_path)));
    let seen_shares = Arc::new(Mutex::new(HashSet::new()));
    let connections = Arc::new(Semaphore::new(MAX_POOL_CONNECTIONS));
    println!(
        "Stratum-PRLT Pool listening on {listen_addr} (shares: {})",
        shares_path.display()
    );

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(permit) = Arc::clone(&connections).acquire_owned().await else {
                break;
            };
            let st = Arc::clone(&state);
            let acc = Arc::clone(&accounting);
            let shares = shares_path.clone();
            let seen = Arc::clone(&seen_shares);
            tokio::spawn(async move {
                let _permit = permit;
                let _ = handle_worker(stream, st, acc, pool_addr, shares, seen).await;
            });
        }
    });

    Ok(())
}

async fn handle_worker(
    stream: AsyncTcpStream,
    state: Arc<NodeState>,
    accounting: Arc<Mutex<PoolAccounting>>,
    pool_addr: Hash,
    shares_path: PathBuf,
    seen_shares: Arc<Mutex<HashSet<Hash>>>,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    let send_template = |cached: &mut Option<(u64, Hash, u64, u64)>,
                         cached_txs: &mut Vec<Transaction>,
                         cached_target: &mut Hash|
     -> Option<TemplateReply> {
        let Ok(Some((tip_h, tip_hash, _))) = state.store.tip() else {
            return None;
        };
        let height = tip_h + 1;
        let rev = state.mempool_revision();

        // Reuse the template while the tip and mempool are unchanged.
        if let Some((h, hash, r, timestamp)) = *cached {
            if h == height && hash == tip_hash && r == rev {
                let msg = PoolMessage::WorkTemplate {
                    height,
                    prev_hash: tip_hash,
                    merkle_root: compute_merkle_root(cached_txs),
                    timestamp,
                    difficulty_target: *cached_target,
                    share_target: make_share_target(cached_target),
                    matrix_dim: POUW_MATRIX_DIM,
                    mode: PouwMode::FallbackGemm,
                };
                let merkle_root = compute_merkle_root(cached_txs);
                let line = serde_json::to_string(&msg).ok()?;
                return Some((
                    line,
                    cached_txs.clone(),
                    *cached_target,
                    height,
                    tip_hash,
                    merkle_root,
                    timestamp,
                ));
            }
        }

        let network_target = state.next_difficulty_target().unwrap_or([0x1f; 32]);
        let share_target = make_share_target(&network_target);

        // Include only mempool txs that are still valid against the tip and
        // claim their fees in the pool coinbase.
        let Ok(mut utxos) = state.store.load_utxo_set() else {
            return None;
        };
        let mut fees = 0u64;
        let mut included: Vec<Transaction> = Vec::new();
        for tx in state.mempool_snapshot_by_fee_rate() {
            let block_verified = matches!(tx.kind, TxKind::BlockChallenge { .. });
            let job_verified = matches!(tx.kind, TxKind::Challenge { .. });
            if let Ok(outcome) =
                utxos.apply_tx_with_fraud(&tx, height, 0, block_verified, job_verified)
            {
                fees = fees.saturating_add(outcome.fee);
                included.push(tx);
            }
        }

        let cb = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height).saturating_add(fees),
                lock: OutputLock::BlockReward {
                    miner_pubkey_hash: pool_addr,
                    unlock_height: height + CHALLENGE_WINDOW,
                    block_height: height,
                },
            }],
        };
        let mut txs = vec![cb];
        txs.extend(included);
        let merkle_root = compute_merkle_root(&txs);

        let recent = state
            .store
            .recent_headers(MEDIAN_TIME_PAST_WINDOW)
            .unwrap_or_default();
        let timestamp = template_timestamp(&recent, now_secs());
        *cached = Some((height, tip_hash, rev, timestamp));
        *cached_txs = txs.clone();
        *cached_target = network_target;

        let msg = PoolMessage::WorkTemplate {
            height,
            prev_hash: tip_hash,
            merkle_root,
            timestamp,
            difficulty_target: network_target,
            share_target,
            matrix_dim: POUW_MATRIX_DIM,
            mode: PouwMode::FallbackGemm,
        };
        let line = serde_json::to_string(&msg).ok()?;
        Some((
            line,
            txs,
            network_target,
            height,
            tip_hash,
            merkle_root,
            timestamp,
        ))
    };

    let mut current_txs: Vec<Transaction> = Vec::new();
    let mut current_net_target = [0x1fu8; 32];
    let mut current_template: Option<(u64, Hash, Hash, u64, Hash)> = None;
    let mut authorized_worker: Option<String> = None;
    let mut last_flush = Instant::now();
    // Cache the last built template; rebuilding it per share re-reads the whole
    // UTXO set, which is the pool's hottest path at high share rates.
    let mut cached: Option<(u64, Hash, u64, u64)> = None;
    let mut cached_txs: Vec<Transaction> = Vec::new();
    let mut cached_target = [0x1fu8; 32];

    while let Ok(Some(line)) = read_line_max(&mut reader, MAX_POOL_LINE).await {
        let Ok(msg) = serde_json::from_str::<PoolMessage>(&line) else {
            continue;
        };
        match msg {
            PoolMessage::Authorize { worker_addr_hex } => {
                let valid = hex::decode(&worker_addr_hex)
                    .map(|b| b.len() == 32)
                    .unwrap_or(false);
                if !valid {
                    continue;
                }
                authorized_worker = Some(worker_addr_hex.clone());
                println!("Pool: worker authorized {worker_addr_hex}");
                if let Some((tmpl, txs, net_t, h, prev, merkle, ts)) =
                    send_template(&mut cached, &mut cached_txs, &mut cached_target)
                {
                    current_txs = txs;
                    current_net_target = net_t;
                    current_template = Some((h, prev, merkle, ts, net_t));
                    writer.write_all(format!("{tmpl}\n").as_bytes()).await?;
                }
            }
            PoolMessage::SubmitShare {
                worker_addr_hex,
                header,
            } => {
                let Some((tmpl_height, tmpl_prev, tmpl_merkle, tmpl_ts, tmpl_target)) =
                    current_template
                else {
                    continue;
                };
                if authorized_worker.as_deref() != Some(worker_addr_hex.as_str())
                    || header.height != tmpl_height
                    || header.prev_hash != tmpl_prev
                    || header.merkle_root != tmpl_merkle
                    || header.timestamp != tmpl_ts
                    || header.difficulty_target != tmpl_target
                    || !matches!(header.pouw_cert.mode, PouwMode::FallbackGemm)
                {
                    let res = {
                        let acc = accounting.lock().unwrap();
                        PoolMessage::ShareResult {
                            accepted: false,
                            reason: "stale or mismatched work template".to_string(),
                            worker_shares: *acc.shares.get(&worker_addr_hex).unwrap_or(&0),
                            total_shares: acc.total_shares,
                        }
                    };
                    let s = serde_json::to_string(&res)?;
                    writer.write_all(format!("{s}\n").as_bytes()).await?;
                    continue;
                }
                let share_target = make_share_target(&current_net_target);
                let res = match verify_share(&header, &share_target) {
                    Ok(work_hash) => {
                        if !is_new_global_share(&seen_shares, work_hash) {
                            // Replaying an identical header must not earn extra credit.
                            let acc = accounting.lock().unwrap();
                            PoolMessage::ShareResult {
                                accepted: false,
                                reason: "duplicate share".to_string(),
                                worker_shares: *acc.shares.get(&worker_addr_hex).unwrap_or(&0),
                                total_shares: acc.total_shares,
                            }
                        } else {
                            let (ws, ts) = {
                                let mut acc = accounting.lock().unwrap();
                                let entry = acc.shares.entry(worker_addr_hex.clone()).or_insert(0);
                                *entry += 1;
                                let ws = *entry;
                                acc.total_shares += 1;
                                if last_flush.elapsed() >= SHARE_FLUSH_INTERVAL {
                                    if let Err(e) = acc.save(&shares_path) {
                                        eprintln!("Pool: failed to persist shares: {e}");
                                    }
                                    last_flush = Instant::now();
                                }
                                (ws, acc.total_shares)
                            };
                            if work_hash <= current_net_target {
                                // Header already commits to the network target, so submit as-is.
                                let block = Block {
                                    header,
                                    txs: current_txs.clone(),
                                };
                                match state.store.commit_block(&block) {
                                    Ok(()) => {
                                        state.on_block_committed(&block);
                                        let mut acc = accounting.lock().unwrap();
                                        acc.blocks_found += 1;
                                        let _ = acc.save(&shares_path);
                                        last_flush = Instant::now();
                                        drop(acc);
                                        let _ = state
                                            .gossip_tx
                                            .send(P2pMessage::NewBlock(Box::new(block)));
                                    }
                                    Err(e) => {
                                        eprintln!("Pool: block candidate rejected: {e}");
                                    }
                                }
                            }
                            PoolMessage::ShareResult {
                                accepted: true,
                                reason: "ok".to_string(),
                                worker_shares: ws,
                                total_shares: ts,
                            }
                        }
                    }
                    Err(e) => {
                        let acc = accounting.lock().unwrap();
                        PoolMessage::ShareResult {
                            accepted: false,
                            reason: e.to_string(),
                            worker_shares: *acc.shares.get(&worker_addr_hex).unwrap_or(&0),
                            total_shares: acc.total_shares,
                        }
                    }
                };
                let s = serde_json::to_string(&res)?;
                writer.write_all(format!("{s}\n").as_bytes()).await?;
                if let Some((tmpl, txs, net_t, h, prev, merkle, ts)) =
                    send_template(&mut cached, &mut cached_txs, &mut cached_target)
                {
                    current_txs = txs;
                    current_net_target = net_t;
                    current_template = Some((h, prev, merkle, ts, net_t));
                    writer.write_all(format!("{tmpl}\n").as_bytes()).await?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub async fn run_pool_miner(
    pool_addr: String,
    worker_addr_hex: String,
    backend: Arc<ComputeBackend>,
) -> Result<()> {
    let stream = AsyncTcpStream::connect(&pool_addr).await?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    let auth = serde_json::to_string(&PoolMessage::Authorize {
        worker_addr_hex: worker_addr_hex.clone(),
    })?;
    writer.write_all(format!("{auth}\n").as_bytes()).await?;

    while let Ok(Some(line)) = read_line_max(&mut reader, MAX_POOL_LINE).await {
        let Ok(msg) = serde_json::from_str::<PoolMessage>(&line) else {
            continue;
        };
        match msg {
            PoolMessage::WorkTemplate {
                height,
                prev_hash,
                merkle_root,
                timestamp,
                difficulty_target,
                share_target,
                matrix_dim: _,
                mode,
            } => {
                let b = Arc::clone(&backend);
                let header = tokio::task::spawn_blocking(move || {
                    // The pool supplies a timestamp strictly above median-time-past;
                    // fast shares/blocks must not reuse the previous second.
                    mine_header(
                        &b,
                        MineParams {
                            height,
                            prev_hash,
                            merkle_root,
                            timestamp,
                            difficulty_target,
                            mode,
                            matrix_dim: POUW_MATRIX_DIM,
                            accept_target: Some(share_target),
                            nonce_start: rand::random(),
                        },
                    )
                })
                .await?;
                let sub = serde_json::to_string(&PoolMessage::SubmitShare {
                    worker_addr_hex: worker_addr_hex.clone(),
                    header,
                })?;
                writer.write_all(format!("{sub}\n").as_bytes()).await?;
            }
            PoolMessage::ShareResult {
                accepted,
                reason,
                worker_shares,
                total_shares,
            } => {
                println!(
                    "Share accepted={accepted} ({reason}) | shares={worker_shares}/{total_shares}"
                );
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct PoolSharesFile {
    shares: HashMap<String, u64>,
    total_shares: u64,
}

#[derive(Deserialize)]
struct PoolUtxo {
    outpoint: utxo::OutPoint,
    output: TxOutput,
}

fn rpc_call(addr: &str, method: &str, params: Value) -> Result<Value> {
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))?;
    let req = format!(
        "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr)?;
    stream.write_all(req.as_bytes())?;
    let mut resp_str = String::new();
    stream.read_to_string(&mut resp_str)?;
    let resp_body = resp_str
        .split("\r\n\r\n")
        .nth(1)
        .ok_or_else(|| anyhow!("malformed HTTP response"))?;
    let v: Value = serde_json::from_str(resp_body)?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        anyhow::bail!("RPC error: {err}");
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

/// Pay pool workers pro-rata from the pool address's spendable UTXOs.
pub fn run_pool_payout(
    rpc: &str,
    pool_key: &SigningKey,
    shares_path: &Path,
    fee: u64,
    min_payout: u64,
    pool_fee_bps: u64,
) -> Result<()> {
    ensure!(pool_fee_bps <= 10_000, "pool fee must be at most 100%");
    let pool_addr = pool_key.address();
    let shares: PoolSharesFile = serde_json::from_slice(&std::fs::read(shares_path)?)?;
    ensure!(shares.total_shares > 0, "no shares recorded yet");

    let raw = rpc_call(rpc, "getutxos", json!([hex::encode(pool_addr)]))?;
    let entries: Vec<PoolUtxo> = serde_json::from_value(raw)?;
    let info = rpc_call(rpc, "getinfo", json!([]))?;
    let current_height = info["height"].as_u64().unwrap_or(0) + 1;
    let mut inputs = Vec::new();
    let mut balance = 0u64;
    for e in entries {
        let spendable = match e.output.lock {
            OutputLock::PqcHash(_) => true,
            OutputLock::BlockReward { unlock_height, .. } => current_height >= unlock_height,
            _ => false,
        };
        if spendable {
            balance = balance.saturating_add(e.output.amount);
            inputs.push(TxInput {
                prev_out: e.outpoint,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: Vec::new(),
            });
        }
    }
    ensure!(
        balance > fee,
        "pool balance {balance} does not cover fee {fee}"
    );

    let gross = balance - fee;
    let pool_fee = gross.saturating_mul(pool_fee_bps) / 10_000;
    let distributable = gross - pool_fee;
    let payouts = split_payouts(
        &shares.shares,
        shares.total_shares,
        distributable,
        min_payout,
    );
    ensure!(!payouts.is_empty(), "nothing to pay out");

    let mut outputs = Vec::new();
    let mut paid = 0u64;
    for (addr_hex, amount) in &payouts {
        let Ok(bytes) = hex::decode(addr_hex) else {
            eprintln!("Pool payout: skipping invalid worker address {addr_hex}");
            continue;
        };
        let Ok(addr) = <[u8; 32]>::try_from(bytes) else {
            eprintln!("Pool payout: skipping non-32-byte worker address {addr_hex}");
            continue;
        };
        outputs.push(TxOutput {
            amount: *amount,
            lock: OutputLock::PqcHash(addr),
        });
        paid = paid.saturating_add(*amount);
    }
    if pool_fee > 0 {
        outputs.push(TxOutput {
            amount: pool_fee,
            lock: OutputLock::PqcHash(pool_addr),
        });
    }
    let change = balance - paid - fee - pool_fee;
    if change > 0 {
        outputs.push(TxOutput {
            amount: change,
            lock: OutputLock::PqcHash(pool_addr),
        });
    }

    let mut tx = Transaction {
        kind: TxKind::Transfer,
        inputs,
        outputs,
    };
    tx.sign_all(pool_key);
    let res = rpc_call(rpc, "sendrawtx", json!([tx]))?;
    println!("{}", serde_json::to_string_pretty(&res)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_template_timestamp_is_strictly_above_mtp() {
        // Eleven headers with several repeated timestamps: the median can equal
        // the newest timestamp, so a template must advance by at least one second.
        let headers: Vec<BlockHeader> = (0..11)
            .map(|i| BlockHeader {
                height: i,
                prev_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                timestamp: 1_000,
                difficulty_target: [0xffu8; 32],
                nonce: 0,
                pouw_cert: consensus::PouwCertificate {
                    mode: PouwMode::FallbackGemm,
                    matrix_dim: POUW_MATRIX_DIM,
                    output_commitment: [0u8; 32],
                    spot_checks: vec![],
                    work_hash: [0u8; 32],
                },
            })
            .collect();
        assert_eq!(template_timestamp(&headers, 999), 1_001);
        assert_eq!(template_timestamp(&headers, 2_000), 2_000);
    }

    #[test]
    fn test_forged_share_is_rejected_by_full_verification() {
        let dim = POUW_MATRIX_DIM;
        let target = [0xffu8; 32];
        let mut header = BlockHeader {
            height: 1,
            prev_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 1_700_000_000,
            difficulty_target: target,
            nonce: 0,
            pouw_cert: consensus::PouwCertificate {
                mode: PouwMode::FallbackGemm,
                matrix_dim: dim,
                output_commitment: [0u8; 32],
                spot_checks: vec![],
                work_hash: [0u8; 32],
            },
        };
        let seed = header.work_seed();
        let (a, b) = consensus::generate_matrices(&seed, dim);
        let fake = [0x42u8; 32];
        let indices =
            consensus::derive_spot_check_indices(&seed, &fake, dim, consensus::SPOT_CHECK_COUNT);
        header.pouw_cert.spot_checks = indices
            .into_iter()
            .map(|(row, col)| consensus::SpotCheck {
                row,
                col,
                value: consensus::compute_spot_check_dot(&a, &b, dim, row, col),
            })
            .collect();
        header.pouw_cert.output_commitment = fake;
        header.pouw_cert.work_hash = consensus::compute_work_hash(&seed, &fake);

        // The old spot-check-only path is fooled; full verification is not.
        assert!(consensus::verify_pouw_work(&header).is_ok());
        let err = verify_share(&header, &target).unwrap_err().to_string();
        assert!(
            err.contains("commitment mismatch"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_share_target_is_easier_than_network_target() {
        let mut net = [0xffu8; 32];
        net[0] = 0x10;
        let share = make_share_target(&net);
        assert!(share > net);
    }

    #[test]
    fn test_replayed_share_is_rejected() {
        let mut seen = HashSet::new();
        let work = [0x7au8; 32];
        assert!(is_new_share(&mut seen, work), "first submission is new");
        assert!(!is_new_share(&mut seen, work), "replay must be rejected");
        assert!(is_new_share(&mut seen, [0x7bu8; 32]));
    }

    #[test]
    fn test_replayed_share_is_rejected_across_connections() {
        let seen = Arc::new(Mutex::new(HashSet::new()));
        let work = [0x5au8; 32];
        assert!(is_new_global_share(&seen, work));
        // A second connection shares the same set.
        assert!(!is_new_global_share(&seen, work));
        assert!(is_new_global_share(&seen, [0x5bu8; 32]));
    }

    #[test]
    fn test_split_payouts_pro_rata_with_dust_drop() {
        let mut shares = HashMap::new();
        shares.insert("aa".to_string(), 1);
        shares.insert("bb".to_string(), 3);

        // 1000 split 1:3.
        let payouts = split_payouts(&shares, 4, 1000, 1);
        assert_eq!(
            payouts,
            vec![("aa".to_string(), 250), ("bb".to_string(), 750)]
        );

        // Worker "aa" is below the dust threshold and is dropped.
        let payouts = split_payouts(&shares, 4, 1000, 300);
        assert_eq!(payouts, vec![("bb".to_string(), 750)]);

        assert!(split_payouts(&shares, 0, 1000, 1).is_empty());
    }
}
