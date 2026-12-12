//! Settings: endpoints, DNS seeds and a connection test.
//!
//! Reads (and the local write) use JSON-RPC; transactions can additionally go
//! straight to peers over the node's P2P protocol. Plaintext http to a
//! non-loopback host is unencrypted and the screen says so.
//!
//! Nothing here needs the user's attention for the wallet to work: the defaults
//! are the DNS seeds plus the seed node's read-only endpoint.

use crate::app::WalletApp;
use crate::config::{normalize_seeds, Config, DEFAULT_RPC_URL, PUBLIC_READ_RPC};
use crate::model::{is_insecure_remote, NetworkForm};
use crate::net::Request;
use crate::theme;
use eframe::egui::{self, RichText};

impl WalletApp {
    pub(crate) fn ui_network(&mut self, ui: &mut egui::Ui) {
        theme::screen_title(
            ui,
            "Settings",
            "The defaults already work: reads go to the seed node, and broadcasts try a local \
             node first, then the DNS seeds directly. Change these only for your own node.",
        );

        let note = self.network.note.clone();
        theme::card_frame().show(ui, |ui| {
            theme::label_caps(ui, "read endpoint");
            theme::text_field(ui, &mut self.network.read_rpc, PUBLIC_READ_RPC, 460.0);
            ui.add_space(8.0);
            theme::label_caps(ui, "local write endpoint (sendrawtx, submitjobpayload)");
            theme::text_field(ui, &mut self.network.write_rpc, DEFAULT_RPC_URL, 460.0);
            ui.add_space(8.0);
            theme::label_caps(ui, "P2P port");
            theme::text_field(ui, &mut self.network.p2p_port, "9333", 100.0);
            ui.add_space(8.0);
            theme::label_caps(ui, "DNS seeds (host or host:port, one per line)");
            theme::text_area(ui, &mut self.network.seeds, 460.0, 3);
        });

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if theme::primary_button(ui, "Save settings").clicked() {
                self.save_network();
            }
            if theme::quiet_button(ui, "Test connection").clicked() {
                self.test_network();
            }
        });

        if let Some(note) = note {
            ui.add_space(8.0);
            theme::muted(ui, &note);
        }
        if let Some(err) = self.test_error.clone() {
            ui.add_space(8.0);
            theme::error_line(ui, &err);
        }

        // Plaintext warning for a remote endpoint.
        let insecure: Vec<&str> = [
            (self.network.read_rpc.as_str(), "read endpoint"),
            (self.network.write_rpc.as_str(), "write endpoint"),
        ]
        .into_iter()
        .filter(|(url, _)| is_insecure_remote(url))
        .map(|(_, label)| label)
        .collect();
        if !insecure.is_empty() {
            ui.add_space(10.0);
            theme::card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new("Plaintext http to a remote host")
                        .size(14.0)
                        .color(theme::ROSE),
                );
                theme::muted(
                    ui,
                    &format!(
                        "The {} sends JSON-RPC over unencrypted http. Anyone on the path can \
                         read and change it. Use https for a remote node, or keep http on \
                         loopback only.",
                        insecure.join(" and the ")
                    ),
                );
            });
        }

        if let Some(report) = self.test.clone() {
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(10.0);
            theme::label_caps(ui, "connection test");
            theme::card_frame().show(ui, |ui| {
                Self::copy_row(ui, "read endpoint", &report.read_rpc);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("height").size(13.0).color(theme::MUTED));
                    ui.label(
                        RichText::new(report.info.height.to_string())
                            .monospace()
                            .size(13.0)
                            .color(theme::INK),
                    );
                    ui.add_space(14.0);
                    ui.label(RichText::new("network").size(13.0).color(theme::MUTED));
                    ui.label(
                        RichText::new(report.info.network_label())
                            .size(13.0)
                            .color(theme::INK),
                    );
                });
                match report.info.chain_id_hex() {
                    Some(chain) => Self::copy_row(ui, "chain id", &chain),
                    None => theme::muted(ui, "the node did not report a chain id"),
                }
                ui.add_space(6.0);
                theme::label_caps(ui, "resolved seeds");
                for seed in &report.seeds {
                    match &seed.error {
                        None => {
                            ui.label(
                                RichText::new(format!(
                                    "{} -> {}",
                                    seed.seed,
                                    seed.addrs.join(", ")
                                ))
                                .monospace()
                                .size(12.0)
                                .color(theme::INK),
                            );
                        }
                        Some(err) => theme::error_line(ui, &format!("{}: {err}", seed.seed)),
                    }
                }
                ui.add_space(4.0);
                theme::muted(
                    ui,
                    "Seed entries are peer addresses (P2P), not RPC endpoints. A seed that \
                     does not resolve is a DNS problem, not proof the node is down.",
                );
            });
        }

        ui.add_space(12.0);
        match Config::path() {
            Some(path) => theme::muted(ui, &format!("settings file: {}", path.display())),
            None => theme::muted(
                ui,
                "No config directory; settings last for this session only.",
            ),
        }
    }

    fn save_network(&mut self) {
        match config_from_form(&self.network) {
            Ok(cfg) => {
                let saved = cfg.save();
                // Apply to this session even if the file could not be written.
                self.network.read_rpc = cfg.read_rpc.clone();
                self.network.write_rpc = cfg.write_rpc.clone();
                self.network.p2p_port = cfg.p2p_port.to_string();
                self.network.seeds = cfg.seeds.join("\n");
                self.cfg = cfg;
                match saved {
                    Ok(path) => {
                        let text = format!("Saved settings to {}", path.display());
                        self.log(text.clone());
                        self.network.note = Some(text);
                    }
                    Err(err) => {
                        let text = format!(
                            "Could not save settings ({err}); they apply to this session only"
                        );
                        self.log(text.clone());
                        self.network.note = Some(text);
                    }
                }
                self.ping();
            }
            Err(err) => self.network.note = Some(format!("Settings not saved: {err}")),
        }
    }

    fn test_network(&mut self) {
        match config_from_form(&self.network) {
            Ok(cfg) => {
                self.test = None;
                self.test_error = None;
                self.dispatch(Request::TestConnection {
                    rpc: cfg.read_rpc,
                    seeds: cfg.seeds,
                    p2p_port: cfg.p2p_port,
                });
            }
            Err(err) => self.test_error = Some(err),
        }
    }
}

/// Validate the form and turn it into a [`Config`].
fn config_from_form(form: &NetworkForm) -> Result<Config, String> {
    let read_rpc = check_endpoint(&form.read_rpc, "the read endpoint")?;
    let write_rpc = check_endpoint(&form.write_rpc, "the write endpoint")?;
    let p2p_port: u16 = form
        .p2p_port
        .trim()
        .parse()
        .map_err(|_| "the P2P port must be a number from 1 to 65535".to_string())?;
    if p2p_port == 0 {
        return Err("the P2P port must be at least 1".to_string());
    }
    let seeds = normalize_seeds(&form.seeds);
    if seeds.is_empty() {
        return Err(
            "at least one DNS seed (host or host:port) is needed for the P2P fallback".to_string(),
        );
    }
    Ok(Config {
        read_rpc,
        write_rpc,
        p2p_port,
        seeds,
    })
}

fn check_endpoint(text: &str, what: &str) -> Result<String, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!("{what} is empty"));
    }
    if trimmed.chars().any(|c| c.is_whitespace()) {
        return Err(format!("{what} contains spaces"));
    }
    if let Some((scheme, _)) = trimmed.split_once("://") {
        if scheme != "http" && scheme != "https" {
            return Err(format!(
                "{what} must use http:// or https://, not {scheme}://"
            ));
        }
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(read: &str, write: &str, port: &str, seeds: &str) -> NetworkForm {
        NetworkForm {
            read_rpc: read.to_string(),
            write_rpc: write.to_string(),
            p2p_port: port.to_string(),
            seeds: seeds.to_string(),
            note: None,
        }
    }

    #[test]
    fn endpoints_and_seeds_are_validated() {
        let cfg = config_from_form(&form(
            "https://node.example:9332",
            "http://127.0.0.1:9332",
            "9333",
            "a.example\n b.example:9444\n",
        ))
        .unwrap();
        assert_eq!(cfg.read_rpc, "https://node.example:9332");
        assert_eq!(cfg.seeds, vec!["a.example", "b.example:9444"]);

        assert!(config_from_form(&form("", "http://127.0.0.1:9332", "9333", "a")).is_err());
        assert!(config_from_form(&form(
            "ftp://node.example",
            "http://127.0.0.1:9332",
            "9333",
            "a"
        ))
        .is_err());
        assert!(config_from_form(&form(
            "http://127.0.0.1:9332",
            "http://127.0.0.1:9332",
            "0",
            "a"
        ))
        .is_err());
        assert!(config_from_form(&form(
            "http://127.0.0.1:9332",
            "http://127.0.0.1:9332",
            "9333",
            ""
        ))
        .is_err());
    }

    #[test]
    fn remote_plaintext_is_flagged_but_loopback_is_not() {
        assert!(is_insecure_remote("http://node.example:9332"));
        assert!(!is_insecure_remote("http://127.0.0.1:9332"));
        assert!(!is_insecure_remote("https://node.example"));
    }
}
