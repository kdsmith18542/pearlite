use crate::state::{NodeState, P2pMessage};
use anyhow::Result;
use consensus::Block;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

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
        *cnt += 1;
    }

    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut rx = state.gossip_tx.subscribe();
    let mut last_sync_request = Instant::now() - Duration::from_secs(60);

    if let Ok(Some((height, tip_hash, _))) = state.store.tip() {
        let hello = P2pMessage::Hello { height, tip_hash };
        if let Ok(line) = serde_json::to_string(&hello) {
            let _ = writer.write_all(format!("{line}\n").as_bytes()).await;
        }
    }

    loop {
        tokio::select! {
            line_res = lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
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
                                    let tip_h = state.store.tip().ok().flatten().map(|t| t.0).unwrap_or(0);
                                    let mut blocks = Vec::new();
                                    for h in from_height..=tip_h {
                                        if let Ok(Some(b)) = state.store.get_block(h) {
                                            blocks.push(b);
                                        }
                                    }
                                    if let Ok(s) = serde_json::to_string(&P2pMessage::Blocks(blocks)) {
                                        let _ = writer.write_all(format!("{s}\n").as_bytes()).await;
                                    }
                                }
                                P2pMessage::Blocks(blocks) => {
                                    apply_received_blocks(&state, &blocks);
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
        let _ = state.store.try_reorg_full_chain(blocks);
    } else {
        for blk in blocks {
            if state.store.commit_block(blk).is_err() {
                break;
            }
            state.on_block_committed(blk);
        }
    }
}
