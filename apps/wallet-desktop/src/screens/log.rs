//! Log: append-only activity, without secrets.

use crate::app::WalletApp;
use crate::theme;
use eframe::egui::{self, RichText};

impl WalletApp {
    pub(crate) fn ui_log(&mut self, ui: &mut egui::Ui) {
        theme::screen_title(
            ui,
            "Log",
            "What this wallet did. The log never contains key material, seeds or \
             signatures; it records addresses, txids and outcomes.",
        );

        let text = self.log_text();
        ui.horizontal(|ui| {
            if theme::quiet_button(ui, "Copy log").clicked() {
                self.copy(ui.ctx(), &text, "log");
            }
            if theme::danger_button(ui, "Clear").clicked() {
                self.log.clear();
            }
        });

        ui.add_space(10.0);
        if self.log.is_empty() {
            theme::muted(ui, "Nothing logged yet.");
            return;
        }
        theme::card_frame().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .max_height(420.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Newest first, so the latest action is visible without scrolling.
                    for entry in self.log.iter().rev() {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(entry.at.as_str())
                                    .monospace()
                                    .size(11.0)
                                    .color(theme::MUTED),
                            );
                            ui.label(
                                RichText::new(entry.text.as_str())
                                    .size(12.0)
                                    .color(theme::INK),
                            );
                        });
                    }
                });
        });
        ui.add_space(8.0);
        theme::muted(
            ui,
            "The log is in memory for this session; clearing it does not touch the chain.",
        );
    }
}
