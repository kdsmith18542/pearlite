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
    let local = listener.local_addr()?;
    check_write_bind(local, allow_writes)?;
    println!(
        "JSON-RPC listening on http://{local} ({})",
        if allow_writes {
            "writes allowed from loopback"
        } else {
            "read-only"
        }
    );

    let connections = Arc::new(Semaphore::new(MAX_RPC_CONNECTIONS));
    tokio::spawn(async move {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                // One transient accept error (EMFILE, ECONNABORTED) must not end
                // the listener for the life of the process: back off and retry.
                Err(err) => {
                    eprintln!("JSON-RPC accept error: {err}");
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                    continue;
                }
            };
            let Ok(permit) = Arc::clone(&connections).acquire_owned().await else {
                break;
            };
            let st = Arc::clone(&state);
            let max_body = if allow_writes {
                MAX_RPC_BODY_WRITE
            } else {
                MAX_RPC_BODY_READ
            };
            tokio::spawn(async move {
                let _permit = permit;
                let _ = handle_http(stream, st, allow_writes, max_body).await;
            });
        }
    });

    Ok(())
}

/// Refuse a write-enabled listener that is not bound to a loopback address.
///
/// Write methods (`sendrawtx`, `submitjobpayload`, `putblob`) are additionally
/// gated on a loopback peer with no browser `Origin`, but a listener reachable
/// from other hosts still invites a same-host proxy to launder writes, and the
/// old build claimed "writes allowed from loopback" whatever it was bound to.
/// Remote nodes expose the read-only listener instead.
fn check_write_bind(addr: std::net::SocketAddr, allow_writes: bool) -> Result<()> {
    anyhow::ensure!(
        !allow_writes || is_loopback_ip(addr.ip()),
        "refusing to start a write-enabled JSON-RPC listener on {addr}: write access is \
         loopback-only. Bind `--rpc` to 127.0.0.1 and expose a read-only listener with \
         `--public-rpc` behind a proxy."
    );
    Ok(())
}

/// Loopback check that also accepts an IPv4-mapped IPv6 address such as
/// `::ffff:127.0.0.1`, which `IpAddr::is_loopback` rejects even though it reaches
/// the same address (a write RPC bound to `[::]` saw local writes as remote).
fn is_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Largest accepted HTTP body on the write listener. `putblob` carries a blob as
/// hex, so a 2 MiB blob (the most the store accepts) is a 4 MiB body.
const MAX_RPC_BODY_WRITE: usize = 4 * 1024 * 1024;
/// Largest accepted body on the read-only listener. No read method takes a large
/// body, so 128 connections holding the write cap (half a gigabyte of transient
/// allocation for a client that pays nothing) is not a cost this listener pays.
const MAX_RPC_BODY_READ: usize = 256 * 1024;
/// Maximum concurrent HTTP connections per listener.
const MAX_RPC_CONNECTIONS: usize = 128;

/// Time allowed to receive a complete request. Without it, 128 idle sockets
/// (slowloris) hold every connection permit and take the RPC and explorer down.
const RPC_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Time allowed to write one response. Without it a client that never reads
/// pins its connection permit and its slot forever.
const RPC_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Pause after a transient accept error before listening again.
const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);
/// Most history entries or mempool txs one call may return.
const MAX_RPC_LIST_ITEMS: usize = 1_000;
/// Most bytes one list reply may serialize to, so a small request cannot ask the
/// node to build hundreds of megabytes of JSON.
const MAX_RPC_LIST_BYTES: usize = 8 * 1024 * 1024;
/// Concurrent blocking handlers. redb reads and JSON work run on the blocking
/// pool; this bounds how many can run at once so a burst cannot exhaust it.
const RPC_BLOCKING_SLOTS: usize = 16;
/// How long a request may wait for a blocking slot before reporting "busy".
const RPC_HANDLER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Largest blob served by `getblob`. Blobs are hex-encoded, so the reply is twice
/// this size; bigger payloads belong behind a ranged fetch, not a JSON string.
const MAX_RPC_BLOB_BYTES: usize = 2 * 1024 * 1024;

/// Network the node serves (`null` before its genesis is checked).
fn network_name(state: &NodeState) -> Option<&'static str> {
    state.network.get().map(|n| n.name())
}

/// The public site, served by the node so one process can host the explorer, the
/// pool view and a homepage preview with no static copy. The same files live in
/// the repository's `web/` directory and can also be served by a reverse proxy
/// directly: the pages use relative asset paths, so both layouts work.
const SITE_CSS: &str = include_str!("../../../web/site.css");
const HOME_HTML: &str = include_str!("../../../web/index.html");
const HOME_JS: &str = include_str!("../../../web/home.js");
const EXPLORER_HTML: &str = include_str!("../../../web/explorer.html");
const EXPLORER_JS: &str = include_str!("../../../web/explorer.js");
const NOT_FOUND_HTML: &str = include_str!("../../../web/not-found.html");

/// A static file the site serves, with the content type to send it as.
struct SiteFile {
    name: &'static str,
    content_type: &'static str,
    body: &'static str,
}

const SITE_FILES: &[SiteFile] = &[
    SiteFile {
        name: "site.css",
        content_type: "text/css; charset=utf-8",
        body: SITE_CSS,
    },
    SiteFile {
        name: "home.js",
        content_type: "text/javascript; charset=utf-8",
        body: HOME_JS,
    },
    SiteFile {
        name: "explorer.js",
        content_type: "text/javascript; charset=utf-8",
        body: EXPLORER_JS,
    },
];

const CONTENT_HTML: &str = "text/html; charset=utf-8";
const CONTENT_JSON: &str = "application/json";
const CONTENT_TEXT: &str = "text/plain; charset=utf-8";

/// Headers every response carries. The CSP allows only files this origin serves,
/// which is why the pages contain no inline script or style attribute.
const SECURITY_HEADERS: &[(&str, &str)] = &[
    ("X-Content-Type-Options", "nosniff"),
    ("Referrer-Policy", "no-referrer"),
    ("X-Frame-Options", "DENY"),
    ("Cross-Origin-Opener-Policy", "same-origin"),
    ("Cross-Origin-Resource-Policy", "same-origin"),
    (
        "Permissions-Policy",
        "accelerometer=(), camera=(), geolocation=(), microphone=(), payment=(), usb=()",
    ),
    (
        "Content-Security-Policy",
        "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
         connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
    ),
];

/// Cache policy: pages revalidate, assets are briefly cacheable, RPC replies are
/// never stored (a shared proxy must not replay one caller's reply to another).
const CACHE_PAGE: &str = "no-cache";
const CACHE_ASSET: &str = "public, max-age=600";
const CACHE_WRITE: &str = "no-store";

/// Normalise a request target into the site's own path space: drop the query and
/// fragment, and accept requests a reverse proxy has already stripped the
/// `/explorer/` prefix from, so `/explorer/site.css` and `/site.css` both resolve.
fn site_path(raw: &str) -> String {
    let bare = raw.split(['?', '#']).next().unwrap_or("/");
    let rest = bare.strip_prefix("/explorer/").unwrap_or(bare);
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    format!("/{rest}")
}

fn site_file(path: &str) -> Option<&'static SiteFile> {
    let name = path.strip_prefix('/').unwrap_or(path);
    SITE_FILES.iter().find(|file| file.name == name)
}

/// Paths that accept a JSON-RPC POST. The explorer posts relative to its own
/// directory, so `/` and `/explorer/` both have to work.
fn is_rpc_path(path: &str) -> bool {
    matches!(path, "/" | "/rpc" | "/explorer" | "/home")
}

/// Content type and body for a static request, or `None` if the path is unknown.
fn site_response(path: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match path {
        // The explorer answers at the root, which is where a reverse proxy sends
        // /explorer/, and at /index.html as it always has.
        "/" | "/explorer" | "/index.html" => Some((CONTENT_HTML, CACHE_PAGE, EXPLORER_HTML)),
        "/home" => Some((CONTENT_HTML, CACHE_PAGE, HOME_HTML)),
        "/health" => Some((CONTENT_JSON, CACHE_WRITE, "{\"ok\":true}")),
        "/robots.txt" => Some((CONTENT_TEXT, CACHE_PAGE, "User-agent: *\nAllow: /\n")),
        _ => site_file(path).map(|file| (file.content_type, CACHE_ASSET, file.body)),
    }
}

struct HttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
    /// Browsers attach `Origin` to cross-site (and same-site) POSTs; the wallet
    /// and scripts do not.
    has_origin: bool,
    /// `If-None-Match`, so a browser can revalidate the static files.
    if_none_match: Option<String>,
}

/// Read a complete HTTP request, honouring `Content-Length` and rejecting
/// oversize bodies.
async fn read_http_request(stream: &mut TcpStream, max_body: usize) -> Result<HttpRequest> {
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

    let head = parse_request_head(&String::from_utf8_lossy(&buf[..header_end]), max_body)?;
    while buf.len() < header_end + head.content_length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let end = (header_end + head.content_length).min(buf.len());
    Ok(HttpRequest {
        method: head.method,
        path: head.path,
        body: buf[header_end..end].to_vec(),
        has_origin: head.has_origin,
        if_none_match: head.if_none_match,
    })
}

/// The parts of a request head the handler needs, parsed from the request line
/// and headers alone so the framing rules can be tested without a socket.
struct RequestHead {
    method: String,
    path: String,
    content_length: usize,
    has_origin: bool,
    if_none_match: Option<String>,
}

fn parse_request_head(head: &str, max_body: usize) -> Result<RequestHead> {
    let headers = head.to_ascii_lowercase();
    let mut lines = headers.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    // A request line needs both a method and a target. Defaulting to "GET /"
    // turned a malformed line into a successful page serve.
    let Some(method) = parts.next() else {
        anyhow::bail!("request line names no method");
    };
    let Some(path) = parts.next() else {
        anyhow::bail!("request line names no target");
    };
    // Chunked bodies are not decoded, and reading `Content-Length` while a proxy
    // forwards `Transfer-Encoding` would mis-frame the request.
    anyhow::ensure!(
        !headers.contains("\r\ntransfer-encoding:"),
        "Transfer-Encoding is not supported; send a Content-Length body"
    );
    let content_length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    anyhow::ensure!(
        content_length <= max_body,
        "request body too large ({content_length} bytes, limit {max_body})"
    );
    let has_origin = headers.lines().any(|line| line.starts_with("origin:"));
    let if_none_match = headers
        .lines()
        .find_map(|line| line.strip_prefix("if-none-match:"))
        .map(|value| value.trim().to_string());
    Ok(RequestHead {
        method: method.to_ascii_uppercase(),
        path: path.to_string(),
        content_length,
        has_origin,
        if_none_match,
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
    max_body: usize,
) -> Result<()> {
    // Loopback clients (the wallet, local scripts) may submit transactions;
    // remote clients are restricted to read-only methods. Public listeners force
    // this off so a local reverse proxy cannot launder write requests.
    let is_local = allow_writes
        && stream
            .peer_addr()
            .map(|addr| is_loopback_ip(addr.ip()))
            .unwrap_or(false);
    let read = tokio::time::timeout(RPC_READ_TIMEOUT, read_http_request(&mut stream, max_body))
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("request timed out")));
    let HttpRequest {
        method,
        path,
        body,
        has_origin,
        if_none_match,
    } = match read {
        Ok(req) => req,
        Err(e) => {
            // Malformed framing is an HTTP error, not a JSON-RPC result: answer
            // 400 so a proxy or client sees the request itself was wrong.
            let json_body = serde_json::to_string(&RpcResponse {
                jsonrpc: "2.0",
                id: Value::Null,
                result: None,
                error: Some(json!({ "code": -32600, "message": e.to_string() })),
            })?;
            write_http(
                &mut stream,
                400,
                "Bad Request",
                CONTENT_JSON,
                CACHE_WRITE,
                json_body.as_bytes(),
                &[],
                false,
            )
            .await?;
            return Ok(());
        }
    };

    // The site is served from the same origin as the RPC, so browsers need no CORS.
    match method.as_str() {
        "GET" | "HEAD" => {
            return serve_site(
                &mut stream,
                &path,
                if_none_match.as_deref(),
                method == "HEAD",
            )
            .await;
        }
        "OPTIONS" => {
            let extra = [("Allow", "GET, HEAD, POST, OPTIONS".to_string())];
            return write_http(
                &mut stream,
                204,
                "No Content",
                CONTENT_TEXT,
                CACHE_WRITE,
                b"",
                &extra,
                true,
            )
            .await;
        }
        "POST" => {
            // JSON-RPC only accepts the paths the pages post to.
            if !is_rpc_path(&site_path(&path)) {
                return write_http(
                    &mut stream,
                    404,
                    "Not Found",
                    CONTENT_HTML,
                    CACHE_PAGE,
                    NOT_FOUND_HTML.as_bytes(),
                    &[],
                    false,
                )
                .await;
            }
        }
        _ => {
            let extra = [("Allow", "GET, HEAD, POST, OPTIONS".to_string())];
            return write_http(
                &mut stream,
                405,
                "Method Not Allowed",
                CONTENT_TEXT,
                CACHE_WRITE,
                b"Method not allowed\n",
                &extra,
                false,
            )
            .await;
        }
    }

    let resp = match serde_json::from_slice::<RpcRequest>(&body) {
        Ok(req) => {
            let id = req.id.clone().unwrap_or(Value::Null);
            // A web page the operator visits can POST to 127.0.0.1 (CSRF / DNS
            // rebinding). Browsers always send `Origin` on such requests, so
            // refuse write methods whenever it is present.
            let can_write = is_local && !has_origin;
            match run_dispatch(&state, &req.method, req.params, can_write).await {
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
    write_http(
        &mut stream,
        200,
        "OK",
        CONTENT_JSON,
        CACHE_WRITE,
        json_body.as_bytes(),
        &[],
        false,
    )
    .await?;
    Ok(())
}

/// Write one complete response. `head_only` answers a HEAD with the same headers
/// and no body. Every reply carries the security headers, so the explorer and the
/// RPC are safe against framing and content sniffing even without a proxy.
#[allow(clippy::too_many_arguments)]
async fn write_http(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    cache: &str,
    body: &[u8],
    extra: &[(&str, String)],
    head_only: bool,
) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: {cache}\r\n",
        body.len()
    );
    for (name, value) in SECURITY_HEADERS {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    // A client that stops reading must not hold its permit forever: every write
    // is bounded, so a stalled reader is dropped instead of pinning the slot.
    let write = async {
        stream.write_all(head.as_bytes()).await?;
        if !head_only && !body.is_empty() {
            stream.write_all(body).await?;
        }
        stream.flush().await
    };
    tokio::time::timeout(RPC_WRITE_TIMEOUT, write)
        .await
        .map_err(|_| anyhow::anyhow!("timed out writing the response"))??;
    Ok(())
}

/// Answer a GET or HEAD for the site, honouring `If-None-Match` so a browser
/// revalidates the files instead of re-downloading them.
async fn serve_site(
    stream: &mut TcpStream,
    path: &str,
    if_none_match: Option<&str>,
    head_only: bool,
) -> Result<()> {
    let Some((content_type, cache, body)) = site_response(&site_path(path)) else {
        return write_http(
            stream,
            404,
            "Not Found",
            CONTENT_HTML,
            CACHE_PAGE,
            NOT_FOUND_HTML.as_bytes(),
            &[],
            head_only,
        )
        .await;
    };
    let etag = blake3::hash(body.as_bytes()).to_hex().to_string();
    let unchanged = if_none_match.is_some_and(|value| {
        value.split(',').any(|candidate| {
            candidate.trim().trim_start_matches("W/").trim_matches('"') == etag.as_str()
        })
    });
    let extra = [("ETag", format!("\"{etag}\""))];
    if unchanged {
        return write_http(
            stream,
            304,
            "Not Modified",
            content_type,
            cache,
            b"",
            &extra,
            true,
        )
        .await;
    }
    write_http(
        stream,
        200,
        "OK",
        content_type,
        cache,
        body.as_bytes(),
        &extra,
        head_only,
    )
    .await
}

/// One block as the explorer's detail view wants it.
fn block_json(blk: &consensus::Block) -> Result<Value> {
    let txids: Vec<String> = blk.txs.iter().map(|tx| hex::encode(tx.txid())).collect();
    let size: usize = blk.txs.iter().map(|tx| tx.canonical_size()).sum();
    Ok(json!({
        "height": blk.header.height,
        "hash": hex::encode(blk.header.block_hash()),
        "header": blk.header,
        "txs": blk.txs,
        "txids": txids,
        "size": size,
    }))
}

/// Serialize a list page, dropping items once the encoded size passes
/// [`MAX_RPC_LIST_BYTES`] so one unauthenticated request cannot make the node
/// build an unbounded `Value` tree. Byte-heavy items (transactions) are the
/// reason this exists; the count cap alone does not bound the size.
fn list_json_bounded<T: Serialize>(items: Vec<T>) -> Result<Value> {
    let total = items.len();
    let mut kept: Vec<Value> = Vec::with_capacity(total.min(64));
    let mut bytes = 0usize;
    for item in items {
        let value = serde_json::to_value(&item)?;
        let size = serde_json::to_string(&value)?.len();
        if bytes + size > MAX_RPC_LIST_BYTES {
            break;
        }
        bytes += size;
        kept.push(value);
    }
    Ok(Value::Array(kept))
}

/// Run the RPC dispatcher on the blocking pool.
///
/// redb reads, UTXO-set loads and JSON work are blocking; running them directly in
/// the tokio task let 128 concurrent requests stall the runtime that also serves
/// P2P, the pool and mining. The semaphore bounds concurrent blocking work, and the
/// timeout turns queueing into an explicit "busy" reply instead of an unbounded wait.
async fn run_dispatch(
    state: &Arc<NodeState>,
    method: &str,
    params: Value,
    can_write: bool,
) -> Result<Value> {
    let slots = blocking_slots();
    let permit = tokio::time::timeout(RPC_HANDLER_TIMEOUT, slots.acquire_owned())
        .await
        .map_err(|_| anyhow::anyhow!("node is busy; try again"))?
        .map_err(|_| anyhow::anyhow!("node is shutting down"))?;
    let st = Arc::clone(state);
    let method = method.to_string();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        dispatch(&st, &method, params, can_write)
    })
    .await
    .map_err(|e| anyhow::anyhow!("handler task failed: {e}"))?
}

/// Process-wide blocking-slot budget for RPC handlers.
fn blocking_slots() -> Arc<Semaphore> {
    static SLOTS: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| Arc::new(Semaphore::new(RPC_BLOCKING_SLOTS))))
}

fn dispatch(state: &NodeState, method: &str, params: Value, can_write: bool) -> Result<Value> {
    // Called only from the blocking pool (see `run_dispatch`): redb reads and JSON
    // serialization must never occupy an async worker thread.
    if is_write_method(method) && !can_write {
        anyhow::bail!(
            "method `{method}` is only available to loopback clients without a browser Origin"
        );
    }
    match method {
        "getinfo" => {
            let tip = state.store.tip()?;
            let (_, utxo_count) = state.store.utxo_totals()?;
            let peers = *state.peer_count.lock().unwrap_or_else(|e| e.into_inner());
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
                "mempool_txs": state.mempool.lock().unwrap_or_else(|e| e.into_inner()).len(),
                "mempool_bytes": state.mempool_bytes(),
                "network": network_name(state),
            }))
        }
        "getnetworkhashps" => {
            let Some((height, tip_hash, _)) = state.store.tip()? else {
                return Ok(json!({ "hashps": "0", "attempts_per_sec": "0", "unit": "PRLT H/s" }));
            };
            // One answer per tip: the homepage and explorer poll this. The lock is
            // held across the computation, which single-flights a burst at a new
            // tip: the first caller builds the answer and the rest read it instead
            // of each reloading 61 blocks. `dispatch` runs on the blocking pool, so
            // holding it here does not stall the async runtime.
            static CACHE: std::sync::Mutex<Option<(Hash, Value)>> = std::sync::Mutex::new(None);
            let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((hash, value)) = cache.as_ref() {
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
            *cache = Some((tip_hash, value.clone()));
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
            block_json(&blk)
        }
        // Compact header for the explorer's block list: a page of 20 blocks would
        // otherwise transfer every transaction in all twenty.
        "getblockheader" => {
            let height = params
                .get(0)
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow::anyhow!("missing height param"))?;
            let blk = state
                .store
                .get_block(height)?
                .ok_or_else(|| anyhow::anyhow!("block not found"))?;
            let size: usize = blk.txs.iter().map(|tx| tx.canonical_size()).sum();
            Ok(json!({
                "height": blk.header.height,
                "hash": hex::encode(blk.header.block_hash()),
                "prev_hash": hex::encode(blk.header.prev_hash),
                "timestamp": blk.header.timestamp,
                "txs": blk.txs.len(),
                "size": size,
                "work_hash": hex::encode(blk.header.pouw_cert.work_hash),
            }))
        }
        // Search box support: resolve a block hash to its canonical height.
        "getblockbyhash" => {
            let hash_hex = params
                .get(0)
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing block hash param"))?;
            let hash: Hash = hex::decode(hash_hex)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("block hash must be 32 bytes hex"))?;
            let height = state
                .store
                .canonical_height_of(&hash)?
                .ok_or_else(|| anyhow::anyhow!("block not found"))?;
            let blk = state
                .store
                .get_block(height)?
                .ok_or_else(|| anyhow::anyhow!("block not found"))?;
            block_json(&blk)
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
                "peer_count": *state.peer_count.lock().unwrap_or_else(|e| e.into_inner()),
                "network": network_name(state),
                // Genesis hash; every signature commits to it (PRLT-SIGN-V3).
                "chain_id": hex::encode(state.store.chain_id()?),
                "mempool_size": state.mempool.lock().unwrap_or_else(|e| e.into_inner()).len(),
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
            // Clone the page out and drop the lock before serializing: byte fields
            // become JSON number arrays, so serializing under the guard would pin
            // the mempool, which block templates and tx validation also need.
            let shown: Vec<Transaction> = {
                let pool = state.mempool.lock().unwrap_or_else(|e| e.into_inner());
                pool.iter()
                    .take(MAX_RPC_LIST_ITEMS)
                    .map(|(_, tx)| tx.clone())
                    .collect()
            };
            list_json_bounded(shown)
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
            // A page, not the whole registry: one escrow costs a redb lookup.
            let jobs: Vec<Value> = escrows
                .iter()
                .take(MAX_RPC_LIST_ITEMS)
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
            anyhow::ensure!(
                data.len() <= MAX_RPC_BLOB_BYTES,
                "blob is {} bytes (over {MAX_RPC_BLOB_BYTES}); refusing to serve it as hex",
                data.len()
            );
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
    fn test_request_head_parsing_rejects_malformed_framing() {
        let ok = parse_request_head(
            "POST /rpc HTTP/1.1\r\ncontent-length: 12\r\nif-none-match: \"abc\"\r\n\r\n",
            MAX_RPC_BODY_WRITE,
        )
        .unwrap();
        assert_eq!(ok.method, "POST");
        assert_eq!(ok.path, "/rpc");
        assert_eq!(ok.content_length, 12);
        assert_eq!(ok.if_none_match.as_deref(), Some("\"abc\""));
        assert!(!ok.has_origin);

        // A request line needs a method and a target.
        assert!(parse_request_head("GET\r\n\r\n", MAX_RPC_BODY_WRITE).is_err());
        assert!(parse_request_head("\r\n\r\n", MAX_RPC_BODY_WRITE).is_err());
        // A chunked body is refused instead of being mis-framed.
        assert!(parse_request_head(
            "POST /rpc HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n",
            MAX_RPC_BODY_WRITE,
        )
        .is_err());
        // An oversize declared body is refused before it is read.
        let big = format!(
            "POST /rpc HTTP/1.1\r\ncontent-length: {}\r\n\r\n",
            MAX_RPC_BODY_WRITE + 1
        );
        assert!(parse_request_head(&big, MAX_RPC_BODY_WRITE).is_err());
        // The read-only listener refuses a body it could never need.
        assert!(parse_request_head(&big, MAX_RPC_BODY_READ).is_err());
        // A browser POST is visible to the write gate.
        assert!(
            parse_request_head(
                "POST /rpc HTTP/1.1\r\norigin: https://example.test\r\n\r\n",
                MAX_RPC_BODY_WRITE,
            )
            .unwrap()
            .has_origin
        );
    }

    #[test]
    fn test_write_listener_refuses_non_loopback_binds() {
        use std::net::SocketAddr;
        let write = |addr: &str| check_write_bind(addr.parse::<SocketAddr>().unwrap(), true);
        let read = |addr: &str| check_write_bind(addr.parse::<SocketAddr>().unwrap(), false);
        // A write-enabled listener may only bind loopback, in any spelling.
        assert!(write("127.0.0.1:9332").is_ok());
        assert!(write("127.1.2.3:9332").is_ok());
        assert!(write("[::1]:9332").is_ok());
        assert!(write("[::ffff:127.0.0.1]:9332").is_ok());
        // Wildcard or public binds are refused rather than silently advertised.
        assert!(write("0.0.0.0:9332").is_err());
        assert!(write("[::]:9332").is_err());
        assert!(write("192.0.2.10:9332").is_err());
        // The read-only listener may bind anything.
        assert!(read("0.0.0.0:9334").is_ok());
        assert!(read("[::]:9334").is_ok());
    }

    #[test]
    fn test_ipv4_mapped_loopback_counts_as_local() {
        use std::net::IpAddr;
        let local = |ip: &str| is_loopback_ip(ip.parse::<IpAddr>().unwrap());
        assert!(local("127.0.0.1"));
        assert!(local("::1"));
        assert!(local("::ffff:127.0.0.1"));
        assert!(!local("::ffff:192.0.2.10"));
        assert!(!local("192.0.2.10"));
        assert!(!local("::"));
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

    #[test]
    fn test_site_paths_accept_both_layouts() {
        // Served directly by the node.
        assert_eq!(site_path("/"), "/");
        assert_eq!(site_path("/home"), "/home");
        assert_eq!(site_path("/site.css"), "/site.css");
        // Reverse proxy strips /explorer/ to the node root, and the browser may
        // also ask for the assets through that prefix.
        assert_eq!(site_path("/explorer/"), "/");
        assert_eq!(site_path("/explorer"), "/explorer");
        assert_eq!(site_path("/explorer/site.css"), "/site.css");
        assert_eq!(site_path("/explorer/explorer.js"), "/explorer.js");
        // Query strings and fragments never take part in routing.
        assert_eq!(site_path("/site.css?v=2"), "/site.css");
        assert_eq!(site_path("/explorer/#/pool"), "/");
    }

    #[test]
    fn test_site_response_table() {
        // The explorer is at the root because a reverse proxy maps /explorer/ here.
        let root = site_response("/").expect("explorer at the root");
        assert_eq!(root.0, CONTENT_HTML);
        assert!(site_response("/home").is_some());
        assert!(site_response("/health").is_some());
        assert!(site_response("/robots.txt").is_some());
        for asset in ["/site.css", "/home.js", "/explorer.js"] {
            let file = site_response(asset).unwrap_or_else(|| panic!("missing {asset}"));
            assert!(!file.2.is_empty(), "{asset} is empty");
        }
        assert_eq!(
            site_response("/index.html").map(|response| response.2),
            Some(EXPLORER_HTML),
            "/index.html keeps serving the explorer"
        );
        // Nothing outside the known files is served, so there is no path traversal.
        for unknown in [
            "/nope",
            "/../etc/passwd",
            "/explorer/../../etc/passwd",
            "/site.css.map",
        ] {
            assert!(
                site_response(unknown).is_none(),
                "{unknown} should not be served"
            );
        }
    }

    #[test]
    fn test_rpc_paths() {
        for allowed in ["/", "/rpc", "/explorer", "/home"] {
            assert!(is_rpc_path(allowed), "{allowed} should accept a POST");
        }
        for refused in ["/site.css", "/explorer.js", "/health", "/anything"] {
            assert!(!is_rpc_path(refused), "{refused} should not accept a POST");
        }
    }

    #[test]
    fn test_security_headers_are_complete_and_strict() {
        let names: Vec<&str> = SECURITY_HEADERS.iter().map(|(name, _)| *name).collect();
        for required in [
            "Content-Security-Policy",
            "X-Content-Type-Options",
            "X-Frame-Options",
            "Referrer-Policy",
        ] {
            assert!(names.contains(&required), "missing header {required}");
        }
        let csp = SECURITY_HEADERS
            .iter()
            .find(|(name, _)| *name == "Content-Security-Policy")
            .expect("csp present")
            .1;
        assert!(
            !csp.contains("unsafe-inline"),
            "the pages carry no inline script or style"
        );
        assert!(csp.contains("frame-ancestors 'none'"));
    }

    #[test]
    fn test_pages_carry_no_inline_script_or_style() {
        // The strict CSP above only holds while this is true.
        for (name, body) in [
            ("index.html", HOME_HTML),
            ("explorer.html", EXPLORER_HTML),
            ("not-found.html", NOT_FOUND_HTML),
            ("explorer.js", EXPLORER_JS),
            ("home.js", HOME_JS),
        ] {
            assert!(!body.contains("onclick="), "inline handler in {name}");
            assert!(
                !body.contains("style=\""),
                "inline style attribute in {name}"
            );
            assert!(!body.contains("<style>"), "inline stylesheet in {name}");
        }
        // The explorer must load its assets and reach the RPC relatively, so the
        // same page works at the node root and behind /explorer/.
        assert!(EXPLORER_HTML.contains("href=\"site.css\""));
        assert!(EXPLORER_HTML.contains("src=\"explorer.js\""));
        assert!(EXPLORER_JS.contains("const RPC_URL = 'rpc'"));
    }
}
