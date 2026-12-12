//! Send: integer-only amount entry, a mandatory review of the exact signed
//! transaction, then broadcast.

use crate::app::{FlowKind, ReviewAction, WalletApp};
use crate::model::SendForm;
use crate::net::Request;
use crate::theme;
use eframe::egui;

impl WalletApp {
    pub(crate) fn ui_send(&mut self, ui: &mut egui::Ui) {
        theme::screen_title(
            ui,
            "Send",
            "Amounts are exact: up to 6 decimal places, integer nacre, never floating point.",
        );

        if self.info.is_none() {
            Self::offline_notice(ui, self.conn_error.as_deref());
            ui.add_space(10.0);
        }

        if let Some(prepared) = self.send.flow.prepared.clone() {
            if let Some(report) = self.send.flow.report.clone() {
                Self::broadcast_panel(ui, &report);
                ui.add_space(10.0);
            }
            if let Some(err) = self.send.flow.broadcast_error.clone() {
                theme::error_line(ui, &err);
                ui.add_space(10.0);
            }
            if self.send.flow.busy {
                theme::muted(ui, "Broadcasting...");
                ui.add_space(8.0);
            }
            match Self::review_panel(ui, &prepared) {
                ReviewAction::Broadcast => {
                    self.send.flow.busy = true;
                    self.broadcast_prepared(prepared, None, FlowKind::Send);
                }
                ReviewAction::Discard => self.send.flow.reset(),
                ReviewAction::None => {}
            }
            return;
        }

        let error = self.send.flow.error.clone();
        let busy = self.send.flow.busy;
        let mut review_clicked = false;

        theme::card_frame().show(ui, |ui| {
            theme::label_caps(ui, "recipient address");
            theme::text_field(ui, &mut self.send.to, "64 hex characters", 560.0);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    theme::label_caps(ui, "amount (PRLT)");
                    theme::text_field(ui, &mut self.send.amount, "e.g. 12.5", 200.0);
                });
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    theme::label_caps(ui, "fee (nacre)");
                    theme::text_field(ui, &mut self.send.fee, "10000", 200.0);
                });
            });
            ui.add_space(10.0);
            if busy {
                theme::muted(ui, "Building and signing the transaction...");
            } else if theme::primary_button(ui, "Review transaction").clicked() {
                review_clicked = true;
            }
            ui.add_space(6.0);
            theme::muted(
                ui,
                "A fee below the relay floor for the signed size is raised automatically; \
                 every ML-DSA-44 input adds about 3.8 KB.",
            );
        });

        if let Some(err) = error {
            ui.add_space(8.0);
            theme::error_line(ui, &err);
        }
        if review_clicked {
            self.start_send();
        }

        ui.add_space(12.0);
        match self.address_hex() {
            Some(address) => {
                theme::muted(ui, "spending from");
                Self::copy_row(ui, "address", &address);
            }
            None => Self::key_hint(ui),
        }
    }

    fn start_send(&mut self) {
        self.send.flow.error = None;
        self.send.flow.report = None;
        self.send.flow.broadcast_error = None;
        self.send.flow.prepared = None;
        let Some(seed) = self.key.as_ref().map(|key| *key.seed) else {
            self.send.flow.error = Some("Load or create a key on the Keys page first.".to_string());
            return;
        };
        match parse_send_form(&self.send) {
            Ok((to, amount, fee)) => {
                self.send.flow.busy = true;
                self.dispatch(Request::PrepareSend {
                    rpc: self.cfg.read_rpc.clone(),
                    seed,
                    to,
                    amount,
                    fee,
                });
            }
            Err(err) => self.send.flow.error = Some(err),
        }
    }
}

fn parse_send_form(form: &SendForm) -> Result<([u8; 32], u64, u64), String> {
    let to_text = form.to.trim();
    if to_text.is_empty() {
        return Err("Enter the recipient address.".to_string());
    }
    let bytes = hex::decode(to_text)
        .map_err(|_| "The recipient must be 64 hex characters (a 32-byte address).".to_string())?;
    let to: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "The recipient must be a 32-byte address (64 hex characters).".to_string())?;
    let amount = wallet::parse_prlt(&form.amount).map_err(|e| e.to_string())?;
    let fee = WalletApp::parse_nacre(&form.fee, "fee")?;
    Ok((to, amount, fee))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(to: &str, amount: &str, fee: &str) -> SendForm {
        SendForm {
            to: to.to_string(),
            amount: amount.to_string(),
            fee: fee.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn valid_forms_parse_to_integer_nacre() {
        let addr = "11".repeat(32);
        let (to, amount, fee) = parse_send_form(&form(&addr, "1.5", "10000")).unwrap();
        assert_eq!(to, [0x11u8; 32]);
        assert_eq!(amount, 1_500_000);
        assert_eq!(fee, 10_000);
    }

    #[test]
    fn bad_recipients_and_amounts_are_refused() {
        let too_short = parse_send_form(&form("11", "1", "1"));
        assert!(too_short.is_err());
        assert!(parse_send_form(&form(&"zz".repeat(32), "1", "1")).is_err());
        let ok_addr = "22".repeat(32);
        assert!(parse_send_form(&form(&ok_addr, "0", "1")).is_err());
        assert!(parse_send_form(&form(&ok_addr, "1.1234567", "1")).is_err());
        assert!(parse_send_form(&form(&ok_addr, "1", "1.5")).is_err());
        assert!(parse_send_form(&form(&ok_addr, "", "1")).is_err());
    }
}
