//! Shared wallet logic for Pearlite (`PRLT`).
//!
//! This crate was a single CLI binary; it is now a library plus the `wallet`
//! binary so the native desktop wallet (`apps/wallet-desktop`) reuses exactly
//! the same RPC transport, key-file handling, coin selection, fee sizing and
//! transaction builders instead of copying them.
//!
//! Invariants carried here (see `AGENTS.md`):
//! - Signatures commit to the spent outputs and to the node's chain id
//!   (`sign_all(sk, &spent, &chain)` with `spent` in input order). An all-zero
//!   chain id is rejected because a node without a committed genesis reports
//!   one.
//! - Secret keys are read from files only, never from the command line, and the
//!   in-memory copies are zeroized.
//! - Fees are sized from the signed transaction: the relay floor is
//!   `canonical_size * MIN_RELAY_FEE_PER_BYTE`, so a fixed fee is not enough
//!   once a few ML-DSA-44 inputs are needed.

use anyhow::{anyhow, ensure, Result};
use consensus::generate_matrices;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;
use utxo::{
    Hash, OutPoint, OutputLock, SigType, SigningKey, Transaction, TxInput, TxKind, TxOutput,
    MAX_JOB_DIM, MAX_JOB_LAYERS,
};
use zeroize::{Zeroize, Zeroizing};

pub use consensus::{BASE_UNITS_PER_PRLT, DECIMALS, MIN_RELAY_FEE_PER_BYTE};
pub use utxo::ComputeJobPayload;

/// Node relay limit for one transaction (`crates/node/src/state.rs::MAX_TX_BYTES`).
pub const MAX_TX_BYTES: u64 = 100_000;
/// Blocks an escrow stays claimable before the buyer may refund it.
pub const JOB_ESCROW_EXPIRY_BLOCKS: u64 = 100;
/// Connect, read and write timeout for the plaintext loopback RPC transport.
pub const RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard cap on one RPC response body.
pub const MAX_RPC_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Bytes per read when draining an RPC response.
const RPC_READ_CHUNK: usize = 16 * 1024;

/// A minimal blocking JSON-RPC transport, so wallet logic is testable without a
/// node (tests inject a mock) and so the CLI and desktop wallet share the code.
pub trait NodeRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value>;
}

/// Blocking plaintext HTTP JSON-RPC over TCP, for a loopback node.
pub struct TcpNodeRpc {
    pub addr: String,
}

impl TcpNodeRpc {
    pub fn new(addr: impl Into<String>) -> Self {
        Self { addr: addr.into() }
    }
}

impl NodeRpc for TcpNodeRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        let body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))?;
        let req = format!(
            "POST / HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.addr,
            body.len(),
            body
        );
        let mut stream = connect_with_timeout(&self.addr, RPC_TIMEOUT)?;
        stream.set_read_timeout(Some(RPC_TIMEOUT))?;
        stream.set_write_timeout(Some(RPC_TIMEOUT))?;
        stream.write_all(req.as_bytes())?;
        let raw = read_capped(&mut stream, MAX_RPC_RESPONSE_BYTES + RPC_READ_CHUNK)?;
        let resp_str =
            String::from_utf8(raw).map_err(|_| anyhow!("node response was not valid UTF-8"))?;
        let (head, resp_body) = resp_str
            .split_once("\r\n\r\n")
            .ok_or_else(|| anyhow!("malformed HTTP response"))?;
        let status_line = head.lines().next().unwrap_or("").trim();
        match http_status_code(status_line) {
            Some(200) => {}
            // Includes a missing or unparsable status line. The node's RPC
            // server answers only 200 for JSON-RPC calls, so anything else is a
            // proxy, a wrong port or a plain error page.
            _ => anyhow::bail!("RPC error: {status_line}"),
        }
        ensure!(
            resp_body.len() <= MAX_RPC_RESPONSE_BYTES,
            "RPC error: response body is {} bytes (over {MAX_RPC_RESPONSE_BYTES})",
            resp_body.len()
        );
        let v: Value = serde_json::from_str(resp_body)?;
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            anyhow::bail!("RPC error: {err}");
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// Connect to the first address that accepts, with a bounded wait. A plain
/// `TcpStream::connect` can hang for minutes on a black-holed host.
fn connect_with_timeout(addr: &str, timeout: Duration) -> Result<TcpStream> {
    let addrs: Vec<std::net::SocketAddr> = addr
        .to_socket_addrs()
        .map_err(|e| anyhow!("resolving {addr}: {e}"))?
        .collect();
    ensure!(!addrs.is_empty(), "resolving {addr}: no addresses");
    let mut last_err = None;
    for sock in addrs {
        match TcpStream::connect_timeout(&sock, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(anyhow!(
        "connecting to {addr}: {}",
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Drain a socket, refusing to buffer more than `cap` bytes.
fn read_capped(stream: &mut TcpStream, cap: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; RPC_READ_CHUNK];
    loop {
        let n = stream
            .read(&mut chunk)
            .map_err(|e| anyhow!("reading the RPC response: {e}"))?;
        if n == 0 {
            return Ok(out);
        }
        ensure!(
            out.len() + n <= cap,
            "RPC error: response exceeded {cap} bytes; is this a node RPC port?"
        );
        out.extend_from_slice(&chunk[..n]);
    }
}

/// HTTP status code from a response's status line, e.g. `HTTP/1.1 200 OK`.
fn http_status_code(status_line: &str) -> Option<u16> {
    status_line.split_whitespace().nth(1)?.parse().ok()
}

/// One unspent output as reported by the node's `getutxos`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UtxoEntry {
    pub outpoint: OutPoint,
    pub output: TxOutput,
}

/// Read a secret key file. Hex keys are not accepted as arguments, because
/// command lines are visible to other local users and kept in shell history.
pub fn load_key(path: &str) -> Result<SigningKey> {
    let file = Path::new(path);
    ensure!(
        file.is_file(),
        "key file {path} not found. Pass the path to a key file from `wallet keygen`; secret keys are not accepted on the command line"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(file)?.permissions().mode();
        ensure!(
            mode & 0o077 == 0,
            "key file is readable by other users; chmod 600 {path}"
        );
    }
    let mut hex_str = std::fs::read_to_string(file)?.trim().to_string();
    let decoded = hex::decode(&hex_str);
    hex_str.zeroize();
    let decoded = Zeroizing::new(decoded?);
    let mut bytes: [u8; 32] = decoded
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("secret key must be a 32-byte ML-DSA seed"))?;
    let key = SigningKey::from_seed(&bytes);
    bytes.zeroize();
    Ok(key)
}

/// Hex encoding of a key's 32-byte seed, zeroized on drop. Callers that write it
/// to a file should use [`write_secret_file`]; callers that print it must warn.
pub fn secret_hex(key: &SigningKey) -> Zeroizing<String> {
    let mut seed = key.to_seed();
    let out = Zeroizing::new(hex::encode(seed));
    seed.zeroize();
    out
}

/// Write a secret key file readable only by its owner (0600 on Unix).
/// `create_new` refuses to overwrite an existing key; `sync_all` and the parent
/// directory fsync make the file durable before it is reported as saved.
pub fn write_secret_file(path: &Path, contents: &str) -> io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    drop(file);
    // Best effort: without the directory entry on disk the file can vanish on a
    // crash. Not every platform lets a directory be opened.
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            if let Ok(handle) = std::fs::File::open(dir) {
                let _ = handle.sync_all();
            }
        }
    }
    Ok(())
}

/// Pick spendable outputs owned by `addr_hex` until they cover `needed`.
///
/// Returns the inputs, the spent outputs in input order (the signing digest
/// commits to them) and their total. Values are `u64` nacre throughout.
pub fn select_utxos(
    rpc: &dyn NodeRpc,
    addr_hex: &str,
    needed: u64,
    current_height: u64,
) -> Result<(Vec<TxInput>, Vec<TxOutput>, u64)> {
    let raw = rpc.call("getutxos", json!([addr_hex]))?;
    let entries: Vec<UtxoEntry> = serde_json::from_value(raw)?;
    let mut inputs = Vec::new();
    let mut spent = Vec::new();
    let mut total = 0u64;

    for e in entries {
        let spendable = match e.output.lock {
            // Ed25519 (PubKeyHash) outputs cannot be spent since the sunset.
            OutputLock::PqcHash(_) => true,
            OutputLock::ChallengeLocked { unlock_height, .. } => current_height >= unlock_height,
            OutputLock::BlockReward { unlock_height, .. } => current_height >= unlock_height,
            _ => false,
        };
        if !spendable {
            continue;
        }
        inputs.push(TxInput {
            prev_out: e.outpoint,
            sig_type: SigType::MlDsa44,
            pubkey: Vec::new(),
            signature: vec![],
        });
        total = total.saturating_add(e.output.amount);
        spent.push(e.output);
        if total >= needed {
            break;
        }
    }
    ensure!(
        total >= needed,
        "insufficient spendable balance: have {total}, need {needed}"
    );
    Ok((inputs, spent, total))
}

/// The chain id (genesis hash) the node follows. Signatures commit to it, so a
/// transaction signed here is valid only on that network. A node that has not
/// committed a genesis block reports zeros and must not be signed for.
pub fn chain_id(rpc: &dyn NodeRpc) -> Result<Hash> {
    let stats = rpc.call("getchainstats", json!([]))?;
    let id = stats
        .get("chain_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("node did not report chain_id; it needs upgrading"))?;
    let bytes: Hash = hex::decode(id)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or_else(|| anyhow!("node reported a malformed chain_id"))?;
    ensure!(
        bytes != [0u8; 32],
        "node reported an all-zero chain_id, so it has no committed genesis; point the wallet at a node with a genesis block before signing"
    );
    Ok(bytes)
}

/// Height to build a transaction for: the node's tip plus one. The node checks
/// lock heights against the next block, so this matches what it accepts.
pub fn next_height(rpc: &dyn NodeRpc) -> Result<u64> {
    let info = rpc.call("getinfo", json!([]))?;
    let height = info["height"].as_u64().unwrap_or(0);
    height
        .checked_add(1)
        .ok_or_else(|| anyhow!("node height overflows; refusing to build"))
}

/// A funded, signed transaction plus the numbers a user must review before
/// broadcasting: the spent outputs (in input order), the fee paid and the
/// total value the requested outputs pay.
#[derive(Debug, Clone)]
pub struct BuiltTx {
    pub tx: Transaction,
    pub spent: Vec<TxOutput>,
    /// Total of the requested outputs, excluding change.
    pub pay: u64,
    pub fee: u64,
    /// Chain id the signature commits to.
    pub chain: Hash,
}

/// Fund `outputs` from the key's spendable outputs, add change, and sign. The
/// fee starts at `min_fee` and is raised until it covers the node's relay floor
/// for the signed size: each ML-DSA-44 input adds about 3.8 KB, so a fixed fee
/// is rejected as soon as a few inputs are needed.
pub fn build_funded_tx_detailed(
    rpc: &dyn NodeRpc,
    sk: &SigningKey,
    kind: TxKind,
    outputs: Vec<TxOutput>,
    min_fee: u64,
    height: u64,
) -> Result<BuiltTx> {
    let my_addr = sk.address();
    let my_hex = hex::encode(my_addr);
    let pay = outputs
        .iter()
        .try_fold(0u64, |acc, o| acc.checked_add(o.amount))
        .ok_or_else(|| anyhow!("output amounts overflow"))?;
    let chain = chain_id(rpc)?;
    let mut fee = min_fee;
    for _ in 0..4 {
        let needed = pay
            .checked_add(fee)
            .ok_or_else(|| anyhow!("amount plus fee overflows"))?;
        // The signature commits to these outputs, so if the node misreports an
        // amount the transaction is invalid rather than overpaying the fee.
        let (inputs, spent, total_in) = select_utxos(rpc, &my_hex, needed, height)?;
        let change = total_in.saturating_sub(needed);
        let mut outs = outputs.clone();
        if change > 0 {
            outs.push(TxOutput {
                amount: change,
                lock: OutputLock::PqcHash(my_addr),
            });
        }
        let mut tx = Transaction {
            kind: kind.clone(),
            inputs,
            outputs: outs,
        };
        tx.sign_all(sk, &spent, &chain);
        let size = tx.canonical_size() as u64;
        ensure!(
            size <= MAX_TX_BYTES,
            "transaction would be {size} bytes (over {MAX_TX_BYTES}); send a smaller amount or consolidate first"
        );
        let floor = size.saturating_mul(MIN_RELAY_FEE_PER_BYTE);
        if fee >= floor {
            // The change output is `total_in - pay - fee`, so the fee is exactly
            // what the transaction removes from the inputs.
            ensure!(
                total_in == pay.saturating_add(fee).saturating_add(change),
                "value conservation failed while building the transaction"
            );
            return Ok(BuiltTx {
                tx,
                spent,
                pay,
                fee,
                chain,
            });
        }
        fee = floor;
    }
    anyhow::bail!("could not settle the transaction fee")
}

/// [`build_funded_tx_detailed`] without the review data.
pub fn build_funded_tx(
    rpc: &dyn NodeRpc,
    sk: &SigningKey,
    kind: TxKind,
    outputs: Vec<TxOutput>,
    min_fee: u64,
    height: u64,
) -> Result<Transaction> {
    Ok(build_funded_tx_detailed(rpc, sk, kind, outputs, min_fee, height)?.tx)
}

/// Deterministic INT8 job payload for the given shape, validated against the
/// consensus bounds so a huge `--dim` cannot abort the process or build a
/// payload the chain rejects.
pub fn job_payload(dim: u32, layers: u32) -> Result<ComputeJobPayload> {
    ensure!(
        (1..=MAX_JOB_DIM).contains(&dim),
        "job dimension {dim} outside 1..={MAX_JOB_DIM}"
    );
    ensure!(
        (1..=MAX_JOB_LAYERS).contains(&layers),
        "job layers {layers} outside 1..={MAX_JOB_LAYERS}"
    );
    let seed: [u8; 32] = rand::random();
    let (a, b) = generate_matrices(&seed, dim);
    let payload = ComputeJobPayload {
        dim,
        layers,
        weights_a: a,
        input_b: b,
    };
    payload.validate()?;
    Ok(payload)
}

/// Work units an escrow pays for: `2 * dim^3 * layers`, checked so a large
/// shape cannot wrap around to a tiny price.
pub fn escrow_work_units(dim: u32, layers: u32) -> Result<u64> {
    let dim = u64::from(dim);
    let cube = dim
        .checked_mul(dim)
        .and_then(|v| v.checked_mul(dim))
        .ok_or_else(|| anyhow!("job dimension {dim} overflows work units"))?;
    cube.checked_mul(2)
        .and_then(|v| v.checked_mul(u64::from(layers)))
        .ok_or_else(|| anyhow!("job work units overflow"))
}

/// An escrow transaction plus the terms its output locks in, for review.
#[derive(Debug, Clone)]
pub struct BuiltEscrow {
    pub built: BuiltTx,
    pub work_units: u64,
    pub expiry_height: u64,
}

/// Build a `JobEscrow` transaction for `payload`, paying `amount` nacre for
/// `2 * dim^3 * layers` work units and expiring 100 blocks after `height`.
pub fn build_job_escrow_tx_detailed(
    rpc: &dyn NodeRpc,
    sk: &SigningKey,
    payload: &ComputeJobPayload,
    amount: u64,
    min_vram_mb: u64,
    fee: u64,
    height: u64,
) -> Result<BuiltEscrow> {
    let my_addr = sk.address();
    // Never build an escrow the chain would reject: the payload carries its own
    // bounds and the node re-validates it.
    payload.validate()?;
    let work_units = escrow_work_units(payload.dim, payload.layers)?;
    let expiry_height = height
        .checked_add(JOB_ESCROW_EXPIRY_BLOCKS)
        .ok_or_else(|| anyhow!("escrow expiry height overflows"))?;
    let outputs = vec![TxOutput {
        amount,
        lock: OutputLock::JobEscrow {
            model_hash: payload.model_hash(),
            input_hash: payload.input_hash(),
            work_units,
            expiry_height,
            buyer_pubkey_hash: my_addr,
            min_vram_mb,
        },
    }];
    let built = build_funded_tx_detailed(rpc, sk, TxKind::JobEscrow, outputs, fee, height)?;
    Ok(BuiltEscrow {
        built,
        work_units,
        expiry_height,
    })
}

/// [`build_job_escrow_tx_detailed`] without the terms.
pub fn build_job_escrow_tx(
    rpc: &dyn NodeRpc,
    sk: &SigningKey,
    payload: &ComputeJobPayload,
    amount: u64,
    min_vram_mb: u64,
    fee: u64,
    height: u64,
) -> Result<Transaction> {
    Ok(
        build_job_escrow_tx_detailed(rpc, sk, payload, amount, min_vram_mb, fee, height)?
            .built
            .tx,
    )
}

/// A signed refund plus the escrow output it spends and the fee it pays.
#[derive(Debug, Clone)]
pub struct BuiltRefund {
    pub tx: Transaction,
    pub escrow: TxOutput,
    pub chain: Hash,
}

/// Build (and sign) a `JobRefund` for the escrow output `txid:vout`, sized to
/// the relay fee floor. Returns the transaction and the escrow output it
/// spends, which the signature commits to.
pub fn build_refund_tx_detailed(
    rpc: &dyn NodeRpc,
    sk: &SigningKey,
    txid_hex: &str,
    vout: u32,
    expected_amount: Option<u64>,
    fee: u64,
) -> Result<BuiltRefund> {
    let my_addr = sk.address();
    let txid_bytes: [u8; 32] = hex::decode(txid_hex)?
        .try_into()
        .map_err(|_| anyhow!("txid must be 32 bytes hex"))?;
    // The signature commits to the escrow output being refunded, so it is
    // read from the escrow transaction rather than typed in.
    let found = rpc.call("gettransaction", json!([hex::encode(txid_bytes)]))?;
    let escrow_tx: Transaction = serde_json::from_value(found["tx"].clone())?;
    let escrow = escrow_tx
        .outputs
        .get(vout as usize)
        .cloned()
        .ok_or_else(|| anyhow!("escrow transaction has no output {vout}"))?;
    ensure!(
        matches!(escrow.lock, OutputLock::JobEscrow { buyer_pubkey_hash, .. } if buyer_pubkey_hash == my_addr),
        "output {vout} is not a job escrow paid by this key"
    );
    if let Some(expected) = expected_amount {
        ensure!(
            expected == escrow.amount,
            "escrow holds {} nacre, not {expected}",
            escrow.amount
        );
    }
    let amount = escrow.amount;
    let spent = [escrow.clone()];
    let chain = chain_id(rpc)?;
    let build = |fee: u64| -> Result<Transaction> {
        ensure!(amount > fee, "amount must exceed fee {fee}");
        let mut tx = Transaction {
            kind: TxKind::JobRefund,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: txid_bytes,
                    vout,
                },
                sig_type: SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: amount - fee,
                lock: OutputLock::PqcHash(my_addr),
            }],
        };
        tx.sign_all(sk, &spent, &chain);
        Ok(tx)
    };
    let mut tx = build(fee)?;
    let floor = (tx.canonical_size() as u64).saturating_mul(MIN_RELAY_FEE_PER_BYTE);
    if fee < floor {
        tx = build(floor)?;
    }
    Ok(BuiltRefund { tx, escrow, chain })
}

/// [`build_refund_tx_detailed`] without the spent output.
pub fn build_refund_tx(
    rpc: &dyn NodeRpc,
    sk: &SigningKey,
    txid_hex: &str,
    vout: u32,
    expected_amount: Option<u64>,
    fee: u64,
) -> Result<Transaction> {
    Ok(build_refund_tx_detailed(rpc, sk, txid_hex, vout, expected_amount, fee)?.tx)
}

/// Nacre per whole PRLT (`10^DECIMALS`), as a literal for amount parsing.
const NACRE_PER_PRLT: u64 = BASE_UNITS_PER_PRLT;

/// Parse a human amount in PRLT into integer nacre.
///
/// Integer-only by design: no floats, at most `DECIMALS` decimal places, zero
/// is refused (an output of zero nacre is rejected by the chain anyway), and a
/// malformed string is an error rather than a guess.
pub fn parse_prlt(input: &str) -> Result<u64> {
    let text = input.trim();
    ensure!(!text.is_empty(), "amount is empty");
    ensure!(
        text.chars().all(|c| c.is_ascii_digit() || c == '.'),
        "amount must be a decimal number like 1.5"
    );
    let (whole_text, frac_text) = match text.split_once('.') {
        Some((whole, frac)) => (whole, frac),
        None => (text, ""),
    };
    ensure!(
        frac_text.chars().all(|c| c.is_ascii_digit()),
        "amount must be a decimal number like 1.5"
    );
    ensure!(
        frac_text.len() <= DECIMALS as usize,
        "amount has more than {DECIMALS} decimal places"
    );
    let whole: u64 = if whole_text.is_empty() {
        0
    } else {
        whole_text
            .parse()
            .map_err(|_| anyhow!("amount is out of range"))?
    };
    let mut nacre = whole
        .checked_mul(NACRE_PER_PRLT)
        .ok_or_else(|| anyhow!("amount is out of range"))?;
    if !frac_text.is_empty() {
        let mut padded = frac_text.to_string();
        while padded.len() < DECIMALS as usize {
            padded.push('0');
        }
        let frac: u64 = padded
            .parse()
            .map_err(|_| anyhow!("amount is out of range"))?;
        nacre = nacre
            .checked_add(frac)
            .ok_or_else(|| anyhow!("amount is out of range"))?;
    }
    ensure!(nacre > 0, "amount must be greater than zero PRLT");
    Ok(nacre)
}

/// Format nacre as a PRLT amount without trailing zeros (`1_500_000` -> `1.5`).
pub fn format_prlt(nacre: u64) -> String {
    let whole = nacre / NACRE_PER_PRLT;
    let mut frac = format!("{:06}", nacre % NACRE_PER_PRLT);
    while frac.ends_with('0') {
        frac.pop();
    }
    if frac.is_empty() {
        format!("{whole}")
    } else {
        format!("{whole}.{frac}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A node stand-in: a fixed UTXO set and chain stats, no network.
    struct MockRpc {
        utxos: Vec<Value>,
        chain_id: String,
        stored_tx: Option<Transaction>,
    }

    impl MockRpc {
        fn new(utxos: Vec<Value>, chain_id: &str) -> Self {
            Self {
                utxos,
                chain_id: chain_id.to_string(),
                stored_tx: None,
            }
        }

        fn with_tx(mut self, tx: Transaction) -> Self {
            self.stored_tx = Some(tx);
            self
        }
    }

    impl NodeRpc for MockRpc {
        fn call(&self, method: &str, params: Value) -> Result<Value> {
            match method {
                "getutxos" => Ok(Value::Array(self.utxos.clone())),
                "getchainstats" => Ok(json!({ "chain_id": self.chain_id, "height": 5 })),
                "getinfo" => Ok(json!({ "height": 5 })),
                "gettransaction" => Ok(json!({ "height": 3, "tx": self.stored_tx.clone() })),
                other => Err(anyhow!("mock does not implement {other} ({params})")),
            }
        }
    }

    /// Encode a mock UTXO entry the way the node's `getutxos` does: the structs
    /// are serialized with serde, so hashes arrive as byte arrays, not hex.
    fn utxo(txid: u8, vout: u32, amount: u64, lock: OutputLock) -> Value {
        serde_json::to_value(UtxoEntry {
            outpoint: OutPoint {
                txid: [txid; 32],
                vout,
            },
            output: TxOutput { amount, lock },
        })
        .expect("mock UTXO encodes")
    }

    const CHAIN: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    #[test]
    fn coin_selection_skips_locked_and_legacy_outputs() {
        let addr = [7u8; 32];
        let utxos = vec![
            // Bonded block reward, still inside its challenge window.
            utxo(
                1,
                0,
                900,
                OutputLock::BlockReward {
                    miner_pubkey_hash: addr,
                    unlock_height: 10,
                    block_height: 1,
                },
            ),
            // Legacy Ed25519 output: unspendable since the sunset.
            utxo(2, 0, 5_000, OutputLock::PubKeyHash(addr)),
            utxo(3, 0, 100, OutputLock::PqcHash(addr)),
            // Matured block reward, spendable at height 5.
            utxo(
                4,
                1,
                250,
                OutputLock::BlockReward {
                    miner_pubkey_hash: addr,
                    unlock_height: 5,
                    block_height: 1,
                },
            ),
            // Claim bond for a different owner, still locked.
            utxo(
                5,
                2,
                700,
                OutputLock::ChallengeLocked {
                    miner_pubkey_hash: addr,
                    unlock_height: 100,
                    job_txid: [9u8; 32],
                    claimed_output_hash: [8u8; 32],
                },
            ),
        ];
        let rpc = MockRpc::new(utxos, CHAIN);
        let addr_hex = hex::encode(addr);
        let (inputs, spent, total) = select_utxos(&rpc, &addr_hex, 300, 5).unwrap();
        assert_eq!(total, 350, "only the spendable outputs count");
        assert_eq!(inputs.len(), 2);
        assert_eq!(
            spent.iter().map(|o| o.amount).collect::<Vec<_>>(),
            vec![100, 250]
        );
        // Inputs and spent outputs must stay in the same order: the signing
        // digest commits to every spent output in input order.
        assert_eq!(inputs[0].prev_out.txid, [3u8; 32]);
        assert_eq!(inputs[1].prev_out.txid, [4u8; 32]);
        assert_eq!(spent[0].amount, 100);
        assert_eq!(spent[1].amount, 250);
        assert!(inputs.iter().all(|i| i.sig_type == SigType::MlDsa44));
    }

    #[test]
    fn coin_selection_reports_insufficient_funds() {
        let addr = [7u8; 32];
        let rpc = MockRpc::new(vec![utxo(1, 0, 500, OutputLock::PqcHash(addr))], CHAIN);
        let err = select_utxos(&rpc, &hex::encode(addr), 10_000, 5)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "insufficient spendable balance: have 500, need 10000");
    }

    #[test]
    fn chain_id_parses_and_rejects_zero() {
        let zero = MockRpc::new(vec![], &hex::encode([0u8; 32]));
        let err = chain_id(&zero).unwrap_err().to_string();
        assert!(err.contains("all-zero chain_id"), "unexpected error: {err}");

        let ok = MockRpc::new(vec![], CHAIN);
        assert_eq!(chain_id(&ok).unwrap(), [0x11u8; 32]);

        let missing = MockRpc::new(vec![], "");
        assert!(chain_id(&missing).is_err());
    }

    #[test]
    fn fee_is_raised_to_the_relay_floor_and_change_conserves_value() {
        let key = SigningKey::from_seed(&[3u8; 32]);
        let addr = key.address();
        let rpc = MockRpc::new(
            vec![utxo(1, 0, 1_000_000, OutputLock::PqcHash(addr))],
            CHAIN,
        );
        let recipient = [9u8; 32];
        let outputs = vec![TxOutput {
            amount: 100_000,
            lock: OutputLock::PqcHash(recipient),
        }];
        let built = build_funded_tx_detailed(&rpc, &key, TxKind::Transfer, outputs, 1, 6).unwrap();

        let size = built.tx.canonical_size() as u64;
        let floor = size.saturating_mul(MIN_RELAY_FEE_PER_BYTE);
        assert!(
            built.fee >= floor,
            "fee {} below floor {}",
            built.fee,
            floor
        );
        assert!(size <= MAX_TX_BYTES);
        // One change output back to the sender plus the payment.
        assert_eq!(built.tx.outputs.len(), 2);
        let paid: u64 = built.tx.outputs.iter().map(|o| o.amount).sum();
        // Outputs pay the recipient plus change; the fee is what leaves the sum.
        assert_eq!(
            paid + built.fee,
            1_000_000,
            "inputs must equal outputs plus fee"
        );
        assert_eq!(built.pay, 100_000);
        assert_eq!(paid, built.pay + (1_000_000 - built.pay - built.fee));
        assert_eq!(built.spent.len(), built.tx.inputs.len());
        assert_eq!(built.chain, [0x11u8; 32]);
        // The change output pays the sender.
        match &built.tx.outputs[1].lock {
            OutputLock::PqcHash(h) => assert_eq!(*h, addr),
            other => panic!("change output has the wrong lock: {other:?}"),
        }
        // A zero fee request still settles at the floor: a fixed fee is not
        // enough for a ~4 KB ML-DSA-44 input.
        assert!(built.fee > 0);
        assert_eq!(built.fee, floor, "fee should settle exactly at the floor");
    }

    #[test]
    fn fee_floor_iteration_reselects_more_inputs() {
        let key = SigningKey::from_seed(&[4u8; 32]);
        let addr = key.address();
        // Two outputs: together they cover the payment, but neither does alone.
        let rpc = MockRpc::new(
            vec![
                utxo(1, 0, 60_000, OutputLock::PqcHash(addr)),
                utxo(2, 0, 60_000, OutputLock::PqcHash(addr)),
            ],
            CHAIN,
        );
        let outputs = vec![TxOutput {
            amount: 100_000,
            lock: OutputLock::PqcHash([1u8; 32]),
        }];
        let built = build_funded_tx_detailed(&rpc, &key, TxKind::Transfer, outputs, 1, 6).unwrap();
        assert_eq!(built.spent.len(), 2, "both outputs are needed");
        let total_in: u64 = built.spent.iter().map(|o| o.amount).sum();
        let total_out: u64 = built.tx.outputs.iter().map(|o| o.amount).sum();
        assert_eq!(total_in - total_out, built.fee);
        assert!(built.fee >= built.tx.canonical_size() as u64 * MIN_RELAY_FEE_PER_BYTE);
    }

    #[test]
    fn refund_pays_the_escrow_minus_the_fee_floor() {
        let buyer = SigningKey::from_seed(&[6u8; 32]);
        let buyer_addr = buyer.address();
        let escrow_tx = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 500_000,
                lock: OutputLock::JobEscrow {
                    model_hash: [1u8; 32],
                    input_hash: [2u8; 32],
                    work_units: 2_048,
                    expiry_height: 10,
                    buyer_pubkey_hash: buyer_addr,
                    min_vram_mb: 6_000,
                },
            }],
        };
        let escrow_txid = hex::encode(escrow_tx.txid());
        let rpc = MockRpc::new(vec![], CHAIN).with_tx(escrow_tx.clone());

        let built = build_refund_tx_detailed(&rpc, &buyer, &escrow_txid, 0, Some(500_000), 1)
            .expect("refund builds");
        assert_eq!(built.tx.kind, TxKind::JobRefund);
        assert_eq!(built.tx.inputs.len(), 1);
        assert_eq!(built.tx.inputs[0].prev_out.txid, escrow_tx.txid());
        assert_eq!(built.tx.inputs[0].prev_out.vout, 0);
        // Exactly one output, back to the buyer, for the escrow minus the fee.
        assert_eq!(built.tx.outputs.len(), 1);
        let fee = 500_000 - built.tx.outputs[0].amount;
        assert!(fee > 0);
        match &built.tx.outputs[0].lock {
            OutputLock::PqcHash(h) => assert_eq!(*h, buyer_addr),
            other => panic!("refund output has the wrong lock: {other:?}"),
        }
        assert_eq!(built.escrow.amount, 500_000);
        assert_eq!(built.chain, [0x11u8; 32]);
        assert!(fee >= built.tx.canonical_size() as u64 * MIN_RELAY_FEE_PER_BYTE);

        // A mistyped amount check must fail rather than refund a surprise.
        let err = build_refund_tx_detailed(&rpc, &buyer, &escrow_txid, 0, Some(1), 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("escrow holds 500000 nacre, not 1"), "{err}");

        // Another key must not be able to refund this escrow.
        let stranger = SigningKey::from_seed(&[7u8; 32]);
        assert!(build_refund_tx(&rpc, &stranger, &escrow_txid, 0, None, 1).is_err());
    }

    #[test]
    fn escrow_builder_prices_work_units_and_expiry() {
        let key = SigningKey::from_seed(&[5u8; 32]);
        let addr = key.address();
        let rpc = MockRpc::new(
            vec![utxo(1, 0, 10_000_000, OutputLock::PqcHash(addr))],
            CHAIN,
        );
        let payload = job_payload(8, 2).unwrap();
        let tx = build_job_escrow_tx(&rpc, &key, &payload, 1_000_000, 6_000, 1, 42).unwrap();
        assert_eq!(tx.kind, TxKind::JobEscrow);
        match &tx.outputs[0].lock {
            OutputLock::JobEscrow {
                work_units,
                expiry_height,
                buyer_pubkey_hash,
                min_vram_mb,
                ..
            } => {
                // 2 * 8^3 * 2
                assert_eq!(*work_units, 2_048);
                assert_eq!(*expiry_height, 142);
                assert_eq!(*buyer_pubkey_hash, addr);
                assert_eq!(*min_vram_mb, 6_000);
            }
            other => panic!("expected a job escrow output, got {other:?}"),
        }
        assert_eq!(tx.outputs[0].amount, 1_000_000);
    }

    #[test]
    fn job_shape_is_validated_before_it_can_abort() {
        assert!(job_payload(0, 1).is_err());
        assert!(job_payload(MAX_JOB_DIM + 1, 1).is_err());
        assert!(job_payload(8, MAX_JOB_LAYERS + 1).is_err());
        assert_eq!(escrow_work_units(8, 2).unwrap(), 2_048);
        assert!(escrow_work_units(u32::MAX, 1).is_err());
    }

    #[test]
    fn prlt_amounts_are_integer_nacre() {
        assert_eq!(parse_prlt("1").unwrap(), 1_000_000);
        assert_eq!(parse_prlt("1.5").unwrap(), 1_500_000);
        assert_eq!(parse_prlt("0.000001").unwrap(), 1);
        assert_eq!(parse_prlt(".5").unwrap(), 500_000);
        assert_eq!(parse_prlt("1.").unwrap(), 1_000_000);
        assert_eq!(parse_prlt(" 12.25 ").unwrap(), 12_250_000);
        assert!(parse_prlt("0").is_err());
        assert!(parse_prlt("0.0").is_err());
        assert!(parse_prlt("1.1234567").is_err());
        assert!(parse_prlt("abc").is_err());
        assert!(parse_prlt("").is_err());
        assert!(parse_prlt("1,5").is_err());
        assert!(parse_prlt("-1").is_err());
        assert!(parse_prlt("1.2.3").is_err());
        assert!(parse_prlt("18446744073709551616").is_err());
    }

    #[test]
    fn prlt_amounts_format_without_trailing_zeros() {
        assert_eq!(format_prlt(1_000_000), "1");
        assert_eq!(format_prlt(1_500_000), "1.5");
        assert_eq!(format_prlt(1), "0.000001");
        assert_eq!(format_prlt(0), "0");
        assert_eq!(format_prlt(12_250_000), "12.25");
        for nacre in [1u64, 999_999, 1_000_001, 123_456_789] {
            assert_eq!(parse_prlt(&format_prlt(nacre)).unwrap(), nacre);
        }
    }

    #[test]
    fn secret_files_are_owner_only_and_never_overwritten() {
        let dir = std::env::temp_dir().join(format!(
            "prlt-wallet-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.key");
        let _ = std::fs::remove_file(&path);

        write_secret_file(&path, &hex::encode([2u8; 32])).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "key file must be 0600");
        }
        let key = load_key(path.to_str().unwrap()).unwrap();
        assert_eq!(key.to_seed(), [2u8; 32]);

        // create_new: an existing key is never clobbered.
        assert!(write_secret_file(&path, &hex::encode([3u8; 32])).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = match load_key(path.to_str().unwrap()) {
                Ok(_) => panic!("a world-readable key file must be refused"),
                Err(err) => err.to_string(),
            };
            assert!(err.contains("readable by other users"), "unexpected: {err}");
        }

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn http_status_line_is_parsed() {
        assert_eq!(http_status_code("HTTP/1.1 200 OK"), Some(200));
        assert_eq!(
            http_status_code("HTTP/1.1 500 Internal Server Error"),
            Some(500)
        );
        assert_eq!(http_status_code("garbage"), None);
        assert_eq!(http_status_code(""), None);
    }
}
