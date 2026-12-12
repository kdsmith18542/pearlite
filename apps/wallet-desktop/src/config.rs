//! Persisted settings: endpoints, P2P port and DNS seeds.
//!
//! The file holds no secrets. It lives at
//! `$XDG_CONFIG_HOME/pearlite-wallet/config.json` (falling back to
//! `$HOME/.config/pearlite-wallet/config.json`) so the app can be started with
//! nothing but the compiled-in defaults.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Compiled-in DNS seed defaults, used until the user edits the Network screen.
/// Every entry is a host or `host:port`; a bare host uses [`DEFAULT_P2P_PORT`].
/// They are the wallet's only default peer source: a new install needs no node
/// address and no selection step.
///
/// The second seed is on a shared host where 9333 is another service, so it
/// carries its Pearlite P2P port explicitly rather than relying on the default.
pub const DEFAULT_SEEDS: [&str; 2] = ["seed.pearlite.cc", "seed2.hashhard.cc:19333"];
/// Default P2P port of a Pearlite node.
pub const DEFAULT_P2P_PORT: u16 = 9333;
/// Default JSON-RPC endpoint of a local node, for both reads and writes.
pub const DEFAULT_RPC_URL: &str = "http://127.0.0.1:9332";
/// Read-only endpoint published by a seed node, used when no local node answers.
///
/// Reads prefer [`DEFAULT_RPC_URL`] because a local node keeps queries private;
/// when that is not running the wallet falls back to this endpoint so a fresh
/// install shows live chain data without any setup. Broadcast never uses it: the
/// public listener refuses writes, so transactions go out over P2P gossip.
pub const PUBLIC_READ_RPC: &str = "https://pearlite.cc/rpc";

fn default_rpc() -> String {
    DEFAULT_RPC_URL.to_string()
}

fn default_read_rpc() -> String {
    PUBLIC_READ_RPC.to_string()
}

fn default_port() -> u16 {
    DEFAULT_P2P_PORT
}

fn default_seeds() -> Vec<String> {
    DEFAULT_SEEDS.iter().map(|s| (*s).to_string()).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Read-only RPC endpoint for chain stats, balances, history and jobs.
    /// May be `https://`.
    pub read_rpc: String,
    /// Local write RPC endpoint for `sendrawtx` / `submitjobpayload`. Plaintext
    /// http is only safe on loopback.
    pub write_rpc: String,
    pub p2p_port: u16,
    /// DNS seeds for peer discovery, each `host` or `host:port`.
    pub seeds: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // Reads default to the seed node's public endpoint so a fresh install
            // shows live chain data with no setup; a local node is used when the
            // user prefers one (it keeps queries private).
            read_rpc: default_read_rpc(),
            write_rpc: default_rpc(),
            p2p_port: default_port(),
            seeds: default_seeds(),
        }
    }
}

impl Config {
    /// Path of the settings file, if a config directory can be determined.
    pub fn path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")))?;
        Some(base.join("pearlite-wallet").join("config.json"))
    }

    /// Load the settings, falling back to the defaults. The second value is a
    /// human-readable warning when an existing file could not be used; the app
    /// shows it in the log rather than failing to start.
    pub fn load() -> (Self, Option<String>) {
        let Some(path) = Self::path() else {
            return (Self::default(), None);
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(cfg) => (cfg.sanitized(), None),
                Err(e) => (
                    Self::default(),
                    Some(format!(
                        "settings at {} are unreadable ({e}); using defaults",
                        path.display()
                    )),
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::default(), None),
            Err(e) => (
                Self::default(),
                Some(format!(
                    "could not read {} ({e}); using defaults",
                    path.display()
                )),
            ),
        }
    }

    /// Drop impossible values so a hand-edited file cannot leave the app in a
    /// state that silently never connects.
    fn sanitized(mut self) -> Self {
        if self.read_rpc.trim().is_empty() {
            self.read_rpc = default_read_rpc();
        }
        if self.write_rpc.trim().is_empty() {
            self.write_rpc = default_rpc();
        }
        if self.p2p_port == 0 {
            self.p2p_port = DEFAULT_P2P_PORT;
        }
        self.seeds = normalize_seeds(&self.seeds.join("\n"));
        if self.seeds.is_empty() {
            self.seeds = default_seeds();
        }
        self
    }

    pub fn save(&self) -> anyhow::Result<PathBuf> {
        let path = Self::path()
            .ok_or_else(|| anyhow::anyhow!("no config directory: set XDG_CONFIG_HOME or HOME"))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, text)?;
        Ok(path)
    }
}

/// Parse a seed list from free text: one per line, or comma separated. Blank
/// entries are dropped and duplicates removed so the peer walk is predictable.
pub fn normalize_seeds(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for piece in text.split(['\n', ',', ' ', '\t', '\r']) {
        let entry = piece.trim();
        if entry.is_empty() {
            continue;
        }
        if !out.iter().any(|seen| seen == entry) {
            out.push(entry.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_are_normalized_from_free_text() {
        let seeds = normalize_seeds("a.example\n b.example:9444 ,\n\n a.example\n");
        assert_eq!(seeds, vec!["a.example", "b.example:9444"]);
        assert!(normalize_seeds(" \n , ").is_empty());
    }

    #[test]
    fn defaults_survive_a_hand_edited_file() {
        let cfg = serde_json::from_str::<Config>(r#"{"read_rpc":"","seeds":[]}"#).unwrap();
        let cfg = cfg.sanitized();
        // Reads default to the seed node so a fresh wallet shows live data;
        // writes default to a local node, with P2P gossip as the fallback.
        assert_eq!(cfg.read_rpc, PUBLIC_READ_RPC);
        assert_eq!(cfg.write_rpc, DEFAULT_RPC_URL);
        assert_eq!(cfg.p2p_port, DEFAULT_P2P_PORT);
        assert_eq!(cfg.seeds.len(), DEFAULT_SEEDS.len());
    }

    #[test]
    fn a_new_wallet_needs_no_node_selection() {
        let cfg = Config::default();
        // Reads work out of the box, and the seeds resolve to real hosts.
        assert_eq!(cfg.read_rpc, PUBLIC_READ_RPC);
        assert!(cfg.seeds.contains(&"seed.pearlite.cc".to_string()));
        assert!(cfg.seeds.contains(&"seed2.hashhard.cc:19333".to_string()));
        // The write endpoint stays a local node, never a remote default.
        assert!(cfg.write_rpc.contains("127.0.0.1") || cfg.write_rpc.contains("localhost"));
    }

    #[test]
    fn config_round_trips_through_json() {
        let cfg = Config::default();
        let text = serde_json::to_string(&cfg).unwrap();
        let back: Config = serde_json::from_str(&text).unwrap();
        assert_eq!(back.read_rpc, cfg.read_rpc);
        assert_eq!(back.seeds, cfg.seeds);
        assert_eq!(back.p2p_port, cfg.p2p_port);
    }
}
