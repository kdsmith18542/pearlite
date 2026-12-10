pub mod blobs;

use anyhow::{ensure, Result};
use consensus::{
    block_reward, block_work, compute_merkle_root, retarget_difficulty_target, verify_pouw_full,
    Block, BlockHeader, TARGET_BLOCK_TIME_SECS,
};
use redb::{Database, ReadableTable, TableDefinition};
use std::path::Path;
use utxo::{Hash, OutPoint, TxOutput, UtxoSet};

const BLOCKS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("blocks");
const HASH_TO_HEIGHT_TABLE: TableDefinition<&[u8; 32], u64> =
    TableDefinition::new("hash_to_height");
const UTXOS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("utxos");
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// Maps `model_hash || input_hash` to the BLAKE3 blob hash holding the serialized job payload.
const JOB_INDEX_TABLE: TableDefinition<&[u8], &[u8; 32]> =
    TableDefinition::new("job_payload_index");

const META_TIP_HEIGHT: &str = "tip_height";
const META_TIP_HASH: &str = "tip_hash";
const META_TOTAL_WORK: &str = "total_work";
const META_TARGET_BLOCK_TIME: &str = "target_block_time";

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
            verify_pouw_full(&block.header)?;
            // The claimed target must equal the LWMA-retargeted value for this height.
            let recent = self.recent_headers(consensus::LWMA_WINDOW + 1)?;
            let expected = retarget_difficulty_target(&recent, self.target_block_time()?);
            ensure!(
                block.header.difficulty_target == expected,
                "difficulty target mismatch at height {expected_height}"
            );
        }

        let mut utxos = self.load_utxo_set()?;
        let reward = block_reward(block.header.height);
        apply_block_txs(&mut utxos, block, reward)?;

        let block_bytes = serde_json::to_vec(block)?;
        let block_hash = block.header.block_hash();
        let new_work = current_work.saturating_add(block_work(&block.header));

        let w = self.db.begin_write()?;
        {
            let mut blocks = w.open_table(BLOCKS_TABLE)?;
            blocks.insert(block.header.height, block_bytes.as_slice())?;

            let mut idx = w.open_table(HASH_TO_HEIGHT_TABLE)?;
            idx.insert(&block_hash, block.header.height)?;

            let mut utxo_tbl = w.open_table(UTXOS_TABLE)?;
            clear_table(&mut utxo_tbl)?;
            for (op, out) in &utxos.entries {
                let k = serde_json::to_vec(op)?;
                let v = serde_json::to_vec(out)?;
                utxo_tbl.insert(k.as_slice(), v.as_slice())?;
            }

            let mut meta = w.open_table(META_TABLE)?;
            meta.insert(
                META_TIP_HEIGHT,
                block.header.height.to_le_bytes().as_slice(),
            )?;
            meta.insert(META_TIP_HASH, block_hash.as_slice())?;
            meta.insert(META_TOTAL_WORK, new_work.to_le_bytes().as_slice())?;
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
                verify_pouw_full(&blk.header)?;
                let expected = retarget_difficulty_target(&headers, target_time);
                ensure!(
                    blk.header.difficulty_target == expected,
                    "difficulty target mismatch in reorg at height {i}"
                );
            }
            headers.push(blk.header.clone());
            apply_block_txs(&mut utxos, blk, block_reward(blk.header.height))?;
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

            for blk in blocks {
                let bytes = serde_json::to_vec(blk)?;
                blk_tbl.insert(blk.header.height, bytes.as_slice())?;
                idx_tbl.insert(&blk.header.block_hash(), blk.header.height)?;
            }

            let mut utxo_tbl = w.open_table(UTXOS_TABLE)?;
            clear_table(&mut utxo_tbl)?;
            for (op, out) in &utxos.entries {
                let k = serde_json::to_vec(op)?;
                let v = serde_json::to_vec(out)?;
                utxo_tbl.insert(k.as_slice(), v.as_slice())?;
            }

            let mut meta = w.open_table(META_TABLE)?;
            meta.insert(
                META_TIP_HEIGHT,
                tip_blk.header.height.to_le_bytes().as_slice(),
            )?;
            meta.insert(META_TIP_HASH, tip_hash.as_slice())?;
            meta.insert(META_TOTAL_WORK, new_work.to_le_bytes().as_slice())?;
        }
        w.commit()?;
        Ok(true)
    }
}

fn apply_block_txs(utxos: &mut UtxoSet, block: &Block, reward: u64) -> Result<()> {
    ensure!(!block.txs.is_empty(), "block must contain coinbase tx");
    let mut fees = 0u64;
    for tx in block.txs.iter().skip(1) {
        fees += utxos.apply_tx(tx, block.header.height, 0)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use consensus::{
        compute_spot_check_dot, compute_work_hash, derive_spot_check_indices, generate_matrices,
        BlockHeader, PouwCertificate, PouwMode, SpotCheck, SPOT_CHECK_COUNT,
    };
    use utxo::{OutputLock, Transaction, TxKind, TxOutput};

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
        let coinbase = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height),
                lock: OutputLock::PubKeyHash([1u8; 32]),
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
