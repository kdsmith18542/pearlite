use anyhow::Result;
use consensus::{
    block_reward, compute_merkle_root, retarget_difficulty_target, Block, BlockHeader,
    PouwCertificate, PouwMode, LWMA_WINDOW,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use storage::ChainStore;
use tokio::sync::broadcast;
use utxo::{Hash, OutputLock, Transaction, TxKind, TxOutput};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum P2pMessage {
    Hello { height: u64, tip_hash: Hash },
    GetBlocks { from_height: u64 },
    Blocks(Vec<Block>),
    NewBlock(Box<Block>),
    NewTx(Transaction),
}

pub struct NodeState {
    pub store: ChainStore,
    pub mempool: Mutex<Vec<Transaction>>,
    pub gossip_tx: broadcast::Sender<P2pMessage>,
    pub peer_count: Mutex<usize>,
    pub target_block_time_secs: u64,
}

impl NodeState {
    pub fn new(store: ChainStore, target_block_time_secs: u64) -> Arc<Self> {
        let (gossip_tx, _) = broadcast::channel(128);
        Arc::new(Self {
            store,
            mempool: Mutex::new(Vec::new()),
            gossip_tx,
            peer_count: Mutex::new(0),
            target_block_time_secs,
        })
    }

    pub fn ensure_genesis(&self, genesis_addr: Hash) -> Result<()> {
        if self.store.tip()?.is_some() {
            return Ok(());
        }
        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        let cb = Transaction {
            kind: TxKind::Coinbase { height: 0 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(0),
                lock: OutputLock::PubKeyHash(genesis_addr),
            }],
        };
        let genesis = Block {
            header: BlockHeader {
                height: 0,
                prev_hash: [0u8; 32],
                merkle_root: compute_merkle_root(std::slice::from_ref(&cb)),
                timestamp: 1_700_000_000,
                difficulty_target: easy,
                nonce: 0,
                pouw_cert: PouwCertificate {
                    mode: PouwMode::FallbackGemm,
                    matrix_dim: 8,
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
            self.target_block_time_secs,
        ))
    }

    pub fn add_to_mempool(&self, tx: Transaction) -> Result<Hash> {
        let txid = tx.txid();
        let mut utxos = self.store.load_utxo_set()?;
        let height = self.store.tip()?.map(|(h, _, _)| h + 1).unwrap_or(1);
        utxos.apply_tx(&tx, height, 0)?;

        let mut pool = self.mempool.lock().unwrap();
        if !pool.iter().any(|existing| existing.txid() == txid) {
            pool.push(tx.clone());
            let _ = self.gossip_tx.send(P2pMessage::NewTx(tx));
        }
        Ok(txid)
    }

    pub fn drain_mempool(&self) -> Vec<Transaction> {
        let mut pool = self.mempool.lock().unwrap();
        std::mem::take(&mut *pool)
    }
}
