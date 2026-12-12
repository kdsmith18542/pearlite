//! Overview: read-only chain and balance summary.

use crate::app::WalletApp;
use crate::model::{prlt, short_hex};
use crate::theme;
use eframe::egui::{self, RichText};

impl WalletApp {
    pub(crate) fn ui_overview(&mut self, ui: &mut egui::Ui) {
        theme::screen_title(
            ui,
            "Overview",
            "Read-only. Balances, history and chain state come from the node; nothing \
             on this page signs anything.",
        );

        if self.info.is_none() {
            Self::offline_notice(ui, self.conn_error.as_deref());
            ui.add_space(10.0);
        }

        if theme::quiet_button(ui, "Refresh").clicked() {
            self.refresh_overview();
        }
        ui.add_space(10.0);

        // Chain card.
        theme::card_frame().show(ui, |ui| {
            theme::label_caps(ui, "chain");
            match &self.info {
                Some(info) => {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("network").size(13.0).color(theme::MUTED));
                        ui.label(
                            RichText::new(info.network_label())
                                .size(13.0)
                                .color(theme::INK),
                        );
                        ui.add_space(14.0);
                        ui.label(RichText::new("height").size(13.0).color(theme::MUTED));
                        ui.label(
                            RichText::new(info.height.to_string())
                                .monospace()
                                .size(13.0)
                                .color(theme::INK),
                        );
                    });
                    if let Some(chain) = info.chain_id_hex() {
                        Self::copy_row(ui, "chain id", &chain);
                    }
                    if !info.tip_hash.is_empty() {
                        Self::copy_row(ui, "tip", &info.tip_hash);
                    }
                    theme::muted(
                        ui,
                        &format!(
                            "{} peer(s), {} mempool tx(s)",
                            info.peer_count.unwrap_or(0),
                            info.mempool_size.unwrap_or(0)
                        ),
                    );
                }
                None => {
                    theme::muted(ui, "No chain data: the node is unreachable.");
                }
            }
        });

        ui.add_space(10.0);

        // Balance card.
        theme::card_frame().show(ui, |ui| {
            theme::label_caps(ui, "balance");
            let Some(address) = self.address_hex() else {
                Self::key_hint(ui);
                return;
            };
            Self::copy_row(ui, "address", &address);
            match &self.balance {
                Some(balance) => {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("spendable").size(13.0).color(theme::MUTED));
                        ui.label(
                            RichText::new(prlt(balance.spendable))
                                .monospace()
                                .size(14.0)
                                .color(theme::INK),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("locked").size(13.0).color(theme::MUTED));
                        ui.label(
                            RichText::new(prlt(balance.locked))
                                .monospace()
                                .size(14.0)
                                .color(theme::INK),
                        );
                        ui.add_space(10.0);
                        theme::muted(
                            ui,
                            "bonded rewards and escrows inside their challenge window",
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("total").size(13.0).color(theme::MUTED));
                        ui.label(
                            RichText::new(prlt(balance.total))
                                .monospace()
                                .size(14.0)
                                .color(theme::INK),
                        );
                        ui.add_space(10.0);
                        theme::muted(ui, &format!("at height {}", balance.height));
                    });
                }
                None => theme::muted(ui, "Balance not loaded: press Refresh."),
            }
            if let Some(err) = &self.balance_error {
                ui.add_space(4.0);
                theme::error_line(ui, err);
            }
        });

        ui.add_space(10.0);

        // History card.
        theme::card_frame().show(ui, |ui| {
            theme::label_caps(ui, "recent history (newest first)");
            if self.history.is_empty() {
                theme::muted(ui, "No confirmed transactions for this address.");
            } else {
                for item in self.history.iter().take(25) {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("#{}", item.height))
                                .monospace()
                                .size(12.0)
                                .color(theme::MUTED),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(short_hex(&item.txid))
                                .monospace()
                                .size(12.0)
                                .color(theme::INK),
                        );
                        if theme::quiet_button(ui, "Copy").clicked() {
                            ui.ctx().copy_text(item.txid.clone());
                        }
                    });
                }
            }
        });
    }
}
