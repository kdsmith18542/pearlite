use crate::state::{NodeState, P2pMessage, MAX_JOB_PAYLOADS, MAX_MEMPOOL_TXS};
use anyhow::Result;
use consensus::{Block, BlockHeader};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// Maximum concurrent peers (devnet-scale DoS guard).
pub const MAX_PEERS: usize = 64;
/// Inbound peers allowed, so the node can always dial out to its own peers.
pub const MAX_INBOUND_PEERS: usize = 48;
/// Inbound peers allowed from one address (IPv6 is grouped by /64 so one
/// subscriber cannot bypass the limit with an address inside its prefix;
/// IPv4-mapped IPv6 counts as its IPv4 address; loopback is exempt for devnets).
pub const MAX_INBOUND_PER_IP: usize = 4;
/// Time a new peer has to send its `Hello`.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// A peer that sends nothing for this long is disconnected. Peers send a
/// `Hello` every `PEER_PING_INTERVAL`, so live peers never reach it.
pub const PEER_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Keepalive interval; the `Hello` also tells the peer our current tip.
pub const PEER_PING_INTERVAL: Duration = Duration::from_secs(60);
/// A peer that does not accept a message for this long is disconnected.
pub const PEER_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Delay before re-dialing a configured peer whose connection ended.
pub const PEER_RECONNECT_DELAY: Duration = Duration::from_secs(30);
/// Maximum accepted P2P line length; longer lines terminate the connection.
pub const MAX_P2P_LINE: usize = 16 * 1024 * 1024;
/// Per-peer message budget per second (burst included).
pub const MAX_PEER_MSGS_PER_SEC: u32 = 64;
/// Pause after a transient accept error before listening again.
const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);
/// A `NewTx` line is JSON where byte fields become number arrays, so it is
/// several times larger than the canonical transaction it carries. Comparing the
/// line length against the canonical limit dropped every transfer above roughly
/// 20 KB; this bound is deliberately loose, and the canonical size is checked
/// again after deserialization.
const MAX_TX_LINE_BYTES: usize = crate::state::MAX_TX_BYTES * 6;
/// Maximum blocks returned in one sync response.
pub const MAX_SYNC_BLOCKS: u64 = 2_000;
/// Minimum spacing between `GetBlocks` requests served to one peer. Each one can
/// return up to `MAX_SYNC_BLOCKS` blocks read from disk, so without a limit a
/// peer could ask 64 times a second and turn the node into a bandwidth amplifier.
pub const MIN_GETBLOCKS_INTERVAL: Duration = Duration::from_millis(500);
/// Most blocks buffered from one peer while downloading a fork longer than one
/// sync response. The fork is validated as a whole once complete.
pub const MAX_PENDING_SYNC_BLOCKS: usize = 200_000;
/// Most canonical bytes buffered from one peer for a pending fork.
pub const MAX_PENDING_SYNC_BYTES: usize = 256 * 1024 * 1024;
/// Global cap on fork-buffer bytes across every peer. The per-peer cap alone let
/// 48 inbound peers account for 12 GiB, so this bounds it for the whole node.
pub const MAX_TOTAL_PENDING_SYNC_BYTES: u64 = 512 * 1024 * 1024;
/// Deadline for one complete line. An idle timeout alone let a peer dribble bytes
/// to keep a large partial buffer resident; a large `Blocks` line still arrives
/// well inside this on any usable link.
const PEER_LINE_DEADLINE: Duration = Duration::from_secs(120);
/// Locator hashes accepted from a peer (a real locator is ~log2(height) + 10).
pub const MAX_LOCATOR_HASHES: usize = 128;
/// Largest serialized `Blocks` reply. Half the line limit, so the receiver never
/// drops it as oversized and the sender never builds a huge reply per request.
pub const MAX_SYNC_REPLY_BYTES: usize = MAX_P2P_LINE / 2;

/// A fork being downloaded from one peer in `MAX_SYNC_BLOCKS` chunks.
#[derive(Default)]
pub(crate) struct SyncBuffer {
    fork_height: u64,
    blocks: Vec<Block>,
    bytes: usize,
    /// Node-wide byte budget; held bytes are released when the buffer resets.
    budget: Option<std::sync::Arc<crate::state::SyncBudget>>,
    /// Bytes this buffer currently reserves from `budget`.
    reserved: u64,
    /// The last `LWMA_WINDOW + 1` headers before the next expected block (local
    /// headers below the fork point, then buffered ones), used to check each
    /// buffered block's difficulty target and timestamp.
    context: Vec<BlockHeader>,
    /// Set when the peer sent blocks no honest node produces (broken links
    /// inside a chunk, a fork at height 0, a header that fails the work or
    /// target screen). The connection handler reads and clears it.
    misbehaved: bool,
}

impl SyncBuffer {
    /// Drop the buffered fork but keep the node-wide budget. Replacing the
    /// buffer with `SyncBuffer::default()` released the reserved bytes but also
    /// lost the budget handle, so every later chunk from that peer went
    /// uncounted against the global cap.
    fn reset(&mut self) {
        let mut fresh = SyncBuffer::default();
        fresh.budget = self.budget.clone();
        // The old buffer is dropped here and releases its reservation.
        *self = fresh;
    }

    /// Reset after invalid data, and flag the peer for a misbehaviour penalty.
    fn reject(&mut self) {
        self.reset();
        self.misbehaved = true;
    }
}

impl Drop for SyncBuffer {
    fn drop(&mut self) {
        if self.reserved > 0 {
            if let Some(budget) = &self.budget {
                budget.release(self.reserved);
            }
        }
    }
}

/// Local canonical headers for heights `below - count .. below`.
fn headers_below(state: &NodeState, below: u64, count: usize) -> Option<Vec<BlockHeader>> {
    let start = below.saturating_sub(count as u64);
    (start..below)
        .map(|h| state.store.get_block(h).ok().flatten().map(|b| b.header))
        .collect()
}

/// Header checks a fork block must pass before it is buffered: full work, the
/// difficulty target the chain rule requires after `context`, the median-time-past
/// bound, and the same future-drift limit block acceptance applies (a block from
/// beyond the clock is invalid, so buffering it only wastes memory). Without them,
/// blocks with a self-chosen easy target cost nothing to make.
fn screen_fork_header(context: &[BlockHeader], header: &BlockHeader, now: u64) -> bool {
    let expected =
        consensus::retarget_difficulty_target(context, consensus::TARGET_BLOCK_TIME_SECS);
    header.difficulty_target == expected
        && header.timestamp > consensus::median_time_past(context).unwrap_or(0)
        && header.timestamp <= now.saturating_add(consensus::MAX_FUTURE_DRIFT_SECS)
        && consensus::verify_pouw_full(header).is_ok()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn locator_request(state: &NodeState) -> Option<String> {
    let locator = state.store.block_locator().ok()?;
    serde_json::to_string(&P2pMessage::GetBlocksLocator { locator }).ok()
}

/// Canonical blocks from `from_height` for a sync reply: at most
/// `MAX_SYNC_BLOCKS`, and at most `MAX_SYNC_REPLY_BYTES` serialized.
fn blocks_from(state: &NodeState, from_height: u64) -> Vec<Block> {
    blocks_from_capped(state, from_height, MAX_SYNC_REPLY_BYTES)
}

/// Like [`blocks_from`] with an explicit byte budget. The first block is always
/// included so sync keeps moving even past an unusually large block.
fn blocks_from_capped(state: &NodeState, from_height: u64, max_bytes: usize) -> Vec<Block> {
    let tip_h = state.store.tip().ok().flatten().map(|t| t.0).unwrap_or(0);
    let mut blocks = Vec::new();
    let mut bytes = 0usize;
    if from_height <= tip_h {
        let last = from_height
            .saturating_add(MAX_SYNC_BLOCKS.saturating_sub(1))
            .min(tip_h);
        for h in from_height..=last {
            let Ok(Some(b)) = state.store.get_block(h) else {
                break;
            };
            let size = serde_json::to_vec(&b)
                .map(|v| v.len())
                .unwrap_or(usize::MAX);
            if !blocks.is_empty() && bytes.saturating_add(size) > max_bytes {
                break;
            }
            bytes = bytes.saturating_add(size);
            blocks.push(b);
        }
    }
    blocks
}

/// Handle one `Blocks` response. Blocks that extend our tip are committed
/// directly; a fork is buffered until the peer sends an empty reply and is then
/// validated as one reorg from its fork point, so forks longer than one response
/// can still win on total work. Returns the next height to request.
pub(crate) fn handle_blocks_chunk(
    state: &NodeState,
    buf: &mut SyncBuffer,
    blocks: Vec<Block>,
) -> Option<u64> {
    let Some(first) = blocks.first() else {
        // An empty reply means the peer has nothing more: apply the fork.
        if !buf.blocks.is_empty() {
            finish_fork(state, buf);
        }
        return None;
    };
    // Replies can be cut short by the byte cap, so a short reply does not mean
    // the peer has nothing more: keep asking until it sends an empty reply.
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
            return next;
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
        let context = headers_below(state, h, consensus::LWMA_WINDOW + 1)?;
        buf.fork_height = h;
        buf.context = context;
    } else {
        let last = buf.blocks.last().expect("non-empty");
        if first.header.height != last.header.height + 1
            || first.header.prev_hash != last.header.block_hash()
        {
            // The peer's chain changed mid-download; start over next time.
            buf.reset();
            return None;
        }
    }

    // Screen before buffering: full work at the difficulty the chain rule
    // requires, so a buffered fork costs its sender real mining work. Full
    // transaction validation happens in the reorg.
    if buf.blocks.len() + blocks.len() > MAX_PENDING_SYNC_BLOCKS {
        buf.reset();
        return None;
    }
    // What the next block must be: continue the buffered run, or start the fork at
    // the first block (whose own height/prev were checked by the caller).
    let mut expected = match buf.blocks.last() {
        Some(last) => (last.header.height + 1, last.header.block_hash()),
        None => (first.header.height, first.header.prev_hash),
    };
    let now = now_secs();
    for blk in &blocks {
        // Heights and prev links must be contiguous inside one chunk too: only the
        // first block was previously checked, so a peer could glue unrelated blocks
        // together and leave the final reorg to discover it after buffering
        // megabytes.
        if blk.header.height != expected.0 || blk.header.prev_hash != expected.1 {
            buf.reject();
            return None;
        }
        // A fork chunk can never legitimately contain height 0: every node creates
        // its own genesis at startup and the handshake pins which one, so a block
        // claiming height 0 in a fork is a different chain.
        if blk.header.height == 0 {
            buf.reject();
            return None;
        }
        if !screen_fork_header(&buf.context, &blk.header, now) {
            buf.reject();
            return None;
        }
        buf.bytes = buf.bytes.saturating_add(consensus::block_size_bytes(blk));
        if buf.bytes > MAX_PENDING_SYNC_BYTES {
            buf.reset();
            return None;
        }
        // Charge the block against the node-wide budget so peers cannot each claim
        // the per-peer limit and multiply it.
        let size = consensus::block_size_bytes(blk) as u64;
        if let Some(budget) = &buf.budget {
            if !budget.try_reserve(size) {
                buf.reset();
                return None;
            }
            buf.reserved = buf.reserved.saturating_add(size);
        }
        buf.context.push(blk.header.clone());
        if buf.context.len() > consensus::LWMA_WINDOW + 1 {
            buf.context.remove(0);
        }
        expected = (blk.header.height + 1, blk.header.block_hash());
    }
    buf.blocks.extend(blocks);
    next
}

/// Validate a fully downloaded fork as one reorg from its fork point.
fn finish_fork(state: &NodeState, buf: &mut SyncBuffer) {
    // Keep the budget handle on the live buffer; `pending` releases its
    // reservation when it is dropped at the end of this function.
    let budget = buf.budget.clone();
    let pending = std::mem::take(buf);
    buf.budget = budget;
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
    // Two bytes of headroom so a line whose content is exactly `max` bytes still
    // fits with its "\r\n"; the limit is applied to the content, not the framing.
    let mut limited = reader.take(max.saturating_add(2) as u64);
    let n = limited.read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Ok(None);
    }
    while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
        buf.pop();
    }
    if buf.len() > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "p2p message too large",
        ));
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<String>> {
    read_line_max(reader, MAX_P2P_LINE).await
}

/// Canonical spelling of a peer address for limits and bans: `::ffff:a.b.c.d`
/// collapses to the same IPv4 address. Loopback spellings stay loopback.
pub(crate) fn canonical_peer_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V4(v4) => std::net::IpAddr::V4(v4),
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => std::net::IpAddr::V6(v6),
        },
    }
}

/// Key used by the per-address inbound limit. IPv6 addresses are grouped by
/// their /64 prefix; loopback keeps its exact address so it stays exempt.
pub(crate) fn peer_limit_key(ip: std::net::IpAddr) -> std::net::IpAddr {
    match canonical_peer_ip(ip) {
        std::net::IpAddr::V4(v4) => std::net::IpAddr::V4(v4),
        std::net::IpAddr::V6(v6) if v6.is_loopback() => std::net::IpAddr::V6(v6),
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments();
            std::net::IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// One connection's claim on a peer slot, released when dropped.
pub(crate) struct PeerSlot {
    state: Arc<NodeState>,
    /// Already normalised with [`peer_limit_key`], so Drop decrements the
    /// exact map entry acquire incremented.
    inbound_ip: Option<std::net::IpAddr>,
}

impl PeerSlot {
    /// `inbound_ip` is the remote address of an inbound connection, or `None`
    /// for a connection we dialed.
    pub(crate) fn acquire(
        state: &Arc<NodeState>,
        inbound_ip: Option<std::net::IpAddr>,
    ) -> Option<Self> {
        let mut total = state.peer_count.lock().unwrap_or_else(|e| e.into_inner());
        if *total >= MAX_PEERS {
            return None;
        }
        let limit_ip = inbound_ip.map(peer_limit_key);
        if let Some(ip) = inbound_ip {
            if state.peer_scores.is_banned(canonical_peer_ip(ip)) {
                return None;
            }
        }
        if let Some(ip) = limit_ip {
            let mut inbound = state
                .inbound_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if inbound.values().sum::<usize>() >= MAX_INBOUND_PEERS {
                return None;
            }
            let from_ip = inbound.entry(ip).or_insert(0);
            if *from_ip >= MAX_INBOUND_PER_IP && !ip.is_loopback() {
                return None;
            }
            *from_ip += 1;
        }
        *total += 1;
        Some(Self {
            state: Arc::clone(state),
            inbound_ip: limit_ip,
        })
    }
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        let mut total = self
            .state
            .peer_count
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *total = total.saturating_sub(1);
        if let Some(ip) = self.inbound_ip {
            let mut inbound = self
                .state
                .inbound_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(n) = inbound.get_mut(&ip) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    inbound.remove(&ip);
                }
            }
        }
    }
}

/// Write one message line, giving up on a peer that stops reading.
async fn send_msg<W: AsyncWriteExt + Unpin>(writer: &mut W, msg: &P2pMessage) -> bool {
    match serde_json::to_string(msg) {
        Ok(line) => send_line(writer, &line).await,
        Err(_) => true,
    }
}

async fn send_line<W: AsyncWriteExt + Unpin>(writer: &mut W, line: &str) -> bool {
    let framed = format!("{line}\n");
    matches!(
        tokio::time::timeout(PEER_WRITE_TIMEOUT, writer.write_all(framed.as_bytes())).await,
        Ok(Ok(()))
    )
}

pub async fn start_p2p(
    listen_addr: String,
    seed_peers: Vec<String>,
    state: Arc<NodeState>,
) -> Result<()> {
    let listener = TcpListener::bind(&listen_addr).await?;
    println!("P2P listening on {listen_addr}");

    // Configured peers are re-dialed whenever their connection ends, so one
    // restart on either side does not leave the node isolated for good.
    for peer in seed_peers {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                if let Ok(Ok(stream)) =
                    tokio::time::timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(&peer)).await
                {
                    handle_peer(stream, Arc::clone(&st), false).await;
                }
                tokio::time::sleep(PEER_RECONNECT_DELAY).await;
            }
        });
    }

    tokio::spawn(async move {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(err) => {
                    // A transient accept error must not silently end P2P for the
                    // life of the process.
                    eprintln!("P2P accept error: {err}");
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                    continue;
                }
            };
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                handle_peer(stream, st, true).await;
            });
        }
    });

    Ok(())
}

/// Read lines from a peer into `lines`. The first must be a `Hello` within
/// `HANDSHAKE_TIMEOUT`; after that the peer must send something at least every
/// `PEER_IDLE_TIMEOUT`. Reading in its own task keeps partly read lines intact:
/// a read cancelled by `select!` would drop the bytes it had buffered.
async fn read_peer_lines(
    reader: tokio::net::tcp::OwnedReadHalf,
    lines: tokio::sync::mpsc::Sender<String>,
) {
    let mut reader = BufReader::new(reader);
    let mut greeted = false;
    loop {
        // Two bounds, not one: a peer may wait `PEER_IDLE_TIMEOUT` for its next
        // message, but once a line has started it must complete within
        // `PEER_LINE_DEADLINE`, so a partial line cannot be kept resident by
        // trickling a byte at a time.
        let wait = if greeted {
            PEER_IDLE_TIMEOUT.min(PEER_LINE_DEADLINE)
        } else {
            HANDSHAKE_TIMEOUT
        };
        let Ok(Ok(Some(line))) = tokio::time::timeout(wait, read_bounded_line(&mut reader)).await
        else {
            return;
        };
        if !greeted {
            if !matches!(
                serde_json::from_str::<P2pMessage>(&line),
                Ok(P2pMessage::Hello { .. })
            ) {
                return;
            }
            greeted = true;
        }
        if lines.send(line).await.is_err() {
            return;
        }
    }
}

fn hello_line(state: &NodeState) -> Option<String> {
    let (height, tip_hash, _) = state.store.tip().ok().flatten()?;
    let genesis_hash = state
        .store
        .get_block(0)
        .ok()
        .flatten()
        .map(|b| b.header.block_hash());
    let network = state.network.get().map(|n| n.name().to_string());
    serde_json::to_string(&P2pMessage::Hello {
        height,
        tip_hash,
        genesis_hash,
        network,
    })
    .ok()
}

async fn handle_peer(stream: TcpStream, state: Arc<NodeState>, inbound: bool) {
    let inbound_ip = if inbound {
        match stream.peer_addr() {
            Ok(addr) => Some(addr.ip()),
            Err(_) => return,
        }
    } else {
        None
    };
    let Some(_slot) = PeerSlot::acquire(&state, inbound_ip) else {
        return;
    };

    let (reader, mut writer) = stream.into_split();
    // Capacity 1: at most one parsed-but-unhandled line per peer in memory.
    let (line_tx, mut line_rx) = tokio::sync::mpsc::channel::<String>(1);
    let reader_task = tokio::spawn(read_peer_lines(reader, line_tx));
    let mut ping = tokio::time::interval_at(
        tokio::time::Instant::now() + PEER_PING_INTERVAL,
        PEER_PING_INTERVAL,
    );
    let mut rx = state.gossip_tx.subscribe();
    let mut last_sync_request = Instant::now() - Duration::from_secs(60);
    let mut last_getblocks_served = Instant::now() - Duration::from_secs(60);
    let mut sync = SyncBuffer::default();
    // The node-wide budget is shared through the state so all peers draw from it.
    sync.budget = Some(std::sync::Arc::clone(&state.sync_budget));
    let mut rate_window = Instant::now();
    let mut rate_count = 0u32;
    // Mempool exchange: ask once this node has the peer's tip, answer once, and
    // take at most a full mempool's worth from one peer.
    let mut peer_height: Option<u64> = None;
    let mut mempool_requested = false;
    let mut mempool_served = false;
    let mut mempool_txs_taken = 0usize;
    let mut mempool_payloads_taken = 0usize;

    let greeted = match hello_line(&state) {
        Some(line) => send_line(&mut writer, &line).await,
        None => false,
    };
    if !greeted {
        reader_task.abort();
        return;
    }

    loop {
        tokio::select! {
            line_res = line_rx.recv() => {
                match line_res {
                    Some(line) => {
                        // Reject oversized NewTx before JSON deserialization. The
                        // line is JSON (bytes as number arrays), so the bound is
                        // larger than the canonical transaction limit; the real
                        // size is checked against MAX_TX_BYTES after parsing.
                        if line.contains("NewTx") && line.len() > MAX_TX_LINE_BYTES {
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
                        let parsed = serde_json::from_str::<P2pMessage>(&line);
                        if parsed.is_err() {
                            // Valid JSON with an unknown shape is version skew and
                            // costs nothing; a line that is not JSON at all is
                            // garbage no honest node sends.
                            let malformed =
                                serde_json::from_str::<serde::de::IgnoredAny>(&line).is_err();
                            if let (true, Some(ip)) = (malformed, inbound_ip) {
                                if state.peer_scores.penalize(
                                    ip,
                                    crate::state::PENALTY_MALFORMED,
                                    "malformed message",
                                ) {
                                    break;
                                }
                            }
                        }
                        if let Ok(msg) = parsed {
                            match msg {
                                P2pMessage::Hello {
                                    height,
                                    genesis_hash,
                                    network,
                                    ..
                                } => {
                                    // Drop peers on another network at the handshake, not at the
                                    // first block. Both fields are required: a peer that leaves
                                    // them out is an old build or hiding its network, and either
                                    // way it would only fail later in a confusing way.
                                    let Some(remote_genesis) = genesis_hash else {
                                        eprintln!("peer sent no genesis hash; dropping it");
                                        break;
                                    };
                                    let Some(remote_net) = network else {
                                        eprintln!("peer sent no network name; dropping it");
                                        break;
                                    };
                                    if let Ok(Some(local_genesis)) = state.store.get_block(0) {
                                        if remote_genesis != local_genesis.header.block_hash() {
                                            break;
                                        }
                                    }
                                    let local_net = state
                                        .network
                                        .get()
                                        .map(|n| n.name().to_string())
                                        .unwrap_or_default();
                                    if !local_net.is_empty() && remote_net != local_net {
                                        break;
                                    }
                                    let local_h = state.store.tip().ok().flatten().map(|t| t.0).unwrap_or(0);
                                    peer_height = Some(height);
                                    if height > local_h {
                                        if let Some(s) = locator_request(&state) {
                                            if !send_line(&mut writer, &s).await {
                                                break;
                                            }
                                        }
                                    } else if !mempool_requested {
                                        mempool_requested = true;
                                        if !send_msg(&mut writer, &P2pMessage::GetMempool).await {
                                            break;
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
                                        // Charge the node-wide egress budget before
                                        // serving; a peer over its share simply gets
                                        // nothing this round and retries.
                                        if !state.egress_budget.try_take(s.len() as u64) {
                                            continue;
                                        }
                                        if !send_line(&mut writer, &s).await {
                                            break;
                                        }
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
                                        if !state.egress_budget.try_take(s.len() as u64) {
                                            continue;
                                        }
                                        if !send_line(&mut writer, &s).await {
                                            break;
                                        }
                                    }
                                }
                                P2pMessage::Blocks(blocks) => {
                                    // Committing or reorging runs full verification
                                    // (a 64^3 GEMM per block), so it runs on the
                                    // blocking pool instead of an async worker.
                                    let mut chunk_buf = std::mem::take(&mut sync);
                                    let st = Arc::clone(&state);
                                    let Ok((chunk_buf, next)) = tokio::task::spawn_blocking(move || {
                                        let next = handle_blocks_chunk(&st, &mut chunk_buf, blocks);
                                        (chunk_buf, next)
                                    })
                                    .await
                                    else {
                                        break;
                                    };
                                    sync = chunk_buf;
                                    if std::mem::take(&mut sync.misbehaved) {
                                        if let Some(ip) = inbound_ip {
                                            if state.peer_scores.penalize(
                                                ip,
                                                crate::state::PENALTY_INVALID_BLOCKS,
                                                "invalid fork blocks",
                                            ) {
                                                break;
                                            }
                                        }
                                    }
                                    if let Some(from_height) = next {
                                        let req = P2pMessage::GetBlocks { from_height };
                                        if let Ok(s) = serde_json::to_string(&req) {
                                            if !send_line(&mut writer, &s).await {
                                                break;
                                            }
                                        }
                                    }
                                    // Caught up with the peer: its pending spends now apply.
                                    let local_h = state.store.tip().ok().flatten().map(|t| t.0).unwrap_or(0);
                                    if !mempool_requested && peer_height.is_some_and(|h| local_h >= h) {
                                        mempool_requested = true;
                                        if !send_msg(&mut writer, &P2pMessage::GetMempool).await {
                                            break;
                                        }
                                    }
                                }
                                P2pMessage::NewBlock(blk) => {
                                    // A block costs a full 64^3 GEMM to verify, so
                                    // the global budget gates it, not just the
                                    // per-peer message rate.
                                    if !state.work_budget.try_take() {
                                        continue;
                                    }
                                    let st = Arc::clone(&state);
                                    let Ok((blk, committed)) = tokio::task::spawn_blocking(move || {
                                        let ok = st.store.commit_block(&blk).is_ok();
                                        (blk, ok)
                                    })
                                    .await
                                    else {
                                        break;
                                    };
                                    if committed {
                                        state.on_block_committed(&blk);
                                        let _ = state.gossip_tx.send(P2pMessage::NewBlock(blk));
                                    } else if last_sync_request.elapsed() >= Duration::from_secs(5) {
                                        // Competing fork: ask for the peer's blocks after
                                        // our last shared block so the heaviest-work reorg
                                        // can decide.
                                        last_sync_request = Instant::now();
                                        if let Some(s) = locator_request(&state) {
                                            if !send_line(&mut writer, &s).await {
                                                break;
                                            }
                                        }
                                    }
                                }
                                P2pMessage::NewTx(tx) => {
                                    if state.work_budget.try_take() {
                                        let _ = state.add_peer_tx(tx);
                                    }
                                }
                                P2pMessage::NewJobPayload(payload) => {
                                    let _ = state.register_peer_job_payload(payload);
                                }
                                P2pMessage::GetMempool => {
                                    if mempool_served {
                                        continue;
                                    }
                                    mempool_served = true;
                                    let mut ok = true;
                                    for batch in state.mempool_batches() {
                                        if !send_msg(&mut writer, &batch).await {
                                            ok = false;
                                            break;
                                        }
                                    }
                                    if !ok {
                                        break;
                                    }
                                }
                                P2pMessage::Mempool { txs, payloads } => {
                                    // Each tx is fully validated, as for NewTx; escrows come
                                    // before the payloads they pay for.
                                    for tx in txs {
                                        if mempool_txs_taken >= MAX_MEMPOOL_TXS {
                                            break;
                                        }
                                        if !state.work_budget.try_take() {
                                            break;
                                        }
                                        mempool_txs_taken += 1;
                                        let _ = state.add_peer_tx(tx);
                                    }
                                    for payload in payloads {
                                        if mempool_payloads_taken >= MAX_JOB_PAYLOADS {
                                            break;
                                        }
                                        mempool_payloads_taken += 1;
                                        let _ = state.register_peer_job_payload(payload);
                                    }
                                }
                            }
                        }
                    }
                    None => break,
                }
            }
            gossip_res = rx.recv() => {
                match gossip_res {
                    Ok(msg) => {
                        if let Ok(s) = serde_json::to_string(&msg) {
                            if !send_line(&mut writer, &s).await {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping.tick() => {
                if let Some(line) = hello_line(&state) {
                    if !send_line(&mut writer, &line).await {
                        break;
                    }
                }
            }
        }
    }
    reader_task.abort();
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

        // B replies in pieces; A keeps asking until an empty reply ends the fork.
        let mut buf = SyncBuffer::default();
        let chunk = |from: u64, to: u64| -> Vec<Block> {
            (from..=to)
                .map(|h| b.store.get_block(h).unwrap().unwrap())
                .collect()
        };
        assert_eq!(handle_blocks_chunk(&a, &mut buf, chunk(1, 2)), Some(3));
        assert_eq!(handle_blocks_chunk(&a, &mut buf, chunk(3, 4)), Some(5));
        // Nothing is applied until the fork is complete.
        assert_eq!(a.store.tip().unwrap().unwrap().0, 3);
        assert_eq!(handle_blocks_chunk(&a, &mut buf, chunk(5, 5)), Some(6));
        assert_eq!(a.store.tip().unwrap().unwrap().0, 3);
        // B has nothing after 5: its empty reply completes the fork.
        assert_eq!(handle_blocks_chunk(&a, &mut buf, vec![]), None);
        assert_eq!(
            a.store.tip().unwrap().unwrap(),
            b.store.tip().unwrap().unwrap()
        );

        // A lighter fork delivered the same way never replaces the heavier chain.
        let (dir_c, c) = node("c");
        mine(&c, &backend, [0xcc; 32]);
        let mut buf = SyncBuffer::default();
        let light = vec![c.store.get_block(1).unwrap().unwrap()];
        assert_eq!(handle_blocks_chunk(&a, &mut buf, light), Some(2));
        assert_eq!(handle_blocks_chunk(&a, &mut buf, vec![]), None);
        assert_eq!(a.store.tip().unwrap().unwrap().0, 5);

        for dir in [dir_a, dir_b, dir_c] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Blocks that claim an easier target than the chain's difficulty rule
    /// allows cost almost nothing to make. They must not be buffered, or a peer
    /// could fill memory with a 200k-block junk "fork".
    #[test]
    fn test_fork_blocks_with_a_self_chosen_easy_target_are_not_buffered() {
        let backend = ComputeBackend::new_auto();
        let (dir, a) = node("easy");
        for _ in 0..3 {
            mine(&a, &backend, [0xaa; 32]);
        }
        let genesis = a.store.get_block(0).unwrap().unwrap();
        let easy = [0xffu8; 32];
        let mut prev = genesis.header.block_hash();
        let mut junk = Vec::new();
        for height in 1..=2u64 {
            let cb = Transaction {
                kind: TxKind::Coinbase { height },
                inputs: vec![],
                outputs: vec![TxOutput {
                    amount: block_reward(height),
                    lock: OutputLock::PqcHash([0xee; 32]),
                }],
            };
            let header = mine_header(
                &backend,
                MineParams {
                    height,
                    prev_hash: prev,
                    merkle_root: compute_merkle_root(std::slice::from_ref(&cb)),
                    timestamp: 1_700_000_000 + height * 60,
                    difficulty_target: easy,
                    mode: consensus::PouwMode::FallbackGemm,
                    matrix_dim: consensus::POUW_MATRIX_DIM,
                    accept_target: None,
                    nonce_start: 0,
                },
            );
            prev = header.block_hash();
            junk.push(Block {
                header,
                txs: vec![cb],
            });
        }
        let mut buf = SyncBuffer::default();
        buf.budget = Some(std::sync::Arc::clone(&a.sync_budget));
        // Junk must end the download instead of asking for more.
        assert_eq!(handle_blocks_chunk(&a, &mut buf, junk), None);
        assert!(buf.blocks.is_empty(), "junk fork blocks were buffered");
        // The peer is flagged for a penalty, and the reset buffer still draws
        // from the node-wide budget.
        assert!(buf.misbehaved, "junk fork blocks were not flagged");
        assert!(buf.budget.is_some(), "the reset dropped the sync budget");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A `Blocks` chunk whose heights or prev links do not line up is refused, so a
    /// peer cannot glue unrelated blocks together and defer the failure to the end
    /// of a multi-megabyte download.
    #[test]
    fn test_sync_chunk_rejects_discontinuous_blocks() {
        let backend = ComputeBackend::new_auto();
        let (dir, a) = node("continuity");
        for _ in 0..3 {
            mine(&a, &backend, [0xaa; 32]);
        }
        // Real blocks 1 and 3, skipping 2: each is valid on its own, but the chunk
        // is not a contiguous run.
        let b1 = a.store.get_block(1).unwrap().unwrap();
        let b3 = a.store.get_block(3).unwrap().unwrap();
        let mut buf = SyncBuffer::default();
        assert_eq!(
            handle_blocks_chunk(&a, &mut buf, vec![b1, b3]),
            None,
            "a discontinuous chunk must be refused"
        );
        assert!(buf.blocks.is_empty(), "nothing may be buffered from it");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The global budget bounds what all peers together can buffer, and a reset
    /// buffer releases its reservation.
    #[test]
    fn test_sync_budget_is_node_wide_and_released() {
        let budget = std::sync::Arc::new(crate::state::SyncBudget::new());
        let limit = MAX_TOTAL_PENDING_SYNC_BYTES;
        // Two peers cannot each claim half and then double it.
        assert!(budget.try_reserve(limit / 2));
        assert!(budget.try_reserve(limit / 2));
        assert!(!budget.try_reserve(1), "the budget must be exhausted");
        budget.release(limit / 2);
        assert!(budget.try_reserve(limit / 4), "released bytes are reusable");

        // A buffer that holds a reservation gives its bytes back when reset.
        let before = budget.used();
        {
            let mut buf = SyncBuffer::default();
            buf.budget = Some(std::sync::Arc::clone(&budget));
            assert!(budget.try_reserve(4096));
            buf.reserved = 4096;
            assert_eq!(budget.used(), before + 4096);
        }
        assert_eq!(budget.used(), before, "dropping the buffer must release it");
    }

    /// A sync reply must fit the receiver's line limit whatever the block size.
    #[test]
    fn test_sync_reply_is_capped_by_size() {
        let backend = ComputeBackend::new_auto();
        let (dir, a) = node("cap");
        for _ in 0..4 {
            mine(&a, &backend, [0xaa; 32]);
        }
        let one = serde_json::to_vec(&a.store.get_block(1).unwrap().unwrap())
            .unwrap()
            .len();
        // Room for two blocks: the reply stops there instead of sending all four.
        let blocks = blocks_from_capped(&a, 1, one * 2 + one / 2);
        assert_eq!(blocks.len(), 2);
        // A single block larger than the cap is still sent, so sync can progress.
        assert_eq!(blocks_from_capped(&a, 1, 1).len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn read_msg(r: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> Option<P2pMessage> {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(5), read_bounded_line(r))
                .await
                .ok()?
                .ok()??;
            if let Ok(msg) = serde_json::from_str::<P2pMessage>(&line) {
                return Some(msg);
            }
        }
    }

    async fn connect(state: &Arc<NodeState>) -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_peer(stream, st, true).await;
        });
        TcpStream::connect(addr).await.unwrap()
    }

    /// A buffered fork costs its sender work only if the screen applies every rule
    /// block acceptance does. A header stamped past the clock allowance used to be
    /// accepted for buffering and rejected much later.
    #[tokio::test]
    async fn test_fork_screen_enforces_future_drift() {
        let (_dir, state) = node("drift");
        let backend = ComputeBackend::new_auto();
        mine(&state, &backend, [1; 32]);
        let block = state.store.get_block(1).unwrap().unwrap();
        let genesis = state.store.get_block(0).unwrap().unwrap();
        let context = vec![genesis.header.clone()];

        assert!(
            screen_fork_header(&context, &block.header, block.header.timestamp),
            "an on-time header must pass"
        );
        // Judge the same header against a clock far behind it: the timestamp then
        // lies beyond the allowance and the screen refuses it.
        let behind = block
            .header
            .timestamp
            .saturating_sub(consensus::MAX_FUTURE_DRIFT_SECS + 1);
        assert!(
            !screen_fork_header(&context, &block.header, behind),
            "a header beyond the future-drift allowance must be refused"
        );
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// A line whose content is exactly the limit is legal; only the framing bytes
    /// are extra. The old reader compared the framed length and rejected it.
    #[tokio::test]
    async fn test_read_line_accepts_exactly_max_bytes() {
        let max = 16;
        let exact = format!("{}\n", "a".repeat(max));
        let mut r = tokio::io::BufReader::new(exact.as_bytes());
        assert_eq!(
            read_line_max(&mut r, max).await.unwrap(),
            Some("a".repeat(max))
        );

        let crlf = format!("{}\r\n", "b".repeat(max));
        let mut r = tokio::io::BufReader::new(crlf.as_bytes());
        assert_eq!(
            read_line_max(&mut r, max).await.unwrap(),
            Some("b".repeat(max))
        );

        let over = format!("{}\n", "c".repeat(max + 1));
        let mut r = tokio::io::BufReader::new(over.as_bytes());
        assert!(read_line_max(&mut r, max).await.is_err());

        let mut r = tokio::io::BufReader::new(&b""[..]);
        assert_eq!(read_line_max(&mut r, max).await.unwrap(), None);
    }

    /// A request that arrives in pieces must survive gossip being sent while it
    /// is half read. Reading inside `select!` into a local buffer dropped the
    /// first piece whenever the gossip branch won, losing the message.
    #[tokio::test]
    async fn test_message_split_across_reads_survives_gossip() {
        let (_dir, a) = node("split");
        let backend = ComputeBackend::new_auto();
        mine(&a, &backend, [1; 32]);
        let (r, mut w) = connect(&a).await.into_split();
        let mut r = BufReader::new(r);
        assert!(matches!(
            read_msg(&mut r).await,
            Some(P2pMessage::Hello { .. })
        ));
        let genesis = a.store.get_block(0).unwrap().unwrap().header.block_hash();
        let hello = serde_json::to_string(&P2pMessage::Hello {
            height: 0,
            tip_hash: [0; 32],
            genesis_hash: Some(genesis),
            network: a.network.get().map(|n| n.name().to_string()),
        })
        .unwrap();
        w.write_all(format!("{hello}\n").as_bytes()).await.unwrap();

        let req = serde_json::to_string(&P2pMessage::GetBlocks { from_height: 1 }).unwrap();
        let (first, rest) = req.split_at(req.len() / 2);
        w.write_all(first.as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let tip = a.store.get_block(1).unwrap().unwrap();
        a.gossip_tx
            .send(P2pMessage::NewBlock(Box::new(tip)))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        w.write_all(format!("{rest}\n").as_bytes()).await.unwrap();

        let mut got_blocks = false;
        while let Some(msg) = read_msg(&mut r).await {
            if let P2pMessage::Blocks(blocks) = msg {
                got_blocks = blocks.len() == 1;
                break;
            }
        }
        assert!(got_blocks, "the split GetBlocks request was lost");
    }

    /// A signed transfer of `key`'s largest output, valid on `state`'s tip.
    fn pending_transfer(state: &NodeState, key: &utxo::SigningKey) -> Transaction {
        let utxos = state.store.load_utxo_set().unwrap();
        let (op, amount) = utxos
            .entries
            .iter()
            .filter(|(_, o)| matches!(o.lock, OutputLock::PqcHash(h) if h == key.address()))
            .map(|(op, o)| (*op, o.amount))
            .max_by_key(|(_, a)| *a)
            .unwrap();
        let mut tx = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![utxo::TxInput {
                prev_out: op,
                sig_type: utxo::SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: Vec::new(),
            }],
            outputs: vec![TxOutput {
                amount: amount - 6_000,
                lock: OutputLock::PqcHash([5u8; 32]),
            }],
        };
        tx.sign_all(key, &utxos.spent_outputs(&tx).unwrap(), &utxos.chain_id);
        tx
    }

    /// A node that connects behind the tip first syncs the blocks, then asks
    /// for the mempool and receives a pending spend of one of those blocks.
    #[tokio::test]
    async fn test_mempool_reaches_a_node_that_connects_later() {
        let backend = ComputeBackend::new_auto();
        let key = utxo::SigningKey::generate();
        let (_da, a) = node("mempool_a");
        let (_db, b) = node("mempool_b");
        mine(&a, &backend, key.address());
        mine(&a, &backend, [1; 32]);
        let tx = pending_transfer(&a, &key);
        let txid = a.add_to_mempool(tx).unwrap();
        assert_eq!(b.store.tip().unwrap().unwrap().0, 0, "b starts behind");

        let stream = connect(&a).await;
        tokio::spawn(handle_peer(stream, Arc::clone(&b), false));
        let mut got = false;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if b.mempool
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|(id, _)| *id == txid)
            {
                got = true;
                break;
            }
        }
        assert_eq!(b.store.tip().unwrap().unwrap().0, 2, "b synced the blocks");
        assert!(got, "the pending transfer never reached b");
    }

    /// The mempool survives a restart; what a block already took is dropped.
    #[test]
    fn test_saved_mempool_is_restored_and_revalidated() {
        let backend = ComputeBackend::new_auto();
        let key = utxo::SigningKey::generate();
        let (dir, a) = node("mempool_save");
        mine(&a, &backend, key.address());
        let tx = pending_transfer(&a, &key);
        let txid = a.add_to_mempool(tx.clone()).unwrap();
        let path = dir.join("chain.mempool.json");
        a.save_mempool(&path).unwrap();

        // A fresh node on the same chain gets it back.
        let (_db, b) = node("mempool_load");
        let block1 = a.store.get_block(1).unwrap().unwrap();
        b.store.commit_block(&block1).unwrap();
        assert_eq!(b.load_mempool(&path).unwrap(), 1);
        assert!(b
            .mempool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(id, _)| *id == txid));

        // Once a block includes it, a reload keeps nothing.
        let (_dc, c) = node("mempool_stale");
        c.store.commit_block(&block1).unwrap();
        let (tip_h, tip_hash, _) = c.store.tip().unwrap().unwrap();
        let height = tip_h + 1;
        let cb = Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: block_reward(height) + 6_000,
                lock: OutputLock::PqcHash([1; 32]),
            }],
        };
        let txs = vec![cb, tx];
        let header = mine_header(
            &backend,
            MineParams {
                height,
                prev_hash: tip_hash,
                merkle_root: compute_merkle_root(&txs),
                timestamp: 1_700_000_000 + height * 60,
                difficulty_target: c.next_difficulty_target().unwrap(),
                mode: consensus::PouwMode::FallbackGemm,
                matrix_dim: consensus::POUW_MATRIX_DIM,
                accept_target: None,
                nonce_start: 0,
            },
        );
        c.store.commit_block(&Block { header, txs }).unwrap();
        assert_eq!(c.load_mempool(&path).unwrap(), 0);
        // A missing file is an empty mempool, not an error.
        assert_eq!(c.load_mempool(&dir.join("none.json")).unwrap(), 0);
    }

    /// A connection that never says Hello is closed instead of holding a slot.
    #[tokio::test]
    async fn test_peer_without_hello_is_dropped() {
        let (_dir, a) = node("nohello");
        let (r, mut w) = connect(&a).await.into_split();
        let mut r = BufReader::new(r);
        assert!(matches!(
            read_msg(&mut r).await,
            Some(P2pMessage::Hello { .. })
        ));
        let req = serde_json::to_string(&P2pMessage::GetBlocks { from_height: 0 }).unwrap();
        w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
        assert!(read_msg(&mut r).await.is_none(), "connection must close");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*a.peer_count.lock().unwrap_or_else(|e| e.into_inner()), 0);
    }

    /// A handshake that hides its network is dropped, not accepted and left to
    /// fail at the first block: the genesis hash and network name are required.
    #[tokio::test]
    async fn test_hello_without_network_fields_is_dropped() {
        for (label, with_genesis, with_network) in
            [("hidden network", true, false), ("no genesis", false, true)]
        {
            let (_dir, a) = node("anonhello");
            let (r, mut w) = connect(&a).await.into_split();
            let mut r = BufReader::new(r);
            assert!(matches!(
                read_msg(&mut r).await,
                Some(P2pMessage::Hello { .. })
            ));
            let genesis_hash =
                with_genesis.then(|| a.store.get_block(0).unwrap().unwrap().header.block_hash());
            let network = with_network.then(|| {
                a.network
                    .get()
                    .map(|n| n.name().to_string())
                    .unwrap_or_default()
            });
            let hello = serde_json::to_string(&P2pMessage::Hello {
                height: 0,
                tip_hash: [0; 32],
                genesis_hash,
                network,
            })
            .unwrap();
            w.write_all(format!("{hello}\n").as_bytes()).await.unwrap();
            assert!(
                read_msg(&mut r).await.is_none(),
                "{label}: connection must close"
            );
        }
    }

    #[test]
    fn test_peer_limit_key_collapses_v4_mapped_and_groups_ipv6_by_64() {
        use std::net::{IpAddr, Ipv6Addr};
        let mapped: IpAddr = "::ffff:10.0.0.7".parse().unwrap();
        assert_eq!(
            peer_limit_key(mapped),
            "10.0.0.7".parse::<IpAddr>().unwrap()
        );

        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff:ffff:ffff:ffff".parse().unwrap();
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(peer_limit_key(a), peer_limit_key(b));
        assert_ne!(peer_limit_key(a), peer_limit_key(other));
        assert_eq!(
            peer_limit_key(a),
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, 0))
        );
        // Loopback remains loopback and is never grouped with a wildcard prefix.
        assert_eq!(
            peer_limit_key("::1".parse().unwrap()),
            "::1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            peer_limit_key("::ffff:127.0.0.1".parse().unwrap()),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn test_ipv6_peers_share_a_64_and_v4_mapped_peer_counts_as_v4() {
        let (_dir, a) = node("v6slots");
        let one: Vec<_> = (0..MAX_INBOUND_PER_IP)
            .map(|i| {
                let ip: std::net::IpAddr = format!("2001:db8:aa:bb::{i:x}").parse().unwrap();
                PeerSlot::acquire(&a, Some(ip)).unwrap()
            })
            .collect();
        // A different host in the same /64 is refused.
        let same_prefix: std::net::IpAddr = "2001:db8:aa:bb:ffff::1".parse().unwrap();
        assert!(PeerSlot::acquire(&a, Some(same_prefix)).is_none());
        // A different /64 still has room.
        let other_prefix: std::net::IpAddr = "2001:db8:aa:bc::1".parse().unwrap();
        let other = PeerSlot::acquire(&a, Some(other_prefix)).expect("different /64");
        drop(other);
        drop(one);

        let v4: std::net::IpAddr = "10.0.0.9".parse().unwrap();
        let mapped: std::net::IpAddr = "::ffff:10.0.0.9".parse().unwrap();
        let held: Vec<_> = (0..MAX_INBOUND_PER_IP - 1)
            .map(|_| PeerSlot::acquire(&a, Some(v4)).unwrap())
            .collect();
        let fourth = PeerSlot::acquire(&a, Some(v4)).expect("fourth IPv4 slot");
        assert!(
            PeerSlot::acquire(&a, Some(mapped)).is_none(),
            "IPv4-mapped address must count against its IPv4 source"
        );
        drop(fourth);
        drop(held);
    }

    /// Inbound peers cannot take every slot, and one address cannot take many.
    #[test]
    fn test_peer_slots_reserve_outbound_and_limit_each_address() {
        let (_dir, a) = node("slots");
        let ip = |n: u8| Some(std::net::IpAddr::from([10, 0, 0, n]));
        let one: Vec<_> = (0..MAX_INBOUND_PER_IP)
            .map(|_| PeerSlot::acquire(&a, ip(1)).unwrap())
            .collect();
        assert!(PeerSlot::acquire(&a, ip(1)).is_none(), "per-address limit");
        let mut held = one;
        let mut n = 2u8;
        while let Some(slot) = PeerSlot::acquire(&a, ip(n)) {
            held.push(slot);
            n += 1;
        }
        assert_eq!(held.len(), MAX_INBOUND_PEERS);
        // Outbound connections still have room.
        let out = PeerSlot::acquire(&a, None).expect("outbound slot");
        drop(out);
        drop(held);
        assert_eq!(*a.peer_count.lock().unwrap_or_else(|e| e.into_inner()), 0);
        assert!(PeerSlot::acquire(&a, ip(1)).is_some());
    }
}
