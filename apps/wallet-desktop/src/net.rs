//! Networking: HTTP JSON-RPC reads/writes plus a trustless P2P broadcast.
//!
//! Everything here runs on one background thread. The UI sends [`Request`]s and
//! polls [`Event`]s, so no socket call can block a frame. Nothing in this module
//! panics on network failure: errors travel back as strings for the log.
//!
//! Broadcast model:
//! 1. `sendrawtx` on the configured local write RPC (the only path that can
//!    also queue a job payload with `submitjobpayload`).
//! 2. If that fails, write the transaction directly to DNS-seed peers over the
//!    node's line-delimited JSON P2P protocol: read the node's `Hello`, send our
//!    own `Hello`, then `NewTx`, and read at most one reply for two seconds.

use crate::config::PUBLIC_READ_RPC;
use crate::model::{
    BalanceView, BroadcastReport, ChainInfo, HistoryItem, InputRef, JobItem, OutputRef, PeerReport,
    PreparedJob, PreparedTx, SeedResolution, TestReport,
};
use anyhow::{anyhow, bail, ensure, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;
use utxo::{ComputeJobPayload, OutputLock, SigningKey, Transaction, TxKind, TxOutput};
use wallet::{BuiltTx, NodeRpc};
use zeroize::Zeroize;

/// RPC connect/read/write timeout.
const RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Wait for the first line (the node's Hello) after connecting.
const P2P_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Wait this long for one reply after sending NewTx, then close.
const P2P_ACK_TIMEOUT: Duration = Duration::from_secs(2);
/// Connect timeout per peer address.
const P2P_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// At most this many seeds are contacted for one broadcast.
const MAX_P2P_PEERS: usize = 4;
/// At most this many resolved addresses are tried per seed.
const MAX_ADDRS_PER_SEED: usize = 2;
/// History rows to ask for (the node caps its own reply).
const HISTORY_LIMIT: u64 = 200;

/// Blocking HTTP JSON-RPC client. Plaintext http is for loopback; https works
/// through rustls for a remote read endpoint.
pub struct HttpRpc {
    url: String,
    /// Endpoints tried after `url` fails. Empty for writes, which must reach the
    /// node the user configured; reads may fall back to the seed node.
    fallbacks: Vec<String>,
    agent: ureq::Agent,
}

impl HttpRpc {
    pub fn new(url: &str) -> Self {
        Self::with_fallbacks(url, Vec::new())
    }

    /// Reads: the configured endpoint first, then the seed node's public
    /// endpoint when the configured one is the default loopback. A wallet with no
    /// local node therefore still shows live chain data.
    pub fn for_reads(url: &str) -> Self {
        Self::with_fallbacks(url, read_fallbacks(url))
    }

    fn with_fallbacks(url: &str, fallbacks: Vec<String>) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(RPC_TIMEOUT)
            .timeout_read(RPC_TIMEOUT)
            .timeout_write(RPC_TIMEOUT)
            .build();
        Self {
            url: normalize_url(url),
            fallbacks: fallbacks.into_iter().map(|u| normalize_url(&u)).collect(),
            agent,
        }
    }
}

/// Endpoints to try after `url` fails. Only the default loopback gets a fallback:
/// a user who typed a specific node must never be silently redirected.
pub fn read_fallbacks(url: &str) -> Vec<String> {
    if normalize_url(url) == normalize_url(crate::config::DEFAULT_RPC_URL) {
        vec![PUBLIC_READ_RPC.to_string()]
    } else {
        Vec::new()
    }
}

/// Accept `host:port` as well as a full URL, so a user can paste either.
fn normalize_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

impl NodeRpc for HttpRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let mut last = self.call_at(&self.url, &body);
        for fallback in &self.fallbacks {
            if last.is_ok() {
                break;
            }
            last = self.call_at(fallback, &body);
        }
        last
    }
}

impl HttpRpc {
    fn call_at(&self, target: &str, body: &Value) -> Result<Value> {
        match self.agent.post(target).send_json(body.clone()) {
            Ok(response) => {
                let value: Value = response
                    .into_json()
                    .map_err(|e| anyhow!("RPC error: invalid JSON from {target}: {e}"))?;
                if let Some(err) = value.get("error").filter(|e| !e.is_null()) {
                    bail!("RPC error: {err}");
                }
                Ok(value.get("result").cloned().unwrap_or(Value::Null))
            }
            Err(ureq::Error::Status(code, response)) => {
                let text = response.into_string().unwrap_or_default();
                let trimmed = text.trim();
                let shown: String = trimmed.chars().take(240).collect();
                bail!("RPC error: HTTP {code} from {target}: {shown}")
            }
            Err(ureq::Error::Transport(err)) => {
                bail!("RPC error: {target}: {err}")
            }
        }
    }
}

/// One unit of background work.
pub enum Request {
    /// Lightweight connectivity check for the status strip.
    Ping {
        rpc: String,
    },
    Overview {
        rpc: String,
        address: Option<String>,
    },
    Jobs {
        rpc: String,
    },
    PrepareSend {
        rpc: String,
        seed: [u8; 32],
        to: [u8; 32],
        amount: u64,
        fee: u64,
    },
    PrepareEscrow {
        rpc: String,
        seed: [u8; 32],
        amount: u64,
        dim: u32,
        layers: u32,
        min_vram_mb: u64,
        fee: u64,
    },
    PrepareRefund {
        rpc: String,
        seed: [u8; 32],
        txid: String,
        vout: u32,
        expected: Option<u64>,
        fee: u64,
    },
    Broadcast {
        write_rpc: String,
        seeds: Vec<String>,
        p2p_port: u16,
        tx: Box<Transaction>,
        payload: Option<Box<ComputeJobPayload>>,
        genesis: Option<[u8; 32]>,
        network: Option<String>,
    },
    TestConnection {
        rpc: String,
        seeds: Vec<String>,
        p2p_port: u16,
    },
}

/// Overview payload: chain state, and balance/history when an address is known.
#[derive(Debug, Clone)]
pub struct OverviewData {
    pub info: ChainInfo,
    pub balance: Option<BalanceView>,
    pub history: Vec<HistoryItem>,
    pub balance_error: Option<String>,
}

/// One finished unit of background work.
pub enum Event {
    Ping(std::result::Result<ChainInfo, String>),
    Overview(std::result::Result<OverviewData, String>),
    Jobs(std::result::Result<Vec<JobItem>, String>),
    PreparedSend(std::result::Result<PreparedTx, String>),
    PreparedEscrow(std::result::Result<PreparedJob, String>),
    PreparedRefund(std::result::Result<PreparedTx, String>),
    Broadcast(std::result::Result<BroadcastReport, String>),
    Test(std::result::Result<TestReport, String>),
}

/// Handle to the background networking thread.
pub struct Worker {
    requests: Sender<Request>,
    events: Receiver<Event>,
}

impl Worker {
    pub fn spawn() -> Result<Self> {
        let (request_tx, request_rx) = mpsc::channel::<Request>();
        let (event_tx, event_rx) = mpsc::channel::<Event>();
        std::thread::Builder::new()
            .name("pearlite-wallet-net".to_string())
            .spawn(move || {
                while let Ok(request) = request_rx.recv() {
                    if event_tx.send(handle(request)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests: request_tx,
            events: event_rx,
        })
    }

    /// Queue work. A dead worker is reported so the UI can say so instead of
    /// spinning forever.
    pub fn send(&self, request: Request) -> bool {
        self.requests.send(request).is_ok()
    }

    pub fn poll(&self) -> Option<Event> {
        match self.events.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => None,
        }
    }
}

fn handle(request: Request) -> Event {
    match request {
        Request::Ping { rpc } => Event::Ping(chain_info(&rpc)),
        Request::Overview { rpc, address } => Event::Overview(overview(&rpc, address)),
        Request::Jobs { rpc } => Event::Jobs(jobs(&rpc)),
        Request::PrepareSend {
            rpc,
            seed,
            to,
            amount,
            fee,
        } => Event::PreparedSend(prepare_send(&rpc, seed, to, amount, fee)),
        Request::PrepareEscrow {
            rpc,
            seed,
            amount,
            dim,
            layers,
            min_vram_mb,
            fee,
        } => Event::PreparedEscrow(prepare_escrow(
            &rpc,
            seed,
            amount,
            dim,
            layers,
            min_vram_mb,
            fee,
        )),
        Request::PrepareRefund {
            rpc,
            seed,
            txid,
            vout,
            expected,
            fee,
        } => Event::PreparedRefund(prepare_refund(&rpc, seed, &txid, vout, expected, fee)),
        Request::Broadcast {
            write_rpc,
            seeds,
            p2p_port,
            tx,
            payload,
            genesis,
            network,
        } => Event::Broadcast(broadcast(
            &write_rpc,
            &seeds,
            p2p_port,
            &tx,
            payload.as_deref(),
            genesis,
            network.as_deref(),
        )),
        Request::TestConnection {
            rpc,
            seeds,
            p2p_port,
        } => Event::Test(test_connection(&rpc, &seeds, p2p_port)),
    }
}

/// Run `f` with a signing key built from `seed`, zeroizing the seed first.
fn with_key<T>(mut seed: [u8; 32], f: impl FnOnce(&SigningKey) -> Result<T>) -> Result<T> {
    let key = SigningKey::from_seed(&seed);
    seed.zeroize();
    f(&key)
}

fn chain_info(rpc_url: &str) -> std::result::Result<ChainInfo, String> {
    let rpc = HttpRpc::for_reads(rpc_url);
    let stats = rpc
        .call("getchainstats", json!([]))
        .map_err(|e| e.to_string())?;
    Ok(ChainInfo::from_stats(&stats))
}

fn overview(rpc_url: &str, address: Option<String>) -> std::result::Result<OverviewData, String> {
    let rpc = HttpRpc::for_reads(rpc_url);
    let stats = rpc
        .call("getchainstats", json!([]))
        .map_err(|e| e.to_string())?;
    let info = ChainInfo::from_stats(&stats);

    let mut balance = None;
    let mut history = Vec::new();
    let mut balance_error = None;
    if let Some(addr) = address {
        match rpc.call("getbalance", json!([addr.clone()])) {
            Ok(value) => balance = Some(BalanceView::from_value(&value)),
            Err(err) => balance_error = Some(err.to_string()),
        }
        match rpc.call("getaddresshistory", json!([addr, HISTORY_LIMIT, null])) {
            Ok(value) => {
                history = parse_history(&value);
            }
            Err(err) => {
                if balance_error.is_none() {
                    balance_error = Some(err.to_string());
                }
            }
        }
    }
    Ok(OverviewData {
        info,
        balance,
        history,
        balance_error,
    })
}

fn parse_history(value: &Value) -> Vec<HistoryItem> {
    value
        .get("history")
        .and_then(|h| h.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(HistoryItem {
                        height: item.get("height")?.as_u64()?,
                        txid: item.get("txid")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn jobs(rpc_url: &str) -> std::result::Result<Vec<JobItem>, String> {
    let rpc = HttpRpc::for_reads(rpc_url);
    let value = rpc.call("getjobs", json!([])).map_err(|e| e.to_string())?;
    Ok(value
        .as_array()
        .map(|items| items.iter().filter_map(JobItem::from_value).collect())
        .unwrap_or_default())
}

fn prepare_send(
    rpc_url: &str,
    seed: [u8; 32],
    to: [u8; 32],
    amount: u64,
    fee: u64,
) -> std::result::Result<PreparedTx, String> {
    with_key(seed, |key| {
        let rpc = HttpRpc::for_reads(rpc_url);
        // Building for the next block is what the node will check lock heights
        // against, and what the signature commits to.
        let height = wallet::next_height(&rpc)?;
        let outputs = vec![TxOutput {
            amount,
            lock: OutputLock::PqcHash(to),
        }];
        let built =
            wallet::build_funded_tx_detailed(&rpc, key, TxKind::Transfer, outputs, fee, height)?;
        let label = format!("to {}", crate::model::short_hex(&hex::encode(to)));
        Ok(prepared_from_built(built, &label, "Transfer"))
    })
    .map_err(|e| e.to_string())
}

fn prepare_escrow(
    rpc_url: &str,
    seed: [u8; 32],
    amount: u64,
    dim: u32,
    layers: u32,
    min_vram_mb: u64,
    fee: u64,
) -> std::result::Result<PreparedJob, String> {
    with_key(seed, |key| {
        let rpc = HttpRpc::for_reads(rpc_url);
        let height = wallet::next_height(&rpc)?;
        // Bounds come from the consensus payload validation inside the wallet.
        let payload = wallet::job_payload(dim, layers)?;
        let escrow = wallet::build_job_escrow_tx_detailed(
            &rpc,
            key,
            &payload,
            amount,
            min_vram_mb,
            fee,
            height,
        )?;
        let label = format!(
            "job escrow: dim {dim}, {layers} layers, {} work units, expires at block {}",
            escrow.work_units, escrow.expiry_height
        );
        Ok(PreparedJob {
            prepared: prepared_from_built(escrow.built, &label, "Job escrow"),
            payload,
            work_units: escrow.work_units,
            expiry_height: escrow.expiry_height,
        })
    })
    .map_err(|e| e.to_string())
}

fn prepare_refund(
    rpc_url: &str,
    seed: [u8; 32],
    txid: &str,
    vout: u32,
    expected: Option<u64>,
    fee: u64,
) -> std::result::Result<PreparedTx, String> {
    with_key(seed, |key| {
        let rpc = HttpRpc::for_reads(rpc_url);
        let built = wallet::build_refund_tx_detailed(&rpc, key, txid, vout, expected, fee)?;
        let total_in = built.escrow.amount;
        let total_out: u64 = built.tx.outputs.iter().map(|o| o.amount).sum();
        let size = built.tx.canonical_size();
        let spent_txid = built
            .tx
            .inputs
            .first()
            .map(|i| hex::encode(i.prev_out.txid))
            .unwrap_or_else(|| txid.to_string());
        Ok(PreparedTx {
            inputs: vec![InputRef {
                txid: spent_txid,
                vout,
                amount: total_in,
            }],
            outputs: built
                .tx
                .outputs
                .iter()
                .map(|o| OutputRef {
                    label: "refund to this wallet".to_string(),
                    amount: o.amount,
                })
                .collect(),
            fee: total_in.saturating_sub(total_out),
            total_in,
            size,
            chain: built.chain,
            kind_label: "Job refund".to_string(),
            tx: built.tx,
        })
    })
    .map_err(|e| e.to_string())
}

/// Turn a signed [`BuiltTx`] into the review model. The last output is change
/// when the inputs paid for more than the requested outputs plus the fee.
fn prepared_from_built(built: BuiltTx, pay_label: &str, kind_label: &str) -> PreparedTx {
    let total_in: u64 = built.spent.iter().map(|o| o.amount).sum();
    let has_change = total_in > built.pay.saturating_add(built.fee);
    let last = built.tx.outputs.len().saturating_sub(1);
    let size = built.tx.canonical_size();
    let inputs = built
        .tx
        .inputs
        .iter()
        .zip(built.spent.iter())
        .map(|(input, output)| InputRef {
            txid: hex::encode(input.prev_out.txid),
            vout: input.prev_out.vout,
            amount: output.amount,
        })
        .collect();
    let outputs = built
        .tx
        .outputs
        .iter()
        .enumerate()
        .map(|(index, output)| OutputRef {
            label: if has_change && index == last {
                "change back to this wallet".to_string()
            } else {
                pay_label.to_string()
            },
            amount: output.amount,
        })
        .collect();
    PreparedTx {
        tx: built.tx,
        inputs,
        outputs,
        fee: built.fee,
        total_in,
        size,
        chain: built.chain,
        kind_label: kind_label.to_string(),
    }
}

/// Broadcast: local write RPC first, P2P seeds as the fallback.
#[allow(clippy::too_many_arguments)]
fn broadcast(
    write_rpc: &str,
    seeds: &[String],
    p2p_port: u16,
    tx: &Transaction,
    payload: Option<&ComputeJobPayload>,
    genesis: Option<[u8; 32]>,
    network: Option<&str>,
) -> std::result::Result<BroadcastReport, String> {
    let mut report = BroadcastReport {
        txid: hex::encode(tx.txid()),
        via: String::new(),
        write_error: None,
        peers: Vec::new(),
        note: None,
    };

    let rpc = HttpRpc::new(write_rpc);
    match rpc.call("sendrawtx", json!([tx])) {
        Ok(value) => {
            report.via = "local write RPC".to_string();
            if let Some(txid) = value.get("txid").and_then(|v| v.as_str()) {
                report.txid = txid.to_string();
            }
            // The escrow must be in the node's mempool before its payload is
            // useful, so this is the only place the payload can be queued.
            if let Some(payload) = payload {
                if let Err(err) = rpc.call("submitjobpayload", json!([payload])) {
                    report.note = Some(format!(
                        "escrow accepted, but the job payload was not queued: {err}"
                    ));
                }
            }
            return Ok(report);
        }
        Err(err) => report.write_error = Some(err.to_string()),
    }

    // Fallback: hand the signed transaction straight to peers. The P2P protocol
    // relays transactions, not job payloads, so an escrow sent this way still
    // needs its payload submitted through a node's RPC.
    report.peers = broadcast_p2p(tx, seeds, p2p_port, genesis, network);
    if report.peers.iter().any(|peer| peer.ok) {
        report.via = "P2P peer".to_string();
        if payload.is_some() {
            report.note = Some(
                "transaction reached a peer, but the job payload must be submitted through a node's RPC before a miner can claim the job"
                    .to_string(),
            );
        }
        Ok(report)
    } else {
        let write_error = report
            .write_error
            .clone()
            .unwrap_or_else(|| "no write endpoint".to_string());
        Err(format!(
            "no route accepted the transaction. local write RPC: {write_error}. P2P: {}",
            report
                .peers
                .iter()
                .map(|peer| format!("{} -> {}", peer.seed, peer.note))
                .collect::<Vec<_>>()
                .join("; ")
        ))
    }
}

fn test_connection(
    rpc_url: &str,
    seeds: &[String],
    p2p_port: u16,
) -> std::result::Result<TestReport, String> {
    let info = chain_info(rpc_url)?;
    let seeds = seeds
        .iter()
        .map(|seed| match resolve_seed(seed, p2p_port) {
            Ok(addrs) => SeedResolution {
                seed: seed.clone(),
                addrs: addrs.iter().map(|addr| addr.to_string()).collect(),
                error: None,
            },
            Err(err) => SeedResolution {
                seed: seed.clone(),
                addrs: Vec::new(),
                error: Some(err),
            },
        })
        .collect();
    Ok(TestReport {
        read_rpc: rpc_url.to_string(),
        info,
        seeds,
    })
}

/// Resolve a seed entry to socket addresses. Entries may be `host` (the given
/// default port is added) or `host:port`.
fn resolve_seed(entry: &str, default_port: u16) -> std::result::Result<Vec<SocketAddr>, String> {
    let entry = entry.trim();
    if entry.is_empty() {
        return Err("empty seed".to_string());
    }
    let with_port = if has_explicit_port(entry) {
        entry.to_string()
    } else {
        format!("{entry}:{default_port}")
    };
    let addrs: Vec<SocketAddr> = with_port
        .to_socket_addrs()
        .map_err(|e| format!("resolve {with_port}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("resolve {with_port}: no addresses"));
    }
    Ok(addrs)
}

/// True when the entry already carries a numeric port (`host:9333`,
/// `[::1]:9333`). A bare IPv6 address without brackets is treated as a host,
/// which is what a user pasting one expects.
fn has_explicit_port(entry: &str) -> bool {
    if let Some(rest) = entry.strip_prefix('[') {
        // Bracketed IPv6: `[::1]:9333`. The colons inside the brackets are part
        // of the address, so the port must come after the closing bracket.
        return match rest.split_once(']') {
            Some((_, after)) => after
                .strip_prefix(':')
                .map(|port| port.parse::<u16>().is_ok())
                .unwrap_or(false),
            None => false,
        };
    }
    match entry.rsplit_once(':') {
        Some((host, port)) => {
            !host.is_empty() && !host.contains(':') && port.parse::<u16>().is_ok()
        }
        None => false,
    }
}

/// Write the transaction to up to [`MAX_P2P_PEERS`] seeds and report each one.
fn broadcast_p2p(
    tx: &Transaction,
    seeds: &[String],
    p2p_port: u16,
    genesis: Option<[u8; 32]>,
    network: Option<&str>,
) -> Vec<PeerReport> {
    let hello = p2p_hello(genesis, network);
    let tx_line = format!("{}\n", json!({ "NewTx": tx }));
    let mut reports = Vec::new();
    let mut tried = 0usize;
    for seed in seeds {
        if tried >= MAX_P2P_PEERS {
            break;
        }
        tried += 1;
        let addrs = match resolve_seed(seed, p2p_port) {
            Ok(addrs) => addrs,
            Err(err) => {
                reports.push(PeerReport {
                    seed: seed.clone(),
                    addr: "-".to_string(),
                    ok: false,
                    note: err,
                });
                continue;
            }
        };
        let mut reported = false;
        let mut last_error = None;
        for addr in addrs.iter().take(MAX_ADDRS_PER_SEED) {
            match send_new_tx(addr, &hello, &tx_line) {
                Ok(note) => {
                    reports.push(PeerReport {
                        seed: seed.clone(),
                        addr: addr.to_string(),
                        ok: true,
                        note,
                    });
                    reported = true;
                    break;
                }
                Err(err) => last_error = Some(err.to_string()),
            }
        }
        if !reported {
            reports.push(PeerReport {
                seed: seed.clone(),
                addr: addrs
                    .first()
                    .map(|addr| addr.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                ok: false,
                note: last_error.unwrap_or_else(|| "no address".to_string()),
            });
        }
    }
    reports
}

/// Our handshake line. `height` and `tip_hash` are deliberately empty: the
/// wallet has no chain, so it announces nothing it cannot prove. The genesis
/// hash and network are only sent when the read node reported them, because a
/// peer drops the connection on a mismatch and also drops a handshake that
/// omits either field. That costs nothing in practice: a transaction can only be
/// built against a known chain id, so the send path always knows both.
fn p2p_hello(genesis: Option<[u8; 32]>, network: Option<&str>) -> String {
    let tip_hash: [u8; 32] = [0u8; 32];
    let mut hello = json!({ "height": 0u64, "tip_hash": tip_hash });
    if let Some(genesis) = genesis {
        hello["genesis_hash"] = json!(genesis);
    }
    if let Some(network) = network {
        hello["network"] = json!(network);
    }
    format!("{}\n", json!({ "Hello": hello }))
}

/// One peer: greet, send NewTx, wait briefly for a reply.
fn send_new_tx(addr: &SocketAddr, hello: &str, tx_line: &str) -> Result<String> {
    let mut stream = TcpStream::connect_timeout(addr, P2P_CONNECT_TIMEOUT)
        .map_err(|e| anyhow!("connect: {e}"))?;
    stream.set_write_timeout(Some(RPC_TIMEOUT))?;
    stream.set_read_timeout(Some(P2P_HANDSHAKE_TIMEOUT))?;
    let reader_stream = stream.try_clone()?;
    let mut reader = BufReader::new(reader_stream);

    // 1. The node speaks first.
    let mut line = String::new();
    let read = reader.read_line(&mut line)?;
    ensure!(read > 0, "peer closed before its Hello");
    ensure!(
        line.contains("\"Hello\""),
        "peer did not greet with Hello: {}",
        line.trim()
    );

    // 2. Our Hello, then the transaction, each on one line.
    stream.write_all(hello.as_bytes())?;
    stream.write_all(tx_line.as_bytes())?;
    stream.flush()?;

    // 3. Give the peer a moment to react, then close. A missing reply is not a
    // failure: nodes apply the transaction before anything is echoed back.
    stream.set_read_timeout(Some(P2P_ACK_TIMEOUT))?;
    let mut reply = String::new();
    match reader.read_line(&mut reply) {
        Ok(0) => Ok("sent NewTx, peer closed".to_string()),
        Ok(_) => Ok("sent NewTx, peer replied".to_string()),
        Err(_) => Ok("sent NewTx, no reply within 2 s".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_accept_bare_hosts() {
        assert_eq!(normalize_url("127.0.0.1:9332"), "http://127.0.0.1:9332");
        assert_eq!(
            normalize_url("https://node.example"),
            "https://node.example"
        );
        assert_eq!(normalize_url(" http://x:1 "), "http://x:1");
    }

    #[test]
    fn only_the_default_loopback_falls_back_to_the_seed() {
        // A wallet with no local node still reads live chain data.
        assert_eq!(
            read_fallbacks(crate::config::DEFAULT_RPC_URL),
            vec![crate::config::PUBLIC_READ_RPC.to_string()]
        );
        // An explicitly chosen node is never silently redirected.
        assert!(read_fallbacks("https://my-node.example/rpc").is_empty());
        assert!(read_fallbacks("127.0.0.1:9999").is_empty());
        // The shipped defaults already point at the seed, so no fallback is needed.
        assert!(read_fallbacks(crate::config::PUBLIC_READ_RPC).is_empty());
    }

    #[test]
    fn seed_ports_are_optional() {
        assert!(has_explicit_port("a.example:9333"));
        assert!(has_explicit_port("[::1]:9333"));
        assert!(!has_explicit_port("a.example"));
        assert!(!has_explicit_port("::1"));
        // Resolution errors are reported, never panics.
        assert!(resolve_seed("", 9333).is_err());
    }

    #[test]
    fn hello_only_claims_what_it_knows() {
        let line = p2p_hello(None, None);
        assert!(line.contains("\"Hello\""));
        assert!(!line.contains("genesis_hash"));
        assert!(!line.contains("network"));

        let line = p2p_hello(Some([7u8; 32]), Some("testnet"));
        assert!(line.contains("genesis_hash"));
        assert!(line.contains("testnet"));
        // One line per message, as the node's reader expects.
        assert_eq!(line.matches('\n').count(), 1);
    }

    #[test]
    fn history_rows_are_parsed_newest_first() {
        let value = json!({
            "history": [
                { "height": 9, "txid": "aa" },
                { "height": 8, "txid": "bb" },
            ]
        });
        let rows = parse_history(&value);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].height, 9);
        assert_eq!(rows[1].txid, "bb");
        assert!(parse_history(&json!({})).is_empty());
    }
}
