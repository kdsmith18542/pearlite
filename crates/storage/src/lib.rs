pub mod blobs;

use anyhow::{ensure, Result};
use consensus::{
    block_reward, block_work, compute_merkle_root, retarget_difficulty_target, verify_pouw_full,
    Block, BlockHeader, TARGET_BLOCK_TIME_SECS,
};
use redb::{Database, ReadableTable, TableDefinition};
use std::path::Path;
use utxo::{Hash, OutPoint, TxKind, TxOutput, UtxoSet};

const BLOCKS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("blocks");
const HASH_TO_HEIGHT_TABLE: TableDefinition<&[u8; 32], u64> =
    TableDefinition::new("hash_to_height");
const UTXOS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("utxos");
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// Maps `model_hash || input_hash` to the BLAKE3 blob hash holding the serialized job payload.
const JOB_INDEX_TABLE: TableDefinition<&[u8], &[u8; 32]> =
    TableDefinition::new("job_payload_index");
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

const META_TIP_HEIGHT: &str = "tip_height";
const META_TIP_HASH: &str = "tip_hash";
const META_TOTAL_WORK: &str = "total_work";
const META_TARGET_BLOCK_TIME: &str = "target_block_time";
const META_FULL_VERIFY: &str = "full_verify";
const META_SUPPLY: &str = "supply";
const META_UTXO_COUNT: &str = "utxo_count";

pub struct ChainStore {
    db: Database,
}

impl ChainStore {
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
            let _ = write_txn.open_table(COINBASE_INDEX_TABLE)?;
            let _ = write_txn.open_table(TX_LOCATION_TABLE)?;
            let _ = write_txn.open_table(ADDRESS_HISTORY_TABLE)?;
            let _ = write_txn.open_table(UTXO_BY_ADDRESS_TABLE)?;
        }
        write_txn.commit()?;
        Ok(Self { db })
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
    pub fn set_full_verification(&self, enabled: bool) -> Result<()> {
        let w = self.db.begin_write()?;
        {
            let mut meta = w.open_table(META_TABLE)?;
            meta.insert(META_FULL_VERIFY, [u8::from(enabled)].as_slice())?;
        }
        w.commit()?;
        Ok(())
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
        let Some(val) = table.get(height)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(val.value())?))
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
        let Some(val) = blocks.get(height)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(val.value())?))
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
            if let Some(val) = blocks.get(h)? {
                let blk: Block = serde_json::from_slice(val.value())?;
                out.push(blk.header);
            }
        }
        Ok(out)
    }

    pub fn load_utxo_set(&self) -> Result<UtxoSet> {
        let r = self.db.begin_read()?;
        let table = r.open_table(UTXOS_TABLE)?;
        let mut set = UtxoSet::new();
        for entry in table.iter()? {
            let (k, v) = entry?;
            let outpoint: OutPoint = serde_json::from_slice(k.value())?;
            let output: TxOutput = serde_json::from_slice(v.value())?;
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
    pub fn address_history(&self, addr: &Hash, limit: usize) -> Result<Vec<(u64, Hash)>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(ADDRESS_HISTORY_TABLE)?;
        let mut start = [0u8; 32];
        start.copy_from_slice(addr);
        let mut end = [0u8; 32];
        end.copy_from_slice(addr);
        // Range scan over `addr || *` (u8 addition keeps it within the same prefix).
        for b in end.iter_mut().rev() {
            if *b != 0xff {
                *b += 1;
                break;
            }
        }
        let mut out = Vec::new();
        for entry in table.range::<&[u8]>(start.as_slice()..end.as_slice())? {
            let (k, _) = entry?;
            let key = k.value();
            if key.len() != 72 {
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
        out.sort_by_key(|(h, _)| *h);
        Ok(out)
    }

    /// Owner address of an output lock, if it has one.
    fn lock_address(lock: &utxo::OutputLock) -> Option<Hash> {
        match lock {
            utxo::OutputLock::PubKeyHash(h) => Some(*h),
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

    /// Spendable balance for an address (indexed, no full UTXO scan).
    pub fn balance_of(&self, addr: &Hash) -> Result<u64> {
        Ok(self
            .address_utxos(addr)?
            .iter()
            .map(|(_, o)| o.amount)
            .sum())
    }

    /// Unspent outputs owned by an address (indexed, no full UTXO scan).
    pub fn address_utxos(&self, addr: &Hash) -> Result<Vec<(OutPoint, TxOutput)>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(UTXO_BY_ADDRESS_TABLE)?;
        let mut start = [0u8; 32];
        start.copy_from_slice(addr);
        let mut end = [0u8; 32];
        end.copy_from_slice(addr);
        for b in end.iter_mut().rev() {
            if *b != 0xff {
                *b += 1;
                break;
            }
        }
        let mut out = Vec::new();
        for entry in table.range::<&[u8]>(start.as_slice()..end.as_slice())? {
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
            let utxos = r.open_table(UTXOS_TABLE)?;
            let k = serde_json::to_vec(&op)?;
            if let Some(v) = utxos.get(k.as_slice())? {
                out.push((op, serde_json::from_slice(v.value())?));
            }
        }
        Ok(out)
    }

    /// Addresses that a transaction pays, used to build the explorer index.
    fn output_addresses(tx: &utxo::Transaction) -> Vec<Hash> {
        let mut out = Vec::new();
        for o in &tx.outputs {
            let addr = match &o.lock {
                utxo::OutputLock::PubKeyHash(h) => Some(*h),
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

    /// Validate and atomically commit a new tip block.
    pub fn commit_block(&self, block: &Block) -> Result<()> {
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
        ensure!(
            block.header.merkle_root == compute_merkle_root(&block.txs),
            "merkle_root mismatch"
        );
        if expected_height > 0 {
            if self.full_verification_enabled()? {
                verify_pouw_full(&block.header)?;
            } else {
                consensus::verify_pouw_certificate(&block.header)?;
            }
            // The claimed target must equal the LWMA-retargeted value for this height.
            let recent = self.recent_headers(consensus::LWMA_WINDOW + 1)?;
            let expected = retarget_difficulty_target(&recent, self.target_block_time()?);
            ensure!(
                block.header.difficulty_target == expected,
                "difficulty target mismatch at height {expected_height}"
            );
        }

        // Prove every block challenge in this block against the stored chain.
        let verified_challenges = {
            let mut verified = std::collections::HashSet::new();
            for tx in &block.txs {
                if let TxKind::BlockChallenge { block_height } = tx.kind {
                    let target = self.get_block(block_height)?.ok_or_else(|| {
                        anyhow::anyhow!("block challenge references unknown height {block_height}")
                    })?;
                    ensure!(
                        consensus::commitment_is_forged(&target.header)?,
                        "block challenge at height {block_height} is invalid: commitment is correct"
                    );
                    verified.insert(tx.txid());
                }
            }
            verified
        };

        let mut utxos = self.load_utxo_set()?;
        let reward = block_reward(block.header.height);
        // Totals before applying, for incremental meta counters.
        let spent_outputs: Vec<(OutPoint, TxOutput)> = block
            .txs
            .iter()
            .flat_map(|tx| tx.inputs.iter())
            .filter_map(|input| {
                utxos
                    .entries
                    .get(&input.prev_out)
                    .map(|o| (input.prev_out, o.clone()))
            })
            .collect();
        let spent_sum: u64 = spent_outputs.iter().map(|(_, o)| o.amount).sum();
        let created_sum: u64 = block
            .txs
            .iter()
            .flat_map(|tx| tx.outputs.iter())
            .map(|o| o.amount)
            .sum();
        let created_count: i64 = block.txs.iter().map(|tx| tx.outputs.len() as i64).sum();
        let spent_count: i64 = block.txs.iter().map(|tx| tx.inputs.len() as i64).sum();
        apply_block_txs(&mut utxos, block, reward, &verified_challenges)?;

        let (old_supply, old_count) = self.utxo_totals()?;
        let new_supply = old_supply
            .saturating_add(created_sum)
            .saturating_sub(spent_sum);
        let new_count = (old_count as i64 + created_count - spent_count).max(0) as u64;

        let block_bytes = serde_json::to_vec(block)?;
        let block_hash = block.header.block_hash();
        let new_work = current_work.saturating_add(block_work(&block.header));

        let w = self.db.begin_write()?;
        {
            let mut blocks = w.open_table(BLOCKS_TABLE)?;
            blocks.insert(block.header.height, block_bytes.as_slice())?;

            let mut idx = w.open_table(HASH_TO_HEIGHT_TABLE)?;
            idx.insert(&block_hash, block.header.height)?;

            let mut cbi = w.open_table(COINBASE_INDEX_TABLE)?;
            cbi.insert(&block.txs[0].txid(), block.header.height)?;

            let mut txi = w.open_table(TX_LOCATION_TABLE)?;
            let mut hist = w.open_table(ADDRESS_HISTORY_TABLE)?;
            for tx in &block.txs {
                let txid = tx.txid();
                txi.insert(&txid, block.header.height)?;
                for addr in Self::output_addresses(tx) {
                    let mut key = Vec::with_capacity(72);
                    key.extend_from_slice(&addr);
                    key.extend_from_slice(&block.header.height.to_be_bytes());
                    key.extend_from_slice(&txid);
                    hist.insert(key.as_slice(), &txid)?;
                }
            }

            let mut utxo_tbl = w.open_table(UTXOS_TABLE)?;
            let mut by_addr = w.open_table(UTXO_BY_ADDRESS_TABLE)?;
            for (op, out) in &spent_outputs {
                let k = serde_json::to_vec(op)?;
                utxo_tbl.remove(k.as_slice())?;
                if let Some(addr) = Self::lock_address(&out.lock) {
                    by_addr.remove(Self::utxo_addr_key(&addr, op).as_slice())?;
                }
            }
            for tx in &block.txs {
                let txid = tx.txid();
                for (vout, out) in tx.outputs.iter().enumerate() {
                    let op = OutPoint {
                        txid,
                        vout: vout as u32,
                    };
                    let k = serde_json::to_vec(&op)?;
                    let v = serde_json::to_vec(out)?;
                    utxo_tbl.insert(k.as_slice(), v.as_slice())?;
                    if let Some(addr) = Self::lock_address(&out.lock) {
                        by_addr.insert(
                            Self::utxo_addr_key(&addr, &op).as_slice(),
                            &out.amount.to_le_bytes(),
                        )?;
                    }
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
        ensure!(!blocks.is_empty(), "cannot reorg to empty chain");
        let new_work: u128 = blocks
            .iter()
            .fold(0u128, |acc, b| acc.saturating_add(block_work(&b.header)));

        if let Some((_, _, current_work)) = self.tip()? {
            if new_work <= current_work {
                return Ok(false);
            }
        }

        let mut utxos = UtxoSet::new();
        let mut prev = [0u8; 32];
        let mut headers: Vec<BlockHeader> = Vec::new();
        let target_time = self.target_block_time()?;
        for (i, blk) in blocks.iter().enumerate() {
            ensure!(blk.header.height == i as u64, "non-contiguous reorg height");
            ensure!(blk.header.prev_hash == prev, "broken prev_hash in reorg");
            ensure!(
                blk.header.merkle_root == compute_merkle_root(&blk.txs),
                "merkle_root mismatch in reorg"
            );
            if i > 0 {
                if self.full_verification_enabled()? {
                    verify_pouw_full(&blk.header)?;
                } else {
                    consensus::verify_pouw_certificate(&blk.header)?;
                }
                let expected = retarget_difficulty_target(&headers, target_time);
                ensure!(
                    blk.header.difficulty_target == expected,
                    "difficulty target mismatch in reorg at height {i}"
                );
            }
            let verified_challenges = {
                let mut verified = std::collections::HashSet::new();
                for tx in &blk.txs {
                    if let TxKind::BlockChallenge { block_height } = tx.kind {
                        let target = blocks.get(block_height as usize).ok_or_else(|| {
                            anyhow::anyhow!(
                                "block challenge references unknown height {block_height}"
                            )
                        })?;
                        ensure!(
                            consensus::commitment_is_forged(&target.header)?,
                            "block challenge at height {block_height} is invalid: commitment is correct"
                        );
                        verified.insert(tx.txid());
                    }
                }
                verified
            };
            headers.push(blk.header.clone());
            apply_block_txs(
                &mut utxos,
                blk,
                block_reward(blk.header.height),
                &verified_challenges,
            )?;
            prev = blk.header.block_hash();
        }

        let tip_blk = blocks.last().unwrap();
        let tip_hash = tip_blk.header.block_hash();

        let w = self.db.begin_write()?;
        {
            let mut blk_tbl = w.open_table(BLOCKS_TABLE)?;
            clear_u64_table(&mut blk_tbl)?;
            let mut idx_tbl = w.open_table(HASH_TO_HEIGHT_TABLE)?;
            clear_hash_table(&mut idx_tbl)?;
            let mut cb_tbl = w.open_table(COINBASE_INDEX_TABLE)?;
            clear_hash_table(&mut cb_tbl)?;
            let mut txi_tbl = w.open_table(TX_LOCATION_TABLE)?;
            clear_hash_table(&mut txi_tbl)?;
            let mut hist_tbl = w.open_table(ADDRESS_HISTORY_TABLE)?;
            clear_history_table(&mut hist_tbl)?;

            for blk in blocks {
                let bytes = serde_json::to_vec(blk)?;
                blk_tbl.insert(blk.header.height, bytes.as_slice())?;
                idx_tbl.insert(&blk.header.block_hash(), blk.header.height)?;
                cb_tbl.insert(&blk.txs[0].txid(), blk.header.height)?;
                for tx in &blk.txs {
                    let txid = tx.txid();
                    txi_tbl.insert(&txid, blk.header.height)?;
                    for addr in Self::output_addresses(tx) {
                        let mut key = Vec::with_capacity(72);
                        key.extend_from_slice(&addr);
                        key.extend_from_slice(&blk.header.height.to_be_bytes());
                        key.extend_from_slice(&txid);
                        hist_tbl.insert(key.as_slice(), &txid)?;
                    }
                }
            }

            let mut utxo_tbl = w.open_table(UTXOS_TABLE)?;
            clear_table(&mut utxo_tbl)?;
            let mut by_addr_tbl = w.open_table(UTXO_BY_ADDRESS_TABLE)?;
            clear_amount_table(&mut by_addr_tbl)?;
            for (op, out) in &utxos.entries {
                let k = serde_json::to_vec(op)?;
                let v = serde_json::to_vec(out)?;
                utxo_tbl.insert(k.as_slice(), v.as_slice())?;
                if let Some(addr) = Self::lock_address(&out.lock) {
                    by_addr_tbl.insert(
                        Self::utxo_addr_key(&addr, op).as_slice(),
                        &out.amount.to_le_bytes(),
                    )?;
                }
            }
            let supply: u64 = utxos.entries.values().map(|o| o.amount).sum();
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

fn apply_block_txs(
    utxos: &mut UtxoSet,
    block: &Block,
    reward: u64,
    verified_challenges: &std::collections::HashSet<Hash>,
) -> Result<()> {
    ensure!(!block.txs.is_empty(), "block must contain coinbase tx");
    let mut fees = 0u64;
    for tx in block.txs.iter().skip(1) {
        let verified = verified_challenges.contains(&tx.txid());
        fees += utxos.apply_tx_verified(tx, block.header.height, 0, verified)?;
    }
    utxos.apply_tx(&block.txs[0], block.header.height, reward + fees)?;
    Ok(())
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
        BlockHeader, PouwCertificate, PouwMode, SpotCheck, SPOT_CHECK_COUNT,
    };
    use utxo::{OutputLock, Transaction, TxInput, TxKind, TxOutput, CHALLENGE_WINDOW};

    #[test]
    fn test_indexed_balances_match_full_scan() {
        let path =
            std::env::temp_dir().join(format!("pearlite_bal_test_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = ChainStore::open(&path).unwrap();
        store.set_target_block_time(60).unwrap();

        let key = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let addr_a = utxo::pubkey_hash(&key.verifying_key().to_bytes());
        let addr_b = [0xccu8; 32];
        let easy = [0xffu8; 32];

        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, addr_a);
        store.commit_block(&genesis).unwrap();

        let mut transfer = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: genesis.txs[0].txid(),
                    vout: 0,
                },
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 2_000,
                lock: OutputLock::PubKeyHash(addr_b),
            }],
        };
        transfer.sign_all(&key);
        let b1 = build_block_with_txs(
            1,
            genesis.header.block_hash(),
            easy,
            1_700_000_001,
            vec![transfer],
        );
        store.commit_block(&b1).unwrap();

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
                .filter(|o| matches!(&o.lock, OutputLock::PubKeyHash(h) if *h == addr_b))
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
        store.set_target_block_time(60).unwrap();

        let key = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let addr_a = utxo::pubkey_hash(&key.verifying_key().to_bytes());
        let addr_b = [0xbbu8; 32];
        let easy = [0xffu8; 32];

        let genesis = build_block_to(0, [0u8; 32], easy, 1_700_000_000, addr_a);
        store.commit_block(&genesis).unwrap();
        let genesis_txid = genesis.txs[0].txid();

        // A transfer from A to B in block 1.
        let mut transfer = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: genesis_txid,
                    vout: 0,
                },
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 1_000,
                lock: OutputLock::PubKeyHash(addr_b),
            }],
        };
        transfer.sign_all(&key);
        let transfer_txid = transfer.txid();

        let b1 = build_block_with_txs(
            1,
            genesis.header.block_hash(),
            easy,
            1_700_000_001,
            vec![transfer],
        );
        store.commit_block(&b1).unwrap();

        // txid -> height for every transaction.
        assert_eq!(store.tx_height(&genesis_txid).unwrap(), Some(0));
        assert_eq!(store.tx_height(&transfer_txid).unwrap(), Some(1));
        let (h, tx) = store.get_transaction(&transfer_txid).unwrap().unwrap();
        assert_eq!(h, 1);
        assert_eq!(tx.txid(), transfer_txid);

        // Address history: A is credited at height 0, B at height 1.
        let hist_a = store.address_history(&addr_a, 100).unwrap();
        assert!(hist_a.iter().any(|(h, t)| *h == 0 && *t == genesis_txid));
        let hist_b = store.address_history(&addr_b, 100).unwrap();
        assert!(hist_b.iter().any(|(h, t)| *h == 1 && *t == transfer_txid));

        // Unrelated address has no history.
        assert!(store
            .address_history(&[0x77u8; 32], 100)
            .unwrap()
            .is_empty());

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
                amount: 1000,
                lock: OutputLock::PubKeyHash([1u8; 32]),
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
            store.commit_block(&genesis).unwrap();
            assert_eq!(store.tip().unwrap().unwrap().0, 0);
        }

        // Reopen from disk and verify persistence
        let store = ChainStore::open(&path).unwrap();
        let loaded = store.get_block(0).unwrap().unwrap();
        assert_eq!(loaded, genesis);
        assert_eq!(store.load_utxo_set().unwrap().balance_of(&[1u8; 32]), 1000);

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
        let coinbase = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height),
                lock: OutputLock::PubKeyHash(miner_addr),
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
                let mut h = blake3::Hasher::new();
                for v in &c {
                    h.update(&v.to_le_bytes());
                }
                let commitment = *h.finalize().as_bytes();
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
                    let mut h = blake3::Hasher::new();
                    for v in &c {
                        h.update(&v.to_le_bytes());
                    }
                    *h.finalize().as_bytes()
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
        let challenger = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let challenger_addr = utxo::pubkey_hash(&challenger.verifying_key().to_bytes());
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
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: honest.txs[0].outputs[0].amount,
                lock: OutputLock::PubKeyHash(challenger_addr),
            }],
        };
        bogus.sign_all(&challenger);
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
                pubkey: [0; 32],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: forged.txs[0].outputs[0].amount,
                lock: OutputLock::PubKeyHash(challenger_addr),
            }],
        };
        slash.sign_all(&challenger);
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
                lock: OutputLock::PubKeyHash([3u8; 32]),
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
            let mut h = blake3::Hasher::new();
            for v in &c {
                h.update(&v.to_le_bytes());
            }
            let commitment = *h.finalize().as_bytes();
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
                lock: OutputLock::PubKeyHash([1u8; 32]),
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
}
