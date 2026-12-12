//! View models shared by the screens, plus small formatting helpers.
//!
//! Money is `u64` nacre everywhere; parsing and formatting go through
//! `wallet::parse_prlt` / `wallet::format_prlt` so the GUI and the CLI agree.

use serde_json::Value;
use utxo::{ComputeJobPayload, Transaction};

/// Left-rail sections. Node endpoints are not one of them: the wallet ships
/// with working defaults (DNS seeds plus the seed node's read-only RPC) and the
/// endpoint fields live behind the Settings button instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Keys,
    Overview,
    Send,
    Receive,
    Jobs,
    Log,
}

impl Section {
    pub const ALL: [Section; 6] = [
        Section::Keys,
        Section::Overview,
        Section::Send,
        Section::Receive,
        Section::Jobs,
        Section::Log,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Section::Keys => "Keys",
            Section::Overview => "Overview",
            Section::Send => "Send",
            Section::Receive => "Receive",
            Section::Jobs => "Jobs",
            Section::Log => "Log",
        }
    }
}

/// Chain state as reported by `getchainstats`.
#[derive(Debug, Clone, Default)]
pub struct ChainInfo {
    pub height: u64,
    pub tip_hash: String,
    pub network: Option<String>,
    pub chain_id: Option<[u8; 32]>,
    pub peer_count: Option<u64>,
    pub mempool_size: Option<u64>,
    /// Parsed but not shown yet; the overview shows height, network and chain id.
    #[allow(dead_code)]
    pub circulating_supply: Option<u64>,
}

impl ChainInfo {
    pub fn from_stats(stats: &Value) -> Self {
        let chain_id = stats
            .get("chain_id")
            .and_then(|v| v.as_str())
            .and_then(|s| hex::decode(s).ok())
            .and_then(|b| <[u8; 32]>::try_from(b).ok());
        Self {
            height: stats.get("height").and_then(|v| v.as_u64()).unwrap_or(0),
            tip_hash: stats
                .get("tip_hash")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            network: stats
                .get("network")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            chain_id,
            peer_count: stats.get("peer_count").and_then(|v| v.as_u64()),
            mempool_size: stats.get("mempool_size").and_then(|v| v.as_u64()),
            circulating_supply: stats.get("circulating_supply").and_then(|v| v.as_u64()),
        }
    }

    pub fn chain_id_hex(&self) -> Option<String> {
        self.chain_id.map(hex::encode)
    }

    /// Short form for the status strip.
    pub fn chain_id_short(&self) -> String {
        match &self.chain_id {
            Some(id) => short_hex(&hex::encode(id)),
            None => "no chain id".to_string(),
        }
    }

    pub fn is_mainnet(&self) -> bool {
        matches!(self.network.as_deref(), Some("mainnet"))
    }

    /// Badge label: the node's network, upper-cased, or `UNKNOWN`.
    pub fn network_label(&self) -> String {
        match self.network.as_deref() {
            Some(name) if !name.is_empty() => name.to_uppercase(),
            _ => "UNKNOWN".to_string(),
        }
    }
}

/// Balance split from `getbalance`.
#[derive(Debug, Clone, Default)]
pub struct BalanceView {
    pub total: u64,
    pub spendable: u64,
    pub locked: u64,
    pub height: u64,
}

impl BalanceView {
    pub fn from_value(v: &Value) -> Self {
        let field = |key: &str| v.get(key).and_then(|x| x.as_u64()).unwrap_or(0);
        Self {
            total: field("balance"),
            spendable: field("spendable"),
            locked: field("locked"),
            height: field("height"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HistoryItem {
    pub height: u64,
    pub txid: String,
}

/// One open job escrow from `getjobs`.
#[derive(Debug, Clone)]
pub struct JobItem {
    pub txid: String,
    pub vout: u32,
    pub amount: u64,
    pub work_units: u64,
    pub expiry_height: u64,
    /// The job's model and input hashes. They identify the payload, which the
    /// Jobs screen reports as available or missing rather than printing raw.
    #[allow(dead_code)]
    pub model_hash: String,
    #[allow(dead_code)]
    pub input_hash: String,
    pub payload_available: bool,
}

impl JobItem {
    pub fn from_value(v: &Value) -> Option<Self> {
        let outpoint = v.get("outpoint")?;
        let txid = outpoint.get("txid")?.as_str()?.to_string();
        let vout = outpoint.get("vout")?.as_u64()? as u32;
        Some(Self {
            txid,
            vout,
            amount: v.get("amount").and_then(|x| x.as_u64()).unwrap_or(0),
            work_units: v.get("work_units").and_then(|x| x.as_u64()).unwrap_or(0),
            expiry_height: v.get("expiry_height").and_then(|x| x.as_u64()).unwrap_or(0),
            model_hash: text(v, "model_hash"),
            input_hash: text(v, "input_hash"),
            payload_available: v
                .get("payload_available")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
        })
    }
}

/// One spent output, in input order.
#[derive(Debug, Clone)]
pub struct InputRef {
    pub txid: String,
    pub vout: u32,
    pub amount: u64,
}

/// One output the transaction creates.
#[derive(Debug, Clone)]
pub struct OutputRef {
    pub label: String,
    pub amount: u64,
}

/// A signed transaction plus everything the review step must show before it is
/// broadcast: spent outputs, outputs, fee, total in, size and chain id.
#[derive(Debug, Clone)]
pub struct PreparedTx {
    pub tx: Transaction,
    pub inputs: Vec<InputRef>,
    pub outputs: Vec<OutputRef>,
    pub fee: u64,
    pub total_in: u64,
    pub size: usize,
    pub chain: [u8; 32],
    pub kind_label: String,
}

impl PreparedTx {
    pub fn txid_hex(&self) -> String {
        hex::encode(self.tx.txid())
    }
}

/// A prepared job escrow plus the payload that must follow it to the node.
#[derive(Debug, Clone)]
pub struct PreparedJob {
    pub prepared: PreparedTx,
    pub payload: ComputeJobPayload,
    pub work_units: u64,
    pub expiry_height: u64,
}

/// Result of a P2P broadcast attempt against one seed.
#[derive(Debug, Clone)]
pub struct PeerReport {
    pub seed: String,
    pub addr: String,
    pub ok: bool,
    pub note: String,
}

/// How a transaction left the wallet.
#[derive(Debug, Clone)]
pub struct BroadcastReport {
    pub txid: String,
    pub via: String,
    pub write_error: Option<String>,
    pub peers: Vec<PeerReport>,
    pub note: Option<String>,
}

/// One seed's DNS resolution result, for the Network screen.
#[derive(Debug, Clone)]
pub struct SeedResolution {
    pub seed: String,
    pub addrs: Vec<String>,
    pub error: Option<String>,
}

/// "Test connection" result.
#[derive(Debug, Clone)]
pub struct TestReport {
    pub read_rpc: String,
    pub info: ChainInfo,
    pub seeds: Vec<SeedResolution>,
}

/// One line in the activity log. Never contains secrets.
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub at: String,
    pub text: String,
}

impl LogEntry {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            at: clock_stamp(),
            text: text.into(),
        }
    }
}

/// Per-flow state (request form -> prepared transaction -> broadcast result).
#[derive(Debug)]
pub struct Flow<T> {
    pub prepared: Option<T>,
    pub error: Option<String>,
    pub report: Option<BroadcastReport>,
    pub broadcast_error: Option<String>,
    pub busy: bool,
}

impl<T> Default for Flow<T> {
    fn default() -> Self {
        Self {
            prepared: None,
            error: None,
            report: None,
            broadcast_error: None,
            busy: false,
        }
    }
}

impl<T> Flow<T> {
    /// Clear everything so the form can be reused after a broadcast.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[derive(Debug, Default)]
pub struct SendForm {
    pub to: String,
    pub amount: String,
    pub fee: String,
    pub flow: Flow<PreparedTx>,
}

#[derive(Debug, Default)]
pub struct ReceiveForm {
    pub amount: String,
    pub error: Option<String>,
}

#[derive(Debug, Default)]
pub struct JobsForm {
    pub dim: String,
    pub layers: String,
    pub min_vram_mb: String,
    pub amount: String,
    pub fee: String,
    pub flow: Flow<PreparedJob>,
    pub refund_txid: String,
    pub refund_vout: String,
    pub refund_amount: String,
    pub refund_fee: String,
    pub refund_flow: Flow<PreparedTx>,
}

#[derive(Debug, Default)]
pub struct NetworkForm {
    pub seeds: String,
    pub read_rpc: String,
    pub write_rpc: String,
    pub p2p_port: String,
    pub note: Option<String>,
}

/// `HH:MM:SS` UTC, so the log needs no date library.
pub fn clock_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let day = secs % 86_400;
    format!(
        "{:02}:{:02}:{:02}Z",
        day / 3600,
        (day % 3600) / 60,
        day % 60
    )
}

/// `head...tail` short form of a hex string, for lists where the full hash
/// does not fit. Plain ASCII, so every font renders it.
pub fn short_hex(hex: &str) -> String {
    if hex.len() <= 20 {
        return hex.to_string();
    }
    format!("{}...{}", &hex[..10], &hex[hex.len() - 6..])
}

/// Nacre as a PRLT amount with the ticker.
pub fn prlt(nacre: u64) -> String {
    format!("{} PRLT", wallet::format_prlt(nacre))
}

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

/// Is this endpoint plaintext http to a non-loopback host?
pub fn is_insecure_remote(url: &str) -> bool {
    let trimmed = url.trim();
    let Some(rest) = trimmed.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("").to_string()
    } else {
        authority.split(':').next().unwrap_or("").to_string()
    };
    match host.as_str() {
        "" | "localhost" | "127.0.0.1" | "::1" | "0:0:0:0:0:0:0:1" => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chain_info_reads_the_rpc_shape() {
        let stats = json!({
            "height": 42,
            "tip_hash": "aa",
            "network": "testnet",
            "chain_id": "1111111111111111111111111111111111111111111111111111111111111111",
            "peer_count": 3,
        });
        let info = ChainInfo::from_stats(&stats);
        assert_eq!(info.height, 42);
        assert_eq!(info.network_label(), "TESTNET");
        assert!(!info.is_mainnet());
        // 10 leading chars + "..." + 6 trailing chars.
        assert_eq!(info.chain_id_short().len(), 19);
        assert_eq!(info.peer_count, Some(3));
    }

    #[test]
    fn missing_network_is_unknown_not_a_crash() {
        let info = ChainInfo::from_stats(&json!({ "height": 1 }));
        assert_eq!(info.network_label(), "UNKNOWN");
        assert_eq!(info.chain_id_short(), "no chain id");
    }

    #[test]
    fn balance_view_defaults_to_zero() {
        let balance = BalanceView::from_value(&json!({
            "balance": 1000, "spendable": 600, "locked": 400, "height": 9
        }));
        assert_eq!(balance.total, 1000);
        assert_eq!(balance.spendable, 600);
        assert_eq!(balance.locked, 400);
        assert_eq!(balance.height, 9);
    }

    #[test]
    fn job_items_parse_escrow_shape() {
        let job = JobItem::from_value(&json!({
            "outpoint": { "txid": "ab", "vout": 2 },
            "amount": 500_000,
            "model_hash": "aa",
            "input_hash": "bb",
            "work_units": 2048,
            "expiry_height": 120,
            "payload_available": true,
        }))
        .unwrap();
        assert_eq!(job.txid, "ab");
        assert_eq!(job.vout, 2);
        assert_eq!(job.work_units, 2048);
        assert!(job.payload_available);
    }

    #[test]
    fn plaintext_http_to_a_remote_host_is_flagged() {
        assert!(is_insecure_remote("http://node.example:9332"));
        assert!(is_insecure_remote("http://192.168.1.4:9332"));
        assert!(!is_insecure_remote("http://127.0.0.1:9332"));
        assert!(!is_insecure_remote("http://localhost:9332"));
        assert!(!is_insecure_remote("http://[::1]:9332"));
        assert!(!is_insecure_remote("https://node.example"));
    }

    #[test]
    fn short_hex_keeps_both_ends() {
        let h = "0123456789abcdef0123456789abcdef";
        let s = short_hex(h);
        assert!(s.starts_with("0123456789"));
        assert!(s.ends_with("abcdef"));
        assert_eq!(s.len(), 19);
        assert_eq!(short_hex("abcd"), "abcd");
    }
}
