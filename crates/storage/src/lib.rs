pub mod blobs;

use anyhow::{ensure, Result};
use consensus::{
    block_reward, block_size_bytes, block_work, compute_merkle_root, execute_compute_job_cpu,
    job_macs, median_time_past, retarget_difficulty_target, verify_pouw_full, Block, BlockHeader,
    ComputeJobPayload, PouwMode, MAX_BLOCK_BYTES, MAX_FUTURE_DRIFT_SECS, MAX_JOB_MACS_PER_BLOCK,
    MAX_JOB_TXS_PER_BLOCK, MAX_REORG_DEPTH, MAX_TXS_PER_BLOCK, MEDIAN_TIME_PAST_WINDOW,
    TARGET_BLOCK_TIME_SECS,
};
use redb::{Database, ReadableTable, TableDefinition};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use utxo::{
    FraudVerified, Hash, OutPoint, OutputLock, Transaction, TxKind, TxOutput, UtxoSet,
    CHALLENGE_WINDOW, MIN_CHALLENGE_BOND,
};

const BLOCKS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("blocks");
const HASH_TO_HEIGHT_TABLE: TableDefinition<&[u8; 32], u64> =
    TableDefinition::new("hash_to_height");
const UTXOS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("utxos");
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// Maps `model_hash || input_hash` to the BLAKE3 blob hash holding the serialized job payload.
const JOB_INDEX_TABLE: TableDefinition<&[u8], &[u8; 32]> =
    TableDefinition::new("job_payload_index");
/// Serialized `ComputeJobPayload` by `model_hash || input_hash`, so consensus can
/// re-execute claims even when the original blob store is unavailable.
const JOB_PAYLOADS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("job_payloads");
/// Maps a coinbase txid to the height of the block that included it.
const COINBASE_INDEX_TABLE: TableDefinition<&[u8; 32], u64> =
    TableDefinition::new("coinbase_index");
/// Explorer index: transaction id -> block height.
const TX_LOCATION_TABLE: TableDefinition<&[u8; 32], u64> = TableDefinition::new("tx_location");
/// Explorer index: `address(32) || height_be(8) || txid(32)` -> txid.
const ADDRESS_HISTORY_TABLE: TableDefinition<&[u8], &[u8; 32]> =
    TableDefinition::new("address_history");
/// Unspent outputs by owner: `address(32) || txid(32) || vout_le(4)` -> amount_le(8).
const UTXO_BY_ADDRESS_TABLE: TableDefinition<&[u8], &[u8; 8]> =
    TableDefinition::new("utxo_by_address");
/// Undo data per canonical block: `height` -> bincode `(block_hash, spent)`,
/// where `spent` lists the pre-existing outputs the block consumed, sorted by
/// outpoint. A reorg restores them when it disconnects the block, so it never
/// replays the chain below the fork. Blocks committed before this table
/// existed have no row; the reorg rebuilds theirs from the tx index.
const BLOCK_UNDO_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("block_undo");

const META_TIP_HEIGHT: &str = "tip_height";
const META_TIP_HASH: &str = "tip_hash";
const META_TOTAL_WORK: &str = "total_work";
const META_TARGET_BLOCK_TIME: &str = "target_block_time";
const META_FULL_VERIFY: &str = "full_verify";
const META_COINBASE_BOND: &str = "coinbase_bond_required";
const META_SUPPLY: &str = "supply";
const META_UTXO_COUNT: &str = "utxo_count";
const META_JOB_PAYLOAD_BYTES: &str = "job_payload_bytes";

pub struct ChainStore {
    db: Database,
    /// Serializes read-validate-apply-write commits in one process. redb
    /// serializes write transactions, but two concurrent commits that both read
    /// the same tip would otherwise both apply different blocks at one height.
    write_lock: std::sync::Mutex<()>,
    /// Authoritative in-memory copy of the UTXO set for this tip.
    ///
    /// Commit used to deserialize every UTXO from redb per block, so block cost
    /// grew with chain age. The set is now loaded once (at the first commit after
    /// open) and mutated in place. An incremental reorg mutates it too and
    /// writes exactly the changes it made; any failed commit or reorg drops it,
    /// and a from-genesis rebuild invalidates it.
    utxos: std::sync::Mutex<Option<UtxoSet>>,
    /// Number of full UTXO-set loads; lets tests prove the cache works.
    #[cfg(test)]
    utxo_loads: std::sync::atomic::AtomicU64,
    /// Heights of every block read from the blocks table; lets tests prove a
    /// reorg does not walk the chain below its fork point.
    #[cfg(test)]
    block_reads: std::sync::Mutex<Vec<u64>>,
}

impl ChainStore {
    /// Open a chain database that must already exist. For read-only tools
    /// such as `node verify`: a mistyped path must fail, not verify an empty
    /// chain it just created.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        ensure!(
            path.is_file(),
            "no chain database at {} (check --data-dir)",
            path.display()
        );
        Self::open(path)
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        if let Some(parent) = path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let db = Database::create(path)?;
        let write_txn = db.begin_write()?;
        {
            let _ = write_txn.open_table(BLOCKS_TABLE)?;
            let _ = write_txn.open_table(HASH_TO_HEIGHT_TABLE)?;
            let _ = write_txn.open_table(UTXOS_TABLE)?;
            let _ = write_txn.open_table(META_TABLE)?;
            let _ = write_txn.open_table(JOB_INDEX_TABLE)?;
            let _ = write_txn.open_table(JOB_PAYLOADS_TABLE)?;
            let _ = write_txn.open_table(COINBASE_INDEX_TABLE)?;
            let _ = write_txn.open_table(TX_LOCATION_TABLE)?;
            let _ = write_txn.open_table(ADDRESS_HISTORY_TABLE)?;
            let _ = write_txn.open_table(UTXO_BY_ADDRESS_TABLE)?;
            let _ = write_txn.open_table(BLOCK_UNDO_TABLE)?;
        }
        write_txn.commit()?;
        Ok(Self {
            db,
            write_lock: std::sync::Mutex::new(()),
            utxos: std::sync::Mutex::new(None),
            #[cfg(test)]
            utxo_loads: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            block_reads: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Record a block read (tests only).
    #[inline]
    fn note_block_read(&self, _height: u64) {
        #[cfg(test)]
        self.block_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(_height);
    }

    /// Drop the cached UTXO set so the next commit reloads it from disk. Called
    /// whenever something other than `commit_block` rewrites the UTXO table.
    fn invalidate_utxos(&self) {
        *self.utxos.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The cached UTXO set for the current tip, loaded on first use.
    ///
    /// The chain id is re-checked on every access: the cache is first filled while
    /// committing genesis, when the store has no block 0 yet and reports an
    /// all-zero chain id. Signatures commit to the chain id, so a stale zero id
    /// would make every subsequent block invalid.
    fn utxos(&self) -> std::sync::MutexGuard<'_, Option<UtxoSet>> {
        let mut guard = self.utxos.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.chain_id().ok();
        let stale = match (guard.as_ref(), current) {
            (Some(set), Some(chain)) => set.chain_id != chain,
            (Some(_), None) => true,
            (None, _) => true,
        };
        if stale {
            *guard = self.load_utxo_set().ok();
        }
        guard
    }

    /// Persist the consensus target block time (written once at genesis).
    pub fn set_target_block_time(&self, secs: u64) -> Result<()> {
        let w = self.db.begin_write()?;
        {
            let mut meta = w.open_table(META_TABLE)?;
            meta.insert(META_TARGET_BLOCK_TIME, secs.to_le_bytes().as_slice())?;
        }
        w.commit()?;
        Ok(())
    }

    /// Target block time used for difficulty validation (defaults to 60s).
    pub fn target_block_time(&self) -> Result<u64> {
        let r = self.db.begin_read()?;
        let meta = r.open_table(META_TABLE)?;
        Ok(meta
            .get(META_TARGET_BLOCK_TIME)?
            .and_then(|v| v.value().try_into().ok().map(u64::from_le_bytes))
            .unwrap_or(TARGET_BLOCK_TIME_SECS))
    }

    /// Enable or disable full (O(N^3)) PoUW verification of incoming blocks.
    ///
    /// With full verification on (default), a forged commitment can never enter the
    /// chain. With it off, light verification is used and security rests on the
    /// bonded block-reward challenge game.
    /// Test-only: production nodes refuse to start when disabled (see
    /// `NodeState::ensure_genesis_for`); `full_verification_enabled` defaults to
    /// true and production must leave it enabled.
    pub fn set_full_verification(&self, enabled: bool) -> Result<()> {
        let w = self.db.begin_write()?;
        {
            let mut meta = w.open_table(META_TABLE)?;
            meta.insert(META_FULL_VERIFY, [u8::from(enabled)].as_slice())?;
        }
        w.commit()?;
        Ok(())
    }

    /// Bootstrap-only switch for the coinbase bond rule, used by tests and the
    /// devnet before any block exists.
    ///
    /// On a chain with a committed tip the rule is immutable: refusing to change
    /// it here means a copied data directory cannot be made to follow a chain
    /// whose miners are un-slashable. Production nodes leave it enabled and
    /// `ensure_production_flags` refuses to start otherwise.
    pub fn set_coinbase_bond_required(&self, enabled: bool) -> Result<()> {
        if self.tip()?.is_some() && !enabled {
            anyhow::bail!(
                "the coinbase bond rule cannot be disabled on a chain that already has blocks"
            );
        }
        let w = self.db.begin_write()?;
        {
            let mut meta = w.open_table(META_TABLE)?;
            meta.insert(META_COINBASE_BOND, [u8::from(enabled)].as_slice())?;
        }
        w.commit()?;
        Ok(())
    }

    pub fn coinbase_bond_required(&self) -> Result<bool> {
        let r = self.db.begin_read()?;
        let meta = r.open_table(META_TABLE)?;
        Ok(meta
            .get(META_COINBASE_BOND)?
            .map(|v| v.value() != [0u8])
            .unwrap_or(true))
    }

    pub fn full_verification_enabled(&self) -> Result<bool> {
        let r = self.db.begin_read()?;
        let meta = r.open_table(META_TABLE)?;
        Ok(meta
            .get(META_FULL_VERIFY)?
            .map(|v| v.value() != [0u8])
            .unwrap_or(true))
    }

    /// Height of the block whose coinbase has this txid, if known.
    pub fn coinbase_height(&self, coinbase_txid: &Hash) -> Result<Option<u64>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(COINBASE_INDEX_TABLE)?;
        Ok(table.get(coinbase_txid)?.map(|v| v.value()))
    }

    pub fn tip(&self) -> Result<Option<(u64, Hash, u128)>> {
        let r = self.db.begin_read()?;
        let meta = r.open_table(META_TABLE)?;
        let Some(h_val) = meta.get(META_TIP_HEIGHT)? else {
            return Ok(None);
        };
        let height = u64::from_le_bytes(h_val.value().try_into()?);
        let hash_val = meta
            .get(META_TIP_HASH)?
            .ok_or_else(|| anyhow::anyhow!("missing tip_hash"))?;
        let hash: Hash = hash_val.value().try_into()?;
        let work_val = meta
            .get(META_TOTAL_WORK)?
            .ok_or_else(|| anyhow::anyhow!("missing total_work"))?;
        let work = u128::from_le_bytes(work_val.value().try_into()?);
        Ok(Some((height, hash, work)))
    }

    pub fn get_block(&self, height: u64) -> Result<Option<Block>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(BLOCKS_TABLE)?;
        self.note_block_read(height);
        let Some(val) = table.get(height)? else {
            return Ok(None);
        };
        Ok(Some(bincode::deserialize(val.value())?))
    }

    /// Transaction with its inclusion height, by txid.
    pub fn get_transaction(&self, txid: &Hash) -> Result<Option<(u64, utxo::Transaction)>> {
        let Some(height) = self.tx_height(txid)? else {
            return Ok(None);
        };
        let Some(block) = self.get_block(height)? else {
            return Ok(None);
        };
        Ok(block
            .txs
            .into_iter()
            .find(|tx| tx.txid() == *txid)
            .map(|tx| (height, tx)))
    }

    pub fn get_block_by_hash(&self, hash: &Hash) -> Result<Option<Block>> {
        let r = self.db.begin_read()?;
        let idx = r.open_table(HASH_TO_HEIGHT_TABLE)?;
        let Some(h) = idx.get(hash)? else {
            return Ok(None);
        };
        let height = h.value();
        let blocks = r.open_table(BLOCKS_TABLE)?;
        self.note_block_read(height);
        let Some(val) = blocks.get(height)? else {
            return Ok(None);
        };
        Ok(Some(bincode::deserialize(val.value())?))
    }

    /// Height of a block hash on the canonical chain (the hash index only holds
    /// canonical blocks; a reorg rebuilds it).
    pub fn canonical_height_of(&self, hash: &Hash) -> Result<Option<u64>> {
        let r = self.db.begin_read()?;
        let idx = r.open_table(HASH_TO_HEIGHT_TABLE)?;
        Ok(idx.get(hash)?.map(|h| h.value()))
    }

    /// Bitcoin-style block locator: the 10 most recent block hashes, then
    /// exponentially sparser ones, always ending with genesis. A peer finds the
    /// newest hash it shares and sends blocks from there, so only the fork
    /// travels.
    pub fn block_locator(&self) -> Result<Vec<Hash>> {
        let Some((tip_h, _, _)) = self.tip()? else {
            return Ok(vec![]);
        };
        let mut out = Vec::new();
        let mut height = tip_h;
        let mut step = 1u64;
        loop {
            if let Some(blk) = self.get_block(height)? {
                out.push(blk.header.block_hash());
            }
            if height == 0 {
                break;
            }
            if out.len() >= 10 {
                step = step.saturating_mul(2);
            }
            height = height.saturating_sub(step);
        }
        Ok(out)
    }

    pub fn recent_headers(&self, count: usize) -> Result<Vec<BlockHeader>> {
        let Some((tip_h, _, _)) = self.tip()? else {
            return Ok(vec![]);
        };
        let start = tip_h.saturating_sub(count.saturating_sub(1) as u64);
        let r = self.db.begin_read()?;
        let blocks = r.open_table(BLOCKS_TABLE)?;
        let mut out = Vec::new();
        for h in start..=tip_h {
            self.note_block_read(h);
            if let Some(val) = blocks.get(h)? {
                let blk: Block = bincode::deserialize(val.value())?;
                out.push(blk.header);
            }
        }
        Ok(out)
    }

    /// The chain id signatures commit to (`PRLT-SIGN-V3`): the genesis block
    /// hash. A store without a genesis block is an error rather than an
    /// all-zero id that a signer could silently commit to (AGENTS.md rule 6).
    pub fn chain_id(&self) -> Result<Hash> {
        self.genesis_hash()?
            .ok_or_else(|| anyhow::anyhow!("chain has no genesis block, so it has no chain id"))
    }

    /// The genesis hash, or `None` before genesis is committed.
    fn genesis_hash(&self) -> Result<Option<Hash>> {
        Ok(self
            .get_block(0)?
            .map(|genesis| genesis.header.block_hash()))
    }

    /// The current UTXO set, tagged with this chain's id.
    pub fn load_utxo_set(&self) -> Result<UtxoSet> {
        #[cfg(test)]
        self.utxo_loads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Before genesis the set is empty and only the genesis coinbase (which
        // carries no signature) is applied to it, so the zero id is never signed
        // over; the cache re-tags the set once block 0 exists.
        let chain_id = self.genesis_hash()?.unwrap_or_default();
        let r = self.db.begin_read()?;
        let table = r.open_table(UTXOS_TABLE)?;
        let mut set = UtxoSet::for_chain(chain_id);
        for entry in table.iter()? {
            let (k, v) = entry?;
            let outpoint: OutPoint = bincode::deserialize(k.value())?;
            let output: TxOutput = bincode::deserialize(v.value())?;
            set.entries.insert(outpoint, output);
        }
        Ok(set)
    }

    fn job_key(model_hash: &Hash, input_hash: &Hash) -> [u8; 64] {
        let mut key = [0u8; 64];
        key[..32].copy_from_slice(model_hash);
        key[32..].copy_from_slice(input_hash);
        key
    }

    /// Persist the blob hash of a job payload under its `(model_hash, input_hash)` identity.
    pub fn put_job_index(
        &self,
        model_hash: &Hash,
        input_hash: &Hash,
        blob_hash: &Hash,
    ) -> Result<()> {
        let key = Self::job_key(model_hash, input_hash);
        let w = self.db.begin_write()?;
        {
            let mut table = w.open_table(JOB_INDEX_TABLE)?;
            table.insert(key.as_slice(), blob_hash)?;
        }
        w.commit()?;
        Ok(())
    }

    pub fn get_job_index(&self, model_hash: &Hash, input_hash: &Hash) -> Result<Option<Hash>> {
        let key = Self::job_key(model_hash, input_hash);
        let r = self.db.begin_read()?;
        let table = r.open_table(JOB_INDEX_TABLE)?;
        Ok(table.get(key.as_slice())?.map(|v| *v.value()))
    }

    pub fn list_job_index(&self) -> Result<Vec<((Hash, Hash), Hash)>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(JOB_INDEX_TABLE)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (k, v) = entry?;
            let k = k.value();
            if k.len() != 64 {
                continue;
            }
            let mut model_hash = [0u8; 32];
            model_hash.copy_from_slice(&k[..32]);
            let mut input_hash = [0u8; 32];
            input_hash.copy_from_slice(&k[32..]);
            out.push(((model_hash, input_hash), *v.value()));
        }
        Ok(out)
    }

    /// Total serialized bytes currently held in the node-local job payload table.
    /// The counter is updated atomically with each insert/remove; older databases
    /// without the counter fall back to one scan of the table.
    pub fn job_payload_total_bytes(&self) -> Result<u64> {
        let r = self.db.begin_read()?;
        let meta = r.open_table(META_TABLE)?;
        if let Some(v) = meta.get(META_JOB_PAYLOAD_BYTES)? {
            if let Ok(arr) = <[u8; 8]>::try_from(v.value()) {
                return Ok(u64::from_le_bytes(arr));
            }
        }
        let payloads = r.open_table(JOB_PAYLOADS_TABLE)?;
        let mut total = 0u64;
        for entry in payloads.iter()? {
            let (_, v) = entry?;
            total = total
                .checked_add(v.value().len() as u64)
                .ok_or_else(|| anyhow::anyhow!("job payload byte total overflow"))?;
        }
        Ok(total)
    }

    /// Persist a complete job payload on-chain (data availability for claim proofs).
    /// Returns the BLAKE3 blob hash of the serialized payload.
    pub fn put_job_payload(&self, payload: &ComputeJobPayload) -> Result<Hash> {
        payload.validate()?;
        let bytes = bincode::serialize(payload)?;
        let blob_hash = *blake3::hash(&bytes).as_bytes();
        let model_hash = payload.model_hash();
        let input_hash = payload.input_hash();
        let key = Self::job_key(&model_hash, &input_hash);
        let w = self.db.begin_write()?;
        {
            let mut payloads = w.open_table(JOB_PAYLOADS_TABLE)?;
            let old_len = payloads
                .get(key.as_slice())?
                .map(|v| v.value().len() as u64)
                .unwrap_or(0);
            let mut meta = w.open_table(META_TABLE)?;
            let old_total = match meta.get(META_JOB_PAYLOAD_BYTES)? {
                Some(v) => u64::from_le_bytes(
                    v.value()
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("corrupt job payload byte counter"))?,
                ),
                None => {
                    let mut total = 0u64;
                    for entry in payloads.iter()? {
                        let (_, v) = entry?;
                        total = total
                            .checked_add(v.value().len() as u64)
                            .ok_or_else(|| anyhow::anyhow!("job payload byte total overflow"))?;
                    }
                    total
                }
            };
            let new_total = old_total
                .checked_sub(old_len)
                .and_then(|t| t.checked_add(bytes.len() as u64))
                .ok_or_else(|| anyhow::anyhow!("job payload byte total overflow"))?;
            payloads.insert(key.as_slice(), bytes.as_slice())?;
            meta.insert(META_JOB_PAYLOAD_BYTES, new_total.to_le_bytes().as_slice())?;
            let mut index = w.open_table(JOB_INDEX_TABLE)?;
            index.insert(key.as_slice(), &blob_hash)?;
        }
        w.commit()?;
        Ok(blob_hash)
    }

    /// Drop a stored job payload and its index entry. Returns the blob hash it
    /// was indexed under, if any. Payloads are not consensus data (claims carry
    /// their own), so this only frees the node-local registry.
    pub fn remove_job_payload(&self, model_hash: &Hash, input_hash: &Hash) -> Result<Option<Hash>> {
        let key = Self::job_key(model_hash, input_hash);
        let w = self.db.begin_write()?;
        let blob = {
            let mut payloads = w.open_table(JOB_PAYLOADS_TABLE)?;
            let removed_len = payloads
                .remove(key.as_slice())?
                .map(|v| v.value().len() as u64)
                .unwrap_or(0);
            let mut meta = w.open_table(META_TABLE)?;
            let old_total = match meta.get(META_JOB_PAYLOAD_BYTES)? {
                Some(v) => u64::from_le_bytes(
                    v.value()
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("corrupt job payload byte counter"))?,
                ),
                None => {
                    let mut total = 0u64;
                    for entry in payloads.iter()? {
                        let (_, v) = entry?;
                        total = total
                            .checked_add(v.value().len() as u64)
                            .ok_or_else(|| anyhow::anyhow!("job payload byte total overflow"))?;
                    }
                    // The removed row is no longer in the table.
                    total.saturating_add(removed_len)
                }
            };
            let new_total = old_total.saturating_sub(removed_len);
            meta.insert(META_JOB_PAYLOAD_BYTES, new_total.to_le_bytes().as_slice())?;
            let mut index = w.open_table(JOB_INDEX_TABLE)?;
            let removed = index.remove(key.as_slice())?.map(|v| *v.value());
            removed
        };
        w.commit()?;
        Ok(blob)
    }

    pub fn get_job_payload(
        &self,
        model_hash: &Hash,
        input_hash: &Hash,
    ) -> Result<Option<ComputeJobPayload>> {
        let key = Self::job_key(model_hash, input_hash);
        let r = self.db.begin_read()?;
        let table = r.open_table(JOB_PAYLOADS_TABLE)?;
        Ok(table
            .get(key.as_slice())?
            .map(|v| bincode::deserialize(v.value()))
            .transpose()?)
    }

    /// Cached `(circulating supply, UTXO count)` maintained incrementally per block.
    pub fn utxo_totals(&self) -> Result<(u64, u64)> {
        let r = self.db.begin_read()?;
        let meta = r.open_table(META_TABLE)?;
        let supply = meta
            .get(META_SUPPLY)?
            .and_then(|v| v.value().try_into().ok().map(u64::from_le_bytes))
            .unwrap_or(0);
        let count = meta
            .get(META_UTXO_COUNT)?
            .and_then(|v| v.value().try_into().ok().map(u64::from_le_bytes))
            .unwrap_or(0);
        Ok((supply, count))
    }

    /// Block height containing `txid`, if indexed.
    pub fn tx_height(&self, txid: &Hash) -> Result<Option<u64>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(TX_LOCATION_TABLE)?;
        Ok(table.get(txid)?.map(|v| v.value()))
    }

    /// Chronological `(height, txid)` history for an address (explorer view).
    /// Transactions touching `addr`, newest first, at most `limit`. `before`
    /// is the last `(height, txid)` of the previous page: the page continues
    /// strictly after it, so entries sharing a height are never skipped.
    pub fn address_history(
        &self,
        addr: &Hash,
        before: Option<(u64, Hash)>,
        limit: usize,
    ) -> Result<Vec<(u64, Hash)>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(ADDRESS_HISTORY_TABLE)?;
        // Keys are `addr || height (BE) || txid`. The bare 32-byte address sorts
        // before every key with that prefix.
        let start = addr.to_vec();
        let end = match before {
            Some((height, txid)) => {
                let mut key = Vec::with_capacity(72);
                key.extend_from_slice(addr);
                key.extend_from_slice(&height.to_be_bytes());
                key.extend_from_slice(&txid);
                key
            }
            None => {
                // `addr + 1`: the first key after this address's prefix.
                let mut next = addr.to_vec();
                let mut carried = true;
                for b in next.iter_mut().rev() {
                    if *b != 0xff {
                        *b += 1;
                        carried = false;
                        break;
                    }
                    *b = 0;
                }
                if carried {
                    // All-0xff address: nothing sorts after its prefix.
                    vec![0xffu8; 73]
                } else {
                    next
                }
            }
        };
        let mut out = Vec::new();
        for entry in table
            .range::<&[u8]>(start.as_slice()..end.as_slice())?
            .rev()
        {
            let (k, _) = entry?;
            let key = k.value();
            if key.len() != 72 || &key[..32] != addr.as_slice() {
                continue;
            }
            let height = u64::from_be_bytes(key[32..40].try_into()?);
            let mut txid = [0u8; 32];
            txid.copy_from_slice(&key[40..72]);
            out.push((height, txid));
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Owner address of an output lock, if it has one.
    fn lock_address(lock: &utxo::OutputLock) -> Option<Hash> {
        match lock {
            utxo::OutputLock::PubKeyHash(h) | utxo::OutputLock::PqcHash(h) => Some(*h),
            utxo::OutputLock::BlockReward {
                miner_pubkey_hash, ..
            } => Some(*miner_pubkey_hash),
            utxo::OutputLock::ChallengeLocked {
                miner_pubkey_hash, ..
            } => Some(*miner_pubkey_hash),
            utxo::OutputLock::JobEscrow {
                buyer_pubkey_hash, ..
            } => Some(*buyer_pubkey_hash),
        }
    }

    fn utxo_addr_key(addr: &Hash, op: &OutPoint) -> Vec<u8> {
        let mut key = Vec::with_capacity(68);
        key.extend_from_slice(addr);
        key.extend_from_slice(&op.txid);
        key.extend_from_slice(&op.vout.to_le_bytes());
        key
    }

    /// Balance for an address, summed from the amounts stored in the address
    /// index, so a public call never deserializes every output it owns.
    pub fn balance_of(&self, addr: &Hash) -> Result<u64> {
        let r = self.db.begin_read()?;
        let table = r.open_table(UTXO_BY_ADDRESS_TABLE)?;
        let (start, end) = Self::addr_range(addr);
        let mut total = 0u64;
        for entry in table.range::<&[u8]>(start.as_slice()..=end.as_slice())? {
            let (k, v) = entry?;
            if k.value().len() == 68 {
                // Fail closed: a saturating sum would report a plausible balance
                // for an index that has already diverged.
                total = total
                    .checked_add(u64::from_le_bytes(*v.value()))
                    .ok_or_else(|| anyhow::anyhow!("address balance overflows u64"))?;
            }
        }
        Ok(total)
    }

    /// Split balance into what can be spent at `height` and what is still locked
    /// by a `BlockReward` or `ChallengeLocked` unlock height.
    pub fn balance_split(&self, addr: &Hash, height: u64) -> Result<(u64, u64)> {
        let utxos = self.address_utxos(addr)?;
        let mut spendable = 0u64;
        let mut locked = 0u64;
        for (_, out) in utxos {
            match &out.lock {
                OutputLock::PqcHash(_) | OutputLock::PubKeyHash(_) => {
                    spendable = spendable
                        .checked_add(out.amount)
                        .ok_or_else(|| anyhow::anyhow!("spendable balance overflows u64"))?;
                }
                OutputLock::BlockReward { unlock_height, .. }
                | OutputLock::ChallengeLocked { unlock_height, .. } => {
                    if height >= *unlock_height {
                        spendable = spendable
                            .checked_add(out.amount)
                            .ok_or_else(|| anyhow::anyhow!("spendable balance overflows u64"))?;
                    } else {
                        locked = locked
                            .checked_add(out.amount)
                            .ok_or_else(|| anyhow::anyhow!("locked balance overflows u64"))?;
                    }
                }
                OutputLock::JobEscrow { .. } => {
                    locked = locked
                        .checked_add(out.amount)
                        .ok_or_else(|| anyhow::anyhow!("locked balance overflows u64"))?;
                }
            }
        }
        Ok((spendable, locked))
    }

    /// Index key range covering every entry of `addr` (keys are `addr || txid || vout`).
    fn addr_range(addr: &Hash) -> (Vec<u8>, Vec<u8>) {
        let start = addr.to_vec();
        let mut end = addr.to_vec();
        end.extend_from_slice(&[0xff; 37]);
        (start, end)
    }

    /// Unspent outputs owned by an address (indexed, no full UTXO scan).
    pub fn address_utxos(&self, addr: &Hash) -> Result<Vec<(OutPoint, TxOutput)>> {
        self.address_utxos_limited(addr, usize::MAX)
    }

    /// At most `limit` unspent outputs owned by an address.
    pub fn address_utxos_limited(
        &self,
        addr: &Hash,
        limit: usize,
    ) -> Result<Vec<(OutPoint, TxOutput)>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(UTXO_BY_ADDRESS_TABLE)?;
        let utxos = r.open_table(UTXOS_TABLE)?;
        let (start, end) = Self::addr_range(addr);
        let mut out = Vec::new();
        for entry in table.range::<&[u8]>(start.as_slice()..=end.as_slice())? {
            if out.len() >= limit {
                break;
            }
            let (k, _) = entry?;
            let key = k.value();
            if key.len() != 68 {
                continue;
            }
            let mut txid = [0u8; 32];
            txid.copy_from_slice(&key[32..64]);
            let mut vout = [0u8; 4];
            vout.copy_from_slice(&key[64..68]);
            let op = OutPoint {
                txid,
                vout: u32::from_le_bytes(vout),
            };
            let k = bincode::serialize(&op)?;
            if let Some(v) = utxos.get(k.as_slice())? {
                out.push((op, bincode::deserialize(v.value())?));
            }
        }
        Ok(out)
    }

    /// Addresses that a transaction pays, used to build the explorer index.
    fn output_addresses(tx: &utxo::Transaction) -> Vec<Hash> {
        let mut out = Vec::new();
        for o in &tx.outputs {
            let addr = match &o.lock {
                utxo::OutputLock::PubKeyHash(h) | utxo::OutputLock::PqcHash(h) => Some(*h),
                utxo::OutputLock::BlockReward {
                    miner_pubkey_hash, ..
                } => Some(*miner_pubkey_hash),
                utxo::OutputLock::ChallengeLocked {
                    miner_pubkey_hash, ..
                } => Some(*miner_pubkey_hash),
                utxo::OutputLock::JobEscrow {
                    buyer_pubkey_hash, ..
                } => Some(*buyer_pubkey_hash),
            };
            if let Some(a) = addr {
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        }
        out
    }

    /// Re-execute every job claim in `block` and prove every job challenge
    /// against the claim it names. Returns the set of challenge txids that were
    /// cryptographically proved fraudulent (and may therefore slash a bond).
    fn validate_job_txs<F>(
        &self,
        block: &Block,
        utxos: &UtxoSet,
        lookup: F,
        verify_claims: bool,
    ) -> Result<HashSet<Hash>>
    where
        F: Fn(&Hash) -> Option<Transaction>,
    {
        let claims: Vec<&Transaction> = block
            .txs
            .iter()
            .filter(|tx| matches!(tx.kind, TxKind::JobClaim { .. }))
            .collect();

        for claim in claims.iter().filter(|_| verify_claims) {
            verify_job_claim(claim, utxos)?;
        }

        let mut verified = HashSet::new();
        for tx in &block.txs {
            let TxKind::Challenge {
                layer,
                actual_output_hash,
            } = &tx.kind
            else {
                continue;
            };
            ensure!(
                tx.inputs.len() == 2,
                "job challenge must spend the claim and a challenger bond"
            );
            let challenged_out = utxos
                .entries
                .get(&tx.inputs[0].prev_out)
                .ok_or_else(|| anyhow::anyhow!("challenged claim output is missing"))?;
            ensure!(
                matches!(challenged_out.lock, OutputLock::ChallengeLocked { .. }),
                "challenge input 0 must be a ChallengeLocked claim"
            );
            let bond_out = utxos
                .entries
                .get(&tx.inputs[1].prev_out)
                .ok_or_else(|| anyhow::anyhow!("challenger bond output is missing"))?;
            ensure!(
                matches!(
                    bond_out.lock,
                    OutputLock::PubKeyHash(_) | OutputLock::PqcHash(_)
                ),
                "challenge input 1 must be a spendable bond"
            );
            ensure!(
                bond_out.amount >= MIN_CHALLENGE_BOND,
                "challenger bond below minimum {MIN_CHALLENGE_BOND}"
            );
            let claim = lookup(&tx.inputs[0].prev_out.txid)
                .ok_or_else(|| anyhow::anyhow!("challenge references a missing claim"))?;
            let TxKind::JobClaim {
                output_hash,
                layer_roots,
                payload,
            } = &claim.kind
            else {
                anyhow::bail!("challenge input does not reference a JobClaim");
            };
            ensure!(claim.inputs.len() == 1, "referenced job claim is malformed");
            let escrow_txid = claim.inputs[0].prev_out.txid;
            let escrow_tx = lookup(&escrow_txid)
                .ok_or_else(|| anyhow::anyhow!("referenced job escrow is unavailable"))?;
            let escrow_out = escrow_tx
                .outputs
                .get(claim.inputs[0].prev_out.vout as usize)
                .ok_or_else(|| anyhow::anyhow!("referenced job escrow output is missing"))?;
            let OutputLock::JobEscrow {
                model_hash,
                input_hash,
                ..
            } = &escrow_out.lock
            else {
                anyhow::bail!("referenced job escrow output has the wrong lock");
            };
            ensure!(
                payload.model_hash() == *model_hash,
                "challenged payload model hash does not match escrow"
            );
            ensure!(
                payload.input_hash() == *input_hash,
                "challenged payload input hash does not match escrow"
            );
            let execution = execute_compute_job_cpu(payload)?;
            let idx = *layer as usize;
            ensure!(
                idx < execution.layer_roots.len(),
                "challenge layer {layer} is out of range"
            );
            let claimed = if idx == execution.layer_roots.len() - 1 {
                *output_hash
            } else {
                *layer_roots
                    .get(idx)
                    .ok_or_else(|| anyhow::anyhow!("claim is missing layer commitment {idx}"))?
            };
            let computed = execution.layer_roots[idx];
            ensure!(
                computed != claimed,
                "job challenge is invalid: re-execution matches the claim"
            );
            ensure!(
                *actual_output_hash != claimed,
                "job challenge must submit a different actual output"
            );
            // The challenge must carry the true re-execution value, not arbitrary
            // bytes: otherwise the field means nothing and no light client or
            // second implementation can check the proof on its own.
            ensure!(
                *actual_output_hash == computed,
                "job challenge actual_output_hash does not match re-execution"
            );
            verified.insert(tx.txid());
        }

        if let PouwMode::PaidJob {
            job_txid,
            output_hash,
        } = &block.header.pouw_cert.mode
        {
            let matching = claims
                .iter()
                .filter(|claim| {
                    matches!(
                        &claim.kind,
                        TxKind::JobClaim {
                            output_hash: claimed,
                            ..
                        } if claimed == output_hash
                    ) && claim.inputs.len() == 1
                        && claim.inputs[0].prev_out.txid == *job_txid
                })
                .count();
            ensure!(
                matching == 1,
                "PaidJob header requires exactly one matching JobClaim, found {matching}"
            );
        }

        Ok(verified)
    }

    fn lookup_tx_in_or_chain(&self, block: &Block, txid: &Hash) -> Option<Transaction> {
        block
            .txs
            .iter()
            .find(|tx| tx.txid() == *txid)
            .cloned()
            .or_else(|| self.get_transaction(txid).ok().flatten().map(|(_, tx)| tx))
    }

    /// Require the block subsidy to be bonded in exact-window `BlockReward`
    /// outputs. Fees may be paid with any lock; the subsidy is what backs the
    /// block-challenge game.
    fn ensure_coinbase_bond(&self, block: &Block) -> Result<()> {
        if !self.coinbase_bond_required()? {
            return Ok(());
        }
        let reward = block_reward(block.header.height);
        if reward == 0 {
            return Ok(());
        }
        let bonded: u64 = block
            .txs
            .first()
            .map(|cb| {
                cb.outputs
                    .iter()
                    .filter_map(|out| match out.lock {
                        OutputLock::BlockReward {
                            block_height,
                            unlock_height,
                            ..
                        } if block_height == block.header.height
                            && unlock_height == block_height + CHALLENGE_WINDOW =>
                        {
                            Some(out.amount)
                        }
                        _ => None,
                    })
                    .fold(0u64, u64::saturating_add)
            })
            .unwrap_or(0);
        ensure!(
            bonded >= reward,
            "coinbase must bond at least {reward} nacre in exact-window BlockReward outputs, found {bonded}"
        );
        Ok(())
    }

    /// Validate and atomically commit a new tip block.
    /// Header rules for a non-genesis block, judged against the headers before
    /// it (oldest first; only the last `HEADER_CONTEXT_WINDOW` are used). The
    /// cheap rules run first, so a header with a stale timestamp or a
    /// self-chosen target is refused before it costs a full GEMM. Shared by
    /// `commit_block` and reorg replay so the two can never disagree.
    fn check_header(&self, header: &BlockHeader, prior: &[BlockHeader]) -> Result<()> {
        let mtp = median_time_past(prior).unwrap_or(0);
        ensure!(
            header.timestamp > mtp,
            "timestamp {} is not greater than median-time-past {mtp}",
            header.timestamp
        );
        ensure!(
            header.timestamp <= now_secs().saturating_add(MAX_FUTURE_DRIFT_SECS),
            "timestamp {} is more than {MAX_FUTURE_DRIFT_SECS}s in the future",
            header.timestamp
        );
        // Timestamps must not go backwards: otherwise a miner can rewind the
        // clock to make its solve times look short and drive the target up.
        if let Some(parent) = prior.last() {
            ensure!(
                header.timestamp >= parent.timestamp,
                "timestamp {} is older than parent #{} ({})",
                header.timestamp,
                parent.height,
                parent.timestamp
            );
        }
        // The claimed target must equal the LWMA-retargeted value for this height.
        let expected = retarget_difficulty_target(prior, TARGET_BLOCK_TIME_SECS);
        ensure!(
            header.difficulty_target == expected,
            "difficulty target mismatch at height {}",
            header.height
        );
        if self.full_verification_enabled()? {
            verify_pouw_full(header)?;
        } else {
            consensus::verify_pouw_certificate(header)?;
        }
        Ok(())
    }

    pub fn commit_block(&self, block: &Block) -> Result<()> {
        let _write_guard = self.write_lock.lock().unwrap();
        let tip = self.tip()?;
        let (expected_height, expected_prev, current_work) = match tip {
            None => (0, [0u8; 32], 0u128),
            Some((h, hash, work)) => (h + 1, hash, work),
        };

        ensure!(
            block.header.height == expected_height,
            "unexpected block height {}, expected {expected_height}",
            block.header.height
        );
        ensure!(
            block.header.prev_hash == expected_prev,
            "prev_hash mismatch at height {expected_height}"
        );
        check_block_body(block)?;
        self.ensure_coinbase_bond(block)?;
        if expected_height > 0 {
            let prior = self.recent_headers(HEADER_CONTEXT_WINDOW)?;
            self.check_header(&block.header, &prior)?;
        }

        // The cached set is this tip's authoritative UTXO state, so a block costs
        // its own transactions instead of the whole chain. It is mutated in place;
        // every error path below drops it, so it can never disagree with redb.
        let mut cache = self.utxos();
        if cache.is_none() {
            anyhow::bail!("UTXO set is unavailable");
        }

        // Re-execute every job claim and prove every job challenge before any tx
        // is applied. Claims are data-available by construction; a missing
        // payload is a consensus error, not a soft failure.
        // Production nodes prove job claims on entry. The test-only light path
        // relies on the bonded challenge game, like the block GEMM path.
        let verified_job_challenges = {
            let snapshot = cache.as_ref().expect("checked above");
            self.validate_job_txs(
                block,
                snapshot,
                |txid| self.lookup_tx_in_or_chain(block, txid),
                self.full_verification_enabled()?,
            )?
        };

        // Prove every block challenge in this block against the stored chain.
        let verified_challenges = prove_block_challenges(block, |height| {
            Ok(self.get_block(height)?.map(|target| target.header))
        })?;

        let reward = block_reward(block.header.height);
        // From here on the cached set is mutated. Any error drops it so a partial
        // application can never outlive the failed commit.
        let utxos = match cache.as_mut() {
            Some(set) => set,
            None => anyhow::bail!("UTXO set is unavailable"),
        };
        // (spent outputs, created outputs, total spent amount)
        type AppliedBlock = (Vec<(OutPoint, TxOutput)>, Vec<(OutPoint, TxOutput)>, u64);
        let applied = (|| -> Result<AppliedBlock> {
            // Snapshot only pre-existing outputs that the block spends. Outputs
            // created and spent later in the same block were never in this map, so
            // they are neither removed from nor double-counted in the persisted set.
            let spent_outputs = spent_before_apply(utxos, block);
            let spent_sum = sum_output_amounts(&spent_outputs)?;

            apply_block_txs(
                utxos,
                block,
                reward,
                &verified_challenges,
                &verified_job_challenges,
            )?;

            // Persist only outputs that survived the block. A same-block spend is
            // absent from `utxos`, so it is not inserted as a phantom UTXO.
            let mut created_outputs: Vec<(OutPoint, TxOutput)> = Vec::new();
            for tx in &block.txs {
                let txid = tx.txid();
                for (vout, out) in tx.outputs.iter().enumerate() {
                    let op = OutPoint {
                        txid,
                        vout: vout as u32,
                    };
                    if utxos.entries.contains_key(&op) {
                        created_outputs.push((op, out.clone()));
                    }
                }
            }
            Ok((spent_outputs, created_outputs, spent_sum))
        })();
        // The cached set now holds the block. Any error before redb commits, in
        // application or in the persistence tail (accounting, serialization, the
        // write transaction), drops it: a dirty cache ahead of redb would make the
        // node reject every valid block until restart.
        let persisted = applied.and_then(|(spent_outputs, created_outputs, spent_sum)| {
            self.persist_block(
                block,
                current_work,
                &spent_outputs,
                &created_outputs,
                spent_sum,
            )
        });
        if persisted.is_err() {
            *cache = None;
        }
        persisted
    }

    /// Write a block whose transactions the cached set has already applied:
    /// accounting, indexes, UTXO delta and tip metadata in one transaction.
    fn persist_block(
        &self,
        block: &Block,
        current_work: u128,
        spent_outputs: &[(OutPoint, TxOutput)],
        created_outputs: &[(OutPoint, TxOutput)],
        spent_sum: u64,
    ) -> Result<()> {
        let created_sum = sum_output_amounts(created_outputs)?;
        let created_count = created_outputs.len() as i64;
        let spent_count = spent_outputs.len() as i64;

        // Accounting fails closed. A saturating sum or a clamped count would keep
        // reporting a plausible supply and UTXO count after the index diverged,
        // which is exactly when an operator needs to hear about it.
        let (old_supply, old_count) = self.utxo_totals()?;
        let new_supply = old_supply
            .checked_add(created_sum)
            .and_then(|supply| supply.checked_sub(spent_sum))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "supply accounting diverged at block #{}: {old_supply} + {created_sum} - {spent_sum}",
                    block.header.height
                )
            })?;
        let count_delta = match old_count as i64 + created_count - spent_count {
            delta if delta >= 0 => delta as u64,
            delta => {
                anyhow::bail!(
                    "utxo count accounting diverged at block #{}: {old_count} outputs, delta {delta}",
                    block.header.height
                )
            }
        };
        let new_count = count_delta;

        let block_bytes = bincode::serialize(block)?;
        let block_hash = block.header.block_hash();
        let new_work = current_work
            .checked_add(block_work(&block.header))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "total work overflows u128 at block #{}",
                    block.header.height
                )
            })?;

        let w = self.db.begin_write()?;
        {
            Self::write_block_rows(&w, block, &block_bytes, spent_outputs)?;

            let mut utxo_tbl = w.open_table(UTXOS_TABLE)?;
            let mut by_addr = w.open_table(UTXO_BY_ADDRESS_TABLE)?;
            for (op, out) in spent_outputs {
                let k = bincode::serialize(op)?;
                utxo_tbl.remove(k.as_slice())?;
                if let Some(addr) = Self::lock_address(&out.lock) {
                    by_addr.remove(Self::utxo_addr_key(&addr, op).as_slice())?;
                }
            }
            for (op, out) in created_outputs {
                let k = bincode::serialize(op)?;
                let v = bincode::serialize(out)?;
                utxo_tbl.insert(k.as_slice(), v.as_slice())?;
                if let Some(addr) = Self::lock_address(&out.lock) {
                    by_addr.insert(
                        Self::utxo_addr_key(&addr, op).as_slice(),
                        &out.amount.to_le_bytes(),
                    )?;
                }
            }

            let mut meta = w.open_table(META_TABLE)?;
            meta.insert(
                META_TIP_HEIGHT,
                block.header.height.to_le_bytes().as_slice(),
            )?;
            meta.insert(META_TIP_HASH, block_hash.as_slice())?;
            meta.insert(META_TOTAL_WORK, new_work.to_le_bytes().as_slice())?;
            meta.insert(META_SUPPLY, new_supply.to_le_bytes().as_slice())?;
            meta.insert(META_UTXO_COUNT, new_count.to_le_bytes().as_slice())?;
        }
        w.commit()?;
        Ok(())
    }

    /// Replace the canonical chain if `blocks` (starting from height 0) is valid and has strictly higher work.
    pub fn try_reorg_full_chain(&self, blocks: &[Block]) -> Result<bool> {
        let _write_guard = self.write_lock.lock().unwrap();
        // Bound deep reorgs: find first divergence from local chain.
        if let Some((tip_h, _, _)) = self.tip()? {
            let common = blocks
                .iter()
                .enumerate()
                .take((tip_h as usize) + 1)
                .take_while(|(i, b)| {
                    self.get_block(*i as u64)
                        .ok()
                        .flatten()
                        .is_some_and(|local| local.header.block_hash() == b.header.block_hash())
                })
                .count() as u64;
            if (common as usize) < blocks.len() || (tip_h + 1) > blocks.len() as u64 {
                // Diverged or length differs: depth = blocks after common prefix.
                let fork_depth = tip_h.saturating_sub(common.saturating_sub(1));
                anyhow::ensure!(
                    fork_depth <= MAX_REORG_DEPTH,
                    "full-chain fork depth {fork_depth} exceeds max reorg depth {MAX_REORG_DEPTH}; use manual checkpoint"
                );
            }
        }
        self.reorg_locked(blocks)
    }

    /// Replace the canonical chain with a fork that branches off after local
    /// height `fork_height - 1`: `new_blocks` starts at `fork_height` and its
    /// first `prev_hash` must be the local block hash at `fork_height - 1`.
    ///
    /// Unlike [`Self::try_reorg_full_chain`] the peer only has to send the
    /// fork, and the comparison is against the whole local chain's work, so a
    /// fork of any length can win.
    ///
    /// Above genesis the reorg costs O(fork depth), not O(chain length): the
    /// local blocks above the fork point are disconnected with their undo data,
    /// and only the fork blocks are validated and applied. The shared prefix is
    /// never read, apart from the header context the fork's first block needs.
    pub fn try_reorg_from(&self, fork_height: u64, new_blocks: &[Block]) -> Result<bool> {
        let _write_guard = self.write_lock.lock().unwrap();
        if fork_height == 0 {
            // A from-genesis replacement must still respect the depth bound: the
            // whole-chain path applies it, and skipping it here let a peer force an
            // unbounded rebuild that replays every block from height 0.
            if let Some((tip_height, _, _)) = self.tip()? {
                let fork_depth = tip_height.saturating_add(1);
                ensure!(
                    fork_depth <= MAX_REORG_DEPTH,
                    "fork depth {fork_depth} exceeds max reorg depth {MAX_REORG_DEPTH}; use manual checkpoint"
                );
            }
            return self.reorg_locked(new_blocks);
        }
        ensure!(!new_blocks.is_empty(), "cannot reorg to empty fork");
        ensure!(
            new_blocks[0].header.height == fork_height,
            "fork starts at height {}, expected {fork_height}",
            new_blocks[0].header.height
        );
        let (tip_height, _, current_work) = self
            .tip()?
            .ok_or_else(|| anyhow::anyhow!("no local chain to fork from"))?;
        ensure!(
            fork_height <= tip_height + 1,
            "fork point {fork_height} is beyond the local tip {tip_height}"
        );
        let fork_depth = tip_height.saturating_sub(fork_height.saturating_sub(1));
        ensure!(
            fork_depth <= MAX_REORG_DEPTH,
            "fork depth {fork_depth} exceeds max reorg depth {MAX_REORG_DEPTH}; use manual checkpoint"
        );
        self.reorg_from_locked(fork_height, tip_height, current_work, new_blocks)
    }

    /// Canonical blocks `start..=end`, oldest first, from one read snapshot.
    fn read_blocks(&self, start: u64, end: u64) -> Result<Vec<Block>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(BLOCKS_TABLE)?;
        let mut out = Vec::with_capacity(end.saturating_sub(start).saturating_add(1) as usize);
        for h in start..=end {
            self.note_block_read(h);
            let val = table
                .get(h)?
                .ok_or_else(|| anyhow::anyhow!("local block {h} is missing"))?;
            out.push(bincode::deserialize(val.value())?);
        }
        Ok(out)
    }

    /// Undo data stored for the canonical block at `height`, if any. A row
    /// that names a different block is corruption, not a fallback case.
    fn stored_undo(&self, height: u64, block_hash: &Hash) -> Result<Option<SpentOutputs>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(BLOCK_UNDO_TABLE)?;
        let Some(val) = table.get(height)? else {
            return Ok(None);
        };
        let (stored_hash, spent): (Hash, SpentOutputs) = bincode::deserialize(val.value())?;
        // A row for another block is stale, not corrupt: a build without undo
        // data (e.g. after a rollback of the binary) can rewrite this height
        // without touching `block_undo`. Ignore it and let the caller rebuild
        // the spent outputs from the tx index, rather than refusing the reorg.
        if stored_hash != *block_hash {
            return Ok(None);
        }
        Ok(Some(spent))
    }

    /// Rebuild the spent outputs of a block committed before undo data was
    /// stored: each input that does not spend an output of the same block is
    /// resolved through the tx index to the transaction that created it.
    fn rebuild_undo(&self, block: &Block) -> Result<SpentOutputs> {
        let height = block.header.height;
        let mut sources: HashMap<u64, Block> = HashMap::new();
        let mut spent = Vec::new();
        for op in external_inputs(block) {
            let source_height = self.tx_height(&op.txid)?.ok_or_else(|| {
                anyhow::anyhow!("block #{height} spends an output of an unindexed transaction")
            })?;
            ensure!(
                source_height < height,
                "block #{height} spends an output indexed at height {source_height}"
            );
            if let std::collections::hash_map::Entry::Vacant(slot) = sources.entry(source_height) {
                slot.insert(self.read_blocks(source_height, source_height)?.remove(0));
            }
            let out = sources[&source_height]
                .txs
                .iter()
                .find(|tx| tx.txid() == op.txid)
                .and_then(|tx| tx.outputs.get(op.vout as usize))
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "block #{height} spends an output missing from block #{source_height}"
                    )
                })?;
            spent.push((op, out));
        }
        sort_outputs(&mut spent);
        Ok(spent)
    }

    /// Index and block rows for one canonical block. Shared by commit and
    /// reorg so the two always write the same rows.
    fn write_block_rows(
        w: &redb::WriteTransaction,
        block: &Block,
        block_bytes: &[u8],
        spent_outputs: &[(OutPoint, TxOutput)],
    ) -> Result<()> {
        let height = block.header.height;
        let block_hash = block.header.block_hash();
        w.open_table(BLOCKS_TABLE)?.insert(height, block_bytes)?;
        w.open_table(HASH_TO_HEIGHT_TABLE)?
            .insert(&block_hash, height)?;
        w.open_table(COINBASE_INDEX_TABLE)?
            .insert(&block.txs[0].txid(), height)?;
        let mut txi = w.open_table(TX_LOCATION_TABLE)?;
        let mut hist = w.open_table(ADDRESS_HISTORY_TABLE)?;
        for tx in &block.txs {
            let txid = tx.txid();
            txi.insert(&txid, height)?;
            for addr in Self::output_addresses(tx) {
                hist.insert(history_key(&addr, height, &txid).as_slice(), &txid)?;
            }
        }
        let mut spent = spent_outputs.to_vec();
        sort_outputs(&mut spent);
        let undo = bincode::serialize(&(block_hash, spent))?;
        w.open_table(BLOCK_UNDO_TABLE)?
            .insert(height, undo.as_slice())?;
        Ok(())
    }

    /// Remove every row [`Self::write_block_rows`] wrote for `block`.
    fn delete_block_rows(w: &redb::WriteTransaction, block: &Block) -> Result<()> {
        let height = block.header.height;
        w.open_table(BLOCKS_TABLE)?.remove(height)?;
        w.open_table(HASH_TO_HEIGHT_TABLE)?
            .remove(&block.header.block_hash())?;
        w.open_table(COINBASE_INDEX_TABLE)?
            .remove(&block.txs[0].txid())?;
        let mut txi = w.open_table(TX_LOCATION_TABLE)?;
        let mut hist = w.open_table(ADDRESS_HISTORY_TABLE)?;
        for tx in &block.txs {
            let txid = tx.txid();
            txi.remove(&txid)?;
            for addr in Self::output_addresses(tx) {
                hist.remove(history_key(&addr, height, &txid).as_slice())?;
            }
        }
        w.open_table(BLOCK_UNDO_TABLE)?.remove(height)?;
        Ok(())
    }

    /// Incremental reorg body for a fork above genesis; the caller holds
    /// `write_lock` and has checked the fork's height and depth bound.
    fn reorg_from_locked(
        &self,
        fork_height: u64,
        tip_height: u64,
        current_work: u128,
        new_blocks: &[Block],
    ) -> Result<bool> {
        ensure!(
            fork_height > 0,
            "incremental reorg needs a fork above genesis"
        );
        // Header context for the fork's first block, then the local branch the
        // fork would replace. Nothing older is read.
        let context_start = fork_height.saturating_sub(HEADER_CONTEXT_WINDOW as u64);
        let mut prior: Vec<BlockHeader> = self
            .read_blocks(context_start, fork_height - 1)?
            .into_iter()
            .map(|b| b.header)
            .collect();
        let mut prev = prior
            .last()
            .map(BlockHeader::block_hash)
            .ok_or_else(|| anyhow::anyhow!("local block {} is missing", fork_height - 1))?;
        ensure!(
            new_blocks[0].header.prev_hash == prev,
            "fork does not connect to the local block at height {}",
            fork_height - 1
        );
        for (j, blk) in new_blocks.iter().enumerate() {
            ensure!(
                blk.header.height == fork_height + j as u64,
                "non-contiguous reorg height"
            );
            ensure!(blk.header.prev_hash == prev, "broken prev_hash in reorg");
            prev = blk.header.block_hash();
        }
        let disconnected = if fork_height <= tip_height {
            self.read_blocks(fork_height, tip_height)?
        } else {
            Vec::new()
        };

        // Work: the tip's total minus the branch being replaced, plus the fork.
        // Checked throughout; a total below its own branch means the stored
        // work has diverged, and the reorg refuses rather than guesses.
        let branch_work = |blocks: &[Block]| {
            blocks
                .iter()
                .try_fold(0u128, |acc, b| acc.checked_add(block_work(&b.header)))
        };
        let old_branch = branch_work(&disconnected)
            .ok_or_else(|| anyhow::anyhow!("local branch work overflows u128"))?;
        let new_work = current_work
            .checked_sub(old_branch)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "total work accounting diverged: tip work {current_work} is below the {} blocks above the fork",
                    disconnected.len()
                )
            })?
            .checked_add(
                branch_work(new_blocks)
                    .ok_or_else(|| anyhow::anyhow!("fork work overflows u128"))?,
            )
            .ok_or_else(|| anyhow::anyhow!("fork work overflows u128"))?;
        if new_work <= current_work {
            return Ok(false);
        }

        // The cached set is mutated in place: rolled back to the fork parent,
        // then advanced through the fork. Any error drops it, as in
        // `commit_block`, so the next commit reloads it from the untouched disk.
        let mut cache = self.utxos();
        let Some(set) = cache.as_mut() else {
            anyhow::bail!("UTXO set is unavailable");
        };
        let result = self
            .stage_reorg(set, fork_height, &disconnected, new_blocks, &mut prior)
            .and_then(|delta| self.persist_reorg(&disconnected, new_blocks, set, &delta, new_work));
        if result.is_err() {
            *cache = None;
        }
        result.map(|()| true)
    }

    /// Roll `set` back over `disconnected` (newest first), then validate and
    /// apply `new_blocks` with the same rules as `commit_block`. Returns what
    /// changed, for [`Self::persist_reorg`].
    fn stage_reorg(
        &self,
        set: &mut UtxoSet,
        fork_height: u64,
        disconnected: &[Block],
        new_blocks: &[Block],
        prior: &mut Vec<BlockHeader>,
    ) -> Result<ReorgDelta> {
        let mut delta = ReorgDelta::default();

        for blk in disconnected.iter().rev() {
            let height = blk.header.height;
            let spent = match self.stored_undo(height, &blk.header.block_hash())? {
                Some(spent) => spent,
                None => self.rebuild_undo(blk)?,
            };
            // The undo data must name exactly the outputs the block spent from
            // before it; anything else would restore the wrong coins.
            let mut expected = external_inputs(blk);
            expected.sort_by_key(|op| (op.txid, op.vout));
            let mut named: Vec<OutPoint> = spent.iter().map(|(op, _)| *op).collect();
            named.sort_by_key(|op| (op.txid, op.vout));
            ensure!(
                named == expected,
                "undo data for block #{height} does not match its inputs"
            );
            let spent_in_block: HashSet<OutPoint> = blk
                .txs
                .iter()
                .flat_map(|tx| tx.inputs.iter().map(|i| i.prev_out))
                .collect();
            for tx in blk.txs.iter().rev() {
                let txid = tx.txid();
                for vout in 0..tx.outputs.len() {
                    let op = OutPoint {
                        txid,
                        vout: vout as u32,
                    };
                    delta.touch(set, op);
                    if set.entries.remove(&op).is_none() {
                        ensure!(
                            spent_in_block.contains(&op),
                            "rollback of block #{height}: output {vout} of a block tx is missing from the UTXO set"
                        );
                    }
                }
            }
            for (op, out) in spent {
                delta.touch(set, op);
                ensure!(
                    set.entries.insert(op, out).is_none(),
                    "rollback of block #{height}: a restored output is already unspent"
                );
            }
        }

        let verify_claims = self.full_verification_enabled()?;
        for (j, blk) in new_blocks.iter().enumerate() {
            let height = blk.header.height;
            let at = |e: anyhow::Error| anyhow::anyhow!("reorg block at height {height}: {e}");
            check_block_body(blk).map_err(at)?;
            self.ensure_coinbase_bond(blk).map_err(at)?;
            let context = &prior[prior.len().saturating_sub(HEADER_CONTEXT_WINDOW)..];
            self.check_header(&blk.header, context).map_err(at)?;
            let on_fork = &new_blocks[..=j];
            let verified_job_challenges = self
                .validate_job_txs(
                    blk,
                    set,
                    |txid| self.lookup_tx_on_fork(on_fork, fork_height, txid),
                    verify_claims,
                )
                .map_err(at)?;
            // A challenged block is either below the fork (shared, so read
            // from the store) or an earlier fork block, never this one or later:
            // the same heights `commit_block` could see.
            let verified_challenges = prove_block_challenges(blk, |target| {
                if target < fork_height {
                    Ok(self.get_block(target)?.map(|b| b.header))
                } else if target < height {
                    Ok(new_blocks
                        .get((target - fork_height) as usize)
                        .map(|b| b.header.clone()))
                } else {
                    Ok(None)
                }
            })
            .map_err(at)?;
            let spent = spent_before_apply(set, blk);
            for tx in &blk.txs {
                for input in &tx.inputs {
                    delta.touch(set, input.prev_out);
                }
                let txid = tx.txid();
                for vout in 0..tx.outputs.len() {
                    delta.touch(
                        set,
                        OutPoint {
                            txid,
                            vout: vout as u32,
                        },
                    );
                }
            }
            apply_block_txs(
                set,
                blk,
                block_reward(height),
                &verified_challenges,
                &verified_job_challenges,
            )
            .map_err(at)?;
            prior.push(blk.header.clone());
            delta.fork_spent.push(spent);
        }
        Ok(delta)
    }

    /// Job-tx lookup for a fork block: the fork blocks up to and including it,
    /// then the shared chain below the fork. A transaction that only exists in
    /// the local branch being replaced is not on this chain.
    fn lookup_tx_on_fork(
        &self,
        on_fork: &[Block],
        fork_height: u64,
        txid: &Hash,
    ) -> Option<Transaction> {
        on_fork
            .iter()
            .flat_map(|b| b.txs.iter())
            .find(|tx| tx.txid() == *txid)
            .cloned()
            .or_else(|| match self.get_transaction(txid) {
                Ok(Some((height, tx))) if height < fork_height => Some(tx),
                _ => None,
            })
    }

    /// Write a staged reorg in one transaction: drop the replaced branch's
    /// rows, add the fork's, apply the net UTXO change and move the tip. If
    /// anything fails nothing is committed and the old chain stays intact.
    fn persist_reorg(
        &self,
        disconnected: &[Block],
        new_blocks: &[Block],
        set: &UtxoSet,
        delta: &ReorgDelta,
        new_work: u128,
    ) -> Result<()> {
        // Net UTXO change: each touched outpoint's state before the reorg
        // against its state now.
        let mut removed: Vec<(OutPoint, &TxOutput)> = Vec::new();
        let mut added: Vec<(OutPoint, &TxOutput)> = Vec::new();
        for (op, before) in &delta.touched {
            match (before, set.entries.get(op)) {
                (Some(old), Some(new)) if old == new => {}
                (old, new) => {
                    if let Some(old) = old {
                        removed.push((*op, old));
                    }
                    if let Some(new) = new {
                        added.push((*op, new));
                    }
                }
            }
        }
        let sum = |outs: &[(OutPoint, &TxOutput)]| {
            outs.iter()
                .try_fold(0u64, |acc, (_, o)| acc.checked_add(o.amount))
                .ok_or_else(|| anyhow::anyhow!("reorg output amounts overflow u64"))
        };
        let (removed_sum, added_sum) = (sum(&removed)?, sum(&added)?);
        let (old_supply, old_count) = self.utxo_totals()?;
        let new_supply = old_supply
            .checked_add(added_sum)
            .and_then(|s| s.checked_sub(removed_sum))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "supply accounting diverged in reorg: {old_supply} + {added_sum} - {removed_sum}"
                )
            })?;
        let new_count = old_count
            .checked_add(added.len() as u64)
            .and_then(|c| c.checked_sub(removed.len() as u64))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "utxo count accounting diverged in reorg: {old_count} + {} - {}",
                    added.len(),
                    removed.len()
                )
            })?;

        let tip = new_blocks
            .last()
            .ok_or_else(|| anyhow::anyhow!("cannot reorg to empty fork"))?;
        let w = self.db.begin_write()?;
        {
            for blk in disconnected {
                Self::delete_block_rows(&w, blk)?;
            }
            for (blk, spent) in new_blocks.iter().zip(&delta.fork_spent) {
                Self::write_block_rows(&w, blk, &bincode::serialize(blk)?, spent)?;
            }

            let mut utxo_tbl = w.open_table(UTXOS_TABLE)?;
            let mut by_addr = w.open_table(UTXO_BY_ADDRESS_TABLE)?;
            for (op, out) in &removed {
                utxo_tbl.remove(bincode::serialize(op)?.as_slice())?;
                if let Some(addr) = Self::lock_address(&out.lock) {
                    by_addr.remove(Self::utxo_addr_key(&addr, op).as_slice())?;
                }
            }
            for (op, out) in &added {
                let v = bincode::serialize(out)?;
                utxo_tbl.insert(bincode::serialize(op)?.as_slice(), v.as_slice())?;
                if let Some(addr) = Self::lock_address(&out.lock) {
                    by_addr.insert(
                        Self::utxo_addr_key(&addr, op).as_slice(),
                        &out.amount.to_le_bytes(),
                    )?;
                }
            }

            let mut meta = w.open_table(META_TABLE)?;
            meta.insert(META_TIP_HEIGHT, tip.header.height.to_le_bytes().as_slice())?;
            meta.insert(META_TIP_HASH, tip.header.block_hash().as_slice())?;
            meta.insert(META_TOTAL_WORK, new_work.to_le_bytes().as_slice())?;
            meta.insert(META_SUPPLY, new_supply.to_le_bytes().as_slice())?;
            meta.insert(META_UTXO_COUNT, new_count.to_le_bytes().as_slice())?;
        }
        w.commit()?;
        Ok(())
    }

    /// From-genesis reorg body; the caller holds `write_lock`. Validates every
    /// block of `blocks` (which starts at height 0) and rebuilds all tables.
    fn reorg_locked(&self, blocks: &[Block]) -> Result<bool> {
        // The reorg rewrites the UTXO table wholesale, so the cached set is stale
        // from this point regardless of whether the reorg succeeds.
        self.invalidate_utxos();
        ensure!(!blocks.is_empty(), "cannot reorg to empty chain");
        if let Some(stored_genesis) = self.get_block(0)? {
            ensure!(
                blocks[0].header.block_hash() == stored_genesis.header.block_hash(),
                "reorg genesis mismatch: refusing a fabricated chain"
            );
        }
        let new_work: u128 = blocks
            .iter()
            .try_fold(0u128, |acc, b| acc.checked_add(block_work(&b.header)))
            .ok_or_else(|| anyhow::anyhow!("fork work overflows u128"))?;

        if let Some((_, _, current_work)) = self.tip()? {
            if new_work <= current_work {
                return Ok(false);
            }
        }

        let mut utxos = UtxoSet::for_chain(
            blocks
                .first()
                .map(|genesis| genesis.header.block_hash())
                .unwrap_or_default(),
        );
        let mut prev = [0u8; 32];
        let mut headers: Vec<BlockHeader> = Vec::new();
        // Undo data for every block, written with the rebuilt chain.
        let mut undo: Vec<SpentOutputs> = Vec::with_capacity(blocks.len());
        for (i, blk) in blocks.iter().enumerate() {
            ensure!(blk.header.height == i as u64, "non-contiguous reorg height");
            ensure!(blk.header.prev_hash == prev, "broken prev_hash in reorg");
            check_block_body(blk).map_err(|e| anyhow::anyhow!("reorg block at height {i}: {e}"))?;
            self.ensure_coinbase_bond(blk)?;
            if i > 0 {
                self.check_header(&blk.header, &headers)
                    .map_err(|e| anyhow::anyhow!("reorg block at height {i}: {e}"))?;
            }
            let verified_job_challenges = self.validate_job_txs(
                blk,
                &utxos,
                |txid| {
                    blocks
                        .iter()
                        .take(i + 1)
                        .flat_map(|b| b.txs.iter())
                        .find(|tx| tx.txid() == *txid)
                        .cloned()
                        .or_else(|| self.get_transaction(txid).ok().flatten().map(|(_, tx)| tx))
                },
                self.full_verification_enabled()?,
            )?;
            // Only earlier blocks can be challenged, as in `commit_block`.
            let verified_challenges = prove_block_challenges(blk, |target| {
                Ok(blocks
                    .get(target as usize)
                    .filter(|_| target < i as u64)
                    .map(|b| b.header.clone()))
            })?;
            headers.push(blk.header.clone());
            undo.push(spent_before_apply(&utxos, blk));
            apply_block_txs(
                &mut utxos,
                blk,
                block_reward(blk.header.height),
                &verified_challenges,
                &verified_job_challenges,
            )?;
            prev = blk.header.block_hash();
        }

        let tip_blk = blocks.last().unwrap();
        let tip_hash = tip_blk.header.block_hash();

        let w = self.db.begin_write()?;
        {
            clear_u64_table(&mut w.open_table(BLOCKS_TABLE)?)?;
            clear_hash_table(&mut w.open_table(HASH_TO_HEIGHT_TABLE)?)?;
            clear_hash_table(&mut w.open_table(COINBASE_INDEX_TABLE)?)?;
            clear_hash_table(&mut w.open_table(TX_LOCATION_TABLE)?)?;
            clear_history_table(&mut w.open_table(ADDRESS_HISTORY_TABLE)?)?;
            clear_u64_table(&mut w.open_table(BLOCK_UNDO_TABLE)?)?;

            for (blk, spent) in blocks.iter().zip(&undo) {
                Self::write_block_rows(&w, blk, &bincode::serialize(blk)?, spent)?;
            }

            let mut utxo_tbl = w.open_table(UTXOS_TABLE)?;
            clear_table(&mut utxo_tbl)?;
            let mut by_addr_tbl = w.open_table(UTXO_BY_ADDRESS_TABLE)?;
            clear_amount_table(&mut by_addr_tbl)?;
            for (op, out) in &utxos.entries {
                let k = bincode::serialize(op)?;
                let v = bincode::serialize(out)?;
                utxo_tbl.insert(k.as_slice(), v.as_slice())?;
                if let Some(addr) = Self::lock_address(&out.lock) {
                    by_addr_tbl.insert(
                        Self::utxo_addr_key(&addr, op).as_slice(),
                        &out.amount.to_le_bytes(),
                    )?;
                }
            }
            let supply: u64 = utxos
                .entries
                .values()
                .try_fold(0u64, |acc, o| acc.checked_add(o.amount))
                .ok_or_else(|| anyhow::anyhow!("supply overflows u64 after reorg"))?;
            let count = utxos.entries.len() as u64;

            let mut meta = w.open_table(META_TABLE)?;
            meta.insert(
                META_TIP_HEIGHT,
                tip_blk.header.height.to_le_bytes().as_slice(),
            )?;
            meta.insert(META_TIP_HASH, tip_hash.as_slice())?;
            meta.insert(META_TOTAL_WORK, new_work.to_le_bytes().as_slice())?;
            meta.insert(META_SUPPLY, supply.to_le_bytes().as_slice())?;
            meta.insert(META_UTXO_COUNT, count.to_le_bytes().as_slice())?;
        }
        w.commit()?;
        Ok(true)
    }
}

/// Headers of context a block needs: the LWMA window plus its parent, which
/// also covers the median-time-past window.
const HEADER_CONTEXT_WINDOW: usize = if consensus::LWMA_WINDOW + 1 > MEDIAN_TIME_PAST_WINDOW {
    consensus::LWMA_WINDOW + 1
} else {
    MEDIAN_TIME_PAST_WINDOW
};

/// Outputs a block spent that existed before it, as `(outpoint, output)`.
type SpentOutputs = Vec<(OutPoint, TxOutput)>;

/// What a staged reorg changed: every touched outpoint's state before the
/// reorg (`None` = absent), and each fork block's spent outputs (undo data).
#[derive(Default)]
struct ReorgDelta {
    touched: HashMap<OutPoint, Option<TxOutput>>,
    fork_spent: Vec<SpentOutputs>,
}

impl ReorgDelta {
    /// Remember `op`'s state before its first change.
    fn touch(&mut self, set: &UtxoSet, op: OutPoint) {
        self.touched
            .entry(op)
            .or_insert_with(|| set.entries.get(&op).cloned());
    }
}

/// Pre-existing outputs `block` spends, read from `utxos` before the block is
/// applied. Outputs created and spent inside the block are not included.
fn spent_before_apply(utxos: &UtxoSet, block: &Block) -> SpentOutputs {
    let mut spent: HashMap<OutPoint, TxOutput> = HashMap::new();
    for input in block.txs.iter().flat_map(|tx| tx.inputs.iter()) {
        if let Some(out) = utxos.entries.get(&input.prev_out) {
            spent.entry(input.prev_out).or_insert_with(|| out.clone());
        }
    }
    let mut spent: SpentOutputs = spent.into_iter().collect();
    sort_outputs(&mut spent);
    spent
}

/// Distinct outpoints `block` spends that no transaction of the block created.
fn external_inputs(block: &Block) -> Vec<OutPoint> {
    let own: HashSet<Hash> = block.txs.iter().map(Transaction::txid).collect();
    let mut seen = HashSet::new();
    block
        .txs
        .iter()
        .flat_map(|tx| tx.inputs.iter().map(|i| i.prev_out))
        .filter(|op| !own.contains(&op.txid) && seen.insert(*op))
        .collect()
}

/// Deterministic order for stored undo data.
fn sort_outputs(outputs: &mut [(OutPoint, TxOutput)]) {
    outputs.sort_by_key(|(op, _)| (op.txid, op.vout));
}

/// `address || height_be || txid`, the address-history key.
fn history_key(addr: &Hash, height: u64, txid: &Hash) -> Vec<u8> {
    let mut key = Vec::with_capacity(72);
    key.extend_from_slice(addr);
    key.extend_from_slice(&height.to_be_bytes());
    key.extend_from_slice(txid);
    key
}

/// Prove every `BlockChallenge` in `block`: the challenged header (from
/// `header_at`, which returns `None` for a height the block cannot see) must
/// carry a forged commitment. Returns the proved challenge txids.
fn prove_block_challenges<F>(block: &Block, header_at: F) -> Result<HashSet<Hash>>
where
    F: Fn(u64) -> Result<Option<BlockHeader>>,
{
    let mut verified = HashSet::new();
    let mut forged_by_height: HashMap<u64, bool> = HashMap::new();
    for tx in &block.txs {
        if let TxKind::BlockChallenge { block_height } = tx.kind {
            let forged = match forged_by_height.get(&block_height) {
                Some(v) => *v,
                None => {
                    let target = header_at(block_height)?.ok_or_else(|| {
                        anyhow::anyhow!("block challenge references unknown height {block_height}")
                    })?;
                    let v = consensus::commitment_is_forged(&target)?;
                    forged_by_height.insert(block_height, v);
                    v
                }
            };
            ensure!(
                forged,
                "block challenge at height {block_height} is invalid: commitment is correct"
            );
            verified.insert(tx.txid());
        }
    }
    Ok(verified)
}

/// Context-free block rules: merkle root, size and count limits, no duplicate
/// transactions, exactly one leading coinbase that mints no covenant outputs,
/// and the per-block job limits. Shared by `commit_block` and reorg replay;
/// the reorg path once carried its own copy that lacked the duplicate and
/// covenant rules, so a fork could be accepted that block-by-block sync rejects.
fn check_block_body(block: &Block) -> Result<()> {
    ensure!(
        block.header.merkle_root == compute_merkle_root(&block.txs),
        "merkle_root mismatch"
    );
    ensure!(
        block_size_bytes(block) <= MAX_BLOCK_BYTES,
        "block exceeds {MAX_BLOCK_BYTES} consensus bytes"
    );
    ensure!(
        block.txs.len() <= MAX_TXS_PER_BLOCK,
        "block contains {} txs, max {MAX_TXS_PER_BLOCK}",
        block.txs.len()
    );
    // The merkle tree pairs an odd last leaf with itself, so [A,B,C] and
    // [A,B,C,C] share a root and therefore a block hash (CVE-2012-2459
    // class). Reject duplicates outright instead of relying on the fact that
    // a repeated tx cannot be applied twice.
    let mut seen = HashSet::with_capacity(block.txs.len());
    for tx in &block.txs {
        ensure!(
            seen.insert(tx.txid()),
            "block contains a duplicate transaction"
        );
    }
    ensure!(
        matches!(
            block.txs.first().map(|tx| &tx.kind),
            Some(TxKind::Coinbase { .. })
        ),
        "block must start with a coinbase"
    );
    // A coinbase has no inputs, so it cannot prove a claim or fund an escrow.
    // Minting covenant outputs here would break the invariant that a
    // ChallengeLocked output implies a proved claim.
    if let Some(coinbase) = block.txs.first() {
        ensure!(
            !coinbase.outputs.iter().any(|out| matches!(
                out.lock,
                OutputLock::ChallengeLocked { .. } | OutputLock::JobEscrow { .. }
            )),
            "coinbase cannot create covenant outputs without a funding transaction"
        );
    }
    ensure!(
        !block
            .txs
            .iter()
            .skip(1)
            .any(|tx| matches!(tx.kind, TxKind::Coinbase { .. })),
        "only the first transaction may be a coinbase"
    );
    let job_txs = block
        .txs
        .iter()
        .filter(|tx| {
            matches!(
                tx.kind,
                TxKind::JobEscrow
                    | TxKind::JobClaim { .. }
                    | TxKind::JobRefund
                    | TxKind::Challenge { .. }
                    | TxKind::BlockChallenge { .. }
            )
        })
        .count();
    ensure!(
        job_txs <= MAX_JOB_TXS_PER_BLOCK,
        "block contains {job_txs} job txs, max {MAX_JOB_TXS_PER_BLOCK}"
    );
    // DoS ceiling on paid-job MACs re-executed per block. Claims execute their
    // payload and challenges re-execute the challenged claim's payload, so both
    // count; counting only claims let a block carry 100 challenges against one
    // claim for the price of one.
    let job_macs_total: u64 = block
        .txs
        .iter()
        .filter_map(|tx| match &tx.kind {
            TxKind::JobClaim { payload, .. } => Some(job_macs(payload)),
            TxKind::Challenge { .. } => Some(consensus::MAX_JOB_MACS_PER_CLAIM),
            _ => None,
        })
        .fold(0u64, |acc, m| acc.saturating_add(m));
    ensure!(
        job_macs_total <= MAX_JOB_MACS_PER_BLOCK,
        "block requires {job_macs_total} job MACs, max {MAX_JOB_MACS_PER_BLOCK}"
    );
    Ok(())
}

/// Prove a `JobClaim` against the escrow it spends in `utxos`: the payload must
/// match the escrow's model/input hashes and its CPU re-execution must reproduce
/// the claimed output and every layer commitment.
///
/// Consensus requires the escrow to exist *before* the claiming block, so
/// callers outside block validation (mempool, block templates) must pass the
/// confirmed chain UTXO set, not a mempool overlay.
pub fn verify_job_claim(claim: &Transaction, utxos: &UtxoSet) -> Result<()> {
    let TxKind::JobClaim {
        output_hash,
        layer_roots,
        payload,
    } = &claim.kind
    else {
        anyhow::bail!("not a job claim");
    };
    ensure!(
        claim.inputs.len() == 1,
        "job claim must spend exactly one escrow"
    );
    let escrow = utxos
        .entries
        .get(&claim.inputs[0].prev_out)
        .ok_or_else(|| anyhow::anyhow!("job claim references a missing escrow"))?;
    let OutputLock::JobEscrow {
        model_hash,
        input_hash,
        ..
    } = &escrow.lock
    else {
        anyhow::bail!("job claim input is not a JobEscrow");
    };
    ensure!(
        payload.model_hash() == *model_hash,
        "job claim payload model hash does not match escrow"
    );
    ensure!(
        payload.input_hash() == *input_hash,
        "job claim payload input hash does not match escrow"
    );
    let execution = execute_compute_job_cpu(payload)?;
    ensure!(
        execution.output_hash == *output_hash,
        "job claim output hash does not match re-execution"
    );
    ensure!(
        execution.layer_roots == *layer_roots,
        "job claim layer commitments do not match re-execution"
    );
    Ok(())
}

/// Sum the amounts of a set of outputs, failing instead of saturating: a value
/// that does not fit means the block (or the index) is already wrong.
fn sum_output_amounts(outputs: &[(OutPoint, TxOutput)]) -> Result<u64> {
    outputs.iter().try_fold(0u64, |acc, (_, out)| {
        acc.checked_add(out.amount)
            .ok_or_else(|| anyhow::anyhow!("block output amounts overflow u64"))
    })
}

fn apply_block_txs(
    utxos: &mut UtxoSet,
    block: &Block,
    reward: u64,
    verified_challenges: &HashSet<Hash>,
    verified_job_challenges: &HashSet<Hash>,
) -> Result<()> {
    ensure!(!block.txs.is_empty(), "block must contain coinbase tx");
    ensure!(
        matches!(block.txs[0].kind, TxKind::Coinbase { .. }),
        "block must start with a coinbase"
    );
    let mut fees = 0u64;
    for tx in block.txs.iter().skip(1) {
        // The two sets hold the challenges this block's validation actually
        // re-executed, so the proof travels as one typed value.
        let fraud = if verified_challenges.contains(&tx.txid()) {
            FraudVerified::block()
        } else if verified_job_challenges.contains(&tx.txid()) {
            FraudVerified::job()
        } else {
            FraudVerified::none()
        };
        let outcome = utxos.apply_tx_with_fraud(tx, block.header.height, 0, fraud)?;
        fees = fees
            .checked_add(outcome.fee)
            .ok_or_else(|| anyhow::anyhow!("block fee overflow"))?;
    }
    let max_coinbase = reward
        .checked_add(fees)
        .ok_or_else(|| anyhow::anyhow!("coinbase allowance overflow"))?;
    utxos.apply_tx(&block.txs[0], block.header.height, max_coinbase)?;
    Ok(())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn clear_table(tbl: &mut redb::Table<&[u8], &[u8]>) -> Result<()> {
    let keys: Vec<Vec<u8>> = tbl
        .iter()?
        .map(|e| e.map(|(k, _)| k.value().to_vec()))
        .collect::<std::result::Result<_, _>>()?;
    for k in keys {
        tbl.remove(k.as_slice())?;
    }
    Ok(())
}

fn clear_u64_table(tbl: &mut redb::Table<u64, &[u8]>) -> Result<()> {
    let keys: Vec<u64> = tbl
        .iter()?
        .map(|e| e.map(|(k, _)| k.value()))
        .collect::<std::result::Result<_, _>>()?;
    for k in keys {
        tbl.remove(k)?;
    }
    Ok(())
}

fn clear_hash_table(tbl: &mut redb::Table<&[u8; 32], u64>) -> Result<()> {
    let keys: Vec<[u8; 32]> = tbl
        .iter()?
        .map(|e| e.map(|(k, _)| *k.value()))
        .collect::<std::result::Result<_, _>>()?;
    for k in keys {
        tbl.remove(&k)?;
    }
    Ok(())
}

fn clear_amount_table(tbl: &mut redb::Table<&[u8], &[u8; 8]>) -> Result<()> {
    let keys: Vec<Vec<u8>> = tbl
        .iter()?
        .map(|e| e.map(|(k, _)| k.value().to_vec()))
        .collect::<std::result::Result<_, _>>()?;
    for k in keys {
        tbl.remove(k.as_slice())?;
    }
    Ok(())
}

fn clear_history_table(tbl: &mut redb::Table<&[u8], &[u8; 32]>) -> Result<()> {
    let keys: Vec<Vec<u8>> = tbl
        .iter()?
        .map(|e| e.map(|(k, _)| k.value().to_vec()))
        .collect::<std::result::Result<_, _>>()?;
    for k in keys {
        tbl.remove(k.as_slice())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use consensus::{
        compute_spot_check_dot, compute_work_hash, derive_spot_check_indices, generate_matrices,
        hash_i32_output, BlockHeader, PouwCertificate, PouwMode, SpotCheck, SPOT_CHECK_COUNT,
    };
    use utxo::{OutputLock, SigningKey, Transaction, TxInput, TxKind, TxOutput, CHALLENGE_WINDOW};

    #[test]
    fn test_indexed_balances_match_full_scan() {
        let path =
            std::env::temp_dir().join(format!("pearlite_bal_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        let key = SigningKey::generate();
        let addr_a = key.address();
        let addr_b = [0xccu8; 32];
        let easy = [0xffu8; 32];

        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, addr_a);
        store.commit_block(&genesis).unwrap();
        let target1 = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let funding = build_block_to(
            1,
            genesis.header.block_hash(),
            target1,
            1_700_000_001,
            addr_a,
        );
        store.commit_block(&funding).unwrap();

        let mut transfer = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: funding.txs[0].txid(),
                    vout: 0,
                },
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 2_000,
                lock: OutputLock::PqcHash(addr_b),
            }],
        };
        transfer.sign_all(
            &key,
            &store
                .load_utxo_set()
                .unwrap()
                .spent_outputs(&transfer)
                .unwrap(),
            &store.chain_id().unwrap(),
        );
        let target2 = retarget_difficulty_target(&store.recent_headers(11).unwrap(), 60);
        let b2 = build_block_with_txs(
            2,
            funding.header.block_hash(),
            target2,
            1_700_000_002,
            vec![transfer],
        );
        store.commit_block(&b2).unwrap();

        // Indexed lookups must equal a full scan of the UTXO set.
        let full = store.load_utxo_set().unwrap();
        assert_eq!(store.balance_of(&addr_a).unwrap(), full.balance_of(&addr_a));
        assert_eq!(store.balance_of(&addr_b).unwrap(), full.balance_of(&addr_b));

        let indexed = store.address_utxos(&addr_b).unwrap();
        assert_eq!(indexed.len(), 1);
        assert_eq!(indexed[0].1.amount, 2_000);
        assert_eq!(
            indexed.len(),
            full.entries
                .values()
                .filter(|o| matches!(&o.lock, OutputLock::PqcHash(h) if *h == addr_b))
                .count()
        );

        // Incremental totals must match the full UTXO set.
        let (supply, count) = store.utxo_totals().unwrap();
        assert_eq!(supply, full.entries.values().map(|o| o.amount).sum::<u64>());
        assert_eq!(count, full.entries.len() as u64);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_explorer_index_tracks_txs_and_addresses() {
        let path =
            std::env::temp_dir().join(format!("pearlite_index_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        let key = SigningKey::generate();
        let addr_a = key.address();
        let addr_b = [0xbbu8; 32];
        let easy = [0xffu8; 32];

        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, addr_a);
        store.commit_block(&genesis).unwrap();
        let genesis_txid = genesis.txs[0].txid();
        let target1 = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let funding = build_block_to(
            1,
            genesis.header.block_hash(),
            target1,
            1_700_000_001,
            addr_a,
        );
        store.commit_block(&funding).unwrap();
        let funding_txid = funding.txs[0].txid();

        // A transfer from A to B in block 2.
        let mut transfer = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: funding_txid,
                    vout: 0,
                },
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 1_000,
                lock: OutputLock::PqcHash(addr_b),
            }],
        };
        transfer.sign_all(
            &key,
            &store
                .load_utxo_set()
                .unwrap()
                .spent_outputs(&transfer)
                .unwrap(),
            &store.chain_id().unwrap(),
        );
        let transfer_txid = transfer.txid();

        let target2 = retarget_difficulty_target(&store.recent_headers(11).unwrap(), 60);
        let b2 = build_block_with_txs(
            2,
            funding.header.block_hash(),
            target2,
            1_700_000_002,
            vec![transfer],
        );
        store.commit_block(&b2).unwrap();

        // txid -> height for every transaction.
        assert_eq!(store.tx_height(&genesis_txid).unwrap(), Some(0));
        assert_eq!(store.tx_height(&funding_txid).unwrap(), Some(1));
        assert_eq!(store.tx_height(&transfer_txid).unwrap(), Some(2));
        let (h, tx) = store.get_transaction(&transfer_txid).unwrap().unwrap();
        assert_eq!(h, 2);
        assert_eq!(tx.txid(), transfer_txid);

        // Address history: A is credited at heights 0 and 1, B at height 2.
        let hist_a = store.address_history(&addr_a, None, 100).unwrap();
        assert!(hist_a.iter().any(|(h, t)| *h == 0 && *t == genesis_txid));
        assert!(hist_a.iter().any(|(h, t)| *h == 1 && *t == funding_txid));
        let hist_b = store.address_history(&addr_b, None, 100).unwrap();
        assert!(hist_b.iter().any(|(h, t)| *h == 2 && *t == transfer_txid));

        // Newest first, and paging continues after the cursor without gaps.
        assert!(hist_a.windows(2).all(|w| w[0].0 >= w[1].0));
        let first = store.address_history(&addr_a, None, 1).unwrap();
        assert_eq!(first.len(), 1);
        let rest = store.address_history(&addr_a, Some(first[0]), 100).unwrap();
        let mut paged = first.clone();
        paged.extend(rest);
        assert_eq!(paged, hist_a);

        // Unrelated address has no history.
        assert!(store
            .address_history(&[0x77u8; 32], None, 100)
            .unwrap()
            .is_empty());

        let _ = std::fs::remove_file(&path);
    }

    /// A from-genesis replacement must respect the reorg depth bound. It used to
    /// return before the check, letting a peer force a full rebuild from height 0.
    #[test]
    fn test_from_genesis_reorg_respects_the_depth_cap() {
        let dir = std::env::temp_dir().join(format!(
            "pearlite_reorg_cap_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ChainStore::open(dir.join("chain.redb")).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        // A chain longer than the reorg bound, built on the real rules.
        let genesis = build_block(0, [0u8; 32], [0xffu8; 32], 1_700_000_000);
        store.commit_block(&genesis).unwrap();
        let mut prev_hash = genesis.header.block_hash();
        let mut prev_header = genesis.header.clone();
        for height in 1..=(consensus::MAX_REORG_DEPTH + 2) {
            let target = retarget_difficulty_target(std::slice::from_ref(&prev_header), 60);
            let block = build_block_to(
                height,
                prev_hash,
                target,
                1_700_000_000 + height * 60,
                [0x71u8; 32],
            );
            store.commit_block(&block).unwrap();
            prev_hash = block.header.block_hash();
            prev_header = block.header;
        }

        // A from-genesis replacement is refused for the depth it would replay.
        let mut fake = genesis.clone();
        fake.header.timestamp += 1;
        let err = store.try_reorg_from(0, &[fake]).unwrap_err().to_string();
        assert!(
            err.contains("max reorg depth"),
            "expected a depth rejection, got: {err}"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Block commit must not reload the whole UTXO set: the set is cached and
    /// mutated in place, so committing N blocks costs a bounded number of loads
    /// no matter how long the chain is.
    #[test]
    fn test_chain_id_is_an_error_before_genesis() {
        let path =
            std::env::temp_dir().join(format!("pearlite_chain_id_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        assert!(store.chain_id().is_err());
        // The pre-genesis UTXO set still loads (genesis is applied to it).
        assert!(store.load_utxo_set().unwrap().entries.is_empty());
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_open_existing_refuses_a_missing_database() {
        let dir =
            std::env::temp_dir().join(format!("pearlite_open_existing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("chain.redb");
        assert!(ChainStore::open_existing(&path).is_err());
        assert!(!path.exists(), "a refused open must not create the file");
        drop(ChainStore::open(&path).unwrap());
        assert!(ChainStore::open_existing(&path).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_block_commit_reuses_the_cached_utxo_set() {
        // Unique name: a previous failed run can leave the file locked.
        let path = std::env::temp_dir().join(format!(
            "pearlite_utxo_cache_{}_{}.redb",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        let addr = [0x61u8; 32];
        let genesis = build_block(0, [0u8; 32], [0xffu8; 32], 1_700_000_000);
        store.commit_block(&genesis).unwrap();
        let loads_after_genesis = store.utxo_loads.load(std::sync::atomic::Ordering::Relaxed);

        // Commit a run of blocks.
        let mut prev_hash = genesis.header.block_hash();
        let mut prev_header = genesis.header.clone();
        for height in 1..=12u64 {
            let target = retarget_difficulty_target(std::slice::from_ref(&prev_header), 60);
            let block =
                build_block_to(height, prev_hash, target, 1_700_000_000 + height * 60, addr);
            store.commit_block(&block).unwrap();
            prev_hash = block.header.block_hash();
            prev_header = block.header;
        }

        let loads = store.utxo_loads.load(std::sync::atomic::Ordering::Relaxed);
        // At most one extra load: the cache is first filled while committing
        // genesis, when the chain id is still zero, so the first post-genesis
        // commit reloads once to pick up the real chain id. After that, commits
        // reuse the cache no matter how many blocks or UTXOs there are.
        assert!(
            loads <= loads_after_genesis + 1,
            "committing 12 blocks reloaded the UTXO set {} times",
            loads - loads_after_genesis
        );
        // The cache must agree with the persisted table.
        let cached = store.load_utxo_set().unwrap();
        assert!(cached.balance_of(&addr) > 0);
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_persistent_chain_store_roundtrip() {
        let path = std::env::temp_dir().join(format!("pearlite_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let coinbase = Transaction {
            kind: TxKind::Coinbase { height: 0 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(0),
                lock: OutputLock::PqcHash([1u8; 32]),
            }],
        };
        let genesis = Block {
            header: BlockHeader {
                height: 0,
                prev_hash: [0u8; 32],
                merkle_root: compute_merkle_root(std::slice::from_ref(&coinbase)),
                timestamp: 1_700_000_000,
                difficulty_target: [0xffu8; 32],
                nonce: 0,
                pouw_cert: PouwCertificate {
                    mode: PouwMode::FallbackGemm,
                    matrix_dim: consensus::POUW_MATRIX_DIM,
                    output_commitment: [0u8; 32],
                    spot_checks: vec![],
                    work_hash: [0u8; 32],
                },
            },
            txs: vec![coinbase],
        };

        {
            let store = ChainStore::open(&path).unwrap();
            store.set_coinbase_bond_required(false).unwrap();
            store.commit_block(&genesis).unwrap();
            assert_eq!(store.tip().unwrap().unwrap().0, 0);
        }

        // Reopen from disk and verify persistence. The bond setting is already
        // persisted, and it may not be changed once the chain has blocks.
        let store = ChainStore::open(&path).unwrap();
        assert!(!store.coinbase_bond_required().unwrap());
        let loaded = store.get_block(0).unwrap().unwrap();
        assert_eq!(loaded, genesis);
        assert_eq!(
            store.load_utxo_set().unwrap().balance_of(&[1u8; 32]),
            block_reward(0)
        );

        let _ = std::fs::remove_file(&path);
    }

    /// The coinbase bond is a consensus rule: a production store (bond required,
    /// the default) must refuse a block whose subsidy is not bonded, and the
    /// switch must not be usable to opt out once the chain has blocks.
    #[test]
    fn test_coinbase_bond_cannot_be_waived_on_a_live_chain() {
        let path =
            std::env::temp_dir().join(format!("pearlite_bond_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_target_block_time(60).unwrap();

        let addr = [0x51u8; 32];
        let genesis = build_block(0, [0u8; 32], [0xffu8; 32], 1_700_000_000);
        store.commit_block(&genesis).unwrap();

        // Bootstrap-only: a chain with a tip refuses to drop the rule.
        assert!(
            store.set_coinbase_bond_required(false).is_err(),
            "the bond rule must be immutable once a block exists"
        );

        // An unbonded coinbase (subsidy paid straight to a PqcHash output) is
        // rejected, which is what makes the challenge game enforceable.
        let target = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let block = build_block_to(1, genesis.header.block_hash(), target, 1_700_000_060, addr);
        assert!(block_reward(1) > 0, "the test needs a non-zero subsidy");
        assert!(
            store.commit_block(&block).is_err(),
            "an unbonded coinbase must not be accepted"
        );

        // Bonding the subsidy in an exact-window BlockReward output is accepted.
        // The header commits to the merkle root, so the block is rebuilt and mined
        // again rather than patched in place.
        let bonded = build_block_locked(
            1,
            genesis.header.block_hash(),
            target,
            1_700_000_060,
            OutputLock::BlockReward {
                miner_pubkey_hash: addr,
                unlock_height: 1 + CHALLENGE_WINDOW,
                block_height: 1,
            },
        );
        store
            .commit_block(&bonded)
            .expect("a bonded coinbase is accepted");

        let _ = std::fs::remove_file(&path);
    }

    fn build_block(height: u64, prev_hash: Hash, difficulty_target: Hash, timestamp: u64) -> Block {
        build_block_to(height, prev_hash, difficulty_target, timestamp, [1u8; 32])
    }

    fn build_block_to(
        height: u64,
        prev_hash: Hash,
        difficulty_target: Hash,
        timestamp: u64,
        miner_addr: Hash,
    ) -> Block {
        build_block_locked(
            height,
            prev_hash,
            difficulty_target,
            timestamp,
            OutputLock::PqcHash(miner_addr),
        )
    }

    /// Same as [`build_block_to`], but with an explicit subsidy lock (used to
    /// build a properly bonded coinbase).
    fn build_block_locked(
        height: u64,
        prev_hash: Hash,
        difficulty_target: Hash,
        timestamp: u64,
        lock: OutputLock,
    ) -> Block {
        let coinbase = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height),
                lock,
            }],
        };
        let merkle_root = compute_merkle_root(std::slice::from_ref(&coinbase));
        let dim = consensus::POUW_MATRIX_DIM;

        let mut nonce = 0u64;
        loop {
            let mut header = BlockHeader {
                height,
                prev_hash,
                merkle_root,
                timestamp,
                difficulty_target,
                nonce,
                pouw_cert: PouwCertificate {
                    mode: PouwMode::FallbackGemm,
                    matrix_dim: dim,
                    output_commitment: [0u8; 32],
                    spot_checks: vec![],
                    work_hash: [0u8; 32],
                },
            };
            if height > 0 {
                let seed = header.work_seed();
                let (a, b) = generate_matrices(&seed, dim);
                let n = dim as usize;
                let mut c = vec![0i32; n * n];
                for r in 0..n {
                    for col in 0..n {
                        c[r * n + col] = compute_spot_check_dot(&a, &b, dim, r as u32, col as u32);
                    }
                }
                let commitment = hash_i32_output(&c);
                let work_hash = compute_work_hash(&seed, &commitment);
                if work_hash > difficulty_target {
                    nonce += 1;
                    continue;
                }
                header.pouw_cert.output_commitment = commitment;
                header.pouw_cert.spot_checks =
                    derive_spot_check_indices(&seed, &commitment, dim, SPOT_CHECK_COUNT)
                        .into_iter()
                        .map(|(row, col)| SpotCheck {
                            row,
                            col,
                            value: c[row as usize * n + col as usize],
                        })
                        .collect();
                header.pouw_cert.work_hash = work_hash;
            }
            return Block {
                header,
                txs: vec![coinbase],
            };
        }
    }

    #[test]
    fn test_difficulty_target_is_enforced() {
        let path =
            std::env::temp_dir().join(format!("pearlite_target_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        let mut genesis_target = [0xffu8; 32];
        genesis_target[0] = 0x1f;
        let genesis = build_block(0, [0u8; 32], genesis_target, 1_700_000_000);
        store.commit_block(&genesis).unwrap();

        let expected = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        // An easier-than-required target is rejected even with a valid PoUW certificate.
        let bad = build_block(1, genesis.header.block_hash(), [0xffu8; 32], 1_700_000_001);
        let err = store.commit_block(&bad).unwrap_err().to_string();
        assert!(err.contains("difficulty target"), "unexpected error: {err}");

        // The LWMA-retargeted target is accepted.
        let good = build_block(1, genesis.header.block_hash(), expected, 1_700_000_001);
        store.commit_block(&good).unwrap();
        assert_eq!(store.tip().unwrap().unwrap().0, 1);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_same_block_spend_does_not_leave_a_phantom_utxo() {
        let path = std::env::temp_dir().join(format!(
            "pearlite_same_block_test_{}.redb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_target_block_time(60).unwrap();
        store.set_coinbase_bond_required(false).unwrap();

        let key_a = SigningKey::generate();
        let key_b = SigningKey::generate();
        let addr_a = key_a.address();
        let addr_b = key_b.address();
        let addr_c = [0xc3u8; 32];

        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, addr_a);
        store.commit_block(&genesis).unwrap();
        let t1 = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let funding = build_block_to(1, genesis.header.block_hash(), t1, 1_700_000_060, addr_a);
        store.commit_block(&funding).unwrap();

        let funding_out = OutPoint {
            txid: funding.txs[0].txid(),
            vout: 0,
        };
        let funding_amount = funding.txs[0].outputs[0].amount;
        let mut tx1 = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: funding_out,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: Vec::new(),
            }],
            outputs: vec![TxOutput {
                amount: 1_000,
                lock: OutputLock::PqcHash(addr_b),
            }],
        };
        tx1.sign_all(
            &key_a,
            &store.load_utxo_set().unwrap().spent_outputs(&tx1).unwrap(),
            &store.chain_id().unwrap(),
        );
        let out1 = OutPoint {
            txid: tx1.txid(),
            vout: 0,
        };

        let mut tx2 = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: out1,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: Vec::new(),
            }],
            outputs: vec![TxOutput {
                amount: 900,
                lock: OutputLock::PqcHash(addr_c),
            }],
        };
        // out1 is created by tx1 in the same block.
        tx2.sign_all(
            &key_b,
            &[tx1.outputs[out1.vout as usize].clone()],
            &store.chain_id().unwrap(),
        );

        let target = retarget_difficulty_target(&store.recent_headers(11).unwrap(), 60);
        let block = build_block_with_txs(
            2,
            funding.header.block_hash(),
            target,
            1_700_000_120,
            vec![tx1, tx2],
        );
        store.commit_block(&block).unwrap();

        let utxos = store.load_utxo_set().unwrap();
        assert!(
            !utxos.entries.contains_key(&out1),
            "same-block-spent output must not persist"
        );
        assert_eq!(utxos.balance_of(&addr_b), 0);
        assert_eq!(utxos.balance_of(&addr_c), 900);
        let (supply, count) = store.utxo_totals().unwrap();
        assert_eq!(
            supply,
            utxos.entries.values().map(|o| o.amount).sum::<u64>()
        );
        assert_eq!(count, utxos.entries.len() as u64);
        assert_eq!(funding_amount, block_reward(1));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_concurrent_commits_are_serialized() {
        let path = std::env::temp_dir().join(format!(
            "pearlite_concurrent_commit_test_{}.redb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = std::sync::Arc::new(ChainStore::open(&path).unwrap());
        store.set_target_block_time(60).unwrap();
        store.set_coinbase_bond_required(false).unwrap();

        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, [1u8; 32]);
        store.commit_block(&genesis).unwrap();
        let target = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let a = build_block_to(
            1,
            genesis.header.block_hash(),
            target,
            1_700_000_060,
            [2u8; 32],
        );
        let b = build_block_to(
            1,
            genesis.header.block_hash(),
            target,
            1_700_000_061,
            [3u8; 32],
        );

        let sa = std::sync::Arc::clone(&store);
        let sb = std::sync::Arc::clone(&store);
        let ta = std::thread::spawn(move || sa.commit_block(&a));
        let tb = std::thread::spawn(move || sb.commit_block(&b));
        let ra = ta.join().unwrap();
        let rb = tb.join().unwrap();
        assert!(
            ra.is_ok() ^ rb.is_ok(),
            "exactly one concurrent block at a height must commit"
        );
        assert_eq!(store.tip().unwrap().unwrap().0, 1);
        let utxos = store.load_utxo_set().unwrap();
        let (supply, count) = store.utxo_totals().unwrap();
        assert_eq!(
            supply,
            utxos.entries.values().map(|o| o.amount).sum::<u64>()
        );
        assert_eq!(count, utxos.entries.len() as u64);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_reorg_rejects_a_fabricated_genesis() {
        let path = std::env::temp_dir().join(format!(
            "pearlite_fake_genesis_test_{}.redb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_target_block_time(60).unwrap();
        store.set_coinbase_bond_required(false).unwrap();

        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, [1u8; 32]);
        store.commit_block(&genesis).unwrap();

        // A zero target saturates chain work at u128::MAX; it must not be able to
        // replace the real genesis just by claiming more work.
        let fake = build_block_to(0, [0u8; 32], [0u8; 32], 1_700_000_001, [2u8; 32]);
        let err = store.try_reorg_full_chain(&[fake]).unwrap_err().to_string();
        assert!(err.contains("genesis mismatch"), "unexpected error: {err}");
        assert_eq!(store.tip().unwrap().unwrap().1, genesis.header.block_hash());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_reorg_to_heavier_chain_rebuilds_utxos_and_indexes() {
        let path =
            std::env::temp_dir().join(format!("pearlite_reorg_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        let addr_a = [0xa1u8; 32];
        let addr_b = [0xb2u8; 32];

        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, addr_a);
        store.commit_block(&genesis).unwrap();
        let t1 = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let b1 = build_block_to(1, genesis.header.block_hash(), t1, 1_700_000_060, addr_a);
        store.commit_block(&b1).unwrap();
        let t2 = retarget_difficulty_target(&store.recent_headers(11).unwrap(), 60);
        let b2 = build_block_to(2, b1.header.block_hash(), t2, 1_700_000_120, addr_a);
        store.commit_block(&b2).unwrap();
        let old_txid = b2.txs[0].txid();

        // Heavier alternative chain: same genesis, four new blocks to addr_b.
        let mut alt = vec![genesis.clone()];
        let mut headers = vec![genesis.header.clone()];
        for i in 1..=4u64 {
            let target = retarget_difficulty_target(&headers, 60);
            let blk = build_block_to(
                i,
                alt.last().unwrap().header.block_hash(),
                target,
                1_700_000_000 + i * 60,
                addr_b,
            );
            headers.push(blk.header.clone());
            alt.push(blk);
        }
        assert!(store.try_reorg_full_chain(&alt).unwrap());
        assert_eq!(store.tip().unwrap().unwrap().0, 4);
        assert_eq!(store.tip().unwrap().unwrap().1, alt[4].header.block_hash());
        assert_eq!(store.tx_height(&old_txid).unwrap(), None);
        assert_eq!(
            store.balance_of(&addr_b).unwrap(),
            alt[1..]
                .iter()
                .map(|b| b.txs[0].outputs[0].amount)
                .sum::<u64>()
        );
        assert_eq!(store.balance_of(&addr_a).unwrap(), 0);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_reorg_from_fork_point_needs_only_the_fork() {
        let path =
            std::env::temp_dir().join(format!("pearlite_fork_reorg_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        let addr_a = [0xa1u8; 32];
        let addr_b = [0xb2u8; 32];
        let extend = |chain: &mut Vec<Block>, upto: u64, addr: Hash| {
            let mut headers: Vec<BlockHeader> = chain.iter().map(|b| b.header.clone()).collect();
            for i in chain.len() as u64..=upto {
                let target = retarget_difficulty_target(&headers, 60);
                let blk = build_block_to(
                    i,
                    chain.last().unwrap().header.block_hash(),
                    target,
                    1_700_000_000 + i * 60 + if addr == addr_b { 7 } else { 0 },
                    addr,
                );
                headers.push(blk.header.clone());
                chain.push(blk);
            }
        };

        // Local chain: genesis + blocks 1..=3 to A.
        let mut local = vec![build_block_to(0, [0u8; 32], easy, 1_700_000_000, addr_a)];
        extend(&mut local, 3, addr_a);
        for blk in &local {
            store.commit_block(blk).unwrap();
        }
        let local_tip = local[3].header.block_hash();

        // Fork after height 1: blocks 2..=5 to B (heavier: two more blocks).
        let mut fork = local[..2].to_vec();
        extend(&mut fork, 5, addr_b);
        let fork_blocks = &fork[2..];

        // A fork that does not connect to our block 1 is refused.
        let mut bad = fork_blocks.to_vec();
        bad[0].header.prev_hash = [9u8; 32];
        assert!(store.try_reorg_from(2, &bad).is_err());
        assert_eq!(store.tip().unwrap().unwrap().1, local_tip);

        // A shorter (lighter) fork does not replace the local chain.
        assert!(!store.try_reorg_from(2, &fork_blocks[..1]).unwrap());
        assert_eq!(store.tip().unwrap().unwrap().1, local_tip);

        // The heavier fork wins with only the fork blocks supplied.
        assert!(store.try_reorg_from(2, fork_blocks).unwrap());
        assert_eq!(store.tip().unwrap().unwrap().0, 5);
        assert_eq!(store.tip().unwrap().unwrap().1, fork[5].header.block_hash());
        // A keeps block 1's reward; blocks 2 and 3 to A were reorged out.
        assert_eq!(
            store.balance_of(&addr_a).unwrap(),
            local[1].txs[0].outputs[0].amount
        );
        assert_eq!(
            store.balance_of(&addr_b).unwrap(),
            fork_blocks
                .iter()
                .map(|b| b.txs[0].outputs[0].amount)
                .sum::<u64>()
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_reorg_applies_the_same_block_rules_as_commit() {
        // A fork block whose coinbase mints a JobEscrow is refused by
        // commit_block; the reorg path must refuse it too, or a node that
        // reorgs would follow a chain every block-by-block node rejects.
        let path =
            std::env::temp_dir().join(format!("pearlite_reorg_rules_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, [0xa1u8; 32]);
        store.commit_block(&genesis).unwrap();
        let target = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let local1 = build_block_to(
            1,
            genesis.header.block_hash(),
            target,
            1_700_000_060,
            [0xa1u8; 32],
        );
        store.commit_block(&local1).unwrap();

        let escrow_lock = OutputLock::JobEscrow {
            model_hash: [1u8; 32],
            input_hash: [2u8; 32],
            work_units: 1,
            expiry_height: 100,
            buyer_pubkey_hash: [0xb2u8; 32],
            min_vram_mb: 0,
        };
        let mut fork = vec![build_block_locked(
            1,
            genesis.header.block_hash(),
            target,
            1_700_000_067,
            escrow_lock,
        )];
        let headers = vec![genesis.header.clone(), fork[0].header.clone()];
        let target2 = retarget_difficulty_target(&headers, 60);
        fork.push(build_block_to(
            2,
            fork[0].header.block_hash(),
            target2,
            1_700_000_127,
            [0xb2u8; 32],
        ));

        // The fork is heavier (two blocks against one), so only the block rule
        // can refuse it.
        let err = store.try_reorg_from(1, &fork).unwrap_err().to_string();
        assert!(err.contains("covenant"), "unexpected error: {err}");
        assert_eq!(store.tip().unwrap().unwrap().1, local1.header.block_hash());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_reorg_reads_no_blocks_below_the_header_context() {
        let path =
            std::env::temp_dir().join(format!("pearlite_reorg_reads_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = test_store(&path);
        let fork_height = HEADER_CONTEXT_WINDOW as u64 + 11;
        let fx = fork_fixture(fork_height + 8, fork_height, fork_height + 10);
        for blk in &fx.local {
            store.commit_block(blk).unwrap();
        }

        store.block_reads.lock().unwrap().clear();
        assert!(store
            .try_reorg_from(fork_height, &fx.fork[fork_height as usize..])
            .unwrap());
        assert_eq!(
            store.tip().unwrap().unwrap().1,
            fx.fork.last().unwrap().header.block_hash()
        );

        // Only genesis (the chain id), the header context of the fork's first
        // block and the replaced branch are read; the old path read every block.
        let floor = fork_height - HEADER_CONTEXT_WINDOW as u64;
        assert!(
            floor > 1,
            "the chain must be longer than the context window"
        );
        let reads = store.block_reads.lock().unwrap().clone();
        let below: Vec<u64> = reads
            .iter()
            .copied()
            .filter(|&h| h != 0 && h < floor)
            .collect();
        assert!(
            below.is_empty(),
            "reorg read blocks below the fork context: {below:?}"
        );
        let depth = fx.local.len() as u64 - fork_height;
        assert!(
            reads.len() as u64 <= 1 + HEADER_CONTEXT_WINDOW as u64 + depth,
            "reorg read {} blocks",
            reads.len()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_incremental_reorg_matches_block_by_block_sync() {
        let pid = std::process::id();
        let paths: Vec<_> = ["reorged", "legacy", "synced", "stale"]
            .iter()
            .map(|n| std::env::temp_dir().join(format!("pearlite_reorg_eq_{n}_{pid}.redb")))
            .collect();
        for p in &paths {
            let _ = std::fs::remove_file(p);
        }
        // Ten local blocks above the fork point are replaced by thirteen.
        let fork_height = 5;
        let fx = fork_fixture(fork_height + 9, fork_height, fork_height + 12);

        let reorged = test_store(&paths[0]);
        let legacy = test_store(&paths[1]);
        let stale = test_store(&paths[3]);
        for blk in &fx.local {
            reorged.commit_block(blk).unwrap();
            legacy.commit_block(blk).unwrap();
            stale.commit_block(blk).unwrap();
        }
        // Blocks committed before undo data existed have none: the replaced
        // branch's spent outputs come back through the tx index instead.
        legacy.drop_undo_data(fork_height);
        // A build without undo data can rewrite a height and leave the old row
        // behind; a row naming another block falls back the same way.
        stale.stale_undo_data(fork_height);
        let synced = test_store(&paths[2]);
        for blk in &fx.fork {
            synced.commit_block(blk).unwrap();
        }

        let fork_blocks = &fx.fork[fork_height as usize..];
        assert!(reorged.try_reorg_from(fork_height, fork_blocks).unwrap());
        assert!(legacy.try_reorg_from(fork_height, fork_blocks).unwrap());
        assert!(stale.try_reorg_from(fork_height, fork_blocks).unwrap());

        // Every table, including address history, tx location, coinbase index,
        // undo data and the supply / UTXO-count / work metadata, matches.
        assert_same_tables(&reorged, &synced);
        assert_same_tables(&legacy, &synced);
        assert_same_tables(&stale, &synced);
        assert_eq!(
            reorged.utxo_totals().unwrap(),
            synced.utxo_totals().unwrap()
        );
        assert_eq!(reorged.tip().unwrap(), synced.tip().unwrap());

        // Spot checks on the explorer indexes the reorg had to move.
        assert_eq!(
            reorged.tx_height(&fx.tx1.txid()).unwrap(),
            Some(fork_height)
        );
        assert_eq!(reorged.tx_height(&fx.tx2.txid()).unwrap(), None);
        assert_eq!(
            reorged.tx_height(&fx.tx3.txid()).unwrap(),
            Some(fork_height + 2)
        );
        for blk in &fx.local[fork_height as usize..] {
            assert_eq!(reorged.coinbase_height(&blk.txs[0].txid()).unwrap(), None);
        }
        assert_eq!(
            reorged.address_history(&fx.addr_c, None, 100).unwrap(),
            synced.address_history(&fx.addr_c, None, 100).unwrap()
        );

        // The cached set the reorg updated in place equals the one on disk.
        {
            let cached = reorged.utxos().as_ref().unwrap().entries.clone();
            assert_eq!(cached, reorged.load_utxo_set().unwrap().entries);
        }
        // And both nodes go on to accept the same next block.
        let headers = synced.recent_headers(HEADER_CONTEXT_WINDOW).unwrap();
        let next = build_block_to(
            fx.fork.len() as u64,
            fx.fork.last().unwrap().header.block_hash(),
            retarget_difficulty_target(&headers, 60),
            headers.last().unwrap().timestamp + 60,
            fx.addr_a,
        );
        for store in [&reorged, &legacy, &synced] {
            store.commit_block(&next).unwrap();
        }
        assert_same_tables(&reorged, &synced);
        assert_same_tables(&legacy, &synced);

        for p in &paths {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn test_failed_reorg_leaves_the_old_chain_intact() {
        let path =
            std::env::temp_dir().join(format!("pearlite_reorg_fail_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = test_store(&path);
        let fork_height = 5;
        let fx = fork_fixture(fork_height + 5, fork_height, fork_height + 8);
        for blk in &fx.local {
            store.commit_block(blk).unwrap();
        }
        // The fork's last block spends block 2's coinbase again, which an
        // earlier fork block already spent: it fails only after the local
        // branch has been rolled back and every other fork block applied.
        let mut fork = fx.fork[fork_height as usize..].to_vec();
        let last = fork.pop().unwrap();
        fork.push(build_block_with_txs(
            last.header.height,
            last.header.prev_hash,
            last.header.difficulty_target,
            last.header.timestamp,
            vec![fx.tx3.clone()],
        ));

        let before = dump_tables(&store);
        let tip = store.tip().unwrap();
        let err = store
            .try_reorg_from(fork_height, &fork)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("reorg block at height"),
            "unexpected error: {err}"
        );
        assert_eq!(store.tip().unwrap(), tip);
        assert_eq!(dump_tables(&store), before);

        // The half-applied cached set was dropped: the next local block is
        // accepted against a set reloaded from the untouched disk.
        let loads = store.utxo_loads.load(std::sync::atomic::Ordering::Relaxed);
        let headers = store.recent_headers(HEADER_CONTEXT_WINDOW).unwrap();
        let next = build_block_to(
            fx.local.len() as u64,
            fx.local.last().unwrap().header.block_hash(),
            retarget_difficulty_target(&headers, 60),
            headers.last().unwrap().timestamp + 60,
            fx.addr_a,
        );
        store.commit_block(&next).unwrap();
        assert_eq!(
            store.utxo_loads.load(std::sync::atomic::Ordering::Relaxed),
            loads + 1
        );
        let full = store.load_utxo_set().unwrap();
        let (supply, count) = store.utxo_totals().unwrap();
        assert_eq!(supply, full.entries.values().map(|o| o.amount).sum::<u64>());
        assert_eq!(count, full.entries.len() as u64);
        let _ = std::fs::remove_file(&path);
    }

    fn test_store(path: &Path) -> ChainStore {
        let store = ChainStore::open(path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();
        store
    }

    impl ChainStore {
        /// Remove the undo rows from `height` up, as on a store whose blocks
        /// were committed before undo data existed.
        fn drop_undo_data(&self, height: u64) {
            let w = self.db.begin_write().unwrap();
            {
                let mut undo = w.open_table(BLOCK_UNDO_TABLE).unwrap();
                let tip = self.tip().unwrap().unwrap().0;
                for h in height..=tip {
                    assert!(undo.remove(h).unwrap().is_some());
                }
            }
            w.commit().unwrap();
        }

        /// Overwrite the undo rows from `height` up with rows for another
        /// block, as left behind when a build without undo data rewrote them.
        fn stale_undo_data(&self, height: u64) {
            let w = self.db.begin_write().unwrap();
            {
                let mut undo = w.open_table(BLOCK_UNDO_TABLE).unwrap();
                let tip = self.tip().unwrap().unwrap().0;
                let row = bincode::serialize(&([0xeeu8; 32], SpentOutputs::new())).unwrap();
                for h in height..=tip {
                    undo.insert(h, row.as_slice()).unwrap();
                }
            }
            w.commit().unwrap();
        }
    }

    /// Assert two stores hold identical rows, naming the first table and key
    /// that differ instead of printing every row.
    fn assert_same_tables(actual: &ChainStore, expected: &ChainStore) {
        for ((name, a), (_, e)) in dump_tables(actual).into_iter().zip(dump_tables(expected)) {
            let a: std::collections::BTreeMap<_, _> = a.into_iter().collect();
            let e: std::collections::BTreeMap<_, _> = e.into_iter().collect();
            for key in a.keys().chain(e.keys()) {
                assert!(
                    a.get(key) == e.get(key),
                    "table {name} differs at key {key:02x?}: {} vs {}",
                    a.get(key).map_or("absent".into(), |v| format!("{v:02x?}")),
                    e.get(key).map_or("absent".into(), |v| format!("{v:02x?}")),
                );
            }
        }
    }

    /// One table's rows as `(key, value)` bytes.
    type TableRows = Vec<(Vec<u8>, Vec<u8>)>;

    /// Every row of every table, as bytes, in key order.
    fn dump_tables(store: &ChainStore) -> Vec<(&'static str, TableRows)> {
        macro_rules! rows {
            ($r:expr, $table:expr, |$k:ident, $v:ident| $key:expr, $val:expr) => {{
                let tbl = $r.open_table($table).unwrap();
                let mut out = Vec::new();
                for entry in tbl.iter().unwrap() {
                    let (k, v) = entry.unwrap();
                    let ($k, $v) = (k.value(), v.value());
                    out.push(($key, $val));
                }
                out
            }};
        }
        let r = store.db.begin_read().unwrap();
        vec![
            (
                "blocks",
                rows!(r, BLOCKS_TABLE, |k, v| k.to_be_bytes().to_vec(), v.to_vec()),
            ),
            (
                "hash_to_height",
                rows!(
                    r,
                    HASH_TO_HEIGHT_TABLE,
                    |k, v| k.to_vec(),
                    v.to_be_bytes().to_vec()
                ),
            ),
            (
                "utxos",
                rows!(r, UTXOS_TABLE, |k, v| k.to_vec(), v.to_vec()),
            ),
            (
                "meta",
                rows!(r, META_TABLE, |k, v| k.as_bytes().to_vec(), v.to_vec()),
            ),
            (
                "coinbase_index",
                rows!(
                    r,
                    COINBASE_INDEX_TABLE,
                    |k, v| k.to_vec(),
                    v.to_be_bytes().to_vec()
                ),
            ),
            (
                "tx_location",
                rows!(
                    r,
                    TX_LOCATION_TABLE,
                    |k, v| k.to_vec(),
                    v.to_be_bytes().to_vec()
                ),
            ),
            (
                "address_history",
                rows!(r, ADDRESS_HISTORY_TABLE, |k, v| k.to_vec(), v.to_vec()),
            ),
            (
                "utxo_by_address",
                rows!(r, UTXO_BY_ADDRESS_TABLE, |k, v| k.to_vec(), v.to_vec()),
            ),
            (
                "block_undo",
                rows!(
                    r,
                    BLOCK_UNDO_TABLE,
                    |k, v| k.to_be_bytes().to_vec(),
                    v.to_vec()
                ),
            ),
        ]
    }

    /// A local chain (mined to A) and a heavier fork (mined to B) sharing
    /// blocks `0..fork_height`.
    /// Transfers make the rollback restore spent outputs: `tx1` (block 1's
    /// coinbase to B) and `tx2` (B to C, a same-block spend of `tx1`) sit in
    /// the local branch at `fork_height + 1`; the fork includes `tx1` at
    /// `fork_height` and `tx3` (block 2's coinbase to C) at `fork_height + 2`.
    struct ForkFixture {
        local: Vec<Block>,
        fork: Vec<Block>,
        tx1: Transaction,
        tx2: Transaction,
        tx3: Transaction,
        addr_a: Hash,
        addr_c: Hash,
    }

    fn fork_fixture(local_tip: u64, fork_height: u64, fork_tip: u64) -> ForkFixture {
        assert!(fork_height >= 3 && fork_tip > local_tip && fork_tip >= fork_height + 2);
        let key_a = SigningKey::generate();
        let key_b = SigningKey::generate();
        let (addr_a, addr_b, addr_c) = (key_a.address(), key_b.address(), [0xc3u8; 32]);
        let extend = |chain: &mut Vec<Block>,
                      upto: u64,
                      skew: u64,
                      miner: Hash,
                      txs_at: &dyn Fn(u64) -> Vec<Transaction>| {
            let mut headers: Vec<BlockHeader> = chain.iter().map(|b| b.header.clone()).collect();
            for h in chain.len() as u64..=upto {
                let target = retarget_difficulty_target(&headers, 60);
                let prev = chain.last().unwrap().header.block_hash();
                let ts = 1_700_000_000 + h * 60 + skew;
                let txs = txs_at(h);
                let blk = if txs.is_empty() {
                    build_block_to(h, prev, target, ts, miner)
                } else {
                    build_block_with_txs(h, prev, target, ts, txs)
                };
                headers.push(blk.header.clone());
                chain.push(blk);
            }
        };
        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        let mut shared = vec![build_block_to(0, [0u8; 32], easy, 1_700_000_000, addr_a)];
        extend(&mut shared, fork_height - 1, 0, addr_a, &|_| vec![]);
        let chain_id = shared[0].header.block_hash();
        let transfer = |key: &SigningKey, prev: OutPoint, spent: &TxOutput, amount, to| {
            let mut tx = Transaction {
                kind: TxKind::Transfer,
                inputs: vec![TxInput {
                    prev_out: prev,
                    sig_type: utxo::SigType::MlDsa44,
                    pubkey: Vec::new(),
                    signature: Vec::new(),
                }],
                outputs: vec![TxOutput {
                    amount,
                    lock: OutputLock::PqcHash(to),
                }],
            };
            tx.sign_all(key, std::slice::from_ref(spent), &chain_id);
            tx
        };
        let coinbase_out = |blk: &Block| {
            (
                OutPoint {
                    txid: blk.txs[0].txid(),
                    vout: 0,
                },
                blk.txs[0].outputs[0].clone(),
            )
        };
        let (op1, out1) = coinbase_out(&shared[1]);
        let tx1 = transfer(&key_a, op1, &out1, 1_000, addr_b);
        let tx2 = transfer(
            &key_b,
            OutPoint {
                txid: tx1.txid(),
                vout: 0,
            },
            &tx1.outputs[0],
            900,
            addr_c,
        );
        let (op2, out2) = coinbase_out(&shared[2]);
        let tx3 = transfer(&key_a, op2, &out2, 2_000, addr_c);

        let mut local = shared.clone();
        extend(&mut local, local_tip, 0, addr_a, &|h| {
            if h == fork_height + 1 {
                vec![tx1.clone(), tx2.clone()]
            } else {
                vec![]
            }
        });
        let mut fork = shared;
        extend(&mut fork, fork_tip, 7, addr_b, &|h| {
            if h == fork_height {
                vec![tx1.clone()]
            } else if h == fork_height + 2 {
                vec![tx3.clone()]
            } else {
                vec![]
            }
        });
        ForkFixture {
            local,
            fork,
            tx1,
            tx2,
            tx3,
            addr_a,
            addr_c,
        }
    }

    #[test]
    fn test_reorg_depth_is_bounded_by_challenge_window() {
        assert_eq!(consensus::MAX_REORG_DEPTH, 720);
        assert_eq!(consensus::MAX_REORG_DEPTH, utxo::CHALLENGE_WINDOW);
        // Depth arithmetic: tip 800, fork at 80 -> depth 721 must be rejected.
        let tip_h = 800u64;
        let fork_height = 80u64;
        let fork_depth = tip_h.saturating_sub(fork_height.saturating_sub(1));
        assert!(fork_depth > consensus::MAX_REORG_DEPTH);
        // Shallow fork: tip 5, fork at 2 -> depth 4 allowed.
        assert!((5u64.saturating_sub(2 - 1)) <= consensus::MAX_REORG_DEPTH);
    }

    #[test]
    fn test_job_claim_is_verified_from_the_payload_in_the_tx() {
        let path = std::env::temp_dir().join(format!(
            "pearlite_claim_payload_test_{}.redb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_target_block_time(60).unwrap();
        store.set_coinbase_bond_required(false).unwrap();

        let buyer = SigningKey::generate();
        let miner = SigningKey::generate();
        let buyer_addr = buyer.address();
        let miner_addr = miner.address();

        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, buyer_addr);
        store.commit_block(&genesis).unwrap();
        let t1 = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let funding = build_block_to(
            1,
            genesis.header.block_hash(),
            t1,
            1_700_000_060,
            buyer_addr,
        );
        store.commit_block(&funding).unwrap();
        let funding_op = OutPoint {
            txid: funding.txs[0].txid(),
            vout: 0,
        };
        let funding_amount = funding.txs[0].outputs[0].amount;

        let payload = ComputeJobPayload {
            dim: 4,
            layers: 1,
            weights_a: (0..16).map(|v| v as i8 - 8).collect(),
            input_b: (0..16).map(|v| 8 - v as i8).collect(),
        };
        let execution = execute_compute_job_cpu(&payload).unwrap();

        let mut escrow = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![TxInput {
                prev_out: funding_op,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: Vec::new(),
            }],
            outputs: vec![
                TxOutput {
                    amount: 10_000,
                    lock: OutputLock::JobEscrow {
                        model_hash: payload.model_hash(),
                        input_hash: payload.input_hash(),
                        work_units: 128,
                        expiry_height: 100,
                        buyer_pubkey_hash: buyer_addr,
                        min_vram_mb: utxo::DEFAULT_MIN_VRAM_MB,
                    },
                },
                TxOutput {
                    amount: funding_amount - 10_000 - 1,
                    lock: OutputLock::PqcHash(buyer_addr),
                },
            ],
        };
        escrow.sign_all(
            &buyer,
            &store
                .load_utxo_set()
                .unwrap()
                .spent_outputs(&escrow)
                .unwrap(),
            &store.chain_id().unwrap(),
        );
        let t2 = retarget_difficulty_target(&store.recent_headers(11).unwrap(), 60);
        let escrow_block = build_block_with_txs(
            2,
            funding.header.block_hash(),
            t2,
            1_700_000_120,
            vec![escrow.clone()],
        );
        store.commit_block(&escrow_block).unwrap();

        let claim_height = 3;
        let mut claim = Transaction {
            kind: TxKind::JobClaim {
                output_hash: execution.output_hash,
                layer_roots: execution.layer_roots.clone(),
                payload: payload.clone(),
            },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: escrow.txid(),
                    vout: 0,
                },
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: Vec::new(),
            }],
            outputs: vec![TxOutput {
                amount: 9_500,
                lock: OutputLock::ChallengeLocked {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: claim_height + CHALLENGE_WINDOW,
                    job_txid: escrow.txid(),
                    claimed_output_hash: execution.output_hash,
                },
            }],
        };
        claim.sign_all(
            &miner,
            &store
                .load_utxo_set()
                .unwrap()
                .spent_outputs(&claim)
                .unwrap(),
            &store.chain_id().unwrap(),
        );

        // Deliberately do NOT call `put_job_payload`: the claim carries the data.
        let t3 = retarget_difficulty_target(&store.recent_headers(11).unwrap(), 60);
        let claim_block = build_block_with_txs(
            claim_height,
            escrow_block.header.block_hash(),
            t3,
            1_700_000_180,
            vec![claim],
        );
        store.commit_block(&claim_block).unwrap();
        assert_eq!(store.tip().unwrap().unwrap().0, claim_height);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_coinbase_subsidy_must_be_bonded() {
        let path = std::env::temp_dir().join(format!(
            "pearlite_coinbase_bond_test_{}.redb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_target_block_time(60).unwrap();
        assert!(store.coinbase_bond_required().unwrap());

        let mut target = [0xffu8; 32];
        target[0] = 0x1f;
        let genesis = build_block(0, [0u8; 32], target, 1_700_000_000);
        store.commit_block(&genesis).unwrap();
        let expected = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);

        // A spendable PqcHash coinbase bypasses the block-challenge bond.
        let bad = build_block_to(
            1,
            genesis.header.block_hash(),
            expected,
            1_700_000_001,
            [9u8; 32],
        );
        let err = store.commit_block(&bad).unwrap_err().to_string();
        assert!(err.contains("must bond"), "unexpected error: {err}");

        // An exact-window BlockReward coinbase is accepted.
        let good = build_bonded_block(
            1,
            genesis.header.block_hash(),
            expected,
            1_700_000_001,
            [9u8; 32],
            false,
        );
        store.commit_block(&good).unwrap();
        assert_eq!(store.tip().unwrap().unwrap().0, 1);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_paid_job_relabel_is_rejected_at_commit() {
        let path =
            std::env::temp_dir().join(format!("pearlite_relabel_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        let mut target = [0xffu8; 32];
        target[0] = 0x1f;
        let genesis = build_block(0, [0u8; 32], target, 1_700_000_000);
        store.commit_block(&genesis).unwrap();
        let expected = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let block = build_block(1, genesis.header.block_hash(), expected, 1_700_000_001);

        // A valid FallbackGemm header cannot be relabelled after the fact: `mode`
        // is bound into work_seed, so the certificate no longer verifies.
        let mut relabelled = block.clone();
        relabelled.header.pouw_cert.mode = PouwMode::PaidJob {
            job_txid: [1u8; 32],
            output_hash: [2u8; 32],
        };
        let err = store.commit_block(&relabelled).unwrap_err().to_string();
        assert!(
            err.contains("work_hash") || err.contains("PaidJob"),
            "relabelled header must be rejected, got: {err}"
        );

        // The original block still commits normally.
        store.commit_block(&block).unwrap();
        assert_eq!(store.tip().unwrap().unwrap().0, 1);
        let _ = std::fs::remove_file(&path);
    }

    /// Build a block that bonds its coinbase, optionally with a forged commitment.
    fn build_bonded_block(
        height: u64,
        prev_hash: Hash,
        difficulty_target: Hash,
        timestamp: u64,
        miner_addr: Hash,
        forged: bool,
    ) -> Block {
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
        let dim = consensus::POUW_MATRIX_DIM;

        let mut nonce = 0u64;
        loop {
            let mut header = BlockHeader {
                height,
                prev_hash,
                merkle_root,
                timestamp,
                difficulty_target,
                nonce,
                pouw_cert: PouwCertificate {
                    mode: PouwMode::FallbackGemm,
                    matrix_dim: dim,
                    output_commitment: [0u8; 32],
                    spot_checks: vec![],
                    work_hash: [0u8; 32],
                },
            };
            if height > 0 {
                let seed = header.work_seed();
                let (a, b) = generate_matrices(&seed, dim);
                let commitment = if forged {
                    // Fake commitment + only the spot-check entries derived from it.
                    let fake = [0x5au8; 32];
                    header.pouw_cert.spot_checks =
                        derive_spot_check_indices(&seed, &fake, dim, SPOT_CHECK_COUNT)
                            .into_iter()
                            .map(|(row, col)| SpotCheck {
                                row,
                                col,
                                value: compute_spot_check_dot(&a, &b, dim, row, col),
                            })
                            .collect();
                    fake
                } else {
                    let n = dim as usize;
                    let mut c = vec![0i32; n * n];
                    for r in 0..n {
                        for col in 0..n {
                            c[r * n + col] =
                                compute_spot_check_dot(&a, &b, dim, r as u32, col as u32);
                        }
                    }
                    hash_i32_output(&c)
                };
                let work_hash = compute_work_hash(&seed, &commitment);
                if work_hash > difficulty_target {
                    nonce += 1;
                    continue;
                }
                if !forged {
                    let n = dim as usize;
                    let mut c = vec![0i32; n * n];
                    for r in 0..n {
                        for col in 0..n {
                            c[r * n + col] =
                                compute_spot_check_dot(&a, &b, dim, r as u32, col as u32);
                        }
                    }
                    header.pouw_cert.spot_checks =
                        derive_spot_check_indices(&seed, &commitment, dim, SPOT_CHECK_COUNT)
                            .into_iter()
                            .map(|(row, col)| SpotCheck {
                                row,
                                col,
                                value: c[row as usize * n + col as usize],
                            })
                            .collect();
                }
                header.pouw_cert.output_commitment = commitment;
                header.pouw_cert.work_hash = work_hash;
            }
            return Block {
                header,
                txs: vec![coinbase],
            };
        }
    }

    #[test]
    fn test_fallback_block_challenge_slashes_forgery() {
        let path =
            std::env::temp_dir().join(format!("pearlite_bond_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        let miner_addr = [9u8; 32];
        let genesis = build_block(0, [0u8; 32], [0xffu8; 32], 1_700_000_000);
        store.commit_block(&genesis).unwrap();

        // Light mode: a forged block would be accepted (this is what the game defends).
        store.set_full_verification(false).unwrap();
        let target1 = retarget_difficulty_target(std::slice::from_ref(&genesis.header), 60);
        let forged = build_bonded_block(
            1,
            genesis.header.block_hash(),
            target1,
            1_700_000_001,
            miner_addr,
            true,
        );
        store.commit_block(&forged).unwrap();
        assert!(
            consensus::commitment_is_forged(&forged.header).unwrap(),
            "test fixture must actually be forged"
        );

        // A challenge against an honest block is rejected regardless of signatures.
        let challenger = SigningKey::generate();
        let challenger_addr = challenger.address();
        let target2 = retarget_difficulty_target(&store.recent_headers(11).unwrap(), 60);
        let honest = build_bonded_block(
            2,
            forged.header.block_hash(),
            target2,
            1_700_000_002,
            [8u8; 32],
            false,
        );
        store.commit_block(&honest).unwrap();

        let mut bogus = Transaction {
            kind: TxKind::BlockChallenge { block_height: 2 },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: honest.txs[0].txid(),
                    vout: 0,
                },
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: honest.txs[0].outputs[0].amount,
                lock: OutputLock::PqcHash(challenger_addr),
            }],
        };
        bogus.sign_all(
            &challenger,
            &store
                .load_utxo_set()
                .unwrap()
                .spent_outputs(&bogus)
                .unwrap(),
            &store.chain_id().unwrap(),
        );
        let target3 = retarget_difficulty_target(&store.recent_headers(11).unwrap(), 60);
        let bogus_block = build_block_with_txs(
            3,
            honest.header.block_hash(),
            target3,
            1_700_000_003,
            vec![bogus],
        );
        let err = store.commit_block(&bogus_block).unwrap_err().to_string();
        assert!(
            err.contains("invalid: commitment is correct"),
            "invalid challenge must be rejected, got: {err}"
        );

        // A valid challenge against the forged block slash-pays the challenger.
        let mut slash = Transaction {
            kind: TxKind::BlockChallenge { block_height: 1 },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: forged.txs[0].txid(),
                    vout: 0,
                },
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: forged.txs[0].outputs[0].amount,
                lock: OutputLock::PqcHash(challenger_addr),
            }],
        };
        slash.sign_all(
            &challenger,
            &store
                .load_utxo_set()
                .unwrap()
                .spent_outputs(&slash)
                .unwrap(),
            &store.chain_id().unwrap(),
        );
        let target3 = retarget_difficulty_target(&store.recent_headers(11).unwrap(), 60);
        let slash_block = build_block_with_txs(
            3,
            honest.header.block_hash(),
            target3,
            1_700_000_003,
            vec![slash],
        );
        store.commit_block(&slash_block).unwrap();

        let utxos = store.load_utxo_set().unwrap();
        assert_eq!(
            utxos.balance_of(&challenger_addr),
            forged.txs[0].outputs[0].amount
        );
        assert_eq!(
            utxos.balance_of(&miner_addr),
            0,
            "forged reward must be slashed"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// Build a block at `height` whose non-coinbase txs are supplied by the caller.
    fn build_block_with_txs(
        height: u64,
        prev_hash: Hash,
        difficulty_target: Hash,
        timestamp: u64,
        txs: Vec<Transaction>,
    ) -> Block {
        let coinbase = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height),
                lock: OutputLock::PqcHash([3u8; 32]),
            }],
        };
        let mut all = vec![coinbase];
        all.extend(txs);
        let merkle_root = compute_merkle_root(&all);
        let dim = consensus::POUW_MATRIX_DIM;

        let mut nonce = 0u64;
        loop {
            let mut header = BlockHeader {
                height,
                prev_hash,
                merkle_root,
                timestamp,
                difficulty_target,
                nonce,
                pouw_cert: PouwCertificate {
                    mode: PouwMode::FallbackGemm,
                    matrix_dim: dim,
                    output_commitment: [0u8; 32],
                    spot_checks: vec![],
                    work_hash: [0u8; 32],
                },
            };
            let seed = header.work_seed();
            let (a, b) = generate_matrices(&seed, dim);
            let n = dim as usize;
            let mut c = vec![0i32; n * n];
            for r in 0..n {
                for col in 0..n {
                    c[r * n + col] = compute_spot_check_dot(&a, &b, dim, r as u32, col as u32);
                }
            }
            let commitment = hash_i32_output(&c);
            let work_hash = compute_work_hash(&seed, &commitment);
            if work_hash > difficulty_target {
                nonce += 1;
                continue;
            }
            header.pouw_cert.spot_checks =
                derive_spot_check_indices(&seed, &commitment, dim, SPOT_CHECK_COUNT)
                    .into_iter()
                    .map(|(row, col)| SpotCheck {
                        row,
                        col,
                        value: c[row as usize * n + col as usize],
                    })
                    .collect();
            header.pouw_cert.output_commitment = commitment;
            header.pouw_cert.work_hash = work_hash;
            return Block { header, txs: all };
        }
    }

    #[test]
    fn test_forged_commitment_is_rejected_at_commit() {
        let path =
            std::env::temp_dir().join(format!("pearlite_forge_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_coinbase_bond_required(false).unwrap();
        store.set_target_block_time(60).unwrap();

        // All-ones target so the forged work_hash always clears the difficulty check.
        let easy = [0xffu8; 32];
        let genesis = build_block(0, [0u8; 32], easy, 1_700_000_000);
        store.commit_block(&genesis).unwrap();

        let dim = consensus::POUW_MATRIX_DIM;
        let coinbase = Transaction {
            kind: TxKind::Coinbase { height: 1 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(1),
                lock: OutputLock::PqcHash([1u8; 32]),
            }],
        };
        let merkle_root = compute_merkle_root(std::slice::from_ref(&coinbase));
        let mut header = BlockHeader {
            height: 1,
            prev_hash: genesis.header.block_hash(),
            merkle_root,
            timestamp: 1_700_000_001,
            difficulty_target: retarget_difficulty_target(
                std::slice::from_ref(&genesis.header),
                60,
            ),
            nonce: 0,
            pouw_cert: PouwCertificate {
                mode: PouwMode::FallbackGemm,
                matrix_dim: dim,
                output_commitment: [0u8; 32],
                spot_checks: vec![],
                work_hash: [0u8; 32],
            },
        };

        // Forge: fake commitment + only the derived spot-check entries.
        let seed = header.work_seed();
        let (a, b) = generate_matrices(&seed, dim);
        let fake_commitment = [0x42u8; 32];
        header.pouw_cert.spot_checks =
            derive_spot_check_indices(&seed, &fake_commitment, dim, SPOT_CHECK_COUNT)
                .into_iter()
                .map(|(row, col)| SpotCheck {
                    row,
                    col,
                    value: compute_spot_check_dot(&a, &b, dim, row, col),
                })
                .collect();
        header.pouw_cert.output_commitment = fake_commitment;
        header.pouw_cert.work_hash = compute_work_hash(&seed, &fake_commitment);

        // The light check is fooled...
        assert!(consensus::verify_pouw_certificate(&header).is_ok());
        // ...but block acceptance is not.
        let err = store
            .commit_block(&Block {
                header,
                txs: vec![coinbase],
            })
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("commitment mismatch"),
            "unexpected error: {err}"
        );
        assert_eq!(store.tip().unwrap().unwrap().0, 0);

        let _ = std::fs::remove_file(&path);
    }
    #[test]
    fn test_job_payload_byte_counter_tracks_insert_overwrite_and_remove() {
        let path = std::env::temp_dir().join(format!(
            "pearlite_payload_bytes_test_{}.redb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        let payload = ComputeJobPayload {
            dim: 4,
            layers: 2,
            weights_a: (0..16).map(|v| v as i8 - 8).collect(),
            input_b: (0..16).map(|v| 8 - v as i8).collect(),
        };
        let size = bincode::serialize(&payload).unwrap().len() as u64;
        assert_eq!(store.job_payload_total_bytes().unwrap(), 0);
        store.put_job_payload(&payload).unwrap();
        assert_eq!(store.job_payload_total_bytes().unwrap(), size);
        // Re-putting the same payload replaces its row, not double-counts it.
        store.put_job_payload(&payload).unwrap();
        assert_eq!(store.job_payload_total_bytes().unwrap(), size);

        let other = ComputeJobPayload {
            dim: 2,
            layers: 1,
            weights_a: vec![1; 4],
            input_b: vec![2; 4],
        };
        let other_size = bincode::serialize(&other).unwrap().len() as u64;
        store.put_job_payload(&other).unwrap();
        assert_eq!(store.job_payload_total_bytes().unwrap(), size + other_size);
        store
            .remove_job_payload(&payload.model_hash(), &payload.input_hash())
            .unwrap();
        assert_eq!(store.job_payload_total_bytes().unwrap(), other_size);
        store
            .remove_job_payload(&other.model_hash(), &other.input_hash())
            .unwrap();
        assert_eq!(store.job_payload_total_bytes().unwrap(), 0);
        let _ = std::fs::remove_file(&path);
    }

    /// Accounting fails closed: a value that does not fit means the block or the
    /// index is already wrong, so it must be an error, not a saturated number.
    #[test]
    fn test_amount_sums_fail_closed() {
        let out = |amount: u64| {
            (
                OutPoint {
                    txid: [0u8; 32],
                    vout: 0,
                },
                TxOutput {
                    amount,
                    lock: OutputLock::PqcHash([0u8; 32]),
                },
            )
        };
        assert_eq!(sum_output_amounts(&[]).unwrap(), 0);
        assert_eq!(sum_output_amounts(&[out(1), out(2)]).unwrap(), 3);
        assert!(sum_output_amounts(&[out(u64::MAX), out(1)]).is_err());
        assert_eq!(sum_output_amounts(&[out(u64::MAX)]).unwrap(), u64::MAX);
    }
}
