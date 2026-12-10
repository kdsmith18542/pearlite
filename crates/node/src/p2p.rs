use crate::state::{NodeState, P2pMessage, MAX_TX_BYTES};
use anyhow::Result;
use consensus::Block;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// Maximum concurrent peers (devnet-scale DoS guard).
pub const MAX_PEERS: usize = 64;
/// Maximum accepted P2P line length; longer lines terminate the connection.
pub const MAX_P2P_LINE: usize = 16 * 1024 * 1024;
/// Per-peer message budget per second (burst included).
pub const MAX_PEER_MSGS_PER_SEC: u32 = 64;
/// Maximum blocks returned in one sync response.
pub const MAX_SYNC_BLOCKS: u64 = 2_000;
/// Minimum spacing between `GetBlocks` requests served to one peer. Each one can
/// return up to `MAX_SYNC_BLOCKS` blocks read from disk, so without a limit a
/// peer could ask 64 times a second and turn the node into a bandwidth amplifier.
pub const MIN_GETBLOCKS_INTERVAL: Duration = Duration::from_millis(500);
/// Most blocks buffered from one peer while downloading a fork longer than one
/// sync response. The fork is validated as a whole once complete.
pub const MAX_PENDING_SYNC_BLOCKS: usize = 200_000;
/// Locator hashes accepted from a peer (a real locator is ~log2(height) + 10).
pub const MAX_LOCATOR_HASHES: usize = 128;

/// A fork being downloaded from one peer in `MAX_SYNC_BLOCKS` chunks.
#[derive(Default)]
pub(crate) struct SyncBuffer {
    fork_height: u64,
    blocks: Vec<Block>,
}

fn locator_request(state: &NodeState) -> Option<String> {
    let locator = state.store.block_locator().ok()?;
    serde_json::to_string(&P2pMessage::GetBlocksLocator { locator }).ok()
}

/// Up to `MAX_SYNC_BLOCKS` canonical blocks starting at `from_height`.
fn blocks_from(state: &NodeState, from_height: u64) -> Vec<Block> {
    let tip_h = state.store.tip().ok().flatten().map(|t| t.0).unwrap_or(0);
    let mut blocks = Vec::new();
    if from_height <= tip_h {
        let last = from_height
            .saturating_add(MAX_SYNC_BLOCKS.saturating_sub(1))
            .min(tip_h);
        for h in from_height..=last {
            if let Ok(Some(b)) = state.store.get_block(h) {
                blocks.push(b);
            }
        }
    }
    blocks
}

/// Handle one `Blocks` response. Blocks that extend our tip are committed
/// directly; a fork is buffered until the peer's last chunk arrives and then
/// validated as one reorg from its fork point, so forks longer than one
/// response can still win on total work. Returns the next height to request.
pub(crate) fn handle_blocks_chunk(
    state: &NodeState,
    buf: &mut SyncBuffer,
    blocks: Vec<Block>,
) -> Option<u64> {
    handle_blocks_chunk_sized(state, buf, blocks, MAX_SYNC_BLOCKS)
}

fn handle_blocks_chunk_sized(
    state: &NodeState,
    buf: &mut SyncBuffer,
    blocks: Vec<Block>,
    chunk_size: u64,
) -> Option<u64> {
    let Some(first) = blocks.first() else {
        // An empty reply ends a fork whose length is a multiple of the chunk size.
        if !buf.blocks.is_empty() {
            finish_fork(state, buf);
        }
        return None;
    };
    let full_chunk = blocks.len() as u64 == chunk_size;
    let next = blocks.last().map(|b| b.header.height.saturating_add(1));

    if buf.blocks.is_empty() {
        let (tip_h, tip_hash, _) = state.store.tip().ok().flatten()?;
        let h = first.header.height;
        if h == tip_h + 1 && first.header.prev_hash == tip_hash {
            for blk in &blocks {
                if state.store.commit_block(blk).is_err() {
                    return None;
                }
                state.on_block_committed(blk);
            }
            return if full_chunk { next } else { None };
        }
        // A fork must branch off a block we hold (or replace from genesis).
        if h > 0 {
            let connects = state
                .store
                .get_block(h - 1)
                .ok()
                .flatten()
                .is_some_and(|b| b.header.block_hash() == first.header.prev_hash);
            if !connects {
                return None;
            }
        }
        buf.fork_height = h;
    } else {
        let last = buf.blocks.last().expect("non-empty");
        if first.header.height != last.header.height + 1
            || first.header.prev_hash != last.header.block_hash()
        {
            // The peer's chain changed mid-download; start over next time.
            *buf = SyncBuffer::default();
            return None;
        }
    }

    // Cheap screen before buffering: every block must carry valid work for its
    // claimed target. Full validation happens in the reorg.
    if buf.blocks.len() + blocks.len() > MAX_PENDING_SYNC_BLOCKS
        || blocks
            .iter()
            .filter(|b| b.header.height > 0)
            .any(|b| consensus::verify_pouw_certificate(&b.header).is_err())
    {
        *buf = SyncBuffer::default();
        return None;
    }
    buf.blocks.extend(blocks);
    if full_chunk {
        return next;
    }

    finish_fork(state, buf);
    None
}

/// Validate a fully downloaded fork as one reorg from its fork point.
fn finish_fork(state: &NodeState, buf: &mut SyncBuffer) {
    let pending = std::mem::take(buf);
    if state
        .store
        .try_reorg_from(pending.fork_height, &pending.blocks)
        .unwrap_or(false)
    {
        state.revalidate_mempool();
    }
}

/// Read one newline-delimited message, refusing to buffer more than `max` bytes.
pub(crate) async fn read_line_max<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<Option<String>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut limited = reader.take(max as u64 + 1);
    let n = limited.read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "p2p message too large",
        ));
    }
    while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
        buf.pop();
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<String>> {
    read_line_max(reader, MAX_P2P_LINE).await
}

pub async fn start_p2p(
    listen_addr: String,
    seed_peers: Vec<String>,
    state: Arc<NodeState>,
) -> Result<()> {
    let listener = TcpListener::bind(&listen_addr).await?;
    println!("P2P listening on {listen_addr}");

    for peer in seed_peers {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            if let Ok(stream) = TcpStream::connect(&peer).await {
                handle_peer(stream, st).await;
            }
        });
    }

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                handle_peer(stream, st).await;
            });
        }
    });

    Ok(())
}

async fn handle_peer(stream: TcpStream, state: Arc<NodeState>) {
    {
        let mut cnt = state.peer_count.lock().unwrap();
        if *cnt >= MAX_PEERS {
            return;
        }
        *cnt += 1;
    }

    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut rx = state.gossip_tx.subscribe();
    let mut last_sync_request = Instant::now() - Duration::from_secs(60);
    let mut last_getblocks_served = Instant::now() - Duration::from_secs(60);
    let mut sync = SyncBuffer::default();
    let mut rate_window = Instant::now();
    let mut rate_count = 0u32;

    if let Ok(Some((height, tip_hash, _))) = state.store.tip() {
        let hello = P2pMessage::Hello { height, tip_hash };
        if let Ok(line) = serde_json::to_string(&hello) {
            let _ = writer.write_all(format!("{line}\n").as_bytes()).await;
        }
    }

    loop {
        tokio::select! {
            line_res = read_bounded_line(&mut reader) => {
                match line_res {
                    Ok(Some(line)) => {
                        // Reject oversized NewTx before JSON deserialization.
                        if line.contains("NewTx") && line.len() > MAX_TX_BYTES + 256 {
                            continue;
                        }
                        if rate_window.elapsed() >= Duration::from_secs(1) {
                            rate_window = Instant::now();
                            rate_count = 0;
                        }
                        rate_count = rate_count.saturating_add(1);
                        if rate_count > MAX_PEER_MSGS_PER_SEC {
                            // Throttle, don't disconnect: a busy peer can catch up
                            // on the next window without a reconnect storm.
                            continue;
                        }
                        if let Ok(msg) = serde_json::from_str::<P2pMessage>(&line) {
                            match msg {
                                P2pMessage::Hello { height, .. } => {
                                    let local_h = state.store.tip().ok().flatten().map(|t| t.0).unwrap_or(0);
                                    if height > local_h {
                                        if let Some(s) = locator_request(&state) {
                                            let _ = writer.write_all(format!("{s}\n").as_bytes()).await;
                                        }
                                    }
                                }
                                P2pMessage::GetBlocks { from_height } => {
                                    if last_getblocks_served.elapsed() < MIN_GETBLOCKS_INTERVAL {
                                        continue;
                                    }
                                    last_getblocks_served = Instant::now();
                                    let blocks = blocks_from(&state, from_height);
                                    if let Ok(s) = serde_json::to_string(&P2pMessage::Blocks(blocks)) {
                                        let _ = writer.write_all(format!("{s}\n").as_bytes()).await;
                                    }
                                }
                                P2pMessage::GetBlocksLocator { locator } => {
                                    if last_getblocks_served.elapsed() < MIN_GETBLOCKS_INTERVAL {
                                        continue;
                                    }
                                    last_getblocks_served = Instant::now();
                                    // Start after the newest hash we share; genesis if none.
                                    let from_height = locator
                                        .iter()
                                        .take(MAX_LOCATOR_HASHES)
                                        .find_map(|h| state.store.canonical_height_of(h).ok().flatten())
                                        .map(|h| h + 1)
                                        .unwrap_or(0);
                                    let blocks = blocks_from(&state, from_height);
                                    if let Ok(s) = serde_json::to_string(&P2pMessage::Blocks(blocks)) {
                                        let _ = writer.write_all(format!("{s}\n").as_bytes()).await;
                                    }
                                }
                                P2pMessage::Blocks(blocks) => {
                                    if let Some(from_height) = handle_blocks_chunk(&state, &mut sync, blocks) {
                                        let req = P2pMessage::GetBlocks { from_height };
                                        if let Ok(s) = serde_json::to_string(&req) {
                                            let _ = writer.write_all(format!("{s}\n").as_bytes()).await;
                                        }
                                    }
                                }
                                P2pMessage::NewBlock(blk) => {
                                    if state.store.commit_block(&blk).is_ok() {
                                        state.on_block_committed(&blk);
                                        let _ = state.gossip_tx.send(P2pMessage::NewBlock(blk));
                                    } else if last_sync_request.elapsed() >= Duration::from_secs(5) {
                                        // Competing fork: ask for the peer's blocks after
                                        // our last shared block so the heaviest-work reorg
                                        // can decide.
                                        last_sync_request = Instant::now();
                                        if let Some(s) = locator_request(&state) {
                                            let _ =
                                                writer.write_all(format!("{s}\n").as_bytes()).await;
                                        }
                                    }
                                }
                                P2pMessage::NewTx(tx) => {
                                    let _ = state.add_peer_tx(tx);
                                }
                                P2pMessage::NewJobPayload(payload) => {
                                    let _ = state.register_peer_job_payload(payload);
                                }
                            }
                        }
                    }
                    _ => break,
                }
            }
            gossip_res = rx.recv() => {
                if let Ok(msg) = gossip_res {
                    if let Ok(s) = serde_json::to_string(&msg) {
                        if writer.write_all(format!("{s}\n").as_bytes()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }

    let mut cnt = state.peer_count.lock().unwrap();
    *cnt = cnt.saturating_sub(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use consensus::{block_reward, compute_merkle_root, Block};
    use pouw_miner::{mine_header, ComputeBackend, MineParams};
    use storage::{blobs::BlobStore, ChainStore};
    use utxo::{OutputLock, Transaction, TxKind, TxOutput};

    fn node(name: &str) -> (std::path::PathBuf, Arc<NodeState>) {
        let dir = std::env::temp_dir().join(format!("pearlite_p2p_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ChainStore::open(dir.join("chain.redb")).unwrap();
        let blobs = BlobStore::open(dir.join("blobs")).unwrap();
        let state = NodeState::new(store, blobs, 60);
        state.store.set_coinbase_bond_required(false).unwrap();
        state.ensure_genesis([0u8; 32]).unwrap();
        (dir, state)
    }

    fn mine(state: &NodeState, backend: &ComputeBackend, miner: utxo::Hash) {
        let (tip_h, tip_hash, _) = state.store.tip().unwrap().unwrap();
        let height = tip_h + 1;
        let cb = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height),
                lock: OutputLock::PqcHash(miner),
            }],
        };
        let header = mine_header(
            backend,
            MineParams {
                height,
                prev_hash: tip_hash,
                merkle_root: compute_merkle_root(std::slice::from_ref(&cb)),
                timestamp: 1_700_000_000 + height * 60,
                difficulty_target: state.next_difficulty_target().unwrap(),
                mode: consensus::PouwMode::FallbackGemm,
                matrix_dim: consensus::POUW_MATRIX_DIM,
                accept_target: None,
                nonce_start: 0,
            },
        );
        state
            .store
            .commit_block(&Block {
                header,
                txs: vec![cb],
            })
            .unwrap();
    }

    #[test]
    fn test_fork_longer_than_one_response_wins_by_work() {
        let backend = ComputeBackend::new_auto();
        let (dir_a, a) = node("a");
        let (dir_b, b) = node("b");
        for _ in 0..3 {
            mine(&a, &backend, [0xaa; 32]);
        }
        for _ in 0..5 {
            mine(&b, &backend, [0xbb; 32]);
        }

        // B answers A's locator: they share only genesis, so B sends from height 1.
        let locator = a.store.block_locator().unwrap();
        let shared = locator
            .iter()
            .find_map(|h| b.store.canonical_height_of(h).unwrap())
            .unwrap();
        assert_eq!(shared, 0);

        // Chunks of 2: [1,2] and [3,4] are full, so A asks for more; [5] ends it.
        let mut buf = SyncBuffer::default();
        let chunk = |from: u64, to: u64| -> Vec<Block> {
            (from..=to)
                .map(|h| b.store.get_block(h).unwrap().unwrap())
                .collect()
        };
        assert_eq!(
            handle_blocks_chunk_sized(&a, &mut buf, chunk(1, 2), 2),
            Some(3)
        );
        assert_eq!(
            handle_blocks_chunk_sized(&a, &mut buf, chunk(3, 4), 2),
            Some(5)
        );
        // Nothing is applied until the fork is complete.
        assert_eq!(a.store.tip().unwrap().unwrap().0, 3);
        assert_eq!(
            handle_blocks_chunk_sized(&a, &mut buf, chunk(5, 5), 2),
            None
        );
        assert_eq!(
            a.store.tip().unwrap().unwrap(),
            b.store.tip().unwrap().unwrap()
        );

        // A lighter fork delivered the same way never replaces the heavier chain.
        let (dir_c, c) = node("c");
        mine(&c, &backend, [0xcc; 32]);
        let mut buf = SyncBuffer::default();
        let light = vec![c.store.get_block(1).unwrap().unwrap()];
        assert_eq!(handle_blocks_chunk_sized(&a, &mut buf, light, 2), None);
        assert_eq!(a.store.tip().unwrap().unwrap().0, 5);

        for dir in [dir_a, dir_b, dir_c] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
