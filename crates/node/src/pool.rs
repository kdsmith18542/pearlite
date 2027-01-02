use crate::p2p::read_line_max;
use crate::state::{NodeState, P2pMessage};
use anyhow::{anyhow, ensure, Result};
use consensus::{
    block_reward, compute_merkle_root, median_time_past, verify_pouw_full_work, Block, BlockHeader,
    PouwMode, MEDIAN_TIME_PAST_WINDOW, POUW_MATRIX_DIM,
};
use pouw_miner::{mine_header_until, BackendChoice, ComputeBackend, MineParams};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::IpAddr;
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
    /// Pool to worker when the connection has been quiet: keeps the TCP
    /// connection (and any NAT mapping on the way) alive. Answered with `Pong`.
    /// Workers that predate it fail to parse it and skip the line.
    Ping,
    /// Worker to pool, answering `Ping`.
    Pong,
}

/// How often the pool checks whether the chain tip moved, so it can push new
/// work to every worker instead of letting them hash a stale template.
const POOL_TIP_POLL: Duration = Duration::from_secs(2);
/// The pool pings a worker after this long without sending it anything.
const POOL_PING_INTERVAL: Duration = Duration::from_secs(60);
/// A write to a worker or pool that takes longer than this ends the connection.
const POOL_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Write one protocol line with a timeout, so a dead peer cannot stall the task.
async fn write_line<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, line: &str) -> Result<()> {
    let mut buf = Vec::with_capacity(line.len() + 1);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
    tokio::time::timeout(POOL_WRITE_TIMEOUT, writer.write_all(&buf))
        .await
        .map_err(|_| anyhow!("write timed out"))??;
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolAccounting {
    pub shares: HashMap<String, u64>,
    pub total_shares: u64,
    pub blocks_found: u64,
    /// `shares` when the pool last found a block. The difference to `shares` is
    /// the current round, recorded when the next block is found.
    #[serde(default)]
    pub round_start: Option<HashMap<String, u64>>,
}

/// One block found by the pool and the shares submitted for it, appended by the
/// pool server to the rounds file. Each block's reward is paid to its own
/// round's shares, so joining just before old rewards mature earns nothing.
/// `hash: None` is the one-time record written when upgrading from cumulative
/// accounting: every pool block at or below `height` is split by its shares.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoundRecord {
    pub height: u64,
    pub hash: Option<String>,
    pub shares: HashMap<String, u64>,
}

/// Rounds file kept next to the shares file (one JSON record per line).
pub fn rounds_path(shares_path: &Path) -> PathBuf {
    shares_path.with_extension("rounds.jsonl")
}

fn append_round(shares_path: &Path, record: &RoundRecord) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(rounds_path(shares_path))?;
    writeln!(file, "{}", serde_json::to_string(record)?)?;
    file.sync_data()?;
    Ok(())
}

/// Shares submitted since `start`, per worker.
fn round_shares(
    shares: &HashMap<String, u64>,
    start: &HashMap<String, u64>,
) -> HashMap<String, u64> {
    shares
        .iter()
        .filter_map(|(w, n)| {
            let d = n.saturating_sub(*start.get(w).unwrap_or(&0));
            (d > 0).then(|| (w.clone(), d))
        })
        .collect()
}

/// Pool blocks kept for `getpoolstats`: more than one reward lock's worth, so
/// every round still awaiting its unlock is counted.
pub const POOL_BLOCK_HISTORY: usize = 1024;
/// Rounds kept with their per-worker shares, for `getpoolworker`.
pub const POOL_RECENT_ROUNDS: usize = 32;
/// Blocks listed by `getpoolstats`.
const POOL_STATS_BLOCKS: usize = 10;
/// Width of one share-rate bucket, in seconds.
const SHARE_RATE_BUCKET_SECS: u64 = 60;
/// Buckets kept for the share rate: a 10-minute window.
const SHARE_RATE_BUCKETS: usize = 10;
/// Multiply-adds in one attempt (`dim^3`): one PRLT H is one INT8 MAC.
const MACS_PER_ATTEMPT: u128 = (consensus::POUW_MATRIX_DIM as u128).pow(3);

/// How long an authorized worker may go without an accepted share before the
/// pool logs a warning. A worker that has stopped hashing still answers pings,
/// so shares are the only sign that it is working.
const POOL_SILENT_WORKER_AFTER: Duration = Duration::from_secs(600);

/// Time since one connection's last accepted share (or its authorization).
struct ShareWatch {
    since: Instant,
    warned: bool,
}

impl ShareWatch {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            warned: false,
        }
    }

    /// True once per silent spell.
    fn newly_silent(&mut self, now: Instant) -> bool {
        if self.warned || now.duration_since(self.since) < POOL_SILENT_WORKER_AFTER {
            return false;
        }
        self.warned = true;
        true
    }
}

/// One block found by the pool, without its per-worker shares.
#[derive(Debug, Clone, PartialEq)]
struct PoolBlockSummary {
    height: u64,
    hash: String,
    shares: u64,
    workers: usize,
}

/// Read-only view of the running pool for the public RPC. It shares the live
/// accounting with the pool server and keeps a bounded history of rounds, so
/// answering a query never reads the rounds file. Nothing in it identifies a
/// worker's connection; workers are known only by payout address.
pub struct PoolView {
    /// Port the pool protocol listens on, shown in the connect command.
    stratum_port: u16,
    /// Advertised pool fee in basis points, if the operator set one.
    pool_fee_bps: Option<u64>,
    accounting: Arc<Mutex<PoolAccounting>>,
    blocks: Mutex<VecDeque<PoolBlockSummary>>,
    recent: Mutex<VecDeque<RoundRecord>>,
    /// Accepted shares per minute: (bucket start, shares, expected attempts).
    rate: Mutex<VecDeque<(u64, u64, u128)>>,
    /// Time of each address's last accepted share since the pool started.
    last_share: Mutex<HashMap<String, u64>>,
    /// Payout ledger written by `pool-payout`, read for owed and paid amounts.
    ledger_path: Option<PathBuf>,
    /// Parsed ledger, keyed on the file's (modified time, length). `pool-payout`
    /// rewrites the whole file, so this identifies a new ledger cheaply.
    ledger_cache: Mutex<Option<(std::time::SystemTime, u64, Arc<PayoutLedger>)>>,
}

impl PoolView {
    /// Build the view from the live accounting and the rounds recorded so far.
    pub fn new(
        stratum_port: u16,
        pool_fee_bps: Option<u64>,
        accounting: Arc<Mutex<PoolAccounting>>,
        rounds: &[RoundRecord],
    ) -> Self {
        let view = Self {
            stratum_port,
            pool_fee_bps,
            accounting,
            blocks: Mutex::new(VecDeque::new()),
            recent: Mutex::new(VecDeque::new()),
            rate: Mutex::new(VecDeque::new()),
            last_share: Mutex::new(HashMap::new()),
            ledger_path: None,
            ledger_cache: Mutex::new(None),
        };
        let start = rounds.len().saturating_sub(POOL_BLOCK_HISTORY);
        for record in &rounds[start..] {
            view.record_round(record.clone());
        }
        view
    }

    /// Read owed and paid amounts from the payout ledger beside `shares_path`.
    pub fn with_ledger(mut self, shares_path: &Path) -> Self {
        self.ledger_path = Some(PayoutLedger::path(shares_path));
        self
    }

    /// Count one accepted share from `worker` at time `now`; `attempts` is the
    /// expected number of attempts to find it (the work of the share target).
    pub fn note_share(&self, worker: &str, now: u64, attempts: u128) {
        self.last_share
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(worker.to_ascii_lowercase(), now);
        let bucket = now - now % SHARE_RATE_BUCKET_SECS;
        let mut rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        match rate.back_mut() {
            Some(b) if b.0 == bucket => {
                b.1 += 1;
                b.2 = b.2.saturating_add(attempts);
            }
            _ => rate.push_back((bucket, 1, attempts)),
        }
        while rate.len() > SHARE_RATE_BUCKETS {
            rate.pop_front();
        }
    }

    /// Shares per minute and the implied pool rate in PRLT H/s over the last
    /// ten minutes. The window starts at the first bucket seen, so a pool that
    /// just started is not under-reported.
    fn share_rate(&self, now: u64) -> (f64, u128) {
        let rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        let oldest = now.saturating_sub(SHARE_RATE_BUCKET_SECS * SHARE_RATE_BUCKETS as u64);
        let live: Vec<_> = rate.iter().filter(|b| b.0 >= oldest).collect();
        let Some(first) = live.first() else {
            return (0.0, 0);
        };
        let secs = now.saturating_sub(first.0).max(SHARE_RATE_BUCKET_SECS);
        let shares: u64 = live.iter().map(|b| b.1).sum();
        let attempts: u128 = live.iter().map(|b| b.2).fold(0, u128::saturating_add);
        (
            shares as f64 * 60.0 / secs as f64,
            attempts.saturating_mul(MACS_PER_ATTEMPT) / secs as u128,
        )
    }

    /// Add a newly recorded round. The legacy migration record (`hash: None`)
    /// stands for many blocks at once and is not listed.
    pub fn record_round(&self, record: RoundRecord) {
        let Some(hash) = record.hash.clone() else {
            return;
        };
        {
            let mut blocks = self.blocks.lock().unwrap_or_else(|e| e.into_inner());
            blocks.push_back(PoolBlockSummary {
                height: record.height,
                hash,
                shares: record.shares.values().sum(),
                workers: record.shares.len(),
            });
            while blocks.len() > POOL_BLOCK_HISTORY {
                blocks.pop_front();
            }
        }
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.push_back(record);
        while recent.len() > POOL_RECENT_ROUNDS {
            recent.pop_front();
        }
    }

    /// Aggregate pool statistics at chain tip `tip`.
    pub fn stats_json(&self, tip: u64) -> Value {
        self.stats_json_at(tip, now_secs())
    }

    fn stats_json_at(&self, tip: u64, now: u64) -> Value {
        let (shares_per_min, hashps) = self.share_rate(now);
        let (total_shares, blocks_found, workers_all_time, round_workers, round_shares) = {
            let acc = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
            let empty = HashMap::new();
            let start = acc.round_start.as_ref().unwrap_or(&empty);
            let (mut rw, mut rs) = (0usize, 0u64);
            for (w, n) in &acc.shares {
                let d = n.saturating_sub(*start.get(w).unwrap_or(&0));
                if d > 0 {
                    rw += 1;
                    rs += d;
                }
            }
            (acc.total_shares, acc.blocks_found, acc.shares.len(), rw, rs)
        };
        let blocks = self.blocks.lock().unwrap_or_else(|e| e.into_inner());
        let locked: Vec<u64> = blocks
            .iter()
            .map(|b| b.height.saturating_add(CHALLENGE_WINDOW))
            .filter(|&unlock| unlock > tip)
            .collect();
        let recent_blocks: Vec<Value> = blocks
            .iter()
            .rev()
            .take(POOL_STATS_BLOCKS)
            .map(|b| {
                let unlock = b.height.saturating_add(CHALLENGE_WINDOW);
                json!({
                    "height": b.height,
                    "hash": b.hash,
                    "shares": b.shares,
                    "workers": b.workers,
                    "unlock_height": unlock,
                    "unlocked": unlock <= tip,
                })
            })
            .collect();
        let last_share_secs_ago = self
            .last_share
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .max()
            .map(|&at| now.saturating_sub(at));
        json!({
            "pool_running": true,
            "stratum_port": self.stratum_port,
            // The rate workers are actually charged, plus the advertised value
            // when the two differ so the explorer cannot mislead a miner.
            "pool_fee_bps": self.effective_fee_bps(),
            "pool_fee_bps_advertised": self.pool_fee_bps,
            "tip_height": tip,
            "challenge_window": CHALLENGE_WINDOW,
            "total_shares": total_shares,
            "last_share_secs_ago": last_share_secs_ago,
            "blocks_found": blocks_found,
            "workers_all_time": workers_all_time,
            "round_workers": round_workers,
            "round_shares": round_shares,
            "shares_per_min": (shares_per_min * 10.0).round() / 10.0,
            "hashps": hashps.to_string(),
            "hashps_unit": "PRLT H/s",
            "rate_window_secs": SHARE_RATE_BUCKET_SECS * SHARE_RATE_BUCKETS as u64,
            "rounds_locked": locked.len(),
            "next_unlock_height": locked.iter().min(),
            "recent_blocks": recent_blocks,
        })
    }

    /// Shares and recent rounds for one payout address (64 hex characters).
    /// The payout ledger, re-parsed only when the file changed.
    ///
    /// `getpoolworker` is public and unauthenticated, and the ledger carries every
    /// pending payout transaction, so parsing it per request was both an
    /// amplification vector and disk I/O on the request path.
    fn cached_ledger(&self, path: &Path) -> std::io::Result<Option<Arc<PayoutLedger>>> {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let modified = meta.modified()?;
        let len = meta.len();
        let mut cache = self.ledger_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_modified, cached_len, ledger)) = cache.as_ref() {
            if *cached_modified == modified && *cached_len == len {
                return Ok(Some(Arc::clone(ledger)));
            }
        }
        let bytes = std::fs::read(path)?;
        let ledger = Arc::new(serde_json::from_slice::<PayoutLedger>(&bytes)?);
        *cache = Some((modified, len, Arc::clone(&ledger)));
        Ok(Some(ledger))
    }

    /// Pool fee in basis points this pool actually charges.
    ///
    /// `node pool --pool-fee-bps` is only a display default; the payout is
    /// authoritative, so the ledger's recorded rate wins whenever it has one.
    fn effective_fee_bps(&self) -> Option<u64> {
        let recorded = self.ledger_path.as_ref().and_then(|path| {
            self.cached_ledger(path)
                .ok()
                .flatten()
                .and_then(|ledger| ledger.state.fee_bps)
        });
        // `None` keeps meaning "no fee was configured or charged", which the
        // explorer shows as unknown rather than as a zero fee.
        recorded.or(self.pool_fee_bps).map(|bps| bps.min(10_000))
    }

    pub fn worker_json(&self, addr: &str, tip: u64) -> Result<Value> {
        ensure!(
            addr.len() == 64 && addr.bytes().all(|c| c.is_ascii_hexdigit()),
            "address must be 64 hex characters"
        );
        let addr = addr.to_ascii_lowercase();
        let (total, round) = {
            let acc = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
            let total = acc.shares.get(&addr).copied().unwrap_or(0);
            let start = acc
                .round_start
                .as_ref()
                .and_then(|s| s.get(&addr))
                .copied()
                .unwrap_or(0);
            (total, total.saturating_sub(start))
        };
        let fee_bps = self.effective_fee_bps().unwrap_or(0);
        let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let rounds: Vec<Value> = recent
            .iter()
            .rev()
            .filter_map(|r| {
                let mine = *r.shares.get(&addr)?;
                let unlock = r.height.saturating_add(CHALLENGE_WINDOW);
                let all = r.shares.values().sum::<u64>();
                // Block subsidy after the advertised pool fee, split by shares.
                // Transaction fees and the payout fee are left out, so this is
                // an estimate.
                let net =
                    consensus::block_reward(r.height) as u128 * (10_000 - fee_bps) as u128 / 10_000;
                let estimate = (net * mine as u128 / all.max(1) as u128) as u64;
                Some(json!({
                    "height": r.height,
                    "hash": r.hash,
                    "shares": mine,
                    "round_shares": all,
                    "estimated_reward": estimate,
                    "unlock_height": unlock,
                    "unlocked": unlock <= tip,
                }))
            })
            .collect();
        drop(recent);
        let payouts = self.ledger_path.as_ref().map(|path| {
            match self.cached_ledger(path) {
                Ok(Some(ledger)) => {
                    let sending: u64 = ledger
                        .pending
                        .iter()
                        .flat_map(|p| p.txs.iter())
                        .flat_map(|tx| tx.outputs.iter())
                        .filter(
                            |o| matches!(o.lock, OutputLock::PqcHash(a) if hex::encode(a) == addr),
                        )
                        .map(|o| o.amount)
                        .sum();
                    json!({
                        "owed": ledger.state.owed.get(&addr).copied().unwrap_or(0),
                        "paid": ledger.state.paid.get(&addr).copied().unwrap_or(0),
                        "sending": sending,
                    })
                }
                // No payout has run yet.
                Ok(None) => json!({ "owed": 0, "paid": 0, "sending": 0 }),
                Err(_) => Value::Null,
            }
        });
        let last_share_secs_ago = self
            .last_share
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&addr)
            .map(|&at| now_secs().saturating_sub(at));
        Ok(json!({
            "address": addr,
            "last_share_secs_ago": last_share_secs_ago,
            "total_shares": total,
            "round_shares": round,
            "recent_rounds": rounds,
            "recent_rounds_window": POOL_RECENT_ROUNDS,
            "payouts": payouts.unwrap_or(Value::Null),
        }))
    }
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
/// Maximum concurrent pool connections from one IP address, so one host cannot
/// take every slot. A farm behind one NAT address still fits comfortably.
const MAX_POOL_CONNECTIONS_PER_IP: usize = 32;
/// Nonces remembered per connection on one template. At the share target a
/// real worker submits a handful per block; past this the set is cleared and
/// the global seen-share set still refuses credit for a replay.
const MAX_WORKER_NONCES: usize = 4096;
/// A worker that sends nothing for this long gives its connection slot back.
/// Workers submit shares far more often than this at the pool's share target.
const POOL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(900);
/// Timeout for the pre-authorize window. A worker that has not authorized yet
/// must not be able to hold a slot for the full idle timeout.
const POOL_PRE_AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Pool messages one connection may send per second. A share costs a full PoUW
/// verification, so without this a single socket can saturate every core.
const POOL_MAX_MSGS_PER_SEC: u32 = 8;
/// Timeout for the payout CLI's RPC client (connect/read/write).
const PAYOUT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Returns true the first time a work hash is seen; false for replays.
pub fn is_new_share(seen: &mut HashSet<Hash>, work_hash: Hash) -> bool {
    seen.insert(work_hash)
}

/// Shares already credited on the current tip. A share is only worth anything
/// when it builds on the tip (anything else can never become a block), so the
/// set belongs to one parent hash and is cleared whenever the tip changes.
///
/// Keying by parent hash rather than by the highest height ever seen matters
/// after a reorg to a lower tip: a height watermark would reject every share
/// below it, including one that meets the network target, and a pool that is
/// the only miner would never extend the chain again.
pub type SeenShares = Arc<Mutex<(Hash, HashSet<Hash>)>>;

/// Global (cross-connection) replay check. A worker can reconnect, but the pool
/// must not credit the same header twice. The caller checks that `prev_hash`
/// is the current tip, so the set only moves with the chain and two stale
/// connections cannot alternate it to re-credit a share.
pub fn is_new_global_share(seen: &SeenShares, prev_hash: Hash, work_hash: Hash) -> bool {
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    if seen.0 != prev_hash {
        *seen = (prev_hash, HashSet::new());
    }
    is_new_share(&mut seen.1, work_hash)
}

/// Split `amount` by share weight. Amounts are rounded down and the remainder
/// goes to the largest weight, so the parts always sum to `amount`.
pub fn split_by_shares(shares: &HashMap<String, u64>, amount: u64) -> Vec<(String, u64)> {
    let total: u128 = shares.values().map(|n| *n as u128).sum();
    if total == 0 {
        return vec![];
    }
    let mut parts: Vec<(String, u64)> = shares
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(w, n)| (w.clone(), ((amount as u128) * (*n as u128) / total) as u64))
        .collect();
    parts.sort();
    let given: u64 = parts.iter().map(|(_, a)| a).sum();
    if let Some(top) = parts
        .iter_mut()
        .max_by(|a, b| shares[&a.0].cmp(&shares[&b.0]).then(b.0.cmp(&a.0)))
    {
        top.1 += amount - given;
    }
    parts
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

/// The PoUW mode a template's block must be mined in: `PaidJob` when it
/// carries the pool's job claim, `FallbackGemm` otherwise.
pub fn template_mode(txs: &[Transaction]) -> PouwMode {
    txs.iter()
        .find_map(|tx| match &tx.kind {
            TxKind::JobClaim { output_hash, .. } => tx.inputs.first().map(|i| PouwMode::PaidJob {
                job_txid: i.prev_out.txid,
                output_hash: *output_hash,
            }),
            _ => None,
        })
        .unwrap_or(PouwMode::FallbackGemm)
}

type TemplateReply = (String, Vec<Transaction>, Hash, u64, Hash, Hash, u64);

pub fn make_share_target(network_target: &Hash) -> Hash {
    // Full 256-bit `network_target * 4`, saturated. The share target stays
    // ~4x easier than the network target at every difficulty, preserving full
    // precision (the old prefix-only version ignored the low 24 bytes).
    let mut out = [0u8; 32];
    let mut carry: u16 = 0;
    for i in (0..32).rev() {
        let v = (network_target[i] as u16) * 4 + carry;
        out[i] = (v & 0xff) as u8;
        carry = v >> 8;
    }
    if carry != 0 {
        return [0xffu8; 32];
    }
    // Ensure progress even at trivial difficulty: share target must exceed
    // network target unless saturated.
    if out <= *network_target && out != [0xffu8; 32] {
        return [0xffu8; 32];
    }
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
    pool_key: SigningKey,
    shares_path: PathBuf,
    pool_fee_bps: Option<u64>,
) -> Result<()> {
    let listener = TcpListener::bind(&listen_addr).await?;
    // Signs the pool's job claims; the claim bond is locked to the pool address.
    let pool_key = Arc::new(pool_key);
    let mut loaded = PoolAccounting::load(&shares_path);
    if loaded.round_start.is_none() {
        // Upgrade from cumulative accounting: blocks found so far are split by
        // the shares submitted so far, then each new block gets its own round.
        if !loaded.shares.is_empty() {
            let tip = state.store.tip()?.map(|t| t.0).unwrap_or(0);
            append_round(
                &shares_path,
                &RoundRecord {
                    height: tip,
                    hash: None,
                    shares: loaded.shares.clone(),
                },
            )?;
        }
        loaded.round_start = Some(loaded.shares.clone());
        loaded.save(&shares_path)?;
    }
    let accounting = Arc::new(Mutex::new(loaded));
    let rounds = read_rounds(&shares_path).unwrap_or_else(|e| {
        eprintln!("Pool: could not read the rounds file for stats: {e}");
        Vec::new()
    });
    if state
        .pool
        .set(
            PoolView::new(
                listener.local_addr()?.port(),
                pool_fee_bps,
                accounting.clone(),
                &rounds,
            )
            .with_ledger(&shares_path),
        )
        .is_err()
    {
        eprintln!("Pool: stats view was already set");
    }
    let seen_shares: SeenShares = Arc::new(Mutex::new(([0u8; 32], HashSet::new())));
    let connections = Arc::new(Semaphore::new(MAX_POOL_CONNECTIONS));
    println!(
        "Stratum-PRLT Pool listening on {listen_addr} (shares: {})",
        shares_path.display()
    );

    let templates = Arc::new(TemplateSource::new(Arc::clone(&state), pool_key));
    let per_ip: Arc<Mutex<HashMap<IpAddr, usize>>> = Arc::new(Mutex::new(HashMap::new()));

    tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let Some(ip_slot) = IpSlot::take(&per_ip, peer.ip()) else {
                // Dropping the stream closes it; the host already holds its share.
                continue;
            };
            let Ok(permit) = Arc::clone(&connections).acquire_owned().await else {
                break;
            };
            let st = Arc::clone(&state);
            let acc = Arc::clone(&accounting);
            let shares = shares_path.clone();
            let seen = Arc::clone(&seen_shares);
            let tmpl = Arc::clone(&templates);
            tokio::spawn(async move {
                let _permit = permit;
                let _ip_slot = ip_slot;
                let _ = handle_worker(stream, st, acc, tmpl, shares, seen).await;
            });
        }
    });

    Ok(())
}

/// One connection slot held by an IP address; released on drop.
struct IpSlot {
    map: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl IpSlot {
    fn take(map: &Arc<Mutex<HashMap<IpAddr, usize>>>, ip: IpAddr) -> Option<Self> {
        let mut m = map.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(ip).or_insert(0);
        if *n >= MAX_POOL_CONNECTIONS_PER_IP {
            return None;
        }
        *n += 1;
        Some(Self {
            map: Arc::clone(map),
            ip,
        })
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.ip) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.ip);
            }
        }
    }
}

/// A built work template and the chain state it was built for.
#[derive(Clone)]
struct BuiltTemplate {
    height: u64,
    tip_hash: Hash,
    revision: u64,
    timestamp: u64,
    txs: Vec<Transaction>,
    network_target: Hash,
}

impl BuiltTemplate {
    fn reply(&self) -> Option<TemplateReply> {
        let merkle_root = compute_merkle_root(&self.txs);
        let msg = PoolMessage::WorkTemplate {
            height: self.height,
            prev_hash: self.tip_hash,
            merkle_root,
            timestamp: self.timestamp,
            difficulty_target: self.network_target,
            share_target: make_share_target(&self.network_target),
            matrix_dim: POUW_MATRIX_DIM,
            mode: template_mode(&self.txs),
        };
        let line = serde_json::to_string(&msg).ok()?;
        Some((
            line,
            self.txs.clone(),
            self.network_target,
            self.height,
            self.tip_hash,
            merkle_root,
            self.timestamp,
        ))
    }
}

/// Node-wide template cache shared by every pool connection.
///
/// Building a template loads the UTXO set and re-verifies the mempool, so it
/// runs on the blocking pool, and at most one build runs at a time: every
/// other connection waits on the lock and then reuses the result. A per
/// connection cache let 128 `Authorize` messages run 128 builds at once on the
/// async workers and starve P2P, RPC and mining.
pub(crate) struct TemplateSource {
    state: Arc<NodeState>,
    pool_key: Arc<SigningKey>,
    cache: tokio::sync::Mutex<Option<BuiltTemplate>>,
}

impl TemplateSource {
    fn new(state: Arc<NodeState>, pool_key: Arc<SigningKey>) -> Self {
        Self {
            state,
            pool_key,
            cache: tokio::sync::Mutex::new(None),
        }
    }

    /// The template for the current tip and mempool, built if it changed.
    async fn current(&self) -> Option<TemplateReply> {
        let Ok(Some((tip_h, tip_hash, _))) = self.state.store.tip() else {
            return None;
        };
        let height = tip_h + 1;
        let revision = self.state.mempool_revision();
        let mut cache = self.cache.lock().await;
        if let Some(t) = cache.as_ref() {
            if t.height == height && t.tip_hash == tip_hash && t.revision == revision {
                return t.reply();
            }
        }
        let state = Arc::clone(&self.state);
        let key = Arc::clone(&self.pool_key);
        let built = tokio::task::spawn_blocking(move || {
            build_template(&state, &key, height, tip_hash, revision)
        })
        .await
        .ok()??;
        let reply = built.reply();
        *cache = Some(built);
        reply
    }
}

/// Build a template on `tip_hash`: the mempool transactions still valid against
/// the tip, the pool's own job claim if one is ready, and a coinbase claiming
/// their fees. Blocking: it loads the UTXO set and re-verifies every candidate.
fn build_template(
    state: &NodeState,
    pool_key: &SigningKey,
    height: u64,
    tip_hash: Hash,
    revision: u64,
) -> Option<BuiltTemplate> {
    let network_target = state.next_difficulty_target().unwrap_or([0x1f; 32]);
    let mut utxos = state.store.load_utxo_set().ok()?;
    // Respect every consensus block limit, or the found block is rejected.
    // One job slot and room for the claim stay free for the pool's own claim.
    let (mut included, mut fees) = state.select_template_txs(
        &mut utxos,
        height,
        1,
        crate::state::TEMPLATE_RESERVED_BYTES + crate::state::TEMPLATE_CLAIM_RESERVED_BYTES,
    );
    if let Some((claim, claim_fee, _)) = state.build_job_claim(&mut utxos, height, pool_key) {
        fees = fees.saturating_add(claim_fee);
        included.push(claim);
    }

    let cb = Transaction {
        kind: TxKind::Coinbase { height },
        inputs: vec![],
        outputs: vec![TxOutput {
            amount: block_reward(height).saturating_add(fees),
            lock: OutputLock::BlockReward {
                miner_pubkey_hash: pool_key.address(),
                unlock_height: height + CHALLENGE_WINDOW,
                block_height: height,
            },
        }],
    };
    let mut txs = vec![cb];
    txs.extend(included);

    let recent = state
        .store
        .recent_headers(MEDIAN_TIME_PAST_WINDOW)
        .unwrap_or_default();
    let timestamp = template_timestamp(&recent, now_secs());
    Some(BuiltTemplate {
        height,
        tip_hash,
        revision,
        timestamp,
        txs,
        network_target,
    })
}

async fn handle_worker(
    stream: AsyncTcpStream,
    state: Arc<NodeState>,
    accounting: Arc<Mutex<PoolAccounting>>,
    templates: Arc<TemplateSource>,
    shares_path: PathBuf,
    seen_shares: SeenShares,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    // Cancel-safe reads: dedicated task owns the BufReader and passes whole
    // lines over a channel. A timeout on `recv` never cancels a partial read,
    // so the Stratum stream cannot desync (same pattern as p2p::read_peer_lines).
    let (line_tx, mut line_rx) = tokio::sync::mpsc::channel::<String>(16);
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        while let Ok(Some(line)) = read_line_max(&mut reader, MAX_POOL_LINE).await {
            if line_tx.send(line).await.is_err() {
                break;
            }
        }
    });

    let mut current_txs: Vec<Transaction> = Vec::new();
    let mut current_net_target = [0x1fu8; 32];
    let mut current_template: Option<(u64, Hash, Hash, u64, Hash)> = None;
    let mut authorized_worker: Option<String> = None;
    let mut share_watch = ShareWatch::new(Instant::now());
    // Per-connection message budget: a share costs a full 64^3 GEMM verification,
    // and the idle timeout alone let one socket submit them at line rate.
    // Nonces this worker already submitted on the current template, so a replay
    // costs a hash-set lookup instead of a GEMM. Cleared when the template moves.
    let mut worker_nonces: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut rate_window = Instant::now();
    let mut rate_count = 0u32;
    let mut rate_throttled = 0u32;
    let mut last_flush = Instant::now();

    let mut tick = tokio::time::interval(POOL_TIP_POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = Instant::now();
    let mut last_tx = Instant::now();
    loop {
        // `recv` on an mpsc channel is cancel-safe; the socket itself is read
        // only by `reader_task` (AGENTS.md rule 8).
        let line = tokio::select! {
            line = line_rx.recv() => {
                let Some(line) = line else { break };
                last_rx = Instant::now();
                // Throttle rather than disconnect: a busy worker catches up next
                // second, and a flood is dropped before it costs verification work.
                if rate_window.elapsed() >= Duration::from_secs(1) {
                    rate_window = Instant::now();
                    rate_count = 0;
                }
                rate_count = rate_count.saturating_add(1);
                if rate_count > POOL_MAX_MSGS_PER_SEC {
                    rate_throttled = rate_throttled.saturating_add(1);
                    continue;
                }
                line
            }
            _ = tick.tick() => {
                // Before Authorize the slot is unauthenticated, so a short window
                // applies: otherwise 128 silent sockets starve real workers.
                let idle_limit = if authorized_worker.is_some() {
                    POOL_IDLE_TIMEOUT
                } else {
                    POOL_PRE_AUTH_TIMEOUT
                };
                if last_rx.elapsed() >= idle_limit {
                    break;
                }
                if let Some(worker) = &authorized_worker {
                    if share_watch.newly_silent(Instant::now()) {
                        eprintln!(
                            "Pool: worker {worker} is connected but has sent no accepted share \
                             for {} minutes; check that it is still hashing",
                            POOL_SILENT_WORKER_AFTER.as_secs() / 60
                        );
                    }
                }
                let Some((_, tmpl_prev, ..)) = current_template else {
                    continue;
                };
                let tip_moved = matches!(state.store.tip(), Ok(Some((_, tip, _))) if tip != tmpl_prev);
                if tip_moved {
                    // New block from anyone (this pool, a peer, a reorg): push
                    // fresh work now rather than after the worker's next share.
                    if let Some((tmpl, txs, net_t, h, prev, merkle, ts)) =
                        templates.current().await
                    {
                        current_txs = txs;
                        current_net_target = net_t;
                        let next = Some((h, prev, merkle, ts, net_t));
                        if next != current_template {
                            worker_nonces.clear();
                        }
                        current_template = next;
                        write_line(&mut writer, &tmpl).await?;
                        last_tx = Instant::now();
                    }
                } else if last_tx.elapsed() >= POOL_PING_INTERVAL {
                    write_line(&mut writer, &serde_json::to_string(&PoolMessage::Ping)?).await?;
                    last_tx = Instant::now();
                }
                continue;
            }
        };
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
                let normalized = worker_addr_hex.to_ascii_lowercase();
                // Log once per connection: Authorize is re-sendable at line rate and
                // an unthrottled line per message can flood journald.
                if authorized_worker.as_deref() != Some(normalized.as_str()) {
                    println!("Pool: worker authorized {normalized}");
                    share_watch = ShareWatch::new(Instant::now());
                }
                authorized_worker = Some(normalized);
                if let Some((tmpl, txs, net_t, h, prev, merkle, ts)) = templates.current().await {
                    current_txs = txs;
                    current_net_target = net_t;
                    current_template = Some((h, prev, merkle, ts, net_t));
                    // A new template makes old nonces irrelevant; drop them so the
                    // set stays bounded by one template's worth of shares.
                    worker_nonces.clear();
                    write_line(&mut writer, &tmpl).await?;
                    last_tx = Instant::now();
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
                    || header.pouw_cert.mode != template_mode(&current_txs)
                {
                    let res = {
                        let acc = accounting.lock().unwrap_or_else(|e| e.into_inner());
                        PoolMessage::ShareResult {
                            accepted: false,
                            reason: "stale or mismatched work template".to_string(),
                            worker_shares: *acc.shares.get(&worker_addr_hex).unwrap_or(&0),
                            total_shares: acc.total_shares,
                        }
                    };
                    let s = serde_json::to_string(&res)?;
                    write_line(&mut writer, &s).await?;
                    last_tx = Instant::now();
                    continue;
                }
                // A share that does not build on the current tip can never become a
                // block; refuse it before it costs a verification. This also keeps
                // the global seen set keyed to the chain, not to a stale connection.
                let on_tip = matches!(
                    state.store.tip(),
                    Ok(Some((_, tip, _))) if tip == header.prev_hash
                );
                if !on_tip {
                    let res = {
                        let acc = accounting.lock().unwrap_or_else(|e| e.into_inner());
                        PoolMessage::ShareResult {
                            accepted: false,
                            reason: "stale share: the tip has moved".to_string(),
                            worker_shares: *acc.shares.get(&worker_addr_hex).unwrap_or(&0),
                            total_shares: acc.total_shares,
                        }
                    };
                    let s = serde_json::to_string(&res)?;
                    write_line(&mut writer, &s).await?;
                    last_tx = Instant::now();
                    continue;
                }
                let share_target = make_share_target(&current_net_target);
                if worker_nonces.len() >= MAX_WORKER_NONCES {
                    worker_nonces.clear();
                }
                // Reject replays before the full PoUW verification: `verify_share`
                // is a 64^3 GEMM and a duplicate header is free to spot. The same
                // (height, nonce) pair is never a fresh share.
                if !worker_nonces.insert(header.nonce) {
                    // Scope the guard so it is dropped before the await below.
                    let res = {
                        let acc = accounting.lock().unwrap_or_else(|e| e.into_inner());
                        PoolMessage::ShareResult {
                            accepted: false,
                            reason: "duplicate share nonce".to_string(),
                            worker_shares: *acc.shares.get(&worker_addr_hex).unwrap_or(&0),
                            total_shares: acc.total_shares,
                        }
                    };
                    let s = serde_json::to_string(&res)?;
                    write_line(&mut writer, &s).await?;
                    last_tx = Instant::now();
                    continue;
                }
                // A share costs a full 64^3 GEMM; verify it off the async workers.
                let verified = {
                    let header = header.clone();
                    tokio::task::spawn_blocking(move || verify_share(&header, &share_target))
                        .await
                        .unwrap_or_else(|e| Err(anyhow!("share verification task failed: {e}")))
                };
                let res = match verified {
                    Ok(work_hash) => {
                        if !is_new_global_share(&seen_shares, header.prev_hash, work_hash) {
                            // Replaying an identical (or stale) header must not earn credit.
                            let acc = accounting.lock().unwrap_or_else(|e| e.into_inner());
                            PoolMessage::ShareResult {
                                accepted: false,
                                reason: "duplicate or stale share".to_string(),
                                worker_shares: *acc.shares.get(&worker_addr_hex).unwrap_or(&0),
                                total_shares: acc.total_shares,
                            }
                        } else {
                            if share_watch.warned {
                                println!("Pool: worker {worker_addr_hex} is sending shares again");
                            }
                            share_watch = ShareWatch::new(Instant::now());
                            let (ws, ts) = {
                                let mut acc = accounting.lock().unwrap_or_else(|e| e.into_inner());
                                let entry = acc.shares.entry(worker_addr_hex.clone()).or_insert(0);
                                *entry += 1;
                                let ws = *entry;
                                acc.total_shares += 1;
                                if let Some(view) = state.pool.get() {
                                    view.note_share(
                                        &worker_addr_hex,
                                        now_secs(),
                                        consensus::target_to_work(&share_target),
                                    );
                                }
                                if last_flush.elapsed() >= SHARE_FLUSH_INTERVAL {
                                    if let Err(e) = acc.save(&shares_path) {
                                        eprintln!("Pool: failed to persist shares: {e}");
                                    }
                                    last_flush = Instant::now();
                                }
                                let ts = acc.total_shares;
                                drop(acc);
                                (ws, ts)
                            };
                            if work_hash <= current_net_target {
                                // Header already commits to the network target, so submit as-is.
                                let block = Block {
                                    header,
                                    txs: current_txs.clone(),
                                };
                                let committed = {
                                    let st = Arc::clone(&state);
                                    let candidate = block.clone();
                                    tokio::task::spawn_blocking(move || {
                                        st.store.commit_block(&candidate)
                                    })
                                    .await
                                    .unwrap_or_else(|e| {
                                        Err(anyhow!("block commit task failed: {e}"))
                                    })
                                };
                                match committed {
                                    Ok(()) => {
                                        state.on_block_committed(&block);
                                        let mut acc =
                                            accounting.lock().unwrap_or_else(|e| e.into_inner());
                                        acc.blocks_found += 1;
                                        let start = acc.round_start.clone().unwrap_or_default();
                                        let record = RoundRecord {
                                            height: block.header.height,
                                            hash: Some(hex::encode(block.header.block_hash())),
                                            shares: round_shares(&acc.shares, &start),
                                        };
                                        let recorded = match append_round(&shares_path, &record) {
                                            Ok(()) => {
                                                acc.round_start = Some(acc.shares.clone());
                                                true
                                            }
                                            // The shares stay in the open round and are
                                            // paid with the next block.
                                            Err(e) => {
                                                eprintln!("Pool: failed to record round: {e}");
                                                false
                                            }
                                        };
                                        let _ = acc.save(&shares_path);
                                        last_flush = Instant::now();
                                        drop(acc);
                                        if recorded {
                                            if let Some(view) = state.pool.get() {
                                                view.record_round(record);
                                            }
                                        }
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
                        let acc = accounting.lock().unwrap_or_else(|e| e.into_inner());
                        PoolMessage::ShareResult {
                            accepted: false,
                            reason: e.to_string(),
                            worker_shares: *acc.shares.get(&worker_addr_hex).unwrap_or(&0),
                            total_shares: acc.total_shares,
                        }
                    }
                };
                let s = serde_json::to_string(&res)?;
                write_line(&mut writer, &s).await?;
                last_tx = Instant::now();
                if let Some((tmpl, txs, net_t, h, prev, merkle, ts)) = templates.current().await {
                    current_txs = txs;
                    current_net_target = net_t;
                    let next = Some((h, prev, merkle, ts, net_t));
                    if next != current_template {
                        // Nonces only identify a share within one template.
                        worker_nonces.clear();
                    }
                    current_template = next;
                    write_line(&mut writer, &tmpl).await?;
                    last_tx = Instant::now();
                }
            }
            _ => {}
        }
    }
    reader_task.abort();
    if rate_throttled > 0 {
        // Surfaced once per connection: a worker that floods shares is either
        // misconfigured or hostile, and the operator should see it.
        eprintln!(
            "Pool: throttled {rate_throttled} messages from {} (limit {POOL_MAX_MSGS_PER_SEC}/s)",
            authorized_worker
                .as_deref()
                .unwrap_or("an unauthorized connection")
        );
    }
    Ok(())
}

pub async fn run_pool_miner(
    pool_addr: String,
    worker_addr_hex: String,
    backend: Arc<ComputeBackend>,
    threads: usize,
    backend_choice: BackendChoice,
) -> Result<()> {
    let stream = AsyncTcpStream::connect(&pool_addr).await?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    // One backend per mining thread: each needs its own GPU buffers/queue, and
    // creating them once avoids re-initialising wgpu per template.
    let threads = threads.max(1);
    let mut backends = Vec::with_capacity(threads);
    for i in 0..threads {
        backends.push(if i == 0 {
            Arc::clone(&backend)
        } else {
            Arc::new(ComputeBackend::new_selected(backend_choice)?)
        });
    }
    for (i, b) in backends.iter().enumerate() {
        println!("Miner thread {i}: {}", b.description());
    }

    let auth = serde_json::to_string(&PoolMessage::Authorize {
        worker_addr_hex: worker_addr_hex.clone(),
    })?;
    write_line(&mut writer, &auth).await?;

    // The socket is read only here, whole lines passed over a channel, so
    // waiting on work and on the pool at once never loses bytes (rule 8).
    let (line_tx, mut line_rx) = tokio::sync::mpsc::channel::<String>(16);
    let reader_task = tokio::spawn(async move {
        while let Ok(Some(line)) = read_line_max(&mut reader, MAX_POOL_LINE).await {
            if line_tx.send(line).await.is_err() {
                break;
            }
        }
    });

    // The template being searched and the search running on it.
    let mut work: Option<MineParams> = None;
    let mut job: Option<MiningJob> = None;
    // A failed GPU leaves the search on the CPU, which may never find a share,
    // so it has to be noticed on a timer rather than on the next hit.
    let mut gpu_check = tokio::time::interval(GPU_CHECK_INTERVAL);
    let result = loop {
        if pouw_miner::gpu_failed() {
            break Err(anyhow!("the GPU mining path failed"));
        }
        let event = tokio::select! {
            _ = gpu_check.tick() => continue,
            line = line_rx.recv() => match line {
                Some(line) => MinerEvent::Line(line),
                None => break Ok(()),
            },
            hit = async {
                match job.as_mut() {
                    Some(j) => j.hits.recv().await,
                    None => std::future::pending().await,
                }
            } => MinerEvent::Hit(hit.map(Box::new)),
        };
        match event {
            MinerEvent::Line(line) => {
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
                        // New work replaces the old at once: a share on the old
                        // template would only be rejected as stale.
                        let params = MineParams {
                            height,
                            prev_hash,
                            merkle_root,
                            timestamp,
                            difficulty_target,
                            mode,
                            matrix_dim: POUW_MATRIX_DIM,
                            accept_target: Some(share_target),
                            nonce_start: 0,
                        };
                        job = Some(MiningJob::start(&backends, &params));
                        work = Some(params);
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
                    PoolMessage::Ping => {
                        let pong = serde_json::to_string(&PoolMessage::Pong)?;
                        if let Err(e) = write_line(&mut writer, &pong).await {
                            break Err(e);
                        }
                    }
                    _ => {}
                }
            }
            MinerEvent::Hit(hit) => {
                job = None;
                let Some(header) = hit else {
                    continue;
                };
                let sub = serde_json::to_string(&PoolMessage::SubmitShare {
                    worker_addr_hex: worker_addr_hex.clone(),
                    header: *header,
                })?;
                if let Err(e) = write_line(&mut writer, &sub).await {
                    break Err(e);
                }
                // Keep hashing the same template from a fresh random nonce
                // until the pool's next template arrives.
                if let Some(params) = &work {
                    job = Some(MiningJob::start(&backends, params));
                }
            }
        }
    };
    drop(job);
    reader_task.abort();
    result
}

/// How often the pool miner checks that its GPU path still works.
const GPU_CHECK_INTERVAL: Duration = Duration::from_secs(5);

enum MinerEvent {
    Line(String),
    Hit(Option<Box<consensus::BlockHeader>>),
}

/// A nonce search on one template across every mining thread. The first share
/// found arrives on `hits`; dropping the job stops all threads.
struct MiningJob {
    stop: Arc<std::sync::atomic::AtomicBool>,
    hits: tokio::sync::mpsc::Receiver<consensus::BlockHeader>,
}

impl MiningJob {
    fn start(backends: &[Arc<ComputeBackend>], params: &MineParams) -> Self {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (hit_tx, hits) = tokio::sync::mpsc::channel(backends.len().max(1));
        for b in backends {
            let b = Arc::clone(b);
            let stop = Arc::clone(&stop);
            let tx = hit_tx.clone();
            let params = MineParams {
                nonce_start: rand::random(),
                ..params.clone()
            };
            tokio::task::spawn_blocking(move || {
                if let Some(header) = mine_header_until(&b, params, &stop) {
                    let _ = tx.blocking_send(header);
                }
            });
        }
        Self { stop, hits }
    }
}

impl Drop for MiningJob {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Settled payout state, kept in the ledger next to the shares file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LedgerState {
    /// Records of the rounds file already settled (paid, credited or orphaned).
    #[serde(default)]
    pub settled_rounds: usize,
    /// Records past `settled_rounds` already settled out of order. A reorg can
    /// append a lower, still-locked record before a mature one; settling the
    /// later record must not advance the prefix over the earlier one, or that
    /// round's reward is never fetched and its shares are never credited.
    #[serde(default)]
    pub settled_ahead: std::collections::BTreeSet<usize>,
    /// Credited amounts not yet paid (below `--min-payout`), held in `change`.
    #[serde(default)]
    pub owed: HashMap<String, u64>,
    /// Shares of rounds whose block left the chain; they join the next round paid.
    #[serde(default)]
    pub orphan_shares: HashMap<String, u64>,
    /// Pool outputs that hold `owed` (change of the last payout).
    #[serde(default)]
    pub change: Vec<(utxo::OutPoint, TxOutput)>,
    /// Total paid to each worker, counted from when this field was added.
    #[serde(default)]
    pub paid: HashMap<String, u64>,
    /// Pool fee in basis points the last payout actually charged, so the pool
    /// view can report what is taken instead of what was advertised on the
    /// command line. Absent in ledgers written before this field existed.
    #[serde(default)]
    pub fee_bps: Option<u64>,
}

impl LedgerState {
    /// Mark record `index` settled, and advance the settled prefix over every
    /// record that is now settled in order.
    pub fn mark_settled(&mut self, index: usize) {
        if index < self.settled_rounds {
            return;
        }
        self.settled_ahead.insert(index);
        while self.settled_ahead.remove(&self.settled_rounds) {
            self.settled_rounds += 1;
        }
    }
}

/// Payout ledger. A payout's effects are recorded in `pending` before it is
/// sent and only become `state` once every transaction is mined, so a run that
/// stops halfway can never pay the same round twice.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PayoutLedger {
    #[serde(flatten)]
    pub state: LedgerState,
    pub pending: Option<PendingPayout>,
    /// Share counts paid under the old cumulative accounting. Rounds cannot be
    /// reconciled with it, so a ledger that has it must be migrated by hand.
    #[serde(default, skip_serializing)]
    pub paid_through: HashMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PendingPayout {
    /// Signed payouts in spending order (each spends the previous one's change).
    /// Re-sent unchanged until mined; never assumed dropped.
    pub txs: Vec<Transaction>,
    /// Ledger state once every transaction is mined.
    pub after: LedgerState,
}

/// Inputs per payout transaction. Each ML-DSA-44 input carries a 1,312-byte
/// public key and a 2,420-byte signature (about 3.8 KB), so 20 inputs plus
/// `MAX_PAYOUT_OUTPUTS` outputs stay under the relay size limit.
pub const MAX_PAYOUT_INPUTS: usize = 20;
/// Worker outputs per payout transaction; anyone left over is paid next time.
pub const MAX_PAYOUT_OUTPUTS: usize = 200;
/// Matured rounds settled per run. The rest wait for the next run.
pub const MAX_ROUNDS_PER_RUN: usize = 10 * (MAX_PAYOUT_INPUTS - 1);

/// A matured pool block reward and the shares that earned it.
#[derive(Debug, Clone)]
pub struct MaturedRound {
    pub reward: (utxo::OutPoint, TxOutput),
    pub shares: HashMap<String, u64>,
}

/// Payout settings from the command line.
#[derive(Debug, Clone)]
pub struct PayoutParams {
    pub min_fee: u64,
    pub min_payout: u64,
    pub pool_fee_bps: u64,
    pub fee_address: Option<Hash>,
    /// Genesis hash of the chain the payouts are signed for (`PRLT-SIGN-V3`).
    pub chain_id: Hash,
}

fn unsigned_inputs(outpoints: &[(utxo::OutPoint, TxOutput)]) -> Vec<TxInput> {
    outpoints
        .iter()
        .map(|(op, _)| TxInput {
            prev_out: *op,
            sig_type: utxo::SigType::MlDsa44,
            pubkey: Vec::new(),
            signature: Vec::new(),
        })
        .collect()
}

/// Build and sign a transaction whose fee covers the relay floor for its real
/// signed size. `build(fee)` returns the unsigned transaction plus extra data.
fn sign_with_relay_fee<T>(
    key: &SigningKey,
    spent: &[TxOutput],
    chain_id: &Hash,
    min_fee: u64,
    build: impl Fn(u64) -> Result<(Transaction, T)>,
) -> Result<(Transaction, T)> {
    let mut fee = min_fee;
    for _ in 0..4 {
        let (mut tx, extra) = build(fee)?;
        tx.sign_all(key, spent, chain_id);
        let size = tx.canonical_size() as u64;
        ensure!(
            size <= crate::state::MAX_TX_BYTES as u64,
            "transaction is {size} bytes, over the {}-byte relay limit",
            crate::state::MAX_TX_BYTES
        );
        let needed = size.saturating_mul(consensus::MIN_RELAY_FEE_PER_BYTE);
        if fee >= needed {
            return Ok((tx, extra));
        }
        fee = needed;
    }
    Err(anyhow!("could not settle the transaction fee"))
}

fn parse_addr(hex_addr: &str) -> Option<Hash> {
    hex::decode(hex_addr)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
}

/// Credit `rounds` (after `fee`) to `owed`: the pool fee to the fee address,
/// the rest to each round's shares.
fn credit_rounds(
    owed: &mut HashMap<String, u64>,
    rounds: &[MaturedRound],
    fee: u64,
    params: &PayoutParams,
) -> Result<()> {
    let total: u64 = rounds
        .iter()
        .try_fold(0u64, |acc, r| acc.checked_add(r.reward.1.amount))
        .ok_or_else(|| anyhow!("reward total overflows"))?;
    ensure!(total > fee, "rewards {total} do not cover fee {fee}");
    let mut fee_left = fee;
    for (i, round) in rounds.iter().enumerate() {
        // Each round bears the transaction fee in proportion to its reward.
        let round_fee = if i + 1 == rounds.len() {
            fee_left
        } else {
            ((fee as u128) * (round.reward.1.amount as u128) / (total as u128)) as u64
        };
        fee_left -= round_fee;
        let net = round.reward.1.amount - round_fee;
        let pool_fee = match params.fee_address {
            Some(addr) => {
                let cut = net.saturating_mul(params.pool_fee_bps) / 10_000;
                *owed.entry(hex::encode(addr)).or_insert(0) += cut;
                cut
            }
            None => 0,
        };
        let parts = split_by_shares(&round.shares, net - pool_fee);
        if parts.is_empty() {
            // No shares recorded for this block: the operator keeps it.
            if let Some(addr) = params.fee_address {
                *owed.entry(hex::encode(addr)).or_insert(0) += net - pool_fee;
            }
            continue;
        }
        for (worker, amount) in parts {
            *owed.entry(worker).or_insert(0) += amount;
        }
    }
    Ok(())
}

/// Plan the payout transactions for `rounds`. Each transaction spends up to
/// `MAX_PAYOUT_INPUTS - 1` round rewards plus the previous change, pays every
/// address whose credit reached `min_payout`, and keeps the rest as change.
/// Returns the signed transactions and the ledger state once they are mined.
pub fn plan_round_payouts(
    pool_key: &SigningKey,
    state: &LedgerState,
    rounds: &[MaturedRound],
    params: &PayoutParams,
) -> Result<(Vec<Transaction>, LedgerState)> {
    let pool_addr = pool_key.address();
    let mut after = state.clone();
    let mut txs = Vec::new();
    let mut rest = rounds;
    while !rest.is_empty() {
        let carried = after.change.clone();
        let take = MAX_PAYOUT_INPUTS.saturating_sub(carried.len()).max(1);
        let (batch, later) = rest.split_at(take.min(rest.len()));
        rest = later;

        let mut inputs = carried.clone();
        inputs.extend(batch.iter().map(|r| r.reward.clone()));
        let spent: Vec<TxOutput> = inputs.iter().map(|(_, o)| o.clone()).collect();
        let total_in: u64 = spent
            .iter()
            .try_fold(0u64, |acc, o| acc.checked_add(o.amount))
            .ok_or_else(|| anyhow!("input total overflows"))?;
        let owed_before = after.owed.clone();

        let (tx, owed_after) =
            sign_with_relay_fee(pool_key, &spent, &params.chain_id, params.min_fee, |fee| {
                let mut owed = owed_before.clone();
                credit_rounds(&mut owed, batch, fee, params)?;
                let mut payable: Vec<(String, u64, Hash)> = owed
                    .iter()
                    .filter(|(_, a)| **a >= params.min_payout.max(1))
                    .filter_map(|(w, a)| parse_addr(w).map(|addr| (w.clone(), *a, addr)))
                    .collect();
                payable.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                payable.truncate(MAX_PAYOUT_OUTPUTS);
                let mut outputs = Vec::new();
                let mut paid = 0u64;
                for (worker, amount, addr) in payable {
                    outputs.push(TxOutput {
                        amount,
                        lock: OutputLock::PqcHash(addr),
                    });
                    paid += amount;
                    owed.remove(&worker);
                }
                let change = total_in
                    .checked_sub(fee)
                    .and_then(|v| v.checked_sub(paid))
                    .ok_or_else(|| anyhow!("payout exceeds its inputs"))?;
                if change > 0 {
                    outputs.push(TxOutput {
                        amount: change,
                        lock: OutputLock::PqcHash(pool_addr),
                    });
                }
                ensure!(!outputs.is_empty(), "payout has no outputs");
                Ok((
                    Transaction {
                        kind: TxKind::Transfer,
                        inputs: unsigned_inputs(&inputs),
                        outputs,
                    },
                    owed,
                ))
            })?;

        let txid = tx.txid();
        let change_vout = match tx.outputs.last() {
            Some(out) if out.lock == OutputLock::PqcHash(pool_addr) => Some(tx.outputs.len() - 1),
            _ => None,
        };
        for (vout, out) in tx.outputs.iter().enumerate() {
            if Some(vout) == change_vout {
                continue;
            }
            if let OutputLock::PqcHash(addr) = out.lock {
                let total = after.paid.entry(hex::encode(addr)).or_insert(0);
                *total = total.saturating_add(out.amount);
            }
        }
        after.change = match tx.outputs.last() {
            Some(out) if out.lock == OutputLock::PqcHash(pool_addr) => vec![(
                utxo::OutPoint {
                    txid,
                    vout: (tx.outputs.len() - 1) as u32,
                },
                out.clone(),
            )],
            _ => Vec::new(),
        };
        after.owed = owed_after;
        txs.push(tx);
    }
    Ok((txs, after))
}

impl PayoutLedger {
    fn path(shares_path: &Path) -> PathBuf {
        shares_path.with_extension("paid.json")
    }

    fn load(shares_path: &Path) -> Result<Self> {
        match std::fs::read(Self::path(shares_path)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, shares_path: &Path) -> Result<()> {
        let path = Self::path(shares_path);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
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
    // Without timeouts a stalled node wedges this run, and the flock then blocks
    // every later payout run behind it.
    stream.set_read_timeout(Some(PAYOUT_RPC_TIMEOUT))?;
    stream.set_write_timeout(Some(PAYOUT_RPC_TIMEOUT))?;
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

/// The canonical block at `height`: its hash and transactions.
/// The node's chain id (genesis hash), which every payout signature commits to.
fn fetch_chain_id(rpc: &str) -> Result<Hash> {
    let stats = rpc_call(rpc, "getchainstats", json!([]))?;
    let id = stats
        .get("chain_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("node did not report chain_id; upgrade the node first"))?;
    parse_addr(id).ok_or_else(|| anyhow!("node reported a malformed chain_id"))
}

fn fetch_block(rpc: &str, height: u64) -> Result<(String, Vec<Transaction>)> {
    let v = rpc_call(rpc, "getblock", json!([height]))?;
    let hash = v["hash"]
        .as_str()
        .ok_or_else(|| anyhow!("getblock {height}: missing hash"))?
        .to_string();
    let txs: Vec<Transaction> = serde_json::from_value(v["txs"].clone())?;
    Ok((hash, txs))
}

/// What a pool block pays the pool: its block reward and, when the block
/// carries the pool's job claim, the claim bond. Both unlock `CHALLENGE_WINDOW`
/// blocks after the block, so they mature with the round.
fn pool_rewards(txs: &[Transaction], pool_addr: Hash) -> Vec<(utxo::OutPoint, TxOutput)> {
    if !txs
        .first()
        .is_some_and(|t| matches!(t.kind, TxKind::Coinbase { .. }))
    {
        return Vec::new();
    }
    let mut found = Vec::new();
    for tx in txs {
        let txid = tx.txid();
        for (vout, o) in tx.outputs.iter().enumerate() {
            let ours = match (&tx.kind, &o.lock) {
                (
                    TxKind::Coinbase { .. },
                    OutputLock::BlockReward {
                        miner_pubkey_hash, ..
                    },
                )
                | (
                    TxKind::JobClaim { .. },
                    OutputLock::ChallengeLocked {
                        miner_pubkey_hash, ..
                    },
                ) => *miner_pubkey_hash == pool_addr,
                _ => false,
            };
            if ours {
                found.push((
                    utxo::OutPoint {
                        txid,
                        vout: vout as u32,
                    },
                    o.clone(),
                ));
            }
        }
    }
    found
}

fn read_rounds(shares_path: &Path) -> Result<Vec<RoundRecord>> {
    let text = match std::fs::read_to_string(rounds_path(shares_path)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    // A torn last line (crash mid-append) is left for the next run.
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str(line) {
            Ok(r) => out.push(r),
            Err(_) => break,
        }
    }
    Ok(out)
}

/// Settle every round of the rounds file whose reward has unlocked and pay
/// each block's reward to the shares submitted for that block.
pub fn run_pool_payout(
    rpc: &str,
    pool_key: &SigningKey,
    shares_path: &Path,
    fee: u64,
    min_payout: u64,
    pool_fee_bps: u64,
    fee_address: Option<Hash>,
) -> Result<()> {
    ensure!(pool_fee_bps <= 10_000, "pool fee must be at most 100%");
    let pool_addr = pool_key.address();
    // The fee must leave the pool address, or it would be pool balance again.
    let fee_address = if pool_fee_bps > 0 {
        let addr = fee_address
            .ok_or_else(|| anyhow!("--fee-address is required when --pool-fee-bps is above 0"))?;
        ensure!(
            addr != pool_addr,
            "--fee-address must differ from the pool address"
        );
        Some(addr)
    } else {
        None
    };
    let params = PayoutParams {
        min_fee: fee,
        min_payout,
        pool_fee_bps,
        fee_address,
        chain_id: fetch_chain_id(rpc)?,
    };

    let mut ledger = PayoutLedger::load(shares_path)?;
    ensure!(
        ledger.paid_through.is_empty(),
        "{} was written by the old cumulative payout; migrate it before paying by rounds",
        PayoutLedger::path(shares_path).display()
    );
    if let Some(pending) = ledger.pending.clone() {
        ensure_pending_mined(rpc, &pending, shares_path)?;
        ledger.state = pending.after;
        ledger.pending = None;
        ledger.save(shares_path)?;
    }

    let records = read_rounds(shares_path)?;
    let info = rpc_call(rpc, "getinfo", json!([]))?;
    let next_height = info["height"].as_u64().unwrap_or(0) + 1;
    let mut after = ledger.state.clone();
    // Recorded with the settlement so the pool view reports the fee this payout
    // charged, not whatever the serving process was started with.
    after.fee_bps = Some(pool_fee_bps);
    let mut matured = Vec::new();
    for (index, record) in records.iter().enumerate().skip(after.settled_rounds) {
        if matured.len() >= MAX_ROUNDS_PER_RUN {
            break;
        }
        if after.settled_ahead.contains(&index) {
            continue;
        }
        // Skip rather than stop: after a reorg a record can be appended out of
        // height order, and stopping here would delay every later round until
        // this one matures (up to a full challenge window).
        if record.height.saturating_add(CHALLENGE_WINDOW) > next_height {
            continue;
        }
        let mut found = Vec::new();
        match &record.hash {
            None => {
                for h in 1..=record.height {
                    let (_, txs) = fetch_block(rpc, h)?;
                    found.extend(pool_rewards(&txs, pool_addr));
                }
            }
            Some(hash) => {
                // A record at or above the tip cannot be fetched yet; treat it as
                // gone instead of failing the whole run.
                match fetch_block(rpc, record.height) {
                    Ok((canonical, txs)) if canonical == *hash => {
                        found = pool_rewards(&txs, pool_addr);
                    }
                    Ok(_) => {}
                    // Missing block: the round is no longer on the canonical chain.
                    Err(_) => {}
                }
            }
        }
        after.mark_settled(index);
        if found.is_empty() {
            // The block left the chain: its shares count toward the next block.
            for (w, n) in &record.shares {
                *after.orphan_shares.entry(w.clone()).or_insert(0) += n;
            }
            continue;
        }
        let mut shares = record.shares.clone();
        for (w, n) in std::mem::take(&mut after.orphan_shares) {
            *shares.entry(w).or_insert(0) += n;
        }
        matured.extend(found.into_iter().map(|reward| MaturedRound {
            reward,
            shares: shares.clone(),
        }));
    }

    if matured.is_empty() {
        if after != ledger.state {
            ledger.state = after;
            ledger.save(shares_path)?;
        }
        println!("Pool payout: no block rewards have unlocked since the last payout");
        return Ok(());
    }
    let (txs, after) = plan_round_payouts(pool_key, &after, &matured, &params)?;
    // Record the payout before sending it: if this run stops halfway, the next
    // run re-sends the same transactions instead of paying again.
    ledger.pending = Some(PendingPayout {
        txs: txs.clone(),
        after,
    });
    ledger.save(shares_path)?;
    for tx in &txs {
        rpc_call(rpc, "sendrawtx", json!([tx]))?;
        let paid = tx
            .outputs
            .iter()
            .filter(|o| o.lock != OutputLock::PqcHash(pool_addr))
            .count();
        println!(
            "Pool payout: sent {} ({} rounds, {paid} payments)",
            hex::encode(tx.txid()),
            tx.inputs.len()
        );
    }
    Ok(())
}

/// Stop unless every transaction of the previous payout is mined. Unmined
/// ones are re-sent unchanged; a payout is never assumed dropped.
fn ensure_pending_mined(rpc: &str, pending: &PendingPayout, shares_path: &Path) -> Result<()> {
    let mut unmined = Vec::new();
    for tx in &pending.txs {
        let txid = hex::encode(tx.txid());
        let mined = rpc_call(rpc, "gettransaction", json!([txid]))
            .map(|v| v.get("height").is_some_and(|h| !h.is_null()))
            .unwrap_or(false);
        if !mined {
            unmined.push(tx);
        }
    }
    if unmined.is_empty() {
        return Ok(());
    }
    for tx in &unmined {
        if let Err(e) = rpc_call(rpc, "sendrawtx", json!([tx])) {
            anyhow::bail!(
                "previous payout {} is not mined and could not be re-sent ({e}). Check whether the pool's outputs were spent on chain before editing {}",
                hex::encode(tx.txid()),
                PayoutLedger::path(shares_path).display()
            );
        }
    }
    anyhow::bail!(
        "previous payout is not fully mined yet ({} of {} transactions re-sent); run again once it is",
        unmined.len(),
        pending.txs.len()
    )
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
    fn test_share_target_is_full_256bit_times_four() {
        // 0x01..00 * 4 = 0x04..00 (no saturation).
        let mut net = [0u8; 32];
        net[0] = 0x01;
        let mut expected = [0u8; 32];
        expected[0] = 0x04;
        assert_eq!(make_share_target(&net), expected);
        // Max target saturates instead of wrapping.
        assert_eq!(make_share_target(&[0xffu8; 32]), [0xffu8; 32]);
        // Low bytes participate (old prefix-only version ignored them).
        let mut low = [0u8; 32];
        low[31] = 0x40;
        let share_low = make_share_target(&low);
        assert_eq!(share_low[31], 0x00);
        assert_eq!(share_low[30], 0x01);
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
        let seen: SeenShares = Arc::new(Mutex::new(([0u8; 32], HashSet::new())));
        let tip_a = [0xa1u8; 32];
        let work = [0x5au8; 32];
        assert!(is_new_global_share(&seen, tip_a, work));
        // A second connection shares the same set.
        assert!(!is_new_global_share(&seen, tip_a, work));
        assert!(is_new_global_share(&seen, tip_a, [0x5bu8; 32]));
        // A new tip clears the set, so it stays bounded.
        let tip_b = [0xb2u8; 32];
        assert!(is_new_global_share(&seen, tip_b, [0x5cu8; 32]));
        assert_eq!(seen.lock().unwrap_or_else(|e| e.into_inner()).1.len(), 1);
        assert!(!is_new_global_share(&seen, tip_b, [0x5cu8; 32]));
    }

    #[test]
    fn test_shares_are_accepted_after_a_reorg_to_a_lower_tip() {
        // The pool saw shares at a high tip, then the chain reorganised to a
        // shorter one with more work. Shares on the new tip must still count,
        // or a pool that is the only miner can never extend the chain again.
        let seen: SeenShares = Arc::new(Mutex::new(([0u8; 32], HashSet::new())));
        assert!(is_new_global_share(&seen, [0x11u8; 32], [0x01u8; 32]));
        assert!(is_new_global_share(&seen, [0x22u8; 32], [0x02u8; 32]));
        assert!(is_new_global_share(&seen, [0x33u8; 32], [0x03u8; 32]));
    }

    #[test]
    fn test_split_by_shares_is_exact_and_pro_rata() {
        let shares: HashMap<String, u64> = [("aa".to_string(), 1), ("bb".to_string(), 3)]
            .into_iter()
            .collect();
        assert_eq!(
            split_by_shares(&shares, 1000),
            vec![("aa".to_string(), 250), ("bb".to_string(), 750)]
        );
        // The remainder goes to the largest share, so nothing is lost.
        let parts = split_by_shares(&shares, 1001);
        assert_eq!(parts.iter().map(|(_, a)| a).sum::<u64>(), 1001);
        assert_eq!(parts[1], ("bb".to_string(), 751));
        assert!(split_by_shares(&HashMap::new(), 1000).is_empty());
    }

    fn reward(pool_addr: Hash, n: u32, amount: u64, height: u64) -> (utxo::OutPoint, TxOutput) {
        (
            utxo::OutPoint {
                txid: [(n % 250) as u8 + 1; 32],
                vout: n / 250,
            },
            TxOutput {
                amount,
                lock: OutputLock::BlockReward {
                    miner_pubkey_hash: pool_addr,
                    unlock_height: height - 1,
                    block_height: height - 1 - CHALLENGE_WINDOW,
                },
            },
        )
    }

    /// Each block's reward goes to the shares submitted for that block: a worker
    /// who only mined the last round is paid for that round alone. Dust is held
    /// as change and paid once it reaches `min_payout`. Every planned
    /// transaction validates, fits the relay limits, and nothing is lost.
    #[test]
    fn test_round_payouts_pay_each_block_to_its_own_shares() {
        let pool_key = SigningKey::generate();
        let pool_addr = pool_key.address();
        let height = 2_000u64;
        let (early, late, tiny, fee_addr) =
            ([0x11u8; 32], [0x22u8; 32], [0x44u8; 32], [0x33u8; 32]);
        let w = |a: [u8; 32]| hex::encode(a);
        let mut utxos = utxo::UtxoSet::new();
        let mut rounds = Vec::new();
        // 30 rounds mined by `early` (plus a sliver from `tiny`), then 1 by `late`.
        for n in 0..31u32 {
            let r = reward(pool_addr, n, 50_000, height);
            utxos.entries.insert(r.0, r.1.clone());
            let shares: HashMap<String, u64> = if n < 30 {
                [(w(early), 999), (w(tiny), 1)].into_iter().collect()
            } else {
                [(w(late), 10)].into_iter().collect()
            };
            rounds.push(MaturedRound { reward: r, shares });
        }
        let params = PayoutParams {
            min_fee: 10_000,
            min_payout: 2_000,
            pool_fee_bps: 100,
            fee_address: Some(fee_addr),
            chain_id: [0u8; 32],
        };
        let (txs, after) =
            plan_round_payouts(&pool_key, &LedgerState::default(), &rounds, &params).unwrap();
        assert_eq!(
            txs.len(),
            2,
            "31 rounds need two transactions of at most 20 inputs"
        );

        let mut fees = 0u64;
        for tx in &txs {
            let size = tx.canonical_size() as u64;
            assert!(
                size <= crate::state::MAX_TX_BYTES as u64,
                "tx is {size} bytes"
            );
            assert!(tx.inputs.len() <= MAX_PAYOUT_INPUTS);
            let fee = utxos
                .apply_tx(tx, height, 0)
                .expect("planned tx must validate");
            assert!(
                fee >= size * consensus::MIN_RELAY_FEE_PER_BYTE,
                "fee {fee} below floor"
            );
            fees += fee;
        }
        let paid = |u: &utxo::UtxoSet, a: [u8; 32]| u.balance_of(&a);
        // `late` gets one round (about 50,000 less fees), not a 1/31 cut of everything.
        let late_paid = paid(&utxos, late);
        assert!(
            (45_000..50_000).contains(&late_paid),
            "late paid {late_paid}"
        );
        assert!(paid(&utxos, early) > 29 * 45_000);
        assert!(paid(&utxos, fee_addr) > 0);
        // The ledger's running totals match what landed on chain.
        assert_eq!(after.paid.get(&w(late)).copied(), Some(late_paid));
        assert_eq!(
            after.paid.get(&w(early)).copied(),
            Some(paid(&utxos, early))
        );
        assert!(
            !after.paid.contains_key(&hex::encode(pool_addr)),
            "change is not a payout"
        );
        // `tiny` earned under min_payout: held as owed in the pool's change.
        assert_eq!(paid(&utxos, tiny), 0);
        assert!(!after.paid.contains_key(&w(tiny)));
        let owed: u64 = after.owed.values().sum();
        assert!(after
            .owed
            .get(&w(tiny))
            .is_some_and(|a| *a > 0 && *a < 2_000));
        assert_eq!(after.change.len(), 1);
        assert_eq!(
            after.change[0].1.amount, owed,
            "change holds exactly what is owed"
        );
        assert_eq!(
            utxos.entries.get(&after.change[0].0),
            Some(&after.change[0].1)
        );
        // Nothing created or lost.
        assert_eq!(
            paid(&utxos, early) + paid(&utxos, late) + paid(&utxos, fee_addr) + owed + fees,
            31 * 50_000
        );

        // Next run: one more round for `tiny` pushes its credit past min_payout,
        // paid from the carried change plus the new reward.
        let r = reward(pool_addr, 40, 50_000, height);
        utxos.entries.insert(r.0, r.1.clone());
        let next = vec![MaturedRound {
            reward: r,
            shares: [(w(tiny), 1)].into_iter().collect(),
        }];
        let (txs, after2) = plan_round_payouts(&pool_key, &after, &next, &params).unwrap();
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0].inputs.len(), 2, "carried change plus the new reward");
        utxos
            .apply_tx(&txs[0], height, 0)
            .expect("second payout validates");
        assert!(
            paid(&utxos, tiny) > 40_000,
            "tiny paid its round plus carried credit"
        );
        assert!(!after2.owed.contains_key(&w(tiny)));
    }

    #[test]
    fn test_out_of_order_settlement_keeps_the_skipped_round() {
        // Record 0 is still locked, record 1 matures first (appended after a
        // reorg). Settling 1 must leave 0 pending until it settles too.
        let mut state = LedgerState::default();
        state.mark_settled(1);
        assert_eq!(state.settled_rounds, 0);
        assert!(state.settled_ahead.contains(&1));
        state.mark_settled(0);
        assert_eq!(state.settled_rounds, 2);
        assert!(state.settled_ahead.is_empty());
        // In-order settlement still moves the prefix one at a time.
        state.mark_settled(2);
        assert_eq!(state.settled_rounds, 3);
    }

    #[test]
    fn test_pending_payout_ledger_roundtrips() {
        let dir = std::env::temp_dir().join(format!("pearlite_ledger_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shares = dir.join("chain.pool.shares.json");
        let mut ledger = PayoutLedger::default();
        ledger.state.settled_rounds = 3;
        ledger.state.owed.insert("aa".into(), 5);
        ledger.pending = Some(PendingPayout {
            txs: vec![],
            after: LedgerState {
                settled_rounds: 7,
                ..Default::default()
            },
        });
        ledger.save(&shares).unwrap();
        assert_eq!(PayoutLedger::load(&shares).unwrap(), ledger);
        // A ledger from the old cumulative payout is detected, not silently reused.
        std::fs::write(
            PayoutLedger::path(&shares),
            br#"{"paid_through":{"aa":4},"pending":null}"#,
        )
        .unwrap();
        assert!(!PayoutLedger::load(&shares).unwrap().paid_through.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rounds_file_append_read_and_torn_tail() {
        let dir = std::env::temp_dir().join(format!("pearlite_rounds_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shares = dir.join("chain.pool.shares.json");
        assert!(read_rounds(&shares).unwrap().is_empty());
        let rec = |h: u64| RoundRecord {
            height: h,
            hash: Some(hex::encode([h as u8; 32])),
            shares: [("aa".to_string(), h)].into_iter().collect(),
        };
        append_round(&shares, &rec(1)).unwrap();
        append_round(&shares, &rec(2)).unwrap();
        // A crash mid-append leaves a partial line: it is ignored until complete.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(rounds_path(&shares))
            .unwrap();
        f.write_all(b"{\"height\":3,\"ha").unwrap();
        assert_eq!(read_rounds(&shares).unwrap(), vec![rec(1), rec(2)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_pool_rewards_finds_only_the_pools_coinbase_outputs() {
        let pool = [7u8; 32];
        let lock = |who: Hash| OutputLock::BlockReward {
            miner_pubkey_hash: who,
            unlock_height: 800,
            block_height: 80,
        };
        let cb = Transaction {
            kind: TxKind::Coinbase { height: 80 },
            inputs: vec![],
            outputs: vec![
                TxOutput {
                    amount: 5,
                    lock: lock([9; 32]),
                },
                TxOutput {
                    amount: 7,
                    lock: lock(pool),
                },
            ],
        };
        let found = pool_rewards(std::slice::from_ref(&cb), pool);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].0,
            utxo::OutPoint {
                txid: cb.txid(),
                vout: 1
            }
        );
        assert!(pool_rewards(&[], pool).is_empty());
    }

    #[test]
    fn test_pool_rewards_include_the_pools_claim_bond() {
        let pool = [7u8; 32];
        let cb = Transaction {
            kind: TxKind::Coinbase { height: 10 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 500,
                lock: OutputLock::BlockReward {
                    miner_pubkey_hash: pool,
                    unlock_height: 10 + CHALLENGE_WINDOW,
                    block_height: 10,
                },
            }],
        };
        let bond = |who: Hash| OutputLock::ChallengeLocked {
            miner_pubkey_hash: who,
            unlock_height: 10 + CHALLENGE_WINDOW,
            job_txid: [1u8; 32],
            claimed_output_hash: [2u8; 32],
        };
        let claim = Transaction {
            kind: TxKind::JobClaim {
                output_hash: [2u8; 32],
                layer_roots: vec![[2u8; 32]],
                payload: utxo::ComputeJobPayload {
                    dim: 4,
                    layers: 1,
                    weights_a: vec![0; 16],
                    input_b: vec![0; 16],
                },
            },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 95,
                lock: bond(pool),
            }],
        };
        let mut foreign = claim.clone();
        foreign.outputs[0].lock = bond([8u8; 32]);
        let found = pool_rewards(&[cb, claim.clone(), foreign], pool);
        let amounts: Vec<u64> = found.iter().map(|(_, o)| o.amount).collect();
        assert_eq!(amounts, vec![500, 95]);
        assert_eq!(found[1].0.txid, claim.txid());
        // A block without a coinbase is not a pool block.
        assert!(pool_rewards(&[claim], pool).is_empty());
    }

    #[test]
    fn test_round_shares_are_the_difference_since_the_last_block() {
        let start: HashMap<String, u64> = [("aa".to_string(), 5)].into_iter().collect();
        let now: HashMap<String, u64> = [("aa".to_string(), 8), ("bb".to_string(), 2)]
            .into_iter()
            .collect();
        let round = round_shares(&now, &start);
        assert_eq!(round.get("aa"), Some(&3));
        assert_eq!(round.get("bb"), Some(&2));
        assert_eq!(round_shares(&now, &now).len(), 0);
    }

    fn addr(c: char) -> String {
        std::iter::repeat_n(c, 64).collect()
    }

    fn round(height: u64, hash: Option<&str>, shares: &[(&str, u64)]) -> RoundRecord {
        RoundRecord {
            height,
            hash: hash.map(str::to_string),
            shares: shares.iter().map(|(w, n)| (w.to_string(), *n)).collect(),
        }
    }

    #[test]
    fn test_pool_view_reports_open_round_and_locked_rounds() {
        let (a, b) = (addr('a'), addr('b'));
        let acc = PoolAccounting {
            shares: HashMap::from([(a.clone(), 10), (b.clone(), 4)]),
            total_shares: 14,
            blocks_found: 2,
            round_start: Some(HashMap::from([(a.clone(), 7)])),
        };
        let rounds = [
            round(50, None, &[(a.as_str(), 5)]),
            round(100, Some("h100"), &[(a.as_str(), 2)]),
            round(900, Some("h900"), &[(a.as_str(), 1)]),
        ];
        let view = PoolView::new(9340, Some(50), Arc::new(Mutex::new(acc)), &rounds);
        let s = view.stats_json(1000);
        assert_eq!(s["stratum_port"], 9340);
        assert_eq!(s["pool_fee_bps"], 50);
        assert_eq!(s["total_shares"], 14);
        assert_eq!(s["workers_all_time"], 2);
        // Open round: 3 new shares from a, 4 from b (not in round_start).
        assert_eq!(s["round_workers"], 2);
        assert_eq!(s["round_shares"], 7);
        // The legacy record is not listed; block 100 unlocked at 820.
        assert_eq!(s["recent_blocks"].as_array().unwrap().len(), 2);
        assert_eq!(s["recent_blocks"][0]["height"], 900);
        assert_eq!(s["recent_blocks"][0]["unlocked"], false);
        assert_eq!(s["recent_blocks"][1]["unlocked"], true);
        assert_eq!(s["rounds_locked"], 1);
        assert_eq!(s["next_unlock_height"], 900 + CHALLENGE_WINDOW);

        view.record_round(round(1000, Some("h1000"), &[(b.as_str(), 4)]));
        let s = view.stats_json(1000);
        assert_eq!(s["rounds_locked"], 2);
        assert_eq!(s["next_unlock_height"], 900 + CHALLENGE_WINDOW);
        assert_eq!(s["recent_blocks"][0]["workers"], 1);
    }

    /// The payout is authoritative on the fee: a ledger recording 250 bps must
    /// win over a pool process started with 50, and the advertised value stays
    /// visible so the explorer cannot quietly overstate a worker's share.
    #[test]
    fn test_pool_fee_comes_from_the_ledger_when_recorded() {
        let dir = std::env::temp_dir().join(format!("pearlite_pool_fee_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shares = dir.join("chain.pool.shares.json");
        let mut ledger = PayoutLedger::default();
        ledger.state.fee_bps = Some(250);
        ledger.save(&shares).unwrap();

        let acc = || {
            Arc::new(Mutex::new(PoolAccounting {
                shares: HashMap::new(),
                total_shares: 0,
                blocks_found: 0,
                round_start: None,
            }))
        };
        let view = PoolView::new(9340, Some(50), acc(), &[]).with_ledger(&shares);
        let s = view.stats_json(10);
        assert_eq!(s["pool_fee_bps"], 250, "the ledger's rate wins");
        assert_eq!(s["pool_fee_bps_advertised"], 50);

        // With no ledger there is nothing to be authoritative, so the value the
        // process was started with is reported.
        let bare = PoolView::new(9340, Some(50), acc(), &[]);
        assert_eq!(bare.stats_json(10)["pool_fee_bps"], 50);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_pool_view_worker_lookup() {
        let a = addr('a');
        let acc = PoolAccounting {
            shares: HashMap::from([(a.clone(), 10)]),
            total_shares: 10,
            blocks_found: 1,
            round_start: Some(HashMap::from([(a.clone(), 6)])),
        };
        let view = PoolView::new(
            9340,
            None,
            Arc::new(Mutex::new(acc)),
            &[round(5, Some("h5"), &[(a.as_str(), 6), ("other", 2)])],
        );
        assert!(view.worker_json("zz", 10).is_err());
        assert!(view.worker_json(&"g".repeat(64), 10).is_err());
        let w = view.worker_json(&a.to_uppercase(), 10).unwrap();
        assert_eq!(w["address"], a);
        assert_eq!(w["total_shares"], 10);
        assert_eq!(w["round_shares"], 4);
        assert_eq!(w["recent_rounds"][0]["shares"], 6);
        assert_eq!(w["recent_rounds"][0]["round_shares"], 8);
        assert_eq!(w["recent_rounds"][0]["unlocked"], false);
        let none = view.worker_json(&addr('c'), 10).unwrap();
        assert_eq!(none["total_shares"], 0);
        assert_eq!(none["recent_rounds"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_pool_view_history_is_bounded() {
        let view = PoolView::new(
            9340,
            None,
            Arc::new(Mutex::new(PoolAccounting::default())),
            &[],
        );
        let total = POOL_BLOCK_HISTORY as u64 + 5;
        for h in 1..=total {
            view.record_round(round(h, Some("x"), &[("w", 1)]));
        }
        assert_eq!(
            view.blocks.lock().unwrap_or_else(|e| e.into_inner()).len(),
            POOL_BLOCK_HISTORY
        );
        assert_eq!(
            view.recent.lock().unwrap_or_else(|e| e.into_inner()).len(),
            POOL_RECENT_ROUNDS
        );
        assert_eq!(
            view.recent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .back()
                .unwrap()
                .height,
            total
        );
        assert!(view.stats_json(total)["pool_fee_bps"].is_null());
        // Every round within the lock is still counted.
        let s = view.stats_json(total);
        assert_eq!(s["rounds_locked"], CHALLENGE_WINDOW);
    }

    #[test]
    fn test_silent_worker_is_reported_once_per_spell() {
        let start = Instant::now();
        let mut watch = ShareWatch::new(start);
        let almost = start + POOL_SILENT_WORKER_AFTER - Duration::from_secs(1);
        assert!(!watch.newly_silent(almost));
        assert!(watch.newly_silent(start + POOL_SILENT_WORKER_AFTER));
        assert!(!watch.newly_silent(start + POOL_SILENT_WORKER_AFTER * 2));
    }

    #[test]
    fn test_pool_view_last_share_age() {
        let view = PoolView::new(
            9340,
            None,
            Arc::new(Mutex::new(PoolAccounting::default())),
            &[],
        );
        assert!(view.stats_json_at(1, 100)["last_share_secs_ago"].is_null());
        view.note_share(&addr('a'), 100, 1);
        view.note_share(&addr('b'), 160, 1);
        assert_eq!(view.stats_json_at(1, 200)["last_share_secs_ago"], 40);
        let w = view.worker_json(&addr('c'), 1).unwrap();
        assert!(w["last_share_secs_ago"].is_null());
        let w = view.worker_json(&addr('A'), 1).unwrap();
        assert!(w["last_share_secs_ago"].as_u64().is_some());
    }

    #[test]
    fn test_pool_view_share_rate() {
        let view = PoolView::new(
            9340,
            None,
            Arc::new(Mutex::new(PoolAccounting::default())),
            &[],
        );
        let s = view.stats_json_at(1, 10_000);
        assert_eq!(s["hashps"], "0");
        // 30 shares of 1,000 attempts each, all in one minute.
        for _ in 0..30 {
            view.note_share("w", 6_000, 1_000);
        }
        let s = view.stats_json_at(1, 6_030);
        assert_eq!(s["shares_per_min"], 30.0);
        assert_eq!(
            s["hashps"],
            (30_000u128 * MACS_PER_ATTEMPT / 60).to_string()
        );
        // Five minutes later the same shares cover a five-minute window.
        let s = view.stats_json_at(1, 6_300);
        assert_eq!(s["shares_per_min"], 6.0);
        // Older than ten minutes: dropped.
        let s = view.stats_json_at(1, 6_000 + 11 * 60);
        assert_eq!(s["shares_per_min"], 0.0);
        for m in 0..20u64 {
            view.note_share("w", 7_000 + m * 60, 1);
        }
        assert_eq!(
            view.rate.lock().unwrap_or_else(|e| e.into_inner()).len(),
            SHARE_RATE_BUCKETS
        );
    }

    #[test]
    fn test_pool_view_worker_payouts_from_ledger() {
        let dir = std::env::temp_dir().join(format!("prlt-ledger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shares_path = dir.join("chain.pool.shares.json");
        let a = addr('a');
        let view = PoolView::new(
            9340,
            Some(50),
            Arc::new(Mutex::new(PoolAccounting::default())),
            &[round(40_000, Some("h"), &[(a.as_str(), 3), ("other", 1)])],
        )
        .with_ledger(&shares_path);
        // No payout has run yet.
        let w = view.worker_json(&a, 40_001).unwrap();
        assert_eq!(w["payouts"]["owed"], 0);
        assert_eq!(w["payouts"]["paid"], 0);
        let expected = consensus::block_reward(40_000) as u128 * 9_950 / 10_000 * 3 / 4;
        assert_eq!(w["recent_rounds"][0]["estimated_reward"], expected as u64);

        let mut ledger = PayoutLedger::default();
        ledger.state.owed.insert(a.clone(), 700);
        ledger.state.paid.insert(a.clone(), 9_000);
        ledger.save(&shares_path).unwrap();
        let w = view.worker_json(&a, 40_001).unwrap();
        assert_eq!(w["payouts"]["owed"], 700);
        assert_eq!(w["payouts"]["paid"], 9_000);
        assert_eq!(w["payouts"]["sending"], 0);

        // The ledger is cached, but a rewrite must invalidate it: `pool-payout`
        // replaces the whole file, which changes both size and mtime.
        ledger.state.owed.insert(a.clone(), 1_234);
        ledger.state.paid.insert(a.clone(), 5_678);
        ledger.save(&shares_path).unwrap();
        let w = view.worker_json(&a, 40_001).unwrap();
        assert_eq!(
            w["payouts"]["owed"], 1_234,
            "a rewritten ledger must be re-read"
        );
        assert_eq!(w["payouts"]["paid"], 5_678);
        // A view without a ledger reports no payout data.
        let bare = PoolView::new(
            9340,
            None,
            Arc::new(Mutex::new(PoolAccounting::default())),
            &[],
        );
        assert!(bare.worker_json(&a, 1).unwrap()["payouts"].is_null());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A fake pool drives the real miner client: the miner must answer a ping,
    /// abandon a template it cannot solve as soon as new work arrives, and
    /// submit a share for the new template.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_miner_answers_ping_and_switches_to_pushed_work() {
        use tokio::io::AsyncWriteExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let worker = addr_hex_of([0x42u8; 32]);
        let miner = tokio::spawn(run_pool_miner(
            addr,
            worker.clone(),
            Arc::new(ComputeBackend::CpuFallback),
            1,
            BackendChoice::Cpu,
        ));
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        assert!(matches!(
            next_msg(&mut reader).await,
            PoolMessage::Authorize { .. }
        ));

        let send = |msg: PoolMessage| serde_json::to_string(&msg).unwrap() + "\n";
        writer
            .write_all(send(PoolMessage::Ping).as_bytes())
            .await
            .unwrap();
        assert!(matches!(next_msg(&mut reader).await, PoolMessage::Pong));

        let template = |height: u64, share_target: Hash| PoolMessage::WorkTemplate {
            height,
            prev_hash: [height as u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 1_800_000_000,
            difficulty_target: [0u8; 32],
            share_target,
            matrix_dim: POUW_MATRIX_DIM,
            mode: PouwMode::FallbackGemm,
        };
        // Height 5 can never yield a share; height 6 yields one at once.
        writer
            .write_all(send(template(5, [0u8; 32])).as_bytes())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        writer
            .write_all(send(template(6, [0xffu8; 32])).as_bytes())
            .await
            .unwrap();
        match next_msg(&mut reader).await {
            PoolMessage::SubmitShare {
                worker_addr_hex,
                header,
            } => {
                assert_eq!(worker_addr_hex, worker);
                assert_eq!(header.height, 6, "share must be for the pushed template");
                assert_eq!(header.prev_hash, [6u8; 32]);
            }
            other => panic!("expected a share, got {other:?}"),
        }
        drop(writer);
        drop(reader);
        let _ = tokio::time::timeout(Duration::from_secs(10), miner).await;
    }

    async fn next_msg<R: tokio::io::AsyncRead + Unpin>(reader: &mut BufReader<R>) -> PoolMessage {
        let line = tokio::time::timeout(
            Duration::from_secs(60),
            read_line_max(reader, MAX_POOL_LINE),
        )
        .await
        .expect("miner went quiet")
        .unwrap()
        .expect("miner closed the connection");
        serde_json::from_str(&line).unwrap()
    }

    fn addr_hex_of(a: [u8; 32]) -> String {
        hex::encode(a)
    }

    /// A block that reaches the node by another path (a peer, a reorg, another
    /// pool) makes the pool push a template for the new tip to every worker,
    /// without waiting for the worker's next share.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_pool_pushes_new_work_when_the_tip_moves() {
        use tokio::io::AsyncWriteExt;
        let dir = std::env::temp_dir().join(format!("pearlite_pool_push_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = storage::ChainStore::open(dir.join("chain.redb")).unwrap();
        let blobs = storage::blobs::BlobStore::open(dir.join("blobs")).unwrap();
        let state = Arc::new(NodeState::new(store, blobs, 60));
        state.store.set_coinbase_bond_required(false).unwrap();
        state.ensure_genesis([1u8; 32]).unwrap();

        // Find a free port, then start the pool on it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let listen = format!("127.0.0.1:{port}");
        start_pool_server(
            listen.clone(),
            Arc::clone(&state),
            SigningKey::generate(),
            dir.join("chain.pool.shares.json"),
            None,
        )
        .await
        .unwrap();

        let stream = AsyncTcpStream::connect(&listen).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let auth = serde_json::to_string(&PoolMessage::Authorize {
            worker_addr_hex: addr_hex_of([0x42u8; 32]),
        })
        .unwrap();
        writer
            .write_all(format!("{auth}\n").as_bytes())
            .await
            .unwrap();
        let PoolMessage::WorkTemplate { height, .. } = next_msg(&mut reader).await else {
            panic!("expected the first template");
        };
        assert_eq!(height, 1);

        // Block 1 arrives from elsewhere.
        let genesis = state.store.get_block(0).unwrap().unwrap();
        let cb = Transaction {
            kind: TxKind::Coinbase { height: 1 },
            inputs: vec![],
            outputs: vec![],
        };
        let header = pouw_miner::mine_header(
            &ComputeBackend::CpuFallback,
            MineParams {
                height: 1,
                prev_hash: genesis.header.block_hash(),
                merkle_root: compute_merkle_root(std::slice::from_ref(&cb)),
                timestamp: genesis.header.timestamp + 1,
                difficulty_target: state.next_difficulty_target().unwrap(),
                mode: PouwMode::FallbackGemm,
                matrix_dim: POUW_MATRIX_DIM,
                accept_target: None,
                nonce_start: 0,
            },
        );
        let block = Block {
            header,
            txs: vec![cb],
        };
        state.store.commit_block(&block).unwrap();

        // Within a couple of tip polls the pool sends work for height 2.
        let PoolMessage::WorkTemplate {
            height, prev_hash, ..
        } = next_msg(&mut reader).await
        else {
            panic!("expected a pushed template");
        };
        assert_eq!(height, 2);
        assert_eq!(prev_hash, block.header.block_hash());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
