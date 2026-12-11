use crate::state::NodeState;
use anyhow::Result;
use consensus::BlockHeader;
use pouw_miner::ComputeJobPayload;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use utxo::{Hash, OutputLock, Transaction};

#[derive(Deserialize)]
struct RpcRequest {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Serialize)]
struct RpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

pub async fn start_rpc(listen_addr: String, state: Arc<NodeState>) -> Result<()> {
    start_rpc_with_mode(listen_addr, state, true).await
}

/// Read-only listener for the public explorer (typically behind nginx): every
/// request is treated as remote regardless of source address, so state-changing
/// methods are refused even when a local reverse proxy connects.
pub async fn start_public_rpc(listen_addr: String, state: Arc<NodeState>) -> Result<()> {
    start_rpc_with_mode(listen_addr, state, false).await
}

async fn start_rpc_with_mode(
    listen_addr: String,
    state: Arc<NodeState>,
    allow_writes: bool,
) -> Result<()> {
    let listener = TcpListener::bind(&listen_addr).await?;
    println!(
        "JSON-RPC listening on http://{listen_addr} ({})",
        if allow_writes {
            "writes allowed from loopback"
        } else {
            "read-only"
        }
    );

    let connections = Arc::new(Semaphore::new(MAX_RPC_CONNECTIONS));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(permit) = Arc::clone(&connections).acquire_owned().await else {
                break;
            };
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                let _permit = permit;
                let _ = handle_http(stream, st, allow_writes).await;
            });
        }
    });

    Ok(())
}

/// Largest accepted HTTP body. Job payloads are ≤ ~16 KiB; larger blobs should
/// be chunked rather than sent as one request.
const MAX_RPC_BODY: usize = 4 * 1024 * 1024;
/// Maximum concurrent HTTP connections per listener.
const MAX_RPC_CONNECTIONS: usize = 128;

/// Time allowed to receive a complete request. Without it, 128 idle sockets
/// (slowloris) hold every connection permit and take the RPC and explorer down.
const RPC_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Most history entries or mempool txs one call may return.
const MAX_RPC_LIST_ITEMS: usize = 1_000;

/// Network the node serves (`null` before its genesis is checked).
fn network_name(state: &NodeState) -> Option<&'static str> {
    state.network.get().map(|n| n.name())
}

/// Self-contained explorer UI served at `GET /`.
const EXPLORER_HTML: &str = include_str!("explorer.html");

struct HttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
    /// Browsers attach `Origin` to cross-site (and same-site) POSTs; the wallet
    /// and scripts do not.
    has_origin: bool,
}

/// Read a complete HTTP request, honouring `Content-Length` and rejecting
/// oversize bodies.
async fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest> {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            anyhow::bail!("request headers too large");
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            anyhow::bail!("connection closed before headers completed");
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    let mut lines = headers.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_ascii_uppercase();
    let path = parts.next().unwrap_or("/").to_string();
    let content_length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_RPC_BODY {
        anyhow::bail!("request body too large ({content_length} bytes)");
    }

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let has_origin = headers.lines().any(|line| line.starts_with("origin:"));
    let end = (header_end + content_length).min(buf.len());
    Ok(HttpRequest {
        method,
        path,
        body: buf[header_end..end].to_vec(),
        has_origin,
    })
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn handle_http(
    mut stream: TcpStream,
    state: Arc<NodeState>,
    allow_writes: bool,
) -> Result<()> {
    // Loopback clients (the wallet, local scripts) may submit transactions;
    // remote clients are restricted to read-only methods. Public listeners force
    // this off so a local reverse proxy cannot launder write requests.
    let is_local = allow_writes
        && stream
            .peer_addr()
            .map(|addr| addr.ip().is_loopback())
            .unwrap_or(false);
    let read = tokio::time::timeout(RPC_READ_TIMEOUT, read_http_request(&mut stream))
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("request timed out")));
    let HttpRequest {
        method,
        path,
        body,
        has_origin,
    } = match read {
        Ok(req) => req,
        Err(e) => {
            let json_body = serde_json::to_string(&RpcResponse {
                jsonrpc: "2.0",
                id: Value::Null,
                result: None,
                error: Some(json!({ "code": -32600, "message": e.to_string() })),
            })?;
            let http_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                json_body.len(),
                json_body
            );
            stream.write_all(http_resp.as_bytes()).await?;
            return Ok(());
        }
    };

    // The explorer UI is served from the same origin as the RPC, so browsers need no CORS.
    if method == "GET" {
        let (content_type, payload) = if path == "/" || path == "/index.html" {
            (
                "text/html; charset=utf-8",
                EXPLORER_HTML.as_bytes().to_vec(),
            )
        } else if path == "/health" {
            ("application/json", b"{\"ok\":true}".to_vec())
        } else {
            (
                "text/plain; charset=utf-8",
                b"Not found. Explorer UI is at /".to_vec(),
            )
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&payload).await?;
        return Ok(());
    }

    let resp = match serde_json::from_slice::<RpcRequest>(&body) {
        Ok(req) => {
            let id = req.id.clone().unwrap_or(Value::Null);
            // A web page the operator visits can POST to 127.0.0.1 (CSRF / DNS
            // rebinding). Browsers always send `Origin` on such requests, so
            // refuse write methods whenever it is present.
            let can_write = is_local && !has_origin;
            match dispatch(&state, &req.method, req.params, can_write) {
                Ok(result) => RpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(result),
                    error: None,
                },
                Err(e) => RpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: None,
                    error: Some(json!({ "code": -32000, "message": e.to_string() })),
                },
            }
        }
        Err(e) => RpcResponse {
            jsonrpc: "2.0",
            id: Value::Null,
            result: None,
            error: Some(json!({ "code": -32700, "message": format!("parse error: {e}") })),
        },
    };

    let json_body = serde_json::to_string(&resp)?;
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        json_body.len(),
        json_body
    );
    stream.write_all(http_resp.as_bytes()).await?;
    Ok(())
}

fn dispatch(state: &NodeState, method: &str, params: Value, can_write: bool) -> Result<Value> {
    if is_write_method(method) && !can_write {
        anyhow::bail!(
            "method `{method}` is only available to loopback clients without a browser Origin"
        );
    }
    match method {
        "getinfo" => {
            let tip = state.store.tip()?;
            let (_, utxo_count) = state.store.utxo_totals()?;
            let peers = *state.peer_count.lock().unwrap();
            let (height, tip_hash, total_work) = match tip {
                Some((h, hash, w)) => (h, hex::encode(hash), w.to_string()),
                None => (0, String::new(), "0".to_string()),
            };
            Ok(json!({
                "height": height,
                "tip_hash": tip_hash,
                "total_work": total_work,
                "utxo_count": utxo_count,
                "peer_count": peers,
                "mempool_txs": state.mempool.lock().unwrap().len(),
                "mempool_bytes": state.mempool_bytes(),
                "network": network_name(state),
            }))
        }
        "getnetworkhashps" => {
            let Some((height, tip_hash, _)) = state.store.tip()? else {
                return Ok(json!({ "hashps": "0", "attempts_per_sec": "0", "unit": "PRLT H/s" }));
            };
            // One answer per tip: the homepage and explorer poll this.
            static CACHE: std::sync::Mutex<Option<(Hash, Value)>> = std::sync::Mutex::new(None);
            if let Some((hash, value)) = CACHE.lock().unwrap().as_ref() {
                if *hash == tip_hash {
                    return Ok(value.clone());
                }
            }
            let first = height.saturating_sub(consensus::LWMA_WINDOW as u64);
            let mut headers = Vec::with_capacity(consensus::LWMA_WINDOW + 1);
            for h in first..=height {
                let block = state
                    .store
                    .get_block(h)?
                    .ok_or_else(|| anyhow::anyhow!("block {h} missing"))?;
                headers.push(block.header);
            }
            let tip_target_attempts =
                consensus::target_to_work(&headers.last().expect("tip header").difficulty_target)
                    / consensus::TARGET_BLOCK_TIME_SECS.max(1) as u128;
            let (attempts_per_sec, secs) = realized_attempts_per_sec(&headers);
            let value = json!({
                "hashps": attempts_per_sec.saturating_mul(MACS_PER_ATTEMPT).to_string(),
                "attempts_per_sec": attempts_per_sec.to_string(),
                "unit": "PRLT H/s",
                "estimated": true,
                "method": "work of the last blocks / their elapsed time, x 64^3 MACs per attempt",
                "blocks": headers.len().saturating_sub(1),
                "window_secs": secs,
                "tip_target_hashps": tip_target_attempts.saturating_mul(MACS_PER_ATTEMPT).to_string(),
                "height": height,
            });
            *CACHE.lock().unwrap() = Some((tip_hash, value.clone()));
            Ok(value)
        }
        "getblock" => {
            let height = params
                .get(0)
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow::anyhow!("missing height param"))?;
            let blk = state
                .store
                .get_block(height)?
                .ok_or_else(|| anyhow::anyhow!("block not found"))?;
            let txids: Vec<String> = blk.txs.iter().map(|tx| hex::encode(tx.txid())).collect();
            Ok(json!({
                "height": blk.header.height,
                "hash": hex::encode(blk.header.block_hash()),
                "header": blk.header,
                "txs": blk.txs,
                "txids": txids,
            }))
        }
        "getblockhash" => {
            let height = params
                .get(0)
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow::anyhow!("missing height param"))?;
            let blk = state
                .store
                .get_block(height)?
                .ok_or_else(|| anyhow::anyhow!("block not found"))?;
            Ok(json!({ "height": height, "hash": hex::encode(blk.header.block_hash()) }))
        }
        "gettransaction" => {
            let txid_hex = params
                .get(0)
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing txid param"))?;
            let txid: Hash = hex::decode(txid_hex)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("txid must be 32 bytes hex"))?;
            let (height, tx) = state
                .store
                .get_transaction(&txid)?
                .ok_or_else(|| anyhow::anyhow!("transaction not found"))?;
            Ok(json!({ "height": height, "tx": tx }))
        }
        "getaddresshistory" => {
            let addr_hex = params
                .get(0)
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing address param"))?;
            let addr: Hash = hex::decode(addr_hex)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("address must be 32 bytes hex"))?;
            let limit = params
                .get(1)
                .and_then(|v| v.as_u64())
                .unwrap_or(200)
                .clamp(1, MAX_RPC_LIST_ITEMS as u64) as usize;
            // Newest first. `before` is the `next_before` of the previous page.
            let before = match params.get(2).and_then(|v| v.as_str()) {
                Some(cursor) => Some(parse_history_cursor(cursor)?),
                None => None,
            };
            let page = state.store.address_history(&addr, before, limit)?;
            let next_before = (page.len() == limit)
                .then(|| page.last().map(|(h, t)| format!("{h}:{}", hex::encode(t))))
                .flatten();
            let history: Vec<Value> = page
                .into_iter()
                .map(|(height, txid)| json!({ "height": height, "txid": hex::encode(txid) }))
                .collect();
            let balance = state.store.balance_of(&addr)?;
            Ok(json!({
                "address": addr_hex,
                "balance": balance,
                "history": history,
                "order": "newest first",
                "next_before": next_before,
            }))
        }
        "getchainstats" => {
            let tip = state.store.tip()?;
            let (height, tip_hash, total_work) = match tip {
                Some((h, hash, w)) => (h, hex::encode(hash), w.to_string()),
                None => (0, String::new(), "0".to_string()),
            };
            let (supply, utxo_count) = state.store.utxo_totals()?;
            Ok(json!({
                "height": height,
                "tip_hash": tip_hash,
                "total_work": total_work,
                "utxo_count": utxo_count,
                "circulating_supply": supply,
                "decimals": consensus::DECIMALS,
                "peer_count": *state.peer_count.lock().unwrap(),
                "network": network_name(state),
                // Genesis hash; every signature commits to it (PRLT-SIGN-V3).
                "chain_id": hex::encode(state.store.chain_id()?),
                "mempool_size": state.mempool.lock().unwrap().len(),
                "mempool_bytes": state.mempool_bytes(),
                "hashrate_unit": "PRLT H/s",
            }))
        }
        "getbalance" => {
            let addr_hex = params
                .get(0)
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing address hex param"))?;
            let bytes = hex::decode(addr_hex)?;
            let addr: Hash = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("address must be 32 bytes"))?;
            let bal = state.store.balance_of(&addr)?;
            let height = state.store.tip()?.map(|t| t.0).unwrap_or(0);
            let (spendable, locked) = state.store.balance_split(&addr, height)?;
            // `balance` stays the total for existing callers; new callers use
            // `spendable` (spendable now) and `locked` (bonded/maturing rewards).
            Ok(json!({
                "address": addr_hex,
                "balance": bal,
                "spendable": spendable,
                "locked": locked,
                "height": height,
            }))
        }
        "getmempool" => {
            // The pool can hold 32 MiB; return at most MAX_RPC_LIST_ITEMS txs.
            let pool = state.mempool.lock().unwrap();
            let shown: Vec<&Transaction> = pool
                .iter()
                .take(MAX_RPC_LIST_ITEMS)
                .map(|(_, tx)| tx)
                .collect();
            Ok(serde_json::to_value(shown)?)
        }
        "sendrawtx" => {
            let tx_val = params
                .get(0)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing tx param"))?;
            let tx: Transaction = serde_json::from_value(tx_val)?;
            let txid = state.add_to_mempool(tx)?;
            Ok(json!({ "txid": hex::encode(txid) }))
        }
        "getutxos" => {
            let addr_hex = params
                .get(0)
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing address hex param"))?;
            let bytes = hex::decode(addr_hex)?;
            let addr: Hash = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("address must be 32 bytes"))?;
            // Capped: an address can own any number of outputs.
            let matching: Vec<Value> = state
                .store
                .address_utxos_limited(&addr, MAX_RPC_LIST_ITEMS)?
                .into_iter()
                .map(|(op, out)| json!({ "outpoint": op, "output": out }))
                .collect();
            Ok(json!(matching))
        }
        "getjobs" => {
            // Cached per tip: public callers no longer trigger a full UTXO scan.
            let escrows = state.open_escrows()?;
            let jobs: Vec<Value> = escrows
                .iter()
                .filter_map(|(op, out)| match out.lock {
                    OutputLock::JobEscrow {
                        model_hash,
                        input_hash,
                        work_units,
                        expiry_height,
                        ..
                    } => Some(json!({
                        "outpoint": op,
                        "amount": out.amount,
                        "model_hash": hex::encode(model_hash),
                        "input_hash": hex::encode(input_hash),
                        "work_units": work_units,
                        "expiry_height": expiry_height,
                        "payload_available": state
                            .store
                            .get_job_index(&model_hash, &input_hash)
                            .ok()
                            .flatten()
                            .is_some(),
                    })),
                    _ => None,
                })
                .collect();
            Ok(json!(jobs))
        }
        "submitjobpayload" => {
            let payload_val = params
                .get(0)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing payload param"))?;
            let payload: ComputeJobPayload = serde_json::from_value(payload_val)?;
            let (model_hash, input_hash) = state.register_job_payload(payload, true)?;
            Ok(json!({
                "model_hash": hex::encode(model_hash),
                "input_hash": hex::encode(input_hash),
            }))
        }
        "putblob" => {
            let hex_data = params
                .get(0)
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing hex data param"))?;
            let bytes = hex::decode(hex_data)?;
            let hash = state.blobs.put(&bytes)?;
            Ok(json!({ "hash": hex::encode(hash), "size": bytes.len() }))
        }
        "getblob" => {
            let hash_hex = params
                .get(0)
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing hash param"))?;
            let hash: Hash = hex::decode(hash_hex)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("hash must be 32 bytes"))?;
            let data = state
                .blobs
                .get(&hash)?
                .ok_or_else(|| anyhow::anyhow!("blob not found"))?;
            Ok(json!({ "hash": hash_hex, "data": hex::encode(data) }))
        }
        "getpoolstats" => {
            // Read-only aggregate for the pool page. No worker connection details.
            let tip_h = state.store.tip()?.map(|t| t.0).unwrap_or(0);
            Ok(match state.pool.get() {
                Some(view) => view.stats_json(tip_h),
                None => json!({
                    "pool_running": false,
                    "tip_height": tip_h,
                    "challenge_window": utxo::CHALLENGE_WINDOW,
                }),
            })
        }
        "getpoolworker" => {
            // Per-worker lookup by payout address: shares only, no connection details.
            let addr_hex = params
                .get(0)
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing address param"))?;
            let view = state
                .pool
                .get()
                .ok_or_else(|| anyhow::anyhow!("this node is not running a pool"))?;
            let tip_h = state.store.tip()?.map(|t| t.0).unwrap_or(0);
            view.worker_json(addr_hex, tip_h)
        }
        _ => Err(anyhow::anyhow!("unknown method: {method}")),
    }
}

/// Methods that mutate node state or the mempool. Only loopback clients may call them.
fn is_write_method(method: &str) -> bool {
    matches!(method, "sendrawtx" | "submitjobpayload" | "putblob")
}

/// Parse an address-history cursor, `height:txid` (txid in hex).
fn parse_history_cursor(cursor: &str) -> Result<(u64, Hash)> {
    let (height, txid) = cursor
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("cursor must be height:txid"))?;
    let height: u64 = height.parse()?;
    let txid: Hash = hex::decode(txid)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("cursor txid must be 32 bytes hex"))?;
    Ok((height, txid))
}

/// Multiply-adds in one attempt (`dim^3`): one PRLT H is one INT8 MAC
/// (HARDWARE_COMPATIBILITY.md section 1).
const MACS_PER_ATTEMPT: u128 = (consensus::POUW_MATRIX_DIM as u128).pow(3);

/// Attempts per second actually spent on `headers[1..]`: the expected attempts
/// of each block (from its target) over the time from the first header to the
/// last. Unlike dividing the tip's target by the block time, a lucky or unlucky
/// streak does not move it much. Returns `(attempts_per_sec, elapsed_secs)`.
fn realized_attempts_per_sec(headers: &[BlockHeader]) -> (u128, u64) {
    let (Some(first), Some(last)) = (headers.first(), headers.last()) else {
        return (0, 0);
    };
    if headers.len() < 2 {
        return (0, 0);
    }
    let work = headers[1..]
        .iter()
        .map(|h| consensus::target_to_work(&h.difficulty_target))
        .fold(0u128, u128::saturating_add);
    let secs = last.timestamp.saturating_sub(first.timestamp).max(1);
    (work / secs as u128, secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_history_cursor_round_trips() {
        let txid = [0xabu8; 32];
        let cursor = format!("{}:{}", 1234, hex::encode(txid));
        assert_eq!(parse_history_cursor(&cursor).unwrap(), (1234, txid));
        assert!(parse_history_cursor("1234").is_err());
        assert!(parse_history_cursor("x:00").is_err());
        assert!(parse_history_cursor("5:abcd").is_err());
    }

    #[test]
    fn test_realized_rate_uses_work_over_elapsed_time() {
        let mut target = [0u8; 32];
        target[3] = 0x10; // 2^256 / (2^228 + 1): just under 2^28 attempts
        let base = crate::state::genesis_block(crate::state::Network::Testnet).header;
        let header = |ts: u64| BlockHeader {
            timestamp: ts,
            difficulty_target: target,
            ..base.clone()
        };
        let work = consensus::target_to_work(&target);
        // 10 blocks after the first, over 1,000 s.
        let headers: Vec<_> = (0..=10).map(|i| header(5_000 + i * 100)).collect();
        assert_eq!(
            realized_attempts_per_sec(&headers),
            (work * 10 / 1_000, 1_000)
        );
        // A lucky last block (2 s) barely moves it.
        let mut lucky = headers.clone();
        lucky.push(header(6_002));
        let (rate, _) = realized_attempts_per_sec(&lucky);
        assert!(rate < work * 11 / 1_000);
        assert_eq!(realized_attempts_per_sec(&headers[..1]), (0, 0));
        assert_eq!(realized_attempts_per_sec(&[]), (0, 0));
    }

    #[test]
    fn test_write_methods_are_loopback_only() {
        assert!(is_write_method("sendrawtx"));
        assert!(is_write_method("submitjobpayload"));
        assert!(is_write_method("putblob"));
        assert!(!is_write_method("getinfo"));
        assert!(!is_write_method("getchainstats"));
        assert!(!is_write_method("getblock"));
    }
}
