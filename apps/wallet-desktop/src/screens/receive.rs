//! Receive: the address, plus a copyable payment request.

use crate::app::WalletApp;
use crate::theme;
use eframe::egui::{self, RichText};

impl WalletApp {
    pub(crate) fn ui_receive(&mut self, ui: &mut egui::Ui) {
        theme::screen_title(
            ui,
            "Receive",
            "Share the address. It is the BLAKE3 hash of the ML-DSA-44 public key, not a \
             secret: give it to anyone who should pay you.",
        );

        let Some(address) = self.address_hex() else {
            theme::card_frame().show(ui, |ui| {
                theme::label_caps(ui, "no key loaded");
                Self::key_hint(ui);
            });
            return;
        };

        theme::card_frame().show(ui, |ui| {
            theme::label_caps(ui, "address");
            Self::copy_row(ui, "address", &address);
            ui.add_space(10.0);
            theme::label_caps(ui, "amount (optional, PRLT)");
            theme::text_field(ui, &mut self.receive.amount, "e.g. 12.5", 200.0);
        });

        let network = self
            .info
            .as_ref()
            .map(|info| info.network_label())
            .unwrap_or_else(|| "UNKNOWN".to_string());
        // Copy the typed amount out before touching any other field, so the
        // borrow of `amount` ends before `error` is assigned.
        let amount_text = self.receive.amount.trim().to_string();
        self.receive.error = None;
        let mut request = None;
        if amount_text.is_empty() {
            request = Some(format!(
                "Please send PRLT to {address} (Pearlite {network})."
            ));
        } else {
            match wallet::parse_prlt(&amount_text) {
                Ok(nacre) => {
                    request = Some(format!(
                        "Please send {} PRLT to {address} (Pearlite {network}).",
                        wallet::format_prlt(nacre)
                    ));
                }
                Err(err) => self.receive.error = Some(err.to_string()),
            }
        }

        if let Some(request) = request {
            ui.add_space(10.0);
            theme::card_frame().show(ui, |ui| {
                theme::label_caps(ui, "payment request");
                ui.label(RichText::new(request.as_str()).size(14.0).color(theme::INK));
                ui.add_space(8.0);
                if theme::quiet_button(ui, "Copy request").clicked() {
                    ui.ctx().copy_text(request.clone());
                }
            });
        }

        if let Some(err) = self.receive.error.clone() {
            ui.add_space(8.0);
            theme::error_line(ui, &err);
        }
        ui.add_space(12.0);
        theme::muted(
            ui,
            "Amounts are integer nacre. A request is only text: the sender still builds \
             and signs the transaction.",
        );
    }
}
