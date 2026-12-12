//! The application shell: state, background-event handling, and the persistent
//! chrome (top bar, left rail, status strip). Screens live in `screens/`.

use crate::config::Config;
use crate::model::{
    BroadcastReport, ChainInfo, HistoryItem, JobItem, JobsForm, LogEntry, NetworkForm, PreparedTx,
    ReceiveForm, Section, SendForm, TestReport,
};
use crate::net::{Event, OverviewData, Request, Worker};
use crate::theme;
use eframe::egui::{self, Align, Layout, Margin, RichText, Stroke};
use std::time::{Duration, Instant};
use utxo::{ComputeJobPayload, SigningKey};
use zeroize::{Zeroize, Zeroizing};

/// The loaded key: seed kept zeroized, address for display and RPC queries.
pub struct LoadedKey {
    pub seed: Zeroizing<[u8; 32]>,
    pub address: [u8; 32],
    /// Path the key came from, or a note that it is not on disk yet.
    pub source: String,
}

/// What the review row's buttons asked for.
pub enum ReviewAction {
    None,
    Broadcast,
    Discard,
}

/// Which screen's flow a broadcast belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowKind {
    Send,
    Escrow,
    Refund,
}

pub struct WalletApp {
    pub(crate) cfg: Config,
    pub(crate) section: Section,
    pub(crate) worker: Worker,
    pub(crate) key: Option<LoadedKey>,
    pub(crate) log: Vec<LogEntry>,
    pub(crate) info: Option<ChainInfo>,
    pub(crate) conn_error: Option<String>,
    pub(crate) balance: Option<crate::model::BalanceView>,
    pub(crate) history: Vec<HistoryItem>,
    pub(crate) balance_error: Option<String>,
    pub(crate) jobs: Vec<JobItem>,
    pub(crate) jobs_error: Option<String>,
    pub(crate) pending: usize,
    pub(crate) send: SendForm,
    pub(crate) receive: ReceiveForm,
    pub(crate) jobs_form: JobsForm,
    pub(crate) network: NetworkForm,
    pub(crate) test: Option<TestReport>,
    pub(crate) test_error: Option<String>,
    pub(crate) keys_note: Option<String>,
    pub(crate) keys_error: Option<String>,
    pub(crate) flash: Option<(String, Instant)>,
    /// Flow that is currently broadcasting, so its report lands on the right
    /// screen even if another screen also holds a prepared transaction.
    pub(crate) pending_broadcast: Option<FlowKind>,
    /// Whether the settings window (node endpoints, seeds) is open. It is hidden
    /// by default: a new wallet talks to the seeds with no configuration.
    pub(crate) settings_open: bool,
}

impl WalletApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> anyhow::Result<Self> {
        theme::install(&cc.egui_ctx);
        let (cfg, warning) = Config::load();
        let worker = Worker::spawn()?;
        let network = NetworkForm {
            seeds: cfg.seeds.join("\n"),
            read_rpc: cfg.read_rpc.clone(),
            write_rpc: cfg.write_rpc.clone(),
            p2p_port: cfg.p2p_port.to_string(),
            note: None,
        };
        let send = SendForm {
            fee: "10000".to_string(),
            ..Default::default()
        };
        let jobs_form = JobsForm {
            dim: "32".to_string(),
            layers: "2".to_string(),
            min_vram_mb: utxo::DEFAULT_MIN_VRAM_MB.to_string(),
            fee: "10000".to_string(),
            refund_vout: "0".to_string(),
            refund_fee: "10000".to_string(),
            ..Default::default()
        };

        let mut app = Self {
            cfg,
            section: Section::Keys,
            worker,
            key: None,
            log: Vec::new(),
            info: None,
            conn_error: None,
            balance: None,
            history: Vec::new(),
            balance_error: None,
            jobs: Vec::new(),
            jobs_error: None,
            pending: 0,
            send,
            receive: ReceiveForm::default(),
            jobs_form,
            network,
            test: None,
            test_error: None,
            keys_note: None,
            keys_error: None,
            flash: None,
            pending_broadcast: None,
            settings_open: false,
        };
        match Config::path() {
            Some(path) => app.log(format!("settings file: {}", path.display())),
            None => app.log("no config directory; settings will not persist"),
        }
        if let Some(warning) = warning {
            app.log(warning);
        }
        app.log("offline-first: keys work with no node; balances and broadcast need one");
        app.ping();
        Ok(app)
    }

    // ---- background work ------------------------------------------------

    pub(crate) fn dispatch(&mut self, request: Request) {
        self.pending = self.pending.saturating_add(1);
        if !self.worker.send(request) {
            self.pending = self.pending.saturating_sub(1);
            self.log("the networking thread is not running; restart the app");
        }
    }

    pub(crate) fn ping(&mut self) {
        let rpc = self.cfg.read_rpc.clone();
        self.dispatch(Request::Ping { rpc });
    }

    pub(crate) fn refresh_overview(&mut self) {
        let rpc = self.cfg.read_rpc.clone();
        let address = self.address_hex();
        self.dispatch(Request::Overview { rpc, address });
    }

    pub(crate) fn refresh_jobs(&mut self) {
        let rpc = self.cfg.read_rpc.clone();
        self.dispatch(Request::Jobs { rpc });
    }

    pub(crate) fn broadcast_prepared(
        &mut self,
        prepared: PreparedTx,
        payload: Option<ComputeJobPayload>,
        flow: FlowKind,
    ) {
        self.pending_broadcast = Some(flow);
        let request = Request::Broadcast {
            write_rpc: self.cfg.write_rpc.clone(),
            seeds: self.cfg.seeds.clone(),
            p2p_port: self.cfg.p2p_port,
            tx: Box::new(prepared.tx),
            payload: payload.map(Box::new),
            // The chain id is the genesis hash, which is what a peer compares
            // against at handshake. Only send it when the node reported one.
            genesis: self.info.as_ref().and_then(|info| info.chain_id),
            network: self.info.as_ref().and_then(|info| info.network.clone()),
        };
        self.dispatch(request);
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        while let Some(event) = self.worker.poll() {
            self.pending = self.pending.saturating_sub(1);
            ctx.request_repaint();
            match event {
                Event::Ping(result) => match result {
                    Ok(info) => {
                        if self.info.is_none() {
                            self.log(format!(
                                "node online: {} at height {}",
                                info.network_label(),
                                info.height
                            ));
                        }
                        self.info = Some(info);
                        self.conn_error = None;
                    }
                    Err(err) => {
                        if self.conn_error.as_deref() != Some(err.as_str()) {
                            self.log(format!("node unreachable: {err}"));
                        }
                        self.info = None;
                        self.conn_error = Some(err);
                    }
                },
                Event::Overview(result) => match result {
                    Ok(OverviewData {
                        info,
                        balance,
                        history,
                        balance_error,
                    }) => {
                        self.info = Some(info);
                        self.balance = balance;
                        self.history = history;
                        self.balance_error = balance_error;
                        self.conn_error = None;
                        self.log("overview refreshed");
                    }
                    Err(err) => {
                        self.balance_error = Some(err.clone());
                        self.log(format!("could not refresh the overview: {err}"));
                    }
                },
                Event::Jobs(result) => match result {
                    Ok(jobs) => {
                        let count = jobs.len();
                        self.jobs = jobs;
                        self.jobs_error = None;
                        self.log(format!("{count} open job escrow(s)"));
                    }
                    Err(err) => {
                        self.jobs_error = Some(err.clone());
                        self.log(format!("could not list jobs: {err}"));
                    }
                },
                Event::PreparedSend(result) => {
                    self.send.flow.busy = false;
                    match result {
                        Ok(prepared) => {
                            self.send.flow.prepared = Some(prepared);
                            self.send.flow.error = None;
                            self.log("transaction built and signed; review it before broadcasting");
                        }
                        Err(err) => {
                            self.send.flow.error = Some(err.clone());
                            self.log(format!("could not build the transaction: {err}"));
                        }
                    }
                }
                Event::PreparedEscrow(result) => {
                    self.jobs_form.flow.busy = false;
                    match result {
                        Ok(prepared) => {
                            self.jobs_form.flow.prepared = Some(prepared);
                            self.jobs_form.flow.error = None;
                            self.log("job escrow built and signed; review it before broadcasting");
                        }
                        Err(err) => {
                            self.jobs_form.flow.error = Some(err.clone());
                            self.log(format!("could not build the job escrow: {err}"));
                        }
                    }
                }
                Event::PreparedRefund(result) => {
                    self.jobs_form.refund_flow.busy = false;
                    match result {
                        Ok(prepared) => {
                            self.jobs_form.refund_flow.prepared = Some(prepared);
                            self.jobs_form.refund_flow.error = None;
                            self.log("refund built and signed; review it before broadcasting");
                        }
                        Err(err) => {
                            self.jobs_form.refund_flow.error = Some(err.clone());
                            self.log(format!("could not build the refund: {err}"));
                        }
                    }
                }
                Event::Broadcast(result) => {
                    // The event belongs to whichever flow is waiting.
                    match result {
                        Ok(report) => {
                            self.log(format!(
                                "broadcast {} via {}",
                                crate::model::short_hex(&report.txid),
                                report.via
                            ));
                            if let Some(note) = &report.note {
                                self.log(note);
                            }
                            self.store_report(report);
                            self.ping();
                            self.refresh_overview();
                        }
                        Err(err) => {
                            self.log(format!("broadcast failed: {err}"));
                            self.store_broadcast_error(err);
                        }
                    }
                    self.jobs_form.refund_flow.busy = false;
                    self.jobs_form.flow.busy = false;
                    self.send.flow.busy = false;
                }
                Event::Test(result) => match result {
                    Ok(report) => {
                        self.log(format!(
                            "test connection: {} at height {}, {} seed(s) resolved",
                            report.info.network_label(),
                            report.info.height,
                            report.seeds.iter().filter(|s| s.error.is_none()).count()
                        ));
                        self.info = Some(report.info.clone());
                        self.conn_error = None;
                        self.test = Some(report);
                        self.test_error = None;
                    }
                    Err(err) => {
                        self.log(format!("test connection failed: {err}"));
                        self.test = None;
                        self.test_error = Some(err);
                    }
                },
            }
        }
    }

    /// Keep a broadcast report on the flow that asked for the broadcast.
    fn store_report(&mut self, report: BroadcastReport) {
        match self.pending_broadcast.take() {
            Some(FlowKind::Send) => self.send.flow.report = Some(report),
            Some(FlowKind::Escrow) => self.jobs_form.flow.report = Some(report),
            Some(FlowKind::Refund) => self.jobs_form.refund_flow.report = Some(report),
            None => {}
        }
    }

    fn store_broadcast_error(&mut self, error: String) {
        match self.pending_broadcast.take() {
            Some(FlowKind::Send) => self.send.flow.broadcast_error = Some(error),
            Some(FlowKind::Escrow) => self.jobs_form.flow.broadcast_error = Some(error),
            Some(FlowKind::Refund) => self.jobs_form.refund_flow.broadcast_error = Some(error),
            None => {}
        }
    }

    // ---- state helpers --------------------------------------------------

    pub(crate) fn address_hex(&self) -> Option<String> {
        self.key.as_ref().map(|key| hex::encode(key.address))
    }

    pub(crate) fn log(&mut self, text: impl Into<String>) {
        if self.log.len() >= 1000 {
            self.log.remove(0);
        }
        self.log.push(LogEntry::new(text));
    }

    pub(crate) fn log_text(&self) -> String {
        self.log
            .iter()
            .map(|entry| format!("{}  {}", entry.at, entry.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Copy text to the clipboard and remember a short confirmation message.
    pub(crate) fn copy(&mut self, ctx: &egui::Context, text: &str, what: &str) {
        ctx.copy_text(text.to_string());
        self.flash = Some((format!("{what} copied"), Instant::now()));
    }

    // ---- chrome ---------------------------------------------------------

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top")
            .frame(
                egui::Frame::none()
                    .fill(theme::PAPER)
                    .inner_margin(Margin::symmetric(22.0, 12.0))
                    .stroke(Stroke::new(1.0_f32, theme::RULE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Pearlite Wallet")
                            .size(20.0)
                            .color(theme::INK),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("self-custody PRLT")
                            .size(12.0)
                            .color(theme::MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // The badge is the only network label, as on the site.
                        if let Some(info) = &self.info {
                            if !info.is_mainnet() {
                                theme::badge(ui, &info.network_label(), theme::PAPER, theme::ROSE);
                            }
                        }
                        let (label, color) = if self.info.is_some() {
                            ("online", theme::TEAL)
                        } else if self.conn_error.is_some() {
                            ("offline", theme::ROSE)
                        } else {
                            ("connecting", theme::MUTED)
                        };
                        ui.label(RichText::new(label).size(12.0).color(color).strong());
                    });
                });
            });
    }

    fn status_strip(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::none()
                    .fill(theme::STRIP)
                    .inner_margin(Margin::symmetric(20.0, 5.0))
                    .stroke(Stroke::new(1.0_f32, theme::RULE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("node")
                            .size(12.0)
                            .color(theme::MUTED)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(self.cfg.read_rpc.as_str())
                            .monospace()
                            .size(12.0)
                            .color(theme::INK),
                    );
                    ui.separator();
                    match (&self.info, &self.conn_error) {
                        (Some(info), _) => {
                            ui.label(
                                RichText::new(format!("height {}", info.height))
                                    .monospace()
                                    .size(12.0)
                                    .color(theme::INK),
                            );
                            ui.separator();
                            ui.label(
                                RichText::new(format!("chain {}", info.chain_id_short()))
                                    .monospace()
                                    .size(12.0)
                                    .color(theme::INK),
                            );
                        }
                        (None, Some(_)) => {
                            ui.label(
                                RichText::new("no chain data (offline)")
                                    .size(12.0)
                                    .color(theme::ROSE),
                            );
                        }
                        (None, None) => {
                            ui.label(
                                RichText::new("querying the node")
                                    .size(12.0)
                                    .color(theme::MUTED),
                            );
                        }
                    }
                    if self.pending > 0 {
                        ui.separator();
                        ui.label(
                            RichText::new(format!("{} in flight", self.pending))
                                .size(12.0)
                                .color(theme::MUTED),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some((text, _)) = &self.flash {
                            ui.label(RichText::new(text).size(12.0).color(theme::TEAL));
                        }
                    });
                });
            });
    }

    fn nav_panel(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("nav")
            .resizable(false)
            .exact_width(218.0)
            .frame(
                egui::Frame::none()
                    .fill(theme::PAPER)
                    .inner_margin(Margin::symmetric(18.0, 20.0))
                    .stroke(Stroke::new(1.0_f32, theme::RULE)),
            )
            .show(ctx, |ui| {
                ui.label(RichText::new("Pearlite").size(17.0).color(theme::INK));
                ui.label(RichText::new("wallet").size(12.0).color(theme::MUTED));
                ui.add_space(18.0);
                for section in Section::ALL {
                    let selected = section == self.section;
                    let width = ui.available_width();
                    let response = ui.add_sized(
                        [width, 30.0],
                        egui::SelectableLabel::new(
                            selected,
                            RichText::new(section.label()).size(15.0),
                        ),
                    );
                    if response.clicked() {
                        self.section = section;
                        if matches!(section, Section::Overview) {
                            self.refresh_overview();
                        }
                        if matches!(section, Section::Jobs) {
                            self.refresh_jobs();
                        }
                    }
                }
                ui.add_space(18.0);
                ui.separator();
                ui.add_space(10.0);
                theme::label_caps(ui, "key");
                match &self.key {
                    Some(key) => {
                        ui.label(
                            RichText::new(crate::model::short_hex(&hex::encode(key.address)))
                                .monospace()
                                .size(12.0)
                                .color(theme::INK),
                        );
                    }
                    None => {
                        ui.label(RichText::new("none loaded").size(12.0).color(theme::MUTED));
                    }
                }
                ui.add_space(14.0);
                ui.separator();
                ui.add_space(8.0);
                if theme::quiet_button(ui, "Settings").clicked() {
                    self.settings_open = true;
                }
            });
    }

    fn content(&mut self, ctx: &egui::Context) {
        let section = self.section;
        egui::CentralPanel::default()
            .frame(theme::page_frame())
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match section {
                        Section::Keys => self.ui_keys(ui),
                        Section::Overview => self.ui_overview(ui),
                        Section::Send => self.ui_send(ui),
                        Section::Receive => self.ui_receive(ui),
                        Section::Jobs => self.ui_jobs(ui),
                        Section::Log => self.ui_log(ui),
                    });
            });
    }

    // ---- shared widgets -------------------------------------------------

    /// Review a signed transaction. Returns what the user chose.
    pub(crate) fn review_panel(ui: &mut egui::Ui, prepared: &PreparedTx) -> ReviewAction {
        theme::card_frame()
            .show(ui, |ui| {
                ui.label(RichText::new("Review").size(17.0).color(theme::INK));
                ui.add_space(2.0);
                theme::muted(
                    ui,
                    "Signatures commit to every input below, its amount, and the chain id. \
                 Check them before broadcasting.",
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("kind").size(13.0).color(theme::MUTED));
                    ui.label(
                        RichText::new(prepared.kind_label.as_str())
                            .size(13.0)
                            .color(theme::INK),
                    );
                    ui.add_space(12.0);
                    ui.label(RichText::new("size").size(13.0).color(theme::MUTED));
                    ui.label(
                        RichText::new(format!("{} bytes", prepared.size))
                            .monospace()
                            .size(13.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("chain id").size(13.0).color(theme::MUTED));
                    ui.label(
                        RichText::new(hex::encode(prepared.chain))
                            .monospace()
                            .size(12.0)
                            .color(theme::INK),
                    );
                });
                ui.add_space(8.0);
                ui.separator();
                theme::label_caps(ui, "inputs (spent outputs)");
                for input in &prepared.inputs {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{}:{}",
                                crate::model::short_hex(&input.txid),
                                input.vout
                            ))
                            .monospace()
                            .size(12.0)
                            .color(theme::INK),
                        );
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(crate::model::prlt(input.amount))
                                .monospace()
                                .size(12.0)
                                .color(theme::INK),
                        );
                    });
                }
                ui.add_space(6.0);
                theme::label_caps(ui, "outputs");
                for output in &prepared.outputs {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(output.label.as_str())
                                .size(12.0)
                                .color(theme::MUTED),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(crate::model::prlt(output.amount))
                                .monospace()
                                .size(12.0)
                                .color(theme::INK),
                        );
                    });
                }
                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("fee").size(13.0).color(theme::MUTED));
                    ui.label(
                        RichText::new(format!(
                            "{} ({} nacre)",
                            crate::model::prlt(prepared.fee),
                            prepared.fee
                        ))
                        .monospace()
                        .size(13.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("total spent").size(13.0).color(theme::MUTED));
                    ui.label(
                        RichText::new(crate::model::prlt(prepared.total_in))
                            .monospace()
                            .size(13.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("txid").size(13.0).color(theme::MUTED));
                    ui.label(
                        RichText::new(prepared.txid_hex())
                            .monospace()
                            .size(12.0)
                            .color(theme::INK),
                    );
                });
                ui.add_space(10.0);
                let mut action = ReviewAction::None;
                ui.horizontal(|ui| {
                    if theme::primary_button(ui, "Sign and broadcast").clicked() {
                        action = ReviewAction::Broadcast;
                    }
                    if theme::quiet_button(ui, "Discard").clicked() {
                        action = ReviewAction::Discard;
                    }
                });
                action
            })
            .inner
    }

    /// Draw a broadcast result: route, txid (copyable) and per-peer outcomes.
    pub(crate) fn broadcast_panel(ui: &mut egui::Ui, report: &BroadcastReport) {
        theme::card_frame().show(ui, |ui| {
            theme::success_line(ui, &format!("Broadcast accepted via {}.", report.via));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("txid").size(13.0).color(theme::MUTED));
                ui.label(
                    RichText::new(report.txid.as_str())
                        .monospace()
                        .size(12.0)
                        .color(theme::INK),
                );
                if theme::quiet_button(ui, "Copy").clicked() {
                    ui.ctx().copy_text(report.txid.clone());
                }
            });
            if let Some(err) = &report.write_error {
                ui.add_space(4.0);
                theme::muted(ui, &format!("local write RPC: {err}"));
            }
            for peer in &report.peers {
                ui.add_space(2.0);
                let color = if peer.ok { theme::TEAL } else { theme::MUTED };
                ui.label(
                    RichText::new(format!("{} ({}): {}", peer.seed, peer.addr, peer.note))
                        .size(12.0)
                        .color(color),
                );
            }
            if let Some(note) = &report.note {
                ui.add_space(4.0);
                theme::muted(ui, note);
            }
            ui.add_space(4.0);
            theme::muted(
                ui,
                "A transaction is final once mined. Check the txid on an explorer.",
            );
        });
    }

    /// Copyable labelled value row.
    pub(crate) fn copy_row(ui: &mut egui::Ui, label: &str, value: &str) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(label).size(13.0).color(theme::MUTED));
            ui.label(
                RichText::new(value)
                    .monospace()
                    .size(12.0)
                    .color(theme::INK),
            );
            if theme::quiet_button(ui, "Copy").clicked() {
                ui.ctx().copy_text(value.to_string());
            }
        });
    }

    /// Offline notice: no node, so balances and broadcast cannot work.
    pub(crate) fn offline_notice(ui: &mut egui::Ui, conn_error: Option<&str>) {
        theme::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("No node reachable")
                    .size(15.0)
                    .color(theme::ROSE),
            );
            theme::muted(
                ui,
                "Keys can still be created and loaded offline. Balances, history, \
                 jobs and broadcasting need a node: set an endpoint on the Network page.",
            );
            if let Some(err) = conn_error {
                ui.add_space(4.0);
                theme::muted(ui, err);
            }
        });
    }

    /// Parse a fee typed in nacre (whole units only, no fractions).
    pub(crate) fn parse_nacre(text: &str, what: &str) -> Result<u64, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(format!("{what} is empty"));
        }
        if !trimmed.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("{what} must be a whole number of nacre"));
        }
        trimmed
            .parse::<u64>()
            .map_err(|_| format!("{what} is out of range"))
    }
}

impl eframe::App for WalletApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events(ctx);
        self.top_bar(ctx);
        self.status_strip(ctx);
        self.nav_panel(ctx);
        self.content(ctx);
        self.settings_window(ctx);

        let flash_expired = self
            .flash
            .as_ref()
            .map(|(_, at)| at.elapsed() > Duration::from_secs(4))
            .unwrap_or(false);
        if flash_expired {
            self.flash = None;
        }
        // Poll while work is in flight or a confirmation is fading; otherwise
        // the app idles without burning a core.
        if self.pending > 0 {
            ctx.request_repaint_after(Duration::from_millis(120));
        } else if self.flash.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

impl WalletApp {
    /// Modal-ish settings window: node endpoints, DNS seeds and the connection
    /// test. Closed by default, because the wallet connects to the seeds on its
    /// own and needs no setup.
    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let mut open = true;
        egui::Window::new("Settings")
            .open(&mut open)
            .resizable(true)
            .default_width(560.0)
            .default_height(420.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.ui_network(ui));
            });
        if !open {
            self.settings_open = false;
        }
    }
}

/// Build a `LoadedKey` from a signing key, zeroizing the intermediate copies.
pub(crate) fn loaded_key(key: &SigningKey, source: String) -> LoadedKey {
    let mut seed_bytes = key.to_seed();
    let seed = Zeroizing::new(seed_bytes);
    seed_bytes.zeroize();
    LoadedKey {
        seed,
        address: key.address(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nacre_fields_are_integers_only() {
        assert_eq!(WalletApp::parse_nacre("10000", "fee").unwrap(), 10_000);
        assert!(WalletApp::parse_nacre("10.5", "fee").is_err());
        assert!(WalletApp::parse_nacre("", "fee").is_err());
        assert!(WalletApp::parse_nacre("-1", "fee").is_err());
    }

    #[test]
    fn loaded_keys_expose_only_the_address() {
        let key = SigningKey::from_seed(&[9u8; 32]);
        let expected = key.address();
        let loaded = loaded_key(&key, "test".to_string());
        assert_eq!(loaded.address, expected);
        assert_eq!(loaded.source, "test");
        // The seed is kept only in a zeroizing buffer.
        assert_eq!(*loaded.seed, [9u8; 32]);
    }
}
