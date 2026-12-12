//! Jobs: list open JobEscrow covenants, create one, and refund an expired one.
//!
//! Both builders are the same ones the CLI uses (`wallet::build_job_escrow_tx_detailed`
//! and `wallet::build_refund_tx_detailed`), so the app cannot drift from
//! `wallet submit-job` / `wallet refund-job`.

use crate::app::{FlowKind, ReviewAction, WalletApp};
use crate::model::{prlt, short_hex, JobsForm};
use crate::net::Request;
use crate::theme;
use eframe::egui::{self, RichText};

impl WalletApp {
    pub(crate) fn ui_jobs(&mut self, ui: &mut egui::Ui) {
        theme::screen_title(
            ui,
            "Jobs",
            "A JobEscrow pays a worker for a deterministic INT8 compute job. The buyer can \
             refund it once it expires without a claim.",
        );

        if self.info.is_none() {
            Self::offline_notice(ui, self.conn_error.as_deref());
            ui.add_space(10.0);
        }

        self.escrow_section(ui);
        ui.add_space(14.0);
        ui.separator();
        ui.add_space(10.0);
        self.refund_section(ui);
        ui.add_space(14.0);
        ui.separator();
        ui.add_space(10.0);
        self.open_escrows(ui);
    }

    fn escrow_section(&mut self, ui: &mut egui::Ui) {
        if let Some(prepared) = self.jobs_form.flow.prepared.clone() {
            if let Some(report) = self.jobs_form.flow.report.clone() {
                Self::broadcast_panel(ui, &report);
                ui.add_space(10.0);
            }
            if let Some(err) = self.jobs_form.flow.broadcast_error.clone() {
                theme::error_line(ui, &err);
                ui.add_space(10.0);
            }
            if self.jobs_form.flow.busy {
                theme::muted(ui, "Broadcasting...");
                ui.add_space(8.0);
            }
            theme::muted(
                ui,
                &format!(
                    "{} work units, expires at block {}. The job payload is submitted right \
                     after the escrow.",
                    prepared.work_units, prepared.expiry_height
                ),
            );
            ui.add_space(6.0);
            match Self::review_panel(ui, &prepared.prepared) {
                ReviewAction::Broadcast => {
                    self.jobs_form.flow.busy = true;
                    let payload = prepared.payload.clone();
                    self.broadcast_prepared(
                        prepared.prepared.clone(),
                        Some(payload),
                        FlowKind::Escrow,
                    );
                }
                ReviewAction::Discard => self.jobs_form.flow.reset(),
                ReviewAction::None => {}
            }
            return;
        }

        let error = self.jobs_form.flow.error.clone();
        let busy = self.jobs_form.flow.busy;
        let mut review_clicked = false;

        theme::label_caps(ui, "create a job escrow");
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    theme::label_caps(ui, "dim");
                    theme::text_field(ui, &mut self.jobs_form.dim, "32", 90.0);
                });
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    theme::label_caps(ui, "layers");
                    theme::text_field(ui, &mut self.jobs_form.layers, "2", 90.0);
                });
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    theme::label_caps(ui, "min VRAM (MB)");
                    theme::text_field(ui, &mut self.jobs_form.min_vram_mb, "6000", 120.0);
                });
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    theme::label_caps(ui, "amount (PRLT)");
                    theme::text_field(ui, &mut self.jobs_form.amount, "e.g. 1", 200.0);
                });
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    theme::label_caps(ui, "fee (nacre)");
                    theme::text_field(ui, &mut self.jobs_form.fee, "10000", 200.0);
                });
            });
            ui.add_space(10.0);
            if busy {
                theme::muted(ui, "Building and signing the escrow...");
            } else if theme::primary_button(ui, "Review job escrow").clicked() {
                review_clicked = true;
            }
            ui.add_space(6.0);
            theme::muted(
                ui,
                &format!(
                    "dim 1..={} and layers 1..={}, so a mistyped shape is an error instead of \
                     an allocation.",
                    utxo::MAX_JOB_DIM,
                    utxo::MAX_JOB_LAYERS
                ),
            );
        });

        if let Some(err) = error {
            ui.add_space(8.0);
            theme::error_line(ui, &err);
        }
        if review_clicked {
            self.start_escrow();
        }
    }

    fn refund_section(&mut self, ui: &mut egui::Ui) {
        if let Some(prepared) = self.jobs_form.refund_flow.prepared.clone() {
            if let Some(report) = self.jobs_form.refund_flow.report.clone() {
                Self::broadcast_panel(ui, &report);
                ui.add_space(10.0);
            }
            if let Some(err) = self.jobs_form.refund_flow.broadcast_error.clone() {
                theme::error_line(ui, &err);
                ui.add_space(10.0);
            }
            if self.jobs_form.refund_flow.busy {
                theme::muted(ui, "Broadcasting...");
                ui.add_space(8.0);
            }
            match Self::review_panel(ui, &prepared) {
                ReviewAction::Broadcast => {
                    self.jobs_form.refund_flow.busy = true;
                    self.broadcast_prepared(prepared, None, FlowKind::Refund);
                }
                ReviewAction::Discard => self.jobs_form.refund_flow.reset(),
                ReviewAction::None => {}
            }
            return;
        }

        let error = self.jobs_form.refund_flow.error.clone();
        let busy = self.jobs_form.refund_flow.busy;
        let mut review_clicked = false;

        theme::label_caps(ui, "refund an expired escrow");
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    theme::label_caps(ui, "escrow txid");
                    theme::text_field(
                        ui,
                        &mut self.jobs_form.refund_txid,
                        "64 hex characters",
                        520.0,
                    );
                });
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    theme::label_caps(ui, "vout");
                    theme::text_field(ui, &mut self.jobs_form.refund_vout, "0", 80.0);
                });
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    theme::label_caps(ui, "expected amount (optional, PRLT)");
                    theme::text_field(ui, &mut self.jobs_form.refund_amount, "amount check", 200.0);
                });
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    theme::label_caps(ui, "fee (nacre)");
                    theme::text_field(ui, &mut self.jobs_form.refund_fee, "10000", 200.0);
                });
            });
            ui.add_space(10.0);
            if busy {
                theme::muted(ui, "Building and signing the refund...");
            } else if theme::quiet_button(ui, "Review refund").clicked() {
                review_clicked = true;
            }
            ui.add_space(6.0);
            theme::muted(
                ui,
                "The escrow output is read from the node, not typed in, so the signature \
                 commits to the real amount and lock.",
            );
        });

        if let Some(err) = error {
            ui.add_space(8.0);
            theme::error_line(ui, &err);
        }
        if review_clicked {
            self.start_refund();
        }
    }

    fn open_escrows(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            theme::label_caps(ui, "open escrows on this chain");
            if theme::quiet_button(ui, "Refresh").clicked() {
                self.refresh_jobs();
            }
        });
        if let Some(err) = &self.jobs_error {
            theme::error_line(ui, err);
        }
        let jobs = self.jobs.clone();
        if jobs.is_empty() {
            theme::muted(
                ui,
                "No open escrows reported. Press Refresh to query the node.",
            );
        }
        let mut pick: Option<(String, u32, u64)> = None;
        for job in &jobs {
            theme::card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{}:{}", short_hex(&job.txid), job.vout))
                            .monospace()
                            .size(12.0)
                            .color(theme::INK),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(prlt(job.amount))
                            .monospace()
                            .size(12.0)
                            .color(theme::INK),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(format!("{} work units", job.work_units))
                            .size(12.0)
                            .color(theme::MUTED),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(format!("expires at {}", job.expiry_height))
                            .size(12.0)
                            .color(theme::MUTED),
                    );
                });
                ui.horizontal(|ui| {
                    let payload_color = if job.payload_available {
                        theme::TEAL
                    } else {
                        theme::ROSE
                    };
                    ui.label(
                        RichText::new(if job.payload_available {
                            "payload available"
                        } else {
                            "payload missing: no miner can claim it"
                        })
                        .size(12.0)
                        .color(payload_color),
                    );
                    ui.add_space(12.0);
                    if theme::quiet_button(ui, "Use for refund").clicked() {
                        pick = Some((job.txid.clone(), job.vout, job.amount));
                    }
                });
            });
            ui.add_space(6.0);
        }
        if let Some((txid, vout, amount)) = pick {
            self.jobs_form.refund_txid = txid;
            self.jobs_form.refund_vout = vout.to_string();
            self.jobs_form.refund_amount = wallet::format_prlt(amount);
            self.jobs_form.refund_flow.reset();
            self.log("filled the refund form from an open escrow");
        }
    }

    fn start_escrow(&mut self) {
        self.jobs_form.flow.error = None;
        self.jobs_form.flow.report = None;
        self.jobs_form.flow.broadcast_error = None;
        self.jobs_form.flow.prepared = None;
        let Some(seed) = self.key.as_ref().map(|key| *key.seed) else {
            self.jobs_form.flow.error =
                Some("Load or create a key on the Keys page first.".to_string());
            return;
        };
        match parse_escrow_form(&self.jobs_form) {
            Ok((amount, dim, layers, min_vram_mb, fee)) => {
                self.jobs_form.flow.busy = true;
                self.dispatch(Request::PrepareEscrow {
                    rpc: self.cfg.read_rpc.clone(),
                    seed,
                    amount,
                    dim,
                    layers,
                    min_vram_mb,
                    fee,
                });
            }
            Err(err) => self.jobs_form.flow.error = Some(err),
        }
    }

    fn start_refund(&mut self) {
        self.jobs_form.refund_flow.error = None;
        self.jobs_form.refund_flow.report = None;
        self.jobs_form.refund_flow.broadcast_error = None;
        self.jobs_form.refund_flow.prepared = None;
        let Some(seed) = self.key.as_ref().map(|key| *key.seed) else {
            self.jobs_form.refund_flow.error =
                Some("Load or create a key on the Keys page first.".to_string());
            return;
        };
        match parse_refund_form(&self.jobs_form) {
            Ok((txid, vout, expected, fee)) => {
                self.jobs_form.refund_flow.busy = true;
                self.dispatch(Request::PrepareRefund {
                    rpc: self.cfg.read_rpc.clone(),
                    seed,
                    txid,
                    vout,
                    expected,
                    fee,
                });
            }
            Err(err) => self.jobs_form.refund_flow.error = Some(err),
        }
    }
}

type EscrowForm = (u64, u32, u32, u64, u64);

fn parse_escrow_form(form: &JobsForm) -> Result<EscrowForm, String> {
    let dim: u32 = form
        .dim
        .trim()
        .parse()
        .map_err(|_| "dim must be a whole number".to_string())?;
    if !(1..=utxo::MAX_JOB_DIM).contains(&dim) {
        return Err(format!("dim must be between 1 and {}", utxo::MAX_JOB_DIM));
    }
    let layers: u32 = form
        .layers
        .trim()
        .parse()
        .map_err(|_| "layers must be a whole number".to_string())?;
    if !(1..=utxo::MAX_JOB_LAYERS).contains(&layers) {
        return Err(format!(
            "layers must be between 1 and {}",
            utxo::MAX_JOB_LAYERS
        ));
    }
    let min_vram_mb: u64 = form
        .min_vram_mb
        .trim()
        .parse()
        .map_err(|_| "minimum VRAM must be a whole number of MB".to_string())?;
    let amount = wallet::parse_prlt(&form.amount).map_err(|e| e.to_string())?;
    let fee = WalletApp::parse_nacre(&form.fee, "fee")?;
    Ok((amount, dim, layers, min_vram_mb, fee))
}

type RefundForm = (String, u32, Option<u64>, u64);

fn parse_refund_form(form: &JobsForm) -> Result<RefundForm, String> {
    let txid = form.refund_txid.trim().to_string();
    if txid.len() != 64 || !txid.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("the escrow txid must be 64 hex characters".to_string());
    }
    let vout: u32 = form
        .refund_vout
        .trim()
        .parse()
        .map_err(|_| "vout must be a whole number".to_string())?;
    let expected = if form.refund_amount.trim().is_empty() {
        None
    } else {
        Some(wallet::parse_prlt(&form.refund_amount).map_err(|e| e.to_string())?)
    };
    let fee = WalletApp::parse_nacre(&form.refund_fee, "fee")?;
    Ok((txid, vout, expected, fee))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> JobsForm {
        JobsForm {
            dim: "32".to_string(),
            layers: "2".to_string(),
            min_vram_mb: "6000".to_string(),
            amount: "1".to_string(),
            fee: "10000".to_string(),
            refund_txid: "ab".repeat(32),
            refund_vout: "0".to_string(),
            refund_amount: "".to_string(),
            refund_fee: "10000".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn escrow_forms_are_validated_before_building() {
        let (amount, dim, layers, vram, fee) = parse_escrow_form(&form()).unwrap();
        assert_eq!(amount, 1_000_000);
        assert_eq!(dim, 32);
        assert_eq!(layers, 2);
        assert_eq!(vram, 6_000);
        assert_eq!(fee, 10_000);

        let mut bad = form();
        bad.dim = (utxo::MAX_JOB_DIM + 1).to_string();
        assert!(parse_escrow_form(&bad).is_err());
        let mut bad = form();
        bad.layers = "0".to_string();
        assert!(parse_escrow_form(&bad).is_err());
        let mut bad = form();
        bad.amount = "0".to_string();
        assert!(parse_escrow_form(&bad).is_err());
    }

    #[test]
    fn refund_forms_need_a_real_txid() {
        let (txid, vout, expected, fee) = parse_refund_form(&form()).unwrap();
        assert_eq!(txid.len(), 64);
        assert_eq!(vout, 0);
        assert!(expected.is_none());
        assert_eq!(fee, 10_000);

        let mut bad = form();
        bad.refund_txid = "ab".to_string();
        assert!(parse_refund_form(&bad).is_err());
        let mut bad = form();
        bad.refund_amount = "1.5".to_string();
        assert_eq!(parse_refund_form(&bad).unwrap().2, Some(1_500_000));
        let mut bad = form();
        bad.refund_vout = "x".to_string();
        assert!(parse_refund_form(&bad).is_err());
    }
}
