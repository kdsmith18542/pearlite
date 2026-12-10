use crate::state::{NodeState, P2pMessage};
use anyhow::Result;
use consensus::{
    block_reward, compute_merkle_root, verify_pouw_certificate, Block, BlockHeader, PouwMode,
};
use pouw_miner::{mine_header, ComputeBackend, MineParams};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use utxo::{Hash, OutputLock, Transaction, TxKind, TxOutput};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PoolMessage {
    Authorize {
        worker_addr_hex: String,
    },
    WorkTemplate {
        height: u64,
        prev_hash: Hash,
        merkle_root: Hash,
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

#[derive(Default)]
pub struct PoolAccounting {
    pub shares: HashMap<String, u64>,
    pub total_shares: u64,
    pub blocks_found: u64,
}

pub fn make_share_target(network_target: &Hash) -> Hash {
    let prefix = u64::from_be_bytes(network_target[..8].try_into().unwrap()).max(1);
    let easier = prefix.saturating_mul(4);
    let mut out = [0xffu8; 32];
    out[..8].copy_from_slice(&easier.to_be_bytes());
    out
}

pub async fn start_pool_server(
    listen_addr: String,
    state: Arc<NodeState>,
    pool_addr: Hash,
    matrix_dim: u32,
) -> Result<()> {
    let listener = TcpListener::bind(&listen_addr).await?;
    let accounting = Arc::new(Mutex::new(PoolAccounting::default()));
    println!("Stratum-PoUW Pool listening on {listen_addr}");

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state);
            let acc = Arc::clone(&accounting);
            tokio::spawn(async move {
                let _ = handle_worker(stream, st, acc, pool_addr, matrix_dim).await;
            });
        }
    });

    Ok(())
}

async fn handle_worker(
    stream: TcpStream,
    state: Arc<NodeState>,
    accounting: Arc<Mutex<PoolAccounting>>,
    pool_addr: Hash,
    matrix_dim: u32,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    let send_template = || {
        let Ok(Some((tip_h, tip_hash, _))) = state.store.tip() else {
            return None;
        };
        let height = tip_h + 1;
        let network_target = state.next_difficulty_target().unwrap_or([0x1f; 32]);
        let share_target = make_share_target(&network_target);
        let cb = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height),
                lock: OutputLock::PubKeyHash(pool_addr),
            }],
        };
        let txs = vec![cb];
        let merkle_root = compute_merkle_root(&txs);
        let msg = PoolMessage::WorkTemplate {
            height,
            prev_hash: tip_hash,
            merkle_root,
            difficulty_target: network_target,
            share_target,
            matrix_dim,
            mode: PouwMode::FallbackGemm,
        };
        let line = serde_json::to_string(&msg).ok()?;
        Some((line, txs, network_target, height, tip_hash, merkle_root))
    };

    let mut current_txs: Vec<Transaction> = Vec::new();
    let mut current_net_target = [0x1fu8; 32];
    let mut current_template: Option<(u64, Hash, Hash)> = None;

    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<PoolMessage>(&line) else {
            continue;
        };
        match msg {
            PoolMessage::Authorize { worker_addr_hex } => {
                println!("Pool: worker authorized {worker_addr_hex}");
                if let Some((tmpl, txs, net_t, h, prev, merkle)) = send_template() {
                    current_txs = txs;
                    current_net_target = net_t;
                    current_template = Some((h, prev, merkle));
                    writer.write_all(format!("{tmpl}\n").as_bytes()).await?;
                }
            }
            PoolMessage::SubmitShare {
                worker_addr_hex,
                header,
            } => {
                let Some((tmpl_height, tmpl_prev, tmpl_merkle)) = current_template else {
                    continue;
                };
                if header.height != tmpl_height
                    || header.prev_hash != tmpl_prev
                    || header.merkle_root != tmpl_merkle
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
                let mut share_header = header.clone();
                share_header.difficulty_target = make_share_target(&current_net_target);
                let res = match verify_pouw_certificate(&share_header) {
                    Ok(()) => {
                        let (ws, ts) = {
                            let mut acc = accounting.lock().unwrap();
                            let entry = acc.shares.entry(worker_addr_hex.clone()).or_insert(0);
                            *entry += 1;
                            let ws = *entry;
                            acc.total_shares += 1;
                            (ws, acc.total_shares)
                        };
                        if header.pouw_cert.work_hash <= current_net_target {
                            let mut net_header = header;
                            net_header.difficulty_target = current_net_target;
                            let block = Block {
                                header: net_header,
                                txs: current_txs.clone(),
                            };
                            if state.store.commit_block(&block).is_ok() {
                                accounting.lock().unwrap().blocks_found += 1;
                                let _ = state.gossip_tx.send(P2pMessage::NewBlock(Box::new(block)));
                            }
                        }
                        PoolMessage::ShareResult {
                            accepted: true,
                            reason: "ok".to_string(),
                            worker_shares: ws,
                            total_shares: ts,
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
                if let Some((tmpl, txs, net_t, h, prev, merkle)) = send_template() {
                    current_txs = txs;
                    current_net_target = net_t;
                    current_template = Some((h, prev, merkle));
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
    let stream = TcpStream::connect(&pool_addr).await?;
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    let auth = serde_json::to_string(&PoolMessage::Authorize {
        worker_addr_hex: worker_addr_hex.clone(),
    })?;
    writer.write_all(format!("{auth}\n").as_bytes()).await?;

    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<PoolMessage>(&line) else {
            continue;
        };
        match msg {
            PoolMessage::WorkTemplate {
                height,
                prev_hash,
                merkle_root,
                share_target,
                matrix_dim,
                mode,
                ..
            } => {
                let b = Arc::clone(&backend);
                let header = tokio::task::spawn_blocking(move || {
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    mine_header(
                        &b,
                        MineParams {
                            height,
                            prev_hash,
                            merkle_root,
                            timestamp: ts,
                            difficulty_target: share_target,
                            mode,
                            matrix_dim,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_share_target_is_easier_than_network_target() {
        let mut net = [0xffu8; 32];
        net[0] = 0x10;
        let share = make_share_target(&net);
        assert!(share > net);
    }
}
