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
use utxo::{Hash, OutPoint, OutputLock, Transaction, TxKind, TxOutput, UtxoSet};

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
            // Reset 2026-12-11 (second reset, after the difficulty and coinbase
            // rules changed): a fresh timestamp makes every pre-change data
            // directory refuse to load. Devnet +60s stays distinct even when both
            // are generated in the same second.
            Network::Testnet => 1_797_048_385,
            Network::Devnet => 1_797_048_445,
        }
    }

    pub fn genesis_address(self) -> Hash {
        match self {
            Network::Mainnet => [0u8; 32],
            Network::Testnet => [0x7eu8; 32],
            Network::Devnet => [0x7du8; 32],
        }
    }

    /// Lower-case name, as reported over RPC and shown by the explorer.
    pub fn name(self) -> &'static str {
        match self {
            Network::Mainnet => "mainnet",
            Network::Testnet => "testnet",
            Network::Devnet => "devnet",
        }
    }
}

/// The fixed genesis block of `network`.
pub fn genesis_block(network: Network) -> Block {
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
    Block {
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
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum P2pMessage {
    Hello {
        height: u64,
        tip_hash: Hash,
        #[serde(default)]
        genesis_hash: Option<Hash>,
        #[serde(default)]
        network: Option<String>,
    },
    GetBlocks {
        from_height: u64,
    },
    /// Ask for blocks after the newest locator hash the peer shares (see
    /// `ChainStore::block_locator`), so only the fork is sent.
    GetBlocksLocator {
        locator: Vec<Hash>,
    },
    Blocks(Vec<Block>),
    NewBlock(Box<Block>),
    NewTx(Transaction),
    NewJobPayload(ComputeJobPayload),
    /// Ask for the peer's pending transactions. Sent once per connection, after
    /// this node has caught up with the peer's tip, so pending spends of recent
    /// blocks are not rejected as missing inputs.
    GetMempool,
    /// One batch of the reply: transactions oldest first (parents before
    /// children), then the payloads of open jobs, each batch under
    /// `MEMPOOL_BATCH_BYTES`.
    Mempool {
        txs: Vec<Transaction>,
        payloads: Vec<ComputeJobPayload>,
    },
}

/// Confirmed `JobEscrow` outputs at one tip.
pub type EscrowList = Arc<Vec<(OutPoint, TxOutput)>>;

/// Maximum canonical size of one relayed transaction.
pub const MAX_TX_BYTES: usize = 100_000;
/// Mempool count ceiling.
pub const MAX_MEMPOOL_TXS: usize = 10_000;
/// Mempool byte ceiling (canonical encoding).
pub const MAX_MEMPOOL_BYTES: u64 = 32 * 1024 * 1024;
/// Template bytes kept free for the header and coinbase.
pub const TEMPLATE_RESERVED_BYTES: usize = 4 * 1024;
/// Extra template bytes kept free for a miner's own job claim (payload +
/// layer roots + ML-DSA key and signature).
pub const TEMPLATE_CLAIM_RESERVED_BYTES: usize = 32 * 1024;
/// Canonical bytes per `Mempool` batch. JSON spells bytes as numbers, so a
/// batch line stays well under `p2p::MAX_P2P_LINE`.
pub const MEMPOOL_BATCH_BYTES: usize = 2 * 1024 * 1024;
/// How often a changed mempool is written to disk.
pub const MEMPOOL_SAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// Maximum distinct job payloads retained on disk.
pub const MAX_JOB_PAYLOADS: usize = 10_000;
/// Byte quota for serialized job payloads in redb (the blob store holds the
/// same bytes, so this bounds both copies). At MAX_JOB_DIM a payload is about
/// 8.2 KiB, so the old 10,000-entry cap alone allowed ~80 MiB.
pub const MAX_JOB_PAYLOAD_BYTES: u64 = 32 * 1024 * 1024;

fn check_payload_quota(total: u64, incoming: u64, limit: u64) -> Result<()> {
    anyhow::ensure!(
        total.checked_add(incoming).is_some_and(|v| v <= limit),
        "job payload registry is full ({limit} bytes with open escrows)"
    );
    Ok(())
}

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

/// Global budget for the expensive parts of admitting peer work: a full PoUW
/// GEMM for a block and an ML-DSA verification for a transaction. The per-peer
/// message limit alone lets 48 peers multiply that work by 48, so this bounds it
/// in absolute terms. Exhausting the budget drops the message; a legitimate peer
/// is unaffected because it never sustains this rate.
pub struct WorkBudget {
    window: Mutex<std::time::Instant>,
    used: std::sync::atomic::AtomicU32,
}

impl WorkBudget {
    /// Expensive verifications allowed per second across all peers.
    const PER_SECOND: u32 = 256;

    fn new() -> Self {
        Self {
            window: Mutex::new(std::time::Instant::now()),
            used: std::sync::atomic::AtomicU32::new(0),
        }
    }

    /// Reserve one unit. `false` means the node is already verifying as much as
    /// it will accept this second.
    pub fn try_take(&self) -> bool {
        let mut window = self.window.lock().unwrap_or_else(|e| e.into_inner());
        if window.elapsed() >= std::time::Duration::from_secs(1) {
            *window = std::time::Instant::now();
            self.used.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        let used = self.used.load(std::sync::atomic::Ordering::Relaxed);
        if used >= Self::PER_SECOND {
            return false;
        }
        self.used
            .store(used + 1, std::sync::atomic::Ordering::Relaxed);
        true
    }
}

/// Node-wide cap on bytes held in P2P fork buffers. The per-peer limit alone
/// allowed 48 inbound peers to account for many gigabytes.
pub struct SyncBudget {
    used: std::sync::atomic::AtomicU64,
}

impl SyncBudget {
    pub fn new() -> Self {
        Self {
            used: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Reserve `bytes`; `false` means the node already holds its fill.
    pub fn try_reserve(&self, bytes: u64) -> bool {
        let limit = crate::p2p::MAX_TOTAL_PENDING_SYNC_BYTES;
        let mut current = self.used.load(Ordering::Relaxed);
        loop {
            if current.saturating_add(bytes) > limit {
                return false;
            }
            match self.used.compare_exchange_weak(
                current,
                current + bytes,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Bytes currently reserved. Used by the budget tests.
    #[cfg(test)]
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    pub fn release(&self, bytes: u64) {
        self.used.fetch_sub(
            bytes.min(self.used.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
    }
}

/// Node-wide cap on sync bytes served to peers per second.
///
/// A `GetBlocks` reply can reach 8 MiB and one peer may ask every 500 ms, so 48
/// peers could pull hundreds of MiB/s of block data and CPU-expensive
/// serialization. This bounds the whole node rather than each peer.
pub struct EgressBudget {
    window: Mutex<std::time::Instant>,
    used: std::sync::atomic::AtomicU64,
}

impl EgressBudget {
    /// Bytes per second the node will serve to peers.
    const PER_SECOND: u64 = 64 * 1024 * 1024;

    pub fn new() -> Self {
        Self {
            window: Mutex::new(std::time::Instant::now()),
            used: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Reserve `bytes` of reply budget. `false` means "serve nothing this round".
    pub fn try_take(&self, bytes: u64) -> bool {
        let mut window = self.window.lock().unwrap_or_else(|e| e.into_inner());
        if window.elapsed() >= std::time::Duration::from_secs(1) {
            *window = std::time::Instant::now();
            self.used.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        let used = self.used.load(std::sync::atomic::Ordering::Relaxed);
        if used.saturating_add(bytes) > Self::PER_SECOND {
            return false;
        }
        self.used
            .store(used + bytes, std::sync::atomic::Ordering::Relaxed);
        true
    }
}

pub struct NodeState {
    pub store: ChainStore,
    pub blobs: BlobStore,
    /// Shared cap on expensive peer-driven verification.
    pub work_budget: WorkBudget,
    /// Shared cap on bytes buffered for incoming forks. `Arc` so each peer's
    /// buffer can charge and release against the same budget.
    pub sync_budget: std::sync::Arc<SyncBudget>,
    /// Shared cap on sync bytes served to peers per second.
    pub egress_budget: EgressBudget,
    /// Pooled transactions with their txids. Keeping the id avoids re-encoding
    /// and re-hashing every pooled tx (up to 32 MiB) on each eviction or block.
    pub mempool: Mutex<Vec<(Hash, Transaction)>>,
    mempool_meta: Mutex<HashMap<Hash, MempoolMeta>>,
    mempool_bytes: AtomicU64,
    mempool_revision: AtomicU64,
    /// Chain UTXO set with every mempool tx applied, keyed by the tip hash it was
    /// built on. Lets an insertion validate one tx instead of re-verifying every
    /// signature in the pool (which made each NewTx cost O(pool) ML-DSA checks).
    mempool_view: Mutex<Option<(Hash, UtxoSet)>>,
    /// Confirmed `JobEscrow` outputs, keyed by the tip hash they were read at.
    /// `getjobs`, payload admission and job selection share it instead of each
    /// loading the whole UTXO set.
    open_escrows: Mutex<Option<(Hash, EscrowList)>>,
    pub gossip_tx: broadcast::Sender<P2pMessage>,
    pub peer_count: Mutex<usize>,
    /// Network this node serves, set once its genesis is checked.
    pub network: std::sync::OnceLock<Network>,
    /// Inbound peer connections per remote address (see `p2p::PeerSlot`).
    pub inbound_peers: Mutex<HashMap<std::net::IpAddr, usize>>,
    /// Misbehaviour scores of inbound peers; an address that reaches
    /// `BAN_SCORE` is refused for `BAN_DURATION`.
    pub peer_scores: PeerScores,
    pub target_block_time_secs: u64,
    /// Worker VRAM budget in MB; jobs declaring more are not claimed.
    pub miner_vram_mb: AtomicU64,
    /// Pool view for `getpoolstats`/`getpoolworker`, set when the pool server
    /// starts. It holds share counts by payout address, never connection details.
    pub pool: std::sync::OnceLock<crate::pool::PoolView>,
}

impl NodeState {
    pub fn new(store: ChainStore, blobs: BlobStore, target_block_time_secs: u64) -> Arc<Self> {
        let (gossip_tx, _) = broadcast::channel(128);
        Arc::new(Self {
            store,
            blobs,
            work_budget: WorkBudget::new(),
            sync_budget: std::sync::Arc::new(SyncBudget::new()),
            egress_budget: EgressBudget::new(),
            mempool: Mutex::new(Vec::new()),
            mempool_meta: Mutex::new(HashMap::new()),
            mempool_bytes: AtomicU64::new(0),
            mempool_revision: AtomicU64::new(0),
            mempool_view: Mutex::new(None),
            open_escrows: Mutex::new(None),
            gossip_tx,
            peer_count: Mutex::new(0),
            network: std::sync::OnceLock::new(),
            inbound_peers: Mutex::new(HashMap::new()),
            peer_scores: PeerScores::default(),
            target_block_time_secs,
            miner_vram_mb: AtomicU64::new(utxo::DEFAULT_MIN_VRAM_MB),
            pool: std::sync::OnceLock::new(),
        })
    }

    #[cfg(test)]
    pub fn ensure_genesis(&self, genesis_addr: Hash) -> Result<()> {
        self.ensure_genesis_for(Network::Mainnet, genesis_addr)
    }

    /// Create the network's genesis block on an empty store, or check that an
    /// existing chain starts from it. A data directory from another network is
    /// refused rather than silently served under the wrong name.
    pub fn ensure_genesis_for(&self, network: Network, _genesis_addr: Hash) -> Result<()> {
        let genesis = genesis_block(network);
        if self.store.tip()?.is_some() {
            let stored = self
                .store
                .get_block(0)?
                .ok_or_else(|| anyhow::anyhow!("chain has a tip but no genesis block"))?;
            anyhow::ensure!(
                stored.header.block_hash() == genesis.header.block_hash(),
                "this data directory holds a different network's chain (expected the {} genesis); use the matching --network or a new --data-dir",
                network.name()
            );
        } else {
            self.store
                .set_target_block_time(self.target_block_time_secs)?;
            self.store.commit_block(&genesis)?;
        }
        let _ = self.network.set(network);
        Ok(())
    }

    /// Fail closed for live nodes: refuse a DB with test-only flags disabled.
    /// Tests call `ensure_genesis` directly and may disable these; `node run`
    /// and `node pool` call this after genesis to guarantee full verification
    /// and the coinbase bond.
    pub fn ensure_production_flags(&self) -> Result<()> {
        anyhow::ensure!(
            self.store.full_verification_enabled()?,
            "refusing to run with full verification disabled (test-only light mode)"
        );
        anyhow::ensure!(
            self.store.coinbase_bond_required()?,
            "refusing to run with coinbase bond disabled (test-only)"
        );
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
        self.insert_mempool_tx(tx)
    }

    /// A transaction relayed by a P2P peer. Job claims are refused: a claim
    /// reveals the job output, and anyone who saw it could re-sign the same
    /// claim with their own key and take the reward. Claims therefore stay with
    /// the node that will mine them (see `insert_mempool_tx`), and the claim
    /// only becomes public inside a block.
    pub fn add_peer_tx(&self, tx: Transaction) -> Result<Hash> {
        anyhow::ensure!(
            !matches!(tx.kind, TxKind::JobClaim { .. }),
            "job claims are not relayed"
        );
        // Fraud proofs are relayed like any other transaction. Their validity
        // cannot be inferred from the tx kind, so insertion proves them (see
        // `fraud_verdict`); without that a verify-only watcher's proof was
        // rejected by every peer and only the mining node could publish one.
        self.insert_mempool_tx(tx)
    }

    /// Insert a job-fraud challenge. The watcher proved it before signing, but
    /// the proof is re-executed here rather than taken on the caller's word, so
    /// this entry point cannot be used to smuggle an unproved challenge in.
    pub fn add_verified_job_challenge(&self, tx: Transaction) -> Result<Hash> {
        anyhow::ensure!(
            matches!(tx.kind, TxKind::Challenge { .. }),
            "not a job challenge"
        );
        self.insert_mempool_tx(tx)
    }

    /// Insert a block-fraud proof, re-executing the challenged commitment here.
    pub fn add_verified_block_challenge(&self, tx: Transaction) -> Result<Hash> {
        anyhow::ensure!(
            matches!(tx.kind, TxKind::BlockChallenge { .. }),
            "not a block challenge"
        );
        self.insert_mempool_tx(tx)
    }

    /// What this node proves about a transaction that carries a fraud proof.
    ///
    /// Only a real re-execution yields a `FraudVerified`, and every path that
    /// applies a challenge asks this instead of trusting a flag: mempool
    /// admission, the mempool view rebuild, revalidation and template selection.
    /// A challenge that cannot be proved right now therefore never reaches a
    /// block template.
    fn fraud_verdict(&self, tx: &Transaction) -> Result<utxo::FraudVerified> {
        match tx.kind {
            TxKind::BlockChallenge { .. } => {
                anyhow::ensure!(
                    self.fraud_proof_is_valid(tx),
                    "block challenge proof is not valid"
                );
                Ok(utxo::FraudVerified::block())
            }
            TxKind::Challenge { .. } => {
                anyhow::ensure!(
                    self.fraud_proof_is_valid(tx),
                    "job challenge proof is not valid"
                );
                Ok(utxo::FraudVerified::job())
            }
            _ => Ok(utxo::FraudVerified::none()),
        }
    }

    fn insert_mempool_tx(&self, tx: Transaction) -> Result<Hash> {
        let txid = tx.txid();
        let size = tx.canonical_size() as u64;
        anyhow::ensure!(size > 0, "empty transaction");
        anyhow::ensure!(
            size <= MAX_TX_BYTES as u64,
            "transaction {size} bytes exceeds relay limit {MAX_TX_BYTES}"
        );

        // A coinbase is only valid as a block's first tx; templates copy the
        // mempool, so one in the pool would make every mined block invalid.
        anyhow::ensure!(
            !matches!(tx.kind, TxKind::Coinbase { .. }),
            "coinbase transactions are not relayed"
        );

        let Some((tip_height, tip_hash, _)) = self.store.tip()? else {
            anyhow::bail!("no chain tip yet");
        };
        let height = tip_height + 1;

        // Prove a fraud proof before taking the mempool locks: re-executing a
        // challenged block or claim is far more work than the bookkeeping below,
        // and templates need those locks to build a block.
        let fraud = self.fraud_verdict(&tx)?;

        let mut pool = self.mempool.lock().unwrap_or_else(|e| e.into_inner());
        if self
            .mempool_meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&txid)
        {
            return Ok(txid);
        }

        // Prove job claims before they can reach a block template. Without this
        // a claim with a wrong output passes plain UTXO checks, pays a fee, gets
        // copied into every template, and makes every mined block invalid while
        // also locking the escrow away from honest claimers. Consensus requires
        // the escrow to be confirmed, so check against the chain set only.
        if matches!(tx.kind, TxKind::JobClaim { .. }) {
            let chain = self.store.load_utxo_set()?;
            storage::verify_job_claim(&tx, &chain)?;
        }

        // Validate against the chain plus every mempool tx (the cached view), so
        // conflicting spends of the same outpoint cannot both enter the pool.
        let mut view_guard = self.mempool_view.lock().unwrap_or_else(|e| e.into_inner());
        let view_is_current = matches!(&*view_guard, Some((hash, _)) if *hash == tip_hash);
        if !view_is_current {
            let mut view = self.store.load_utxo_set()?;
            for (_, existing) in pool.iter() {
                // Prove again here: an entry whose proof no longer verifies is
                // simply left out, and `revalidate_mempool` evicts it.
                let Ok(fraud) = self.fraud_verdict(existing) else {
                    continue;
                };
                // A stale entry is dropped later by `revalidate_mempool`.
                let _ = view.apply_tx_with_fraud(existing, height, 0, fraud);
            }
            *view_guard = Some((tip_hash, view));
        }
        let view = &mut view_guard.as_mut().expect("view built above").1;
        let restored: Vec<(OutPoint, TxOutput)> = tx
            .inputs
            .iter()
            .filter_map(|i| {
                view.entries
                    .get(&i.prev_out)
                    .map(|o| (i.prev_out, o.clone()))
            })
            .collect();
        // `apply_tx_with_fraud` only mutates the set after every check passes.
        let outcome = view.apply_tx_with_fraud(&tx, height, 0, fraud)?;
        let paid = outcome.fee.saturating_add(outcome.burned);
        // Fraud proofs pay the same relay floor as any other transaction:
        // exempting them let a verified-but-useless challenge spam every
        // template for free. The watcher deducts this fee from its payout.
        let min_fee = size.saturating_mul(consensus::MIN_RELAY_FEE_PER_BYTE);
        if paid < min_fee {
            undo_view_apply(view, &tx, txid, restored);
            anyhow::bail!("relay fee {paid} below {min_fee} (1 nacre/byte)");
        }

        let mut meta = self.mempool_meta.lock().unwrap_or_else(|e| e.into_inner());
        let mut bytes = self.mempool_bytes.load(Ordering::Relaxed);
        let new_meta = MempoolMeta { size, fee: paid };
        if pool.len() >= MAX_MEMPOOL_TXS || bytes.saturating_add(size) > MAX_MEMPOOL_BYTES {
            let worst = pool
                .iter()
                .enumerate()
                .filter_map(|(idx, (id, _))| meta.get(id).map(|m| (idx, m.fee_rate())))
                .min_by_key(|(_, rate)| *rate);
            let Some((idx, _)) = worst.filter(|(_, r)| new_meta.fee_rate() > *r) else {
                undo_view_apply(view, &tx, txid, restored);
                anyhow::bail!("mempool full: new fee rate is not better than the eviction floor");
            };
            let (removed_id, _) = pool.remove(idx);
            if let Some(old) = meta.remove(&removed_id) {
                bytes = bytes.saturating_sub(old.size);
            }
            // The evicted tx (and any child of it) is still applied in the view;
            // rebuild it on the next insertion. `revalidate_mempool` drops orphans.
            *view_guard = None;
        }

        pool.push((txid, tx.clone()));
        meta.insert(txid, new_meta);
        bytes = bytes.saturating_add(size);
        self.mempool_bytes.store(bytes, Ordering::Relaxed);
        drop(meta);
        drop(view_guard);
        drop(pool);
        self.bump_mempool_revision();
        // Never broadcast a claim: see `add_peer_tx`.
        if !matches!(tx.kind, TxKind::JobClaim { .. }) {
            let _ = self.gossip_tx.send(P2pMessage::NewTx(tx));
        }
        Ok(txid)
    }

    /// Drop mempool txs that were included in (or conflict with) a committed block.
    pub fn on_block_committed(&self, block: &Block) {
        let included: std::collections::HashSet<Hash> =
            block.txs.iter().map(|tx| tx.txid()).collect();
        let spent: std::collections::HashSet<OutPoint> = block
            .txs
            .iter()
            .flat_map(|tx| tx.inputs.iter().map(|input| input.prev_out))
            .collect();
        let mut pool = self.mempool.lock().unwrap_or_else(|e| e.into_inner());
        let mut meta = self.mempool_meta.lock().unwrap_or_else(|e| e.into_inner());
        let before = pool.len();
        let mut removed_bytes = 0u64;
        pool.retain(|(id, tx)| {
            let keep = !included.contains(id)
                && !tx
                    .inputs
                    .iter()
                    .any(|input| spent.contains(&input.prev_out));
            if !keep {
                if let Some(old) = meta.remove(id) {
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
        // Hold the pool lock while reading the tip and UTXO set so the rebuilt
        // view cannot be paired with a different tip than the one it reflects.
        let mut pool = self.mempool.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(Some((tip_height, tip_hash, _))) = self.store.tip() else {
            return;
        };
        let Ok(mut utxos) = self.store.load_utxo_set() else {
            return;
        };
        let height = tip_height + 1;
        let mut meta = self.mempool_meta.lock().unwrap_or_else(|e| e.into_inner());
        let before = pool.len();
        let mut kept = Vec::with_capacity(pool.len());
        let mut bytes = 0u64;
        for (txid, tx) in pool.drain(..) {
            // Re-prove fraud proofs before trusting them: a wrong or stale proof
            // must never enter a template, because commit would then reject every
            // block the node builds. Dropping it here (keep = false) evicts it.
            let is_fraud_proof = matches!(
                tx.kind,
                TxKind::BlockChallenge { .. } | TxKind::Challenge { .. }
            );
            let fraud = if is_fraud_proof {
                match self.fraud_verdict(&tx) {
                    Ok(fraud) => fraud,
                    Err(_) => {
                        meta.remove(&txid);
                        continue;
                    }
                }
            } else {
                utxo::FraudVerified::none()
            };
            if utxos.apply_tx_with_fraud(&tx, height, 0, fraud).is_ok() {
                let size = meta
                    .get(&txid)
                    .map(|m| m.size)
                    .unwrap_or_else(|| tx.canonical_size() as u64);
                meta.entry(txid).or_insert(MempoolMeta { size, fee: 0 });
                bytes = bytes.saturating_add(size);
                kept.push((txid, tx));
            } else {
                meta.remove(&txid);
            }
        }
        let changed = kept.len() != before;
        *pool = kept;
        self.mempool_bytes.store(bytes, Ordering::Relaxed);
        drop(meta);
        // `utxos` is now exactly chain + kept mempool txs: reuse it as the view.
        *self.mempool_view.lock().unwrap_or_else(|e| e.into_inner()) = Some((tip_hash, utxos));
        drop(pool);
        if changed {
            self.bump_mempool_revision();
        }
    }

    /// Mempool txs for a block template at `height`, applied to `utxos` (the
    /// confirmed chain set), in fee-rate order and within every consensus block
    /// limit. Returns the selected txs and their total fees.
    ///
    /// `reserved_job_txs` / `reserved_bytes` leave room for txs the caller adds
    /// itself (its own job claim, the coinbase and header).
    pub fn select_template_txs(
        &self,
        utxos: &mut UtxoSet,
        height: u64,
        reserved_job_txs: usize,
        reserved_bytes: usize,
    ) -> (Vec<Transaction>, u64) {
        let byte_budget = consensus::MAX_BLOCK_BYTES.saturating_sub(reserved_bytes);
        let job_budget = consensus::MAX_JOB_TXS_PER_BLOCK.saturating_sub(reserved_job_txs);
        // Coinbase plus any tx the caller reserves a job slot for.
        let tx_budget = consensus::MAX_TXS_PER_BLOCK.saturating_sub(1 + reserved_job_txs);
        let chain_escrows: std::collections::HashSet<OutPoint> = utxos
            .entries
            .iter()
            .filter(|(_, o)| matches!(o.lock, OutputLock::JobEscrow { .. }))
            .map(|(op, _)| *op)
            .collect();

        let mut bytes = 0usize;
        let mut job_txs = 0usize;
        let mut job_macs_total = 0u64;
        let mut fees = 0u64;
        let mut included = Vec::new();
        for tx in self.mempool_snapshot_by_fee_rate() {
            if included.len() >= tx_budget {
                break;
            }
            let size = tx.canonical_size();
            if bytes.saturating_add(size) > byte_budget {
                continue;
            }
            let is_job = is_job_tx(&tx);
            if is_job && job_txs >= job_budget {
                continue;
            }
            // Consensus DoS ceiling: skip claims that would exceed per-block MACs.
            if let TxKind::JobClaim { payload, .. } = &tx.kind {
                let m = consensus::job_macs(payload);
                if job_macs_total.saturating_add(m) > consensus::MAX_JOB_MACS_PER_BLOCK {
                    continue;
                }
            }
            // Consensus proves claims against escrows confirmed before the block.
            if matches!(tx.kind, TxKind::JobClaim { .. })
                && !tx
                    .inputs
                    .first()
                    .is_some_and(|i| chain_escrows.contains(&i.prev_out))
            {
                continue;
            }
            let is_fraud_proof = matches!(
                tx.kind,
                TxKind::BlockChallenge { .. } | TxKind::Challenge { .. }
            );
            let fraud = if is_fraud_proof {
                match self.fraud_verdict(&tx) {
                    Ok(fraud) => fraud,
                    Err(_) => continue,
                }
            } else {
                utxo::FraudVerified::none()
            };
            if let Ok(outcome) = utxos.apply_tx_with_fraud(&tx, height, 0, fraud) {
                fees = fees.saturating_add(outcome.fee);
                bytes += size;
                if is_job {
                    job_txs += 1;
                }
                if let TxKind::JobClaim { payload, .. } = &tx.kind {
                    job_macs_total = job_macs_total.saturating_add(consensus::job_macs(payload));
                }
                included.push(tx);
            }
        }
        (included, fees)
    }

    /// Whether a fraud proof in the mempool still proves what it claims.
    ///
    /// Template selection used to trust the transaction *kind*, so a proof that was
    /// wrong (or whose subject left the chain after a reorg) would be included in
    /// every block; commit then rejected the block and the node mined nothing until
    /// a restart. Re-proving here costs one BLAKE3 commitment check for a block
    /// challenge and one CPU job execution for a job challenge.
    pub fn fraud_proof_is_valid(&self, tx: &Transaction) -> bool {
        match &tx.kind {
            TxKind::BlockChallenge { block_height } => {
                let Ok(Some(block)) = self.store.get_block(*block_height) else {
                    return false;
                };
                // Only the canonical block at that height can be challenged.
                matches!(
                    self.store.canonical_height_of(&block.header.block_hash()),
                    Ok(Some(h)) if h == *block_height
                ) && consensus::commitment_is_forged(&block.header).unwrap_or(false)
            }
            TxKind::Challenge {
                layer,
                actual_output_hash,
            } => {
                let Some(claim_out) = tx.inputs.first() else {
                    return false;
                };
                let Ok(Some((_, claim))) = self.store.get_transaction(&claim_out.prev_out.txid)
                else {
                    return false;
                };
                let TxKind::JobClaim {
                    output_hash,
                    layer_roots,
                    payload,
                } = &claim.kind
                else {
                    return false;
                };
                let Ok(execution) = consensus::execute_compute_job_cpu(payload) else {
                    return false;
                };
                let idx = *layer as usize;
                let Some(computed) = execution.layer_roots.get(idx).copied() else {
                    return false;
                };
                let claimed = if idx == execution.layer_roots.len() - 1 {
                    *output_hash
                } else {
                    match layer_roots.get(idx) {
                        Some(root) => *root,
                        None => return false,
                    }
                };
                // The proof must disagree with the claim and match re-execution.
                claimed != computed && *actual_output_hash == computed
            }
            _ => true,
        }
    }

    #[allow(dead_code)]
    pub fn mempool_snapshot(&self) -> Vec<Transaction> {
        self.mempool
            .lock()
            .unwrap()
            .iter()
            .map(|(_, tx)| tx.clone())
            .collect()
    }

    /// Mempool snapshot ordered by fee rate (highest first) for block templates.
    pub fn mempool_snapshot_by_fee_rate(&self) -> Vec<Transaction> {
        let pool = self.mempool.lock().unwrap_or_else(|e| e.into_inner());
        let meta = self.mempool_meta.lock().unwrap_or_else(|e| e.into_inner());
        let mut txs: Vec<(u128, Transaction)> = pool
            .iter()
            .map(|(id, tx)| {
                let rate = meta.get(id).map(|m| m.fee_rate()).unwrap_or(0);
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
    /// Pending transactions a peer may take: everything but job claims (never
    /// relayed) and fraud proofs (each node's watcher proves its own), oldest
    /// first.
    pub fn shareable_mempool(&self) -> Vec<Transaction> {
        self.mempool
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, tx)| {
                !matches!(
                    tx.kind,
                    TxKind::JobClaim { .. }
                        | TxKind::Challenge { .. }
                        | TxKind::BlockChallenge { .. }
                )
            })
            .map(|(_, tx)| tx.clone())
            .collect()
    }

    /// Payloads of jobs whose escrow is still open (confirmed or pending).
    pub fn open_job_payloads(&self) -> Vec<ComputeJobPayload> {
        let Ok(index) = self.store.list_job_index() else {
            return Vec::new();
        };
        index
            .into_iter()
            .filter(|((m, i), _)| self.has_open_escrow(m, i))
            .filter_map(|((m, i), _)| self.get_job_payload(&m, &i))
            .collect()
    }

    /// The `Mempool` reply to a peer's `GetMempool`, split into batches.
    pub fn mempool_batches(&self) -> Vec<P2pMessage> {
        let mut batches = Vec::new();
        let mut txs = Vec::new();
        let mut size = 0usize;
        for tx in self.shareable_mempool() {
            let n = tx.canonical_size();
            if size + n > MEMPOOL_BATCH_BYTES && !txs.is_empty() {
                batches.push(P2pMessage::Mempool {
                    txs: std::mem::take(&mut txs),
                    payloads: Vec::new(),
                });
                size = 0;
            }
            size += n;
            txs.push(tx);
        }
        let mut payloads = Vec::new();
        for payload in self.open_job_payloads() {
            let n = payload.weights_a.len() + payload.input_b.len() + 16;
            if size + n > MEMPOOL_BATCH_BYTES && !(txs.is_empty() && payloads.is_empty()) {
                batches.push(P2pMessage::Mempool {
                    txs: std::mem::take(&mut txs),
                    payloads: std::mem::take(&mut payloads),
                });
                size = 0;
            }
            size += n;
            payloads.push(payload);
        }
        if !txs.is_empty() || !payloads.is_empty() {
            batches.push(P2pMessage::Mempool { txs, payloads });
        }
        batches
    }

    /// Write the shareable mempool to `path` (atomically: temp file, then
    /// rename), so a restart does not lose pending transactions.
    pub fn save_mempool(&self, path: &std::path::Path) -> Result<()> {
        let txs = self.shareable_mempool();
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&txs)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Re-insert transactions saved by `save_mempool`. Each is validated again
    /// against the current tip; ones a block already included or that no
    /// longer apply are dropped. Returns how many were kept.
    pub fn load_mempool(&self, path: &std::path::Path) -> Result<usize> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        let txs: Vec<Transaction> = serde_json::from_slice(&bytes)?;
        Ok(txs
            .into_iter()
            .filter(|tx| self.add_peer_tx(tx.clone()).is_ok())
            .count())
    }

    /// Reload the mempool saved at `path`, then save it there every
    /// `MEMPOOL_SAVE_INTERVAL` while it keeps changing. A stopped node loses at
    /// most that interval of pending transactions, and peers fill the rest.
    pub fn keep_mempool_on_disk(self: &Arc<Self>, path: std::path::PathBuf) {
        match self.load_mempool(&path) {
            Ok(0) => {}
            Ok(n) => println!("Mempool: restored {n} pending transactions"),
            Err(e) => eprintln!("Mempool: could not restore {}: {e}", path.display()),
        }
        let state = Arc::clone(self);
        tokio::spawn(async move {
            let mut saved = state.mempool_revision();
            let mut tick = tokio::time::interval(MEMPOOL_SAVE_INTERVAL);
            loop {
                tick.tick().await;
                let rev = state.mempool_revision();
                if rev == saved {
                    continue;
                }
                let st = Arc::clone(&state);
                let p = path.clone();
                match tokio::task::spawn_blocking(move || st.save_mempool(&p)).await {
                    Ok(Ok(())) => saved = rev,
                    Ok(Err(e)) => eprintln!("Mempool: save failed: {e}"),
                    Err(_) => {}
                }
            }
        });
    }

    pub fn mempool_revision(&self) -> u64 {
        self.mempool_revision.load(Ordering::Relaxed)
    }

    fn bump_mempool_revision(&self) {
        self.mempool_revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Confirmed `JobEscrow` outputs at the current tip (cached per tip).
    pub fn open_escrows(&self) -> Result<EscrowList> {
        let Some((_, tip_hash, _)) = self.store.tip()? else {
            return Ok(Arc::new(Vec::new()));
        };
        let mut cache = self.open_escrows.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((hash, list)) = &*cache {
            if *hash == tip_hash {
                return Ok(Arc::clone(list));
            }
        }
        let mut list: Vec<(OutPoint, TxOutput)> = self
            .store
            .load_utxo_set()?
            .entries
            .into_iter()
            .filter(|(_, out)| matches!(out.lock, OutputLock::JobEscrow { .. }))
            .collect();
        list.sort_by_key(|(op, _)| (op.txid, op.vout));
        let list = Arc::new(list);
        *cache = Some((tip_hash, Arc::clone(&list)));
        Ok(list)
    }

    /// Whether a confirmed or mempool `JobEscrow` names this payload.
    pub fn has_open_escrow(&self, model_hash: &Hash, input_hash: &Hash) -> bool {
        let names = |out: &TxOutput| {
            matches!(
                &out.lock,
                OutputLock::JobEscrow { model_hash: m, input_hash: i, .. }
                    if m == model_hash && i == input_hash
            )
        };
        let confirmed = self
            .open_escrows()
            .map(|list| list.iter().any(|(_, out)| names(out)))
            .unwrap_or(false);
        confirmed
            || self
                .mempool
                .lock()
                .unwrap()
                .iter()
                .any(|(_, tx)| tx.outputs.iter().any(names))
    }

    /// Persist a job payload (blob store) and index it by `(model_hash, input_hash)`.
    ///
    /// This is the local (loopback RPC) path. The payload is only gossiped once
    /// an escrow for it is known, because peers refuse payloads without one
    /// (see [`Self::register_peer_job_payload`]).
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
        if existing {
            // Already registered. Re-sending it is free for a peer (the escrow is
            // still open) and would otherwise rewrite two redb tables and fsync
            // per message, so stop here instead of committing the same bytes again.
            return Ok((model_hash, input_hash));
        }
        if self.store.list_job_index()?.len() >= MAX_JOB_PAYLOADS {
            self.prune_job_payloads()?;
            anyhow::ensure!(
                self.store.list_job_index()?.len() < MAX_JOB_PAYLOADS,
                "job payload registry is full ({MAX_JOB_PAYLOADS} entries with open escrows)"
            );
        }
        // The blob must use the same encoding `put_job_payload` hashes (bincode),
        // otherwise pruning looks up a hash that was never stored and every
        // payload leaks in the blob directory forever.
        let bytes = bincode::serialize(&payload)?;
        let incoming = bytes.len() as u64;
        let total = self.store.job_payload_total_bytes()?;
        if check_payload_quota(total, incoming, MAX_JOB_PAYLOAD_BYTES).is_err() {
            self.prune_job_payloads()?;
            let total = self.store.job_payload_total_bytes()?;
            check_payload_quota(total, incoming, MAX_JOB_PAYLOAD_BYTES)?;
        }
        // Keep the content-addressed blob for large model distribution, and the
        // redb copy so consensus can prove claims without the blob directory.
        let _ = self.blobs.put(&bytes)?;
        self.store.put_job_payload(&payload)?;
        if gossip && self.has_open_escrow(&model_hash, &input_hash) {
            let _ = self.gossip_tx.send(P2pMessage::NewJobPayload(payload));
        }
        Ok((model_hash, input_hash))
    }

    /// A payload relayed by a P2P peer. Only accepted when a confirmed or
    /// mempool escrow pays for it; otherwise any peer could fill the registry
    /// with junk and block real jobs.
    pub fn register_peer_job_payload(&self, payload: ComputeJobPayload) -> Result<(Hash, Hash)> {
        payload.validate()?;
        anyhow::ensure!(
            self.has_open_escrow(&payload.model_hash(), &payload.input_hash()),
            "no open JobEscrow pays for this payload"
        );
        self.register_job_payload(payload, false)
    }

    /// Free registry entries whose escrow is gone (claimed, refunded or never
    /// created). Returns how many were removed.
    pub fn prune_job_payloads(&self) -> Result<usize> {
        let mut removed = 0;
        for ((model_hash, input_hash), _) in self.store.list_job_index()? {
            if !self.has_open_escrow(&model_hash, &input_hash) {
                if let Some(blob) = self.store.remove_job_payload(&model_hash, &input_hash)? {
                    let _ = self.blobs.remove(&blob);
                }
                removed += 1;
            }
        }
        Ok(removed)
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

    /// A signed `JobClaim` for the first open job this node can run, applied to
    /// `utxos` at `height`. Returns the claim, its fee and the block's `PaidJob`
    /// mode, or `None` when there is no job or the claim does not apply. The
    /// bond is locked to `key`'s address, so solo miners and pools both claim
    /// with the key that will later spend it. Jobs are bounded
    /// (`MAX_JOB_DIM`, `MAX_JOB_LAYERS`), so the CPU reference is fast and,
    /// being what consensus re-executes, cannot disagree with it.
    pub fn build_job_claim(
        &self,
        utxos: &mut UtxoSet,
        height: u64,
        key: &utxo::SigningKey,
    ) -> Option<(Transaction, u64, PouwMode)> {
        let (op, amount, payload) = self.find_claimable_job()?;
        let run = match consensus::execute_compute_job_cpu(&payload) {
            Ok(run) => run,
            Err(e) => {
                eprintln!("job claim: payload does not execute, skipping: {e}");
                return None;
            }
        };
        let mut claim = Transaction {
            kind: TxKind::JobClaim {
                output_hash: run.output_hash,
                layer_roots: run.layer_roots,
                payload,
            },
            inputs: vec![utxo::TxInput {
                prev_out: op,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: Vec::new(),
            }],
            outputs: vec![TxOutput {
                amount: amount.saturating_sub(amount.saturating_mul(500) / 10_000),
                lock: OutputLock::ChallengeLocked {
                    miner_pubkey_hash: key.address(),
                    unlock_height: height + utxo::CHALLENGE_WINDOW,
                    job_txid: op.txid,
                    claimed_output_hash: run.output_hash,
                },
            }],
        };
        let spent = match utxos.spent_outputs(&claim) {
            Ok(spent) => spent,
            Err(e) => {
                eprintln!("job claim: escrow input missing, skipping: {e}");
                return None;
            }
        };
        claim.sign_all(key, &spent, &utxos.chain_id);
        let fee = utxos.apply_tx(&claim, height, 0).ok()?;
        let mode = PouwMode::PaidJob {
            job_txid: op.txid,
            output_hash: run.output_hash,
        };
        Some((claim, fee, mode))
    }

    pub fn find_claimable_job(&self) -> Option<(OutPoint, u64, ComputeJobPayload)> {
        let escrows = self.open_escrows().ok()?;
        let budget = self.miner_vram_mb.load(Ordering::Relaxed);
        let next_height = self.store.tip().ok().flatten().map(|(h, _, _)| h + 1)?;
        for (op, out) in escrows.iter() {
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

/// Transactions counted against `MAX_JOB_TXS_PER_BLOCK` by consensus.
pub fn is_job_tx(tx: &Transaction) -> bool {
    matches!(
        tx.kind,
        TxKind::JobEscrow
            | TxKind::JobClaim { .. }
            | TxKind::JobRefund
            | TxKind::Challenge { .. }
            | TxKind::BlockChallenge { .. }
    )
}

/// Reverse a successful `apply_tx_with_fraud` of `tx` on `view`: drop the
/// outputs it created and restore the outputs it spent.
fn undo_view_apply(
    view: &mut UtxoSet,
    tx: &Transaction,
    txid: Hash,
    restored: Vec<(OutPoint, TxOutput)>,
) {
    for vout in 0..tx.outputs.len() {
        view.entries.remove(&OutPoint {
            txid,
            vout: vout as u32,
        });
    }
    view.entries.extend(restored);
}

/// Points for a line that is not JSON at all.
pub const PENALTY_MALFORMED: u32 = 20;
/// Points for fork blocks that fail the header screen or break their own links.
pub const PENALTY_INVALID_BLOCKS: u32 = 50;
/// Score at which an address is banned.
pub const BAN_SCORE: u32 = 100;
/// How long a ban lasts.
pub const BAN_DURATION: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// Addresses tracked at once; past this, everything but active bans is dropped.
const MAX_TRACKED_PEERS: usize = 4096;
/// A score resets after this long without new misbehaviour.
const SCORE_DECAY: std::time::Duration = std::time::Duration::from_secs(3600);

#[derive(Clone, Copy)]
struct PeerScore {
    score: u32,
    last: std::time::Instant,
    banned_until: Option<std::time::Instant>,
}

/// Per-address misbehaviour scores for inbound peers.
///
/// Only behaviour no honest node shows is scored (lines that are not JSON,
/// fork blocks that fail the work screen), so a peer on a competing fork or
/// a different version is never banned. Loopback is exempt.
#[derive(Default)]
pub struct PeerScores {
    inner: Mutex<HashMap<std::net::IpAddr, PeerScore>>,
}

impl PeerScores {
    /// Add `points` to `ip`'s score. Returns true when the address is banned,
    /// so the caller drops the connection.
    pub fn penalize(&self, ip: std::net::IpAddr, points: u32, reason: &str) -> bool {
        self.penalize_at(ip, points, reason, std::time::Instant::now())
    }

    fn penalize_at(
        &self,
        ip: std::net::IpAddr,
        points: u32,
        reason: &str,
        now: std::time::Instant,
    ) -> bool {
        let ip = crate::p2p::canonical_peer_ip(ip);
        if ip.is_loopback() {
            return false;
        }
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_TRACKED_PEERS && !map.contains_key(&ip) {
            map.retain(|_, s| s.banned_until.is_some_and(|t| t > now));
            if map.len() >= MAX_TRACKED_PEERS {
                return false;
            }
        }
        let entry = map.entry(ip).or_insert(PeerScore {
            score: 0,
            last: now,
            banned_until: None,
        });
        if entry.banned_until.is_some_and(|t| t <= now)
            || now.duration_since(entry.last) >= SCORE_DECAY
        {
            entry.score = 0;
            entry.banned_until = None;
        }
        entry.score = entry.score.saturating_add(points);
        entry.last = now;
        if entry.banned_until.is_some() {
            return true;
        }
        if entry.score >= BAN_SCORE {
            entry.banned_until = Some(now + BAN_DURATION);
            eprintln!(
                "P2P: banning {ip} for {}h (score {}, last: {reason})",
                BAN_DURATION.as_secs() / 3600,
                entry.score
            );
            return true;
        }
        false
    }

    /// True while `ip` is banned.
    pub fn is_banned(&self, ip: std::net::IpAddr) -> bool {
        self.is_banned_at(ip, std::time::Instant::now())
    }

    fn is_banned_at(&self, ip: std::net::IpAddr, now: std::time::Instant) -> bool {
        let ip = crate::p2p::canonical_peer_ip(ip);
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&ip)
            .and_then(|s| s.banned_until)
            .is_some_and(|t| t > now)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_peer_scores_ban_garbage_but_not_loopback() {
        let scores = PeerScores::default();
        let ip: std::net::IpAddr = "203.0.113.7".parse().unwrap();
        let t0 = std::time::Instant::now();
        assert!(!scores.penalize_at(ip, PENALTY_INVALID_BLOCKS, "test", t0));
        assert!(!scores.is_banned_at(ip, t0));
        assert!(scores.penalize_at(ip, PENALTY_INVALID_BLOCKS, "test", t0));
        assert!(scores.is_banned_at(ip, t0));
        // The ban expires and the address starts again from zero.
        let later = t0 + BAN_DURATION + std::time::Duration::from_secs(1);
        assert!(!scores.is_banned_at(ip, later));
        assert!(!scores.penalize_at(ip, PENALTY_MALFORMED, "test", later));
        // Scores decay: occasional garbage spread over hours never bans.
        let mut t = later;
        for _ in 0..20 {
            t += SCORE_DECAY;
            assert!(!scores.penalize_at(ip, PENALTY_MALFORMED, "test", t));
        }
        let lo: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..10 {
            assert!(!scores.penalize_at(lo, PENALTY_INVALID_BLOCKS, "test", t0));
        }
        assert!(!scores.is_banned_at(lo, t0));
    }

    use super::*;
    use utxo::{SigType, SigningKey, TxInput};

    fn transfer(
        from: (OutPoint, &TxOutput),
        amount: u64,
        key: &SigningKey,
        to: Hash,
        chain: &Hash,
    ) -> Transaction {
        let (from, spent) = from;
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
        tx.sign_all(key, std::slice::from_ref(spent), chain);
        tx
    }

    /// The genesis hash is the chain id that every signature commits to, and it
    /// is published in the docs. Pin it: an accidental change to the genesis
    /// construction would silently change every signature's domain.
    #[test]
    fn test_genesis_hashes_are_pinned() {
        // Second reset 2026-12-11 (difficulty and coinbase rules); documented in
        // GENESIS.md and TESTNET.md.
        assert_eq!(
            hex::encode(genesis_block(Network::Testnet).header.block_hash()),
            "fe00f66b6fc0cd298869e0d7c0254931e0ec25b19d59bca802808b1122e6d047"
        );
        // Mainnet still carries the pre-launch placeholder timestamp.
        assert_eq!(
            hex::encode(genesis_block(Network::Mainnet).header.block_hash()),
            "fca18cc92a2213a69658ca14c7d8c13a93c8270069d2f65f5fdc61aa1273a29b"
        );
        // Devnet must never collide with testnet.
        assert_ne!(
            genesis_block(Network::Devnet).header.block_hash(),
            genesis_block(Network::Testnet).header.block_hash()
        );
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

        let tx1 = transfer(
            (outpoint, &output),
            output.amount / 2,
            &key,
            other,
            &utxos.chain_id,
        );
        let tx2 = transfer(
            (outpoint, &output),
            output.amount / 2 + 1,
            &key,
            addr,
            &utxos.chain_id,
        );

        // First spend enters the pool; the conflicting second spend must be rejected.
        state.add_to_mempool(tx1.clone()).unwrap();
        // A child of the mempool parent must also become an orphan if the parent
        // is mined alone.
        let child = transfer(
            (
                OutPoint {
                    txid: tx1.txid(),
                    vout: 0,
                },
                &tx1.outputs[0],
            ),
            output.amount / 8,
            &other_key,
            addr,
            &utxos.chain_id,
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

        // Reopening a chain under another network is refused; the same one is fine.
        let reopen = |name: &str, network: Network| {
            let dir = root.join(name);
            let store = ChainStore::open(dir.join("chain.redb")).unwrap();
            let blobs = BlobStore::open(dir.join("blobs")).unwrap();
            let state = NodeState::new(store, blobs, 60);
            state
                .ensure_genesis_for(network, [9u8; 32])
                .map(|()| *state.network.get().unwrap())
        };
        assert_eq!(
            reopen("testnet", Network::Testnet).unwrap(),
            Network::Testnet
        );
        let err = reopen("mainnet", Network::Testnet).unwrap_err().to_string();
        assert!(err.contains("different network"), "unexpected error: {err}");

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

    /// A challenge is only applied when this node re-executes the referenced
    /// work. Every entry point used to take that verdict as a `bool` from its
    /// caller, so a watcher bug (or any caller) could assert it; now each path
    /// proves for itself and an unproved challenge is refused everywhere.
    #[test]
    fn test_unproved_challenge_is_refused_by_every_entry_point() {
        let dir = std::env::temp_dir().join(format!("pearlite_state_fraud_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ChainStore::open(dir.join("chain.redb")).unwrap();
        let blobs = BlobStore::open(dir.join("blobs")).unwrap();
        let key = SigningKey::generate();
        let state = NodeState::new(store, blobs, 60);
        state.store.set_coinbase_bond_required(false).unwrap();
        state.ensure_genesis(key.address()).unwrap();

        // Garbage proof: the claim it names does not exist, so no re-execution
        // can confirm fraud.
        let job_challenge = Transaction {
            kind: TxKind::Challenge {
                layer: 0,
                actual_output_hash: [0x11; 32],
            },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: [0x22; 32],
                    vout: 0,
                },
                sig_type: utxo::SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![],
        };
        let block_challenge = Transaction {
            kind: TxKind::BlockChallenge { block_height: 1 },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: [0x33; 32],
                    vout: 0,
                },
                sig_type: utxo::SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![],
        };

        assert!(state.fraud_verdict(&job_challenge).is_err());
        assert!(state.fraud_verdict(&block_challenge).is_err());
        // The watcher's own path no longer trusts its verdict.
        assert!(state
            .add_verified_job_challenge(job_challenge.clone())
            .is_err());
        assert!(state
            .add_verified_block_challenge(block_challenge.clone())
            .is_err());
        // Nor does the generic or peer path.
        assert!(state.add_to_mempool(job_challenge.clone()).is_err());
        assert!(state.add_peer_tx(block_challenge).is_err());
        // A wrapper refuses the wrong kind before it even looks at a proof.
        let wrong = state.add_verified_job_challenge(Transaction {
            kind: TxKind::BlockChallenge { block_height: 1 },
            inputs: vec![],
            outputs: vec![],
        });
        assert!(wrong
            .unwrap_err()
            .to_string()
            .contains("not a job challenge"));
        assert_eq!(state.mempool_bytes(), 0, "nothing may enter the pool");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_job_payload_byte_quota_bounds_the_registry() {
        // A max-shape payload (64x64 * 2 bytes + bincode overhead) fits well
        // within the quota, while two such payloads exceed a one-payload limit.
        let max_payload = ComputeJobPayload {
            dim: utxo::MAX_JOB_DIM,
            layers: utxo::MAX_JOB_LAYERS,
            weights_a: vec![0; (utxo::MAX_JOB_DIM * utxo::MAX_JOB_DIM) as usize],
            input_b: vec![0; (utxo::MAX_JOB_DIM * utxo::MAX_JOB_DIM) as usize],
        };
        let size = bincode::serialize(&max_payload).unwrap().len() as u64;
        assert!(
            (8_000..9_000).contains(&size),
            "max payload is {size} bytes"
        );
        assert!(MAX_JOB_PAYLOAD_BYTES >= size);
        check_payload_quota(0, size, size).unwrap();
        assert!(check_payload_quota(size, 1, size).is_err());
        assert!(check_payload_quota(u64::MAX, 1, MAX_JOB_PAYLOAD_BYTES).is_err());
    }
}
