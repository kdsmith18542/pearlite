use anyhow::Result;
use clap::ValueEnum;
use consensus::{
    block_reward, compute_merkle_root, retarget_difficulty_target, Block, BlockHeader,
    PouwCertificate, PouwMode, LWMA_WINDOW,
};
use pouw_miner::ComputeJobPayload;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use storage::blobs::BlobStore;
use storage::ChainStore;
use tokio::sync::broadcast;
use utxo::{Hash, OutPoint, OutputLock, Transaction, TxKind, TxOutput};

/// Chain identity for genesis-only separation. Testnet and mainnet have different
/// genesis hashes, so blocks cannot be replayed across chains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Network {
    Mainnet,
    Testnet,
    Devnet,
}

impl Network {
    pub fn genesis_timestamp(self) -> u64 {
        match self {
            // Mainnet candidate: pre-launch placeholder, frozen at launch.
            Network::Mainnet => 1_700_000_000,
            // Distinct testnet/devnet genesis; earlier than current wall clock so
            // mined blocks can be strictly greater than median-time-past.
            Network::Testnet | Network::Devnet => 1_780_000_000,
        }
    }

    pub fn genesis_address(self) -> Hash {
        match self {
            Network::Mainnet => [0u8; 32],
            Network::Testnet | Network::Devnet => [0x7eu8; 32],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum P2pMessage {
    Hello { height: u64, tip_hash: Hash },
    GetBlocks { from_height: u64 },
    Blocks(Vec<Block>),
    NewBlock(Box<Block>),
    NewTx(Transaction),
    NewJobPayload(ComputeJobPayload),
}

/// Maximum canonical size of one relayed transaction.
pub const MAX_TX_BYTES: usize = 100_000;
/// Mempool count ceiling.
pub const MAX_MEMPOOL_TXS: usize = 10_000;
/// Mempool byte ceiling (canonical encoding).
pub const MAX_MEMPOOL_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum distinct job payloads retained on disk.
pub const MAX_JOB_PAYLOADS: usize = 10_000;

#[derive(Debug, Clone, Copy)]
struct MempoolMeta {
    size: u64,
    fee: u64,
}

impl MempoolMeta {
    fn fee_rate(&self) -> u128 {
        if self.size == 0 {
            0
        } else {
            self.fee as u128 * 1_000_000 / self.size as u128
        }
    }
}

pub struct NodeState {
    pub store: ChainStore,
    pub blobs: BlobStore,
    pub mempool: Mutex<Vec<Transaction>>,
    mempool_meta: Mutex<HashMap<Hash, MempoolMeta>>,
    mempool_bytes: AtomicU64,
    mempool_revision: AtomicU64,
    pub gossip_tx: broadcast::Sender<P2pMessage>,
    pub peer_count: Mutex<usize>,
    pub target_block_time_secs: u64,
    /// Worker VRAM budget in MB; jobs declaring more are not claimed.
    pub miner_vram_mb: AtomicU64,
}

impl NodeState {
    pub fn new(store: ChainStore, blobs: BlobStore, target_block_time_secs: u64) -> Arc<Self> {
        let (gossip_tx, _) = broadcast::channel(128);
        Arc::new(Self {
            store,
            blobs,
            mempool: Mutex::new(Vec::new()),
            mempool_meta: Mutex::new(HashMap::new()),
            mempool_bytes: AtomicU64::new(0),
            mempool_revision: AtomicU64::new(0),
            gossip_tx,
            peer_count: Mutex::new(0),
            target_block_time_secs,
            miner_vram_mb: AtomicU64::new(utxo::DEFAULT_MIN_VRAM_MB),
        })
    }

    #[cfg(test)]
    pub fn ensure_genesis(&self, genesis_addr: Hash) -> Result<()> {
        self.ensure_genesis_for(Network::Mainnet, genesis_addr)
    }

    pub fn ensure_genesis_for(&self, network: Network, _genesis_addr: Hash) -> Result<()> {
        if self.store.tip()?.is_some() {
            return Ok(());
        }
        self.store
            .set_target_block_time(self.target_block_time_secs)?;
        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        // Genesis is chain data, not node-local: the zero-value coinbase uses a
        // fixed burn address so every node computes the same genesis hash.
        let cb = Transaction {
            kind: TxKind::Coinbase { height: 0 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(0),
                lock: OutputLock::PqcHash(network.genesis_address()),
            }],
        };
        let genesis = Block {
            header: BlockHeader {
                height: 0,
                prev_hash: [0u8; 32],
                merkle_root: compute_merkle_root(std::slice::from_ref(&cb)),
                timestamp: network.genesis_timestamp(),
                difficulty_target: easy,
                nonce: 0,
                pouw_cert: PouwCertificate {
                    mode: PouwMode::FallbackGemm,
                    matrix_dim: consensus::POUW_MATRIX_DIM,
                    output_commitment: [0u8; 32],
                    spot_checks: vec![],
                    work_hash: [0u8; 32],
                },
            },
            txs: vec![cb],
        };
        self.store.commit_block(&genesis)?;
        Ok(())
    }

    pub fn next_difficulty_target(&self) -> Result<Hash> {
        let headers = self.store.recent_headers(LWMA_WINDOW + 1)?;
        Ok(retarget_difficulty_target(
            &headers,
            consensus::TARGET_BLOCK_TIME_SECS,
        ))
    }

    pub fn add_to_mempool(&self, tx: Transaction) -> Result<Hash> {
        self.insert_mempool_tx(tx, false, false)
    }

    /// Insert a job-fraud challenge that the watcher has already proved by
    /// re-executing the claim. Ordinary mempool validation cannot prove fraud
    /// without the job payload, so this is the only path that accepts one.
    pub fn add_verified_job_challenge(&self, tx: Transaction) -> Result<Hash> {
        self.insert_mempool_tx(tx, false, true)
    }

    /// Insert a block-fraud proof that the watcher has already verified by
    /// re-executing the challenged block.
    pub fn add_verified_block_challenge(&self, tx: Transaction) -> Result<Hash> {
        self.insert_mempool_tx(tx, true, false)
    }

    fn insert_mempool_tx(
        &self,
        tx: Transaction,
        block_fraud_verified: bool,
        job_fraud_verified: bool,
    ) -> Result<Hash> {
        let txid = tx.txid();
        let size = tx.canonical_size() as u64;
        anyhow::ensure!(size > 0, "empty transaction");
        anyhow::ensure!(
            size <= MAX_TX_BYTES as u64,
            "transaction {size} bytes exceeds relay limit {MAX_TX_BYTES}"
        );

        let mut utxos = self.store.load_utxo_set()?;
        let height = self.store.tip()?.map(|(h, _, _)| h + 1).unwrap_or(1);

        let mut pool = self.mempool.lock().unwrap();
        if pool.iter().any(|existing| existing.txid() == txid) {
            return Ok(txid);
        }
        // Validate against the chain plus every mempool tx, so conflicting
        // spends of the same outpoint cannot both enter the pool.
        for existing in pool.iter() {
            let existing_block = matches!(existing.kind, TxKind::BlockChallenge { .. });
            let existing_job = matches!(existing.kind, TxKind::Challenge { .. });
            utxos.apply_tx_with_fraud(existing, height, 0, existing_block, existing_job)?;
        }
        let outcome =
            utxos.apply_tx_with_fraud(&tx, height, 0, block_fraud_verified, job_fraud_verified)?;
        let paid = outcome.fee.saturating_add(outcome.burned);
        let is_fraud_proof = matches!(
            tx.kind,
            TxKind::Challenge { .. } | TxKind::BlockChallenge { .. }
        );
        if !is_fraud_proof {
            let min_fee = size.saturating_mul(consensus::MIN_RELAY_FEE_PER_BYTE);
            anyhow::ensure!(
                paid >= min_fee,
                "relay fee {paid} below {min_fee} (1 nacre/byte)"
            );
        }

        let mut meta = self.mempool_meta.lock().unwrap();
        let mut bytes = self.mempool_bytes.load(Ordering::Relaxed);
        let new_meta = MempoolMeta { size, fee: paid };
        if pool.len() >= MAX_MEMPOOL_TXS || bytes.saturating_add(size) > MAX_MEMPOOL_BYTES {
            let worst = pool
                .iter()
                .enumerate()
                .filter_map(|(idx, existing)| {
                    meta.get(&existing.txid())
                        .copied()
                        .map(|m| (idx, m.fee_rate()))
                })
                .min_by_key(|(_, rate)| *rate);
            let Some((idx, worst_rate)) = worst else {
                anyhow::bail!("mempool is full");
            };
            anyhow::ensure!(
                new_meta.fee_rate() > worst_rate,
                "mempool full: new fee rate is not better than the eviction floor"
            );
            let removed = pool.remove(idx);
            if let Some(old) = meta.remove(&removed.txid()) {
                bytes = bytes.saturating_sub(old.size);
            }
        }

        pool.push(tx.clone());
        meta.insert(txid, new_meta);
        bytes = bytes.saturating_add(size);
        self.mempool_bytes.store(bytes, Ordering::Relaxed);
        drop(meta);
        drop(pool);
        self.bump_mempool_revision();
        let _ = self.gossip_tx.send(P2pMessage::NewTx(tx));
        Ok(txid)
    }

    /// Drop mempool txs that were included in (or conflict with) a committed block.
    pub fn on_block_committed(&self, block: &Block) {
        let included: Vec<Hash> = block.txs.iter().map(|tx| tx.txid()).collect();
        let spent: Vec<OutPoint> = block
            .txs
            .iter()
            .flat_map(|tx| tx.inputs.iter().map(|input| input.prev_out))
            .collect();
        let mut pool = self.mempool.lock().unwrap();
        let mut meta = self.mempool_meta.lock().unwrap();
        let before = pool.len();
        let mut removed_bytes = 0u64;
        pool.retain(|tx| {
            let keep = !included.contains(&tx.txid())
                && !tx
                    .inputs
                    .iter()
                    .any(|input| spent.contains(&input.prev_out));
            if !keep {
                if let Some(old) = meta.remove(&tx.txid()) {
                    removed_bytes = removed_bytes.saturating_add(old.size);
                }
            }
            keep
        });
        let changed = pool.len() != before;
        if removed_bytes > 0 {
            self.mempool_bytes
                .fetch_sub(removed_bytes, Ordering::Relaxed);
        }
        drop(meta);
        drop(pool);
        if changed {
            self.bump_mempool_revision();
        }
        self.revalidate_mempool();
    }

    /// Re-apply every mempool tx against the current chain tip and drop any that
    /// no longer validate (orphaned children, reorg conflicts, spent parents).
    /// Without this, one orphan makes every later insertion fail.
    pub fn revalidate_mempool(&self) {
        let Ok(mut utxos) = self.store.load_utxo_set() else {
            return;
        };
        let height = self
            .store
            .tip()
            .ok()
            .flatten()
            .map(|(h, _, _)| h + 1)
            .unwrap_or(1);
        let mut pool = self.mempool.lock().unwrap();
        let mut meta = self.mempool_meta.lock().unwrap();
        let mut kept = Vec::with_capacity(pool.len());
        let mut bytes = 0u64;
        for tx in pool.drain(..) {
            let block_verified = matches!(tx.kind, TxKind::BlockChallenge { .. });
            let job_verified = matches!(tx.kind, TxKind::Challenge { .. });
            if utxos
                .apply_tx_with_fraud(&tx, height, 0, block_verified, job_verified)
                .is_ok()
            {
                let txid = tx.txid();
                let size = meta
                    .get(&txid)
                    .map(|m| m.size)
                    .unwrap_or_else(|| tx.canonical_size() as u64);
                meta.entry(txid).or_insert(MempoolMeta { size, fee: 0 });
                bytes = bytes.saturating_add(size);
                kept.push(tx);
            } else {
                meta.remove(&tx.txid());
            }
        }
        let changed = kept.len() != pool.len();
        *pool = kept;
        self.mempool_bytes.store(bytes, Ordering::Relaxed);
        drop(meta);
        drop(pool);
        if changed {
            self.bump_mempool_revision();
        }
    }

    #[allow(dead_code)]
    pub fn mempool_snapshot(&self) -> Vec<Transaction> {
        self.mempool.lock().unwrap().clone()
    }

    /// Mempool snapshot ordered by fee rate (highest first) for block templates.
    pub fn mempool_snapshot_by_fee_rate(&self) -> Vec<Transaction> {
        let pool = self.mempool.lock().unwrap();
        let meta = self.mempool_meta.lock().unwrap();
        let mut txs: Vec<(u128, Transaction)> = pool
            .iter()
            .map(|tx| {
                let rate = meta.get(&tx.txid()).map(|m| m.fee_rate()).unwrap_or(0);
                (rate, tx.clone())
            })
            .collect();
        txs.sort_by_key(|a| std::cmp::Reverse(a.0));
        txs.into_iter().map(|(_, tx)| tx).collect()
    }

    pub fn mempool_bytes(&self) -> u64 {
        self.mempool_bytes.load(Ordering::Relaxed)
    }

    /// Monotonic revision counter; changes whenever the mempool contents change.
    pub fn mempool_revision(&self) -> u64 {
        self.mempool_revision.load(Ordering::Relaxed)
    }

    fn bump_mempool_revision(&self) {
        self.mempool_revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Persist a job payload (blob store) and index it by `(model_hash, input_hash)`.
    pub fn register_job_payload(
        &self,
        payload: ComputeJobPayload,
        gossip: bool,
    ) -> Result<(Hash, Hash)> {
        payload.validate()?;
        let model_hash = payload.model_hash();
        let input_hash = payload.input_hash();
        let existing = self
            .store
            .get_job_index(&model_hash, &input_hash)?
            .is_some();
        if !existing && self.store.list_job_index()?.len() >= MAX_JOB_PAYLOADS {
            anyhow::bail!("job payload registry is full ({MAX_JOB_PAYLOADS} entries)");
        }
        let bytes = serde_json::to_vec(&payload)?;
        // Keep the content-addressed blob for large model distribution, and the
        // redb copy so consensus can prove claims without the blob directory.
        let _ = self.blobs.put(&bytes)?;
        self.store.put_job_payload(&payload)?;
        if gossip {
            let _ = self.gossip_tx.send(P2pMessage::NewJobPayload(payload));
        }
        Ok((model_hash, input_hash))
    }

    pub fn get_job_payload(
        &self,
        model_hash: &Hash,
        input_hash: &Hash,
    ) -> Option<ComputeJobPayload> {
        self.store
            .get_job_payload(model_hash, input_hash)
            .ok()
            .flatten()
            .filter(|payload| payload.validate().is_ok())
    }

    pub fn set_miner_vram_mb(&self, mb: u64) {
        self.miner_vram_mb.store(mb, Ordering::Relaxed);
    }

    pub fn find_claimable_job(&self) -> Option<(OutPoint, u64, ComputeJobPayload)> {
        let utxos = self.store.load_utxo_set().ok()?;
        let budget = self.miner_vram_mb.load(Ordering::Relaxed);
        let next_height = self.store.tip().ok().flatten().map(|(h, _, _)| h + 1)?;
        for (op, out) in &utxos.entries {
            if let OutputLock::JobEscrow {
                model_hash,
                input_hash,
                min_vram_mb,
                expiry_height,
                ..
            } = out.lock
            {
                if expiry_height < next_height || min_vram_mb > budget {
                    continue;
                }
                if let Some(payload) = self.get_job_payload(&model_hash, &input_hash) {
                    return Some((*op, out.amount, payload));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use utxo::{SigType, SigningKey, TxInput};

    fn transfer(from: OutPoint, amount: u64, key: &SigningKey, to: Hash) -> Transaction {
        let mut tx = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: from,
                sig_type: SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount,
                lock: OutputLock::PqcHash(to),
            }],
        };
        tx.sign_all(key);
        tx
    }

    #[test]
    fn test_mempool_rejects_conflicts_and_prunes_committed_blocks() {
        let dir = std::env::temp_dir().join(format!("pearlite_state_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ChainStore::open(dir.join("chain.redb")).unwrap();
        let blobs = BlobStore::open(dir.join("blobs")).unwrap();

        let key = SigningKey::generate();
        let addr = key.address();
        let other_key = SigningKey::generate();
        let other = other_key.address();

        let state = NodeState::new(store, blobs, 60);
        state.store.set_coinbase_bond_required(false).unwrap();
        state.ensure_genesis(addr).unwrap();

        // Genesis carries no subsidy (launch ramp starts at zero), so mine block 1
        // to the test address before exercising the mempool.
        let genesis = state.store.get_block(0).unwrap().unwrap();
        let height = 1u64;
        let target = state.next_difficulty_target().unwrap();
        let cb = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: consensus::block_reward(height),
                lock: OutputLock::PqcHash(addr),
            }],
        };
        let header = pouw_miner::mine_header(
            &pouw_miner::ComputeBackend::new_auto(),
            pouw_miner::MineParams {
                height,
                prev_hash: genesis.header.block_hash(),
                merkle_root: consensus::compute_merkle_root(std::slice::from_ref(&cb)),
                timestamp: genesis.header.timestamp + 1,
                difficulty_target: target,
                mode: consensus::PouwMode::FallbackGemm,
                matrix_dim: consensus::POUW_MATRIX_DIM,
                accept_target: None,
                nonce_start: 0,
            },
        );
        state
            .store
            .commit_block(&consensus::Block {
                header,
                txs: vec![cb],
            })
            .unwrap();

        let utxos = state.store.load_utxo_set().unwrap();
        let (outpoint, output) = utxos
            .entries
            .iter()
            .filter(|(_, v)| v.amount > 1)
            .map(|(k, v)| (*k, v.clone()))
            .next()
            .unwrap();

        let tx1 = transfer(outpoint, output.amount / 2, &key, other);
        let tx2 = transfer(outpoint, output.amount / 2 + 1, &key, addr);

        // First spend enters the pool; the conflicting second spend must be rejected.
        state.add_to_mempool(tx1.clone()).unwrap();
        // A child of the mempool parent must also become an orphan if the parent
        // is mined alone.
        let child = transfer(
            OutPoint {
                txid: tx1.txid(),
                vout: 0,
            },
            output.amount / 8,
            &other_key,
            addr,
        );
        state.add_to_mempool(child).unwrap();
        assert!(state.add_to_mempool(tx2.clone()).is_err());
        assert_eq!(state.mempool_snapshot().len(), 2);

        // A block including tx1 clears it and the orphaned child from the pool.
        let genesis = state.store.get_block(0).unwrap().unwrap();
        state.on_block_committed(&Block {
            header: genesis.header.clone(),
            txs: vec![tx1.clone()],
        });
        assert!(state.mempool_snapshot().is_empty());

        // A block spending the same outpoint (tx2) also evicts the conflicting tx.
        state.add_to_mempool(tx1).unwrap();
        state.on_block_committed(&Block {
            header: genesis.header,
            txs: vec![tx2],
        });
        assert!(state.mempool_snapshot().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_genesis_is_identical_across_node_keys() {
        let root =
            std::env::temp_dir().join(format!("pearlite_genesis_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let make = |name: &str, key: &SigningKey| {
            let dir = root.join(name);
            let store = ChainStore::open(dir.join("chain.redb")).unwrap();
            let blobs = BlobStore::open(dir.join("blobs")).unwrap();
            let state = NodeState::new(store, blobs, 60);
            state.ensure_genesis(key.address()).unwrap();
            state
                .store
                .get_block(0)
                .unwrap()
                .unwrap()
                .header
                .block_hash()
        };
        let a = make("a", &SigningKey::generate());
        let b = make("b", &SigningKey::generate());
        assert_eq!(a, b, "genesis must not depend on the local node key");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_testnet_genesis_differs_from_mainnet() {
        let root = std::env::temp_dir().join(format!(
            "pearlite_network_genesis_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let make = |name: &str, network: Network| {
            let dir = root.join(name);
            let store = ChainStore::open(dir.join("chain.redb")).unwrap();
            let blobs = BlobStore::open(dir.join("blobs")).unwrap();
            let state = NodeState::new(store, blobs, 60);
            state.ensure_genesis_for(network, [9u8; 32]).unwrap();
            state
                .store
                .get_block(0)
                .unwrap()
                .unwrap()
                .header
                .block_hash()
        };
        let mainnet = make("mainnet", Network::Mainnet);
        let testnet = make("testnet", Network::Testnet);
        assert_ne!(mainnet, testnet, "testnet genesis must not replay mainnet");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_job_payload_registry_persists_across_restart() {
        let dir = std::env::temp_dir().join(format!("pearlite_jobs_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let payload = ComputeJobPayload {
            dim: 4,
            layers: 2,
            weights_a: (0..16).map(|v| v as i8 - 8).collect(),
            input_b: (0..16).map(|v| 8 - v as i8).collect(),
        };

        let (model_hash, input_hash) = {
            let store = ChainStore::open(dir.join("chain.redb")).unwrap();
            let blobs = BlobStore::open(dir.join("blobs")).unwrap();
            let state = NodeState::new(store, blobs, 60);
            state.register_job_payload(payload.clone(), false).unwrap()
        };

        // Reopen from disk: the payload must survive a node restart.
        let store = ChainStore::open(dir.join("chain.redb")).unwrap();
        let blobs = BlobStore::open(dir.join("blobs")).unwrap();
        let state = NodeState::new(store, blobs, 60);
        let loaded = state.get_job_payload(&model_hash, &input_hash).unwrap();
        assert_eq!(loaded.dim, payload.dim);
        assert_eq!(loaded.layers, payload.layers);
        assert_eq!(loaded.weights_a, payload.weights_a);
        assert_eq!(loaded.input_b, payload.input_b);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
