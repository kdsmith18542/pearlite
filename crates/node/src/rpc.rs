use crate::state::NodeState;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use utxo::{Hash, Transaction};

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
    let listener = TcpListener::bind(&listen_addr).await?;
    println!("JSON-RPC listening on http://{listen_addr}");

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                let _ = handle_http(stream, st).await;
            });
        }
    });

    Ok(())
}

async fn handle_http(mut stream: TcpStream, state: Arc<NodeState>) -> Result<()> {
    let mut buf = vec![0u8; 65536];
    let n = stream.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    let raw = String::from_utf8_lossy(&buf[..n]);
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").trim();

    let resp = match serde_json::from_str::<RpcRequest>(body) {
        Ok(req) => {
            let id = req.id.clone().unwrap_or(Value::Null);
            match dispatch(&state, &req.method, req.params) {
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

fn dispatch(state: &NodeState, method: &str, params: Value) -> Result<Value> {
    match method {
        "getinfo" => {
            let tip = state.store.tip()?;
            let utxos = state.store.load_utxo_set()?;
            let peers = *state.peer_count.lock().unwrap();
            let (height, tip_hash, total_work) = match tip {
                Some((h, hash, w)) => (h, hex::encode(hash), w.to_string()),
                None => (0, String::new(), "0".to_string()),
            };
            Ok(json!({
                "height": height,
                "tip_hash": tip_hash,
                "total_work": total_work,
                "utxo_count": utxos.entries.len(),
                "peer_count": peers,
            }))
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
            Ok(serde_json::to_value(blk)?)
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
            let bal = state.store.load_utxo_set()?.balance_of(&addr);
            Ok(json!({ "address": addr_hex, "balance": bal }))
        }
        "getmempool" => {
            let pool = state.mempool.lock().unwrap();
            Ok(serde_json::to_value(&*pool)?)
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
        _ => Err(anyhow::anyhow!("unknown method: {method}")),
    }
}
