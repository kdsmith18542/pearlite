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
                                        let req = P2pMessage::GetBlocks { from_height: 0 };
                                        if let Ok(s) = serde_json::to_string(&req) {
                                            let _ = writer.write_all(format!("{s}\n").as_bytes()).await;
                                        }
                                    }
                                }
                                P2pMessage::GetBlocks { from_height } => {
                                    if last_getblocks_served.elapsed() < MIN_GETBLOCKS_INTERVAL {
                                        continue;
                                    }
                                    last_getblocks_served = Instant::now();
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
                                    if let Ok(s) = serde_json::to_string(&P2pMessage::Blocks(blocks)) {
                                        let _ = writer.write_all(format!("{s}\n").as_bytes()).await;
                                    }
                                }
                                P2pMessage::Blocks(blocks) => {
                                    let next = blocks
                                        .last()
                                        .map(|b| b.header.height.saturating_add(1));
                                    apply_received_blocks(&state, &blocks);
                                    if blocks.len() as u64 == MAX_SYNC_BLOCKS {
                                        if let Some(from_height) = next {
                                            let req = P2pMessage::GetBlocks { from_height };
                                            if let Ok(s) = serde_json::to_string(&req) {
                                                let _ = writer
                                                    .write_all(format!("{s}\n").as_bytes())
                                                    .await;
                                            }
                                        }
                                    }
                                }
                                P2pMessage::NewBlock(blk) => {
                                    if state.store.commit_block(&blk).is_ok() {
                                        state.on_block_committed(&blk);
                                        let _ = state.gossip_tx.send(P2pMessage::NewBlock(blk));
                                    } else if last_sync_request.elapsed() >= Duration::from_secs(5) {
                                        // Competing fork at the same height: pull the peer's
                                        // full chain so the heaviest-work reorg can decide.
                                        last_sync_request = Instant::now();
                                        let req = P2pMessage::GetBlocks { from_height: 0 };
                                        if let Ok(s) = serde_json::to_string(&req) {
                                            let _ =
                                                writer.write_all(format!("{s}\n").as_bytes()).await;
                                        }
                                    }
                                }
                                P2pMessage::NewTx(tx) => {
                                    let _ = state.add_to_mempool(tx);
                                }
                                P2pMessage::NewJobPayload(payload) => {
                                    let _ = state.register_job_payload(payload, false);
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

fn apply_received_blocks(state: &NodeState, blocks: &[Block]) {
    if blocks.is_empty() {
        return;
    }
    if blocks[0].header.height == 0 {
        if state.store.try_reorg_full_chain(blocks).unwrap_or(false) {
            state.revalidate_mempool();
        }
    } else {
        for blk in blocks {
            if state.store.commit_block(blk).is_err() {
                break;
            }
            state.on_block_committed(blk);
        }
    }
}
