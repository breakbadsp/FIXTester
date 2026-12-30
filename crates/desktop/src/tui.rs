//! Native Terminal UI (`ratatui` + `crossterm`) sharing the same FIXTester `Engine`.
//!
//! Runs over pure SSH and in bare-minimum Linux containers with zero X11, Wayland,
//! OpenGL, or Mesa libraries installed.

mod render;

use std::collections::BTreeMap;
use std::io;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::Result;
use crate::engine::{
    DictionaryInput, Engine, EngineSnapshot, EntryInspection, OrderRequest, ProfileInput,
    ProfileSnapshot, QuickExecutionRequest, RawFixRequest,
};
use crate::load::{BenchmarkReport, LoadConfig, LoadGlobals, LoadStatus, ScheduleKind};
use crate::model::OrderKind;
use crate::model::templates::LastOrderDraft;
use crate::store::{Categories, Category, Filter};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    Profiles,
    Blotter,
    Timeline,
    Inspector,
}

impl Focus {
    fn next(self) -> Self {
        match self {
            Self::Profiles => Self::Blotter,
            Self::Blotter => Self::Timeline,
            Self::Timeline => Self::Inspector,
            Self::Inspector => Self::Profiles,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Profiles => Self::Inspector,
            Self::Blotter => Self::Profiles,
            Self::Timeline => Self::Blotter,
            Self::Inspector => Self::Timeline,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct FormModal {
    pub(crate) kind: ModalKind,
    pub(crate) title: String,
    pub(crate) fields: Vec<(&'static str, String)>,
    pub(crate) active: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModalKind {
    NewOrder,
    AddProfile,
    RawTags,
    Search,
    LoadConfig,
    Help,
}

#[derive(Debug)]
pub(crate) struct TuiApp {
    engine: Engine,
    pub(crate) snap: EngineSnapshot,
    pub(crate) inspection: Option<EntryInspection>,
    pub(crate) focus: Focus,
    pub(crate) selected_profile: Option<i64>,
    pub(crate) blotter_idx: usize,
    pub(crate) timeline_idx: usize,
    pub(crate) inspector_scroll: u16,
    pub(crate) filter: Filter,
    pub(crate) notice: String,
    pub(crate) notice_error: bool,
    pub(crate) modal: Option<FormModal>,
    pub(crate) quit: bool,
    pub(crate) load_mode: bool,
    pub(crate) load_config: LoadConfig,
    pub(crate) load_status: LoadStatus,
    pub(crate) load_report: Option<BenchmarkReport>,
    pub(crate) load_scroll: u16,
    pub(crate) load_chart: usize,
    /// Where `w` writes a report; the working directory when empty.
    pub(crate) export_dir: std::path::PathBuf,
    last_fp: u64,
    preset_idx: usize,
    global_idx: usize,
}

impl TuiApp {
    pub(crate) fn new(engine: Engine) -> Result<Self> {
        let filter = Filter {
            categories: Categories::VIEW,
            ..Filter::default()
        };
        let snap = engine.snapshot(None, &filter, None)?;
        let selected_profile = snap.selected_profile;
        let last_fp = engine.state_fingerprint();
        let mut load_config = engine.new_load_config();
        if let Some(p) = snap.profiles.iter().find(|p| p.role == "initiator") {
            load_config.initiator_profile_ids.push(p.id);
        }
        if let Some(p) = snap.profiles.iter().find(|p| p.role == "acceptor") {
            load_config.acceptor_profile_ids.push(p.id);
        }
        let load_status = engine.load_status();
        let load_report = engine
            .load_reports()
            .ok()
            .and_then(|v| v.into_iter().next());
        let mut app = Self {
            engine,
            snap,
            inspection: None,
            focus: Focus::Profiles,
            selected_profile,
            blotter_idx: 0,
            timeline_idx: 0,
            inspector_scroll: 0,
            filter,
            notice: "Press ? for shortcuts · L Load Benchmark · s Connect/Stop · n New Order · p Add Profile · q Quit"
                .into(),
            notice_error: false,
            modal: None,
            quit: false,
            load_mode: false,
            load_config,
            load_status,
            load_report,
            load_scroll: 0,
            load_chart: 0,
            export_dir: std::path::PathBuf::new(),
            last_fp,
            preset_idx: 0,
            global_idx: 0,
        };
        app.refresh_inspection();
        Ok(app)
    }

    pub(crate) fn current_profile(&self) -> Option<&ProfileSnapshot> {
        let id = self.selected_profile?;
        self.snap.profiles.iter().find(|p| p.id == id)
    }

    pub(crate) fn visible_blotter(&self) -> Vec<&crate::engine::BlotterOrderDto> {
        let is_acc = self.current_profile().is_some_and(|p| p.role == "acceptor");
        self.snap
            .blotter
            .iter()
            .filter(|o| if is_acc { o.incoming } else { !o.incoming })
            .collect()
    }

    pub(crate) fn poll(&mut self) -> bool {
        let fp = self.engine.state_fingerprint();
        let was_running = self.load_status.running;
        if fp != self.last_fp || was_running {
            self.last_fp = fp;
            self.load_status = self.engine.load_status();
            if let Some(rep) = self.load_status.latest_report.clone() {
                self.load_report = Some(rep);
            }
            let _ = self.reload();
            return true;
        }
        false
    }

    fn reload(&mut self) -> Result<()> {
        self.snap = self
            .engine
            .snapshot(self.selected_profile, &self.filter, None)?;
        self.selected_profile = self.snap.selected_profile;
        let blotter_len = self.visible_blotter().len();
        if blotter_len == 0 {
            self.blotter_idx = 0;
        } else {
            self.blotter_idx = self.blotter_idx.min(blotter_len - 1);
        }
        if self.snap.entries.is_empty() {
            self.timeline_idx = 0;
        } else {
            self.timeline_idx = self.timeline_idx.min(self.snap.entries.len() - 1);
        }
        self.refresh_inspection();
        Ok(())
    }

    fn refresh_inspection(&mut self) {
        let Some(pid) = self.selected_profile else {
            self.inspection = None;
            return;
        };
        let entry_id = if self.focus == Focus::Blotter {
            self.visible_blotter()
                .get(self.blotter_idx)
                .map(|o| o.latest_entry_id)
                .or_else(|| self.snap.entries.get(self.timeline_idx).map(|e| e.id))
        } else {
            self.snap.entries.get(self.timeline_idx).map(|e| e.id)
        };
        self.inspection = entry_id.and_then(|eid| self.engine.inspect_entry(pid, eid).ok());
    }

    fn set_ok(&mut self, msg: impl Into<String>) {
        self.notice = msg.into();
        self.notice_error = false;
    }

    fn set_err(&mut self, msg: impl Into<String>) {
        self.notice = msg.into();
        self.notice_error = true;
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(key);
            return;
        }
        if self.load_mode {
            self.handle_load_key(key);
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('L') => {
                self.load_mode = true;
                self.sync_load_defaults();
                self.load_status = self.engine.load_status();
                if self.load_report.is_none() {
                    self.load_report = self
                        .engine
                        .load_reports()
                        .ok()
                        .and_then(|v| v.into_iter().next());
                }
                self.set_ok("Load & Benchmark Studio · c Configure · s Start/Stop · x Abort · w Export HTML · L Back");
            }
            KeyCode::Tab => {
                self.focus = self.focus.next();
                self.refresh_inspection();
            }
            KeyCode::BackTab => {
                self.focus = self.focus.prev();
                self.refresh_inspection();
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Char('s') | KeyCode::F(5) => self.toggle_session(),
            KeyCode::Char('C') => self.clean_start(),
            KeyCode::Char('m') => self.toggle_auto_match(),
            KeyCode::Char('M') => self.match_peer_once(),
            KeyCode::Char('r') => self.reset_local(),
            KeyCode::Char('T') => self.send_admin(true),
            KeyCode::Char('H') => self.send_admin(false),
            KeyCode::Char('A') => self.cycle_automation_preset(),
            KeyCode::Char('h') => {
                let shown = self.filter.categories.contains(Category::Heartbeat);
                self.filter.categories = self.filter.categories.with(Category::Heartbeat, !shown);
                let _ = self.reload();
            }
            KeyCode::Char('e') => {
                self.filter.errors_only = !self.filter.errors_only;
                let _ = self.reload();
            }
            KeyCode::Char('n') => self.open_new_order_modal(),
            KeyCode::Char('p') => self.open_add_profile_modal(),
            KeyCode::Char('t') => self.open_raw_tags_modal(),
            KeyCode::Char('/') => self.open_search_modal(),
            KeyCode::Char('?') => self.open_help_modal(),
            KeyCode::Char('a') if self.focus == Focus::Blotter => self.quick_blotter_action("ack"),
            KeyCode::Char('f') if self.focus == Focus::Blotter => self.quick_blotter_action("fill"),
            KeyCode::Char('x') if self.focus == Focus::Blotter => {
                self.quick_blotter_action("reject");
            }
            KeyCode::Char('c') if self.focus == Focus::Blotter => self.cancel_selected_order(),
            _ => {}
        }
    }

    fn move_selection(&mut self, delta: isize) {
        match self.focus {
            Focus::Profiles => {
                if self.snap.profiles.is_empty() {
                    return;
                }
                let cur = self
                    .selected_profile
                    .and_then(|id| self.snap.profiles.iter().position(|p| p.id == id))
                    .unwrap_or(0);
                let next = step_index(cur, self.snap.profiles.len(), delta);
                self.selected_profile = Some(self.snap.profiles[next].id);
                self.timeline_idx = 0;
                self.blotter_idx = 0;
                self.inspector_scroll = 0;
                let _ = self.reload();
            }
            Focus::Blotter => {
                let len = self.visible_blotter().len();
                if len > 0 {
                    self.blotter_idx = step_index(self.blotter_idx, len, delta);
                    self.inspector_scroll = 0;
                    self.refresh_inspection();
                }
            }
            Focus::Timeline => {
                let len = self.snap.entries.len();
                if len > 0 {
                    self.timeline_idx = step_index(self.timeline_idx, len, delta);
                    self.inspector_scroll = 0;
                    self.refresh_inspection();
                }
            }
            Focus::Inspector => {
                if delta < 0 {
                    self.inspector_scroll = self.inspector_scroll.saturating_sub(2);
                } else {
                    self.inspector_scroll = self.inspector_scroll.saturating_add(2);
                }
            }
        }
    }

    fn toggle_session(&mut self) {
        let Some(p) = self.current_profile().cloned() else {
            self.set_err("Add or select a profile first.");
            return;
        };
        if p.running {
            self.engine.stop_session(p.id);
            self.set_ok(format!("Stopping {}…", p.name));
        } else {
            match self.engine.start_session(p.id, false) {
                Ok(()) => self.set_ok(format!("Started {}.", p.name)),
                Err(err) => self.set_err(err.to_string()),
            }
        }
        let _ = self.reload();
    }

    fn clean_start(&mut self) {
        let Some(p) = self.current_profile().cloned() else {
            return;
        };
        match self.engine.clean_start_session(p.id) {
            Ok(()) => self.set_ok(format!("Clean start complete for {}.", p.name)),
            Err(err) => self.set_err(err.to_string()),
        }
        let _ = self.reload();
    }

    fn toggle_auto_match(&mut self) {
        let Some(p) = self.current_profile().cloned() else {
            return;
        };
        match self.engine.set_auto_match(p.id, !p.auto_match) {
            Ok(()) => self.set_ok(if p.auto_match {
                "Auto-match disabled."
            } else {
                "Auto-match enabled."
            }),
            Err(err) => self.set_err(err.to_string()),
        }
        let _ = self.reload();
    }

    fn match_peer_once(&mut self) {
        let Some(p) = self.current_profile().cloned() else {
            return;
        };
        match self.engine.start_session(p.id, true) {
            Ok(()) => self.set_ok(format!("Match Peer started for {}.", p.name)),
            Err(err) => self.set_err(err.to_string()),
        }
        let _ = self.reload();
    }

    fn reset_local(&mut self) {
        let Some(p) = self.current_profile().cloned() else {
            return;
        };
        match self.engine.reset_local(p.id) {
            Ok(seq) => self.set_ok(format!(
                "Reset locally to TX {} / RX {}.",
                seq.next_sender, seq.next_target
            )),
            Err(err) => self.set_err(err.to_string()),
        }
        let _ = self.reload();
    }

    fn send_admin(&mut self, test_request: bool) {
        let Some(p) = self.current_profile().cloned() else {
            return;
        };
        let res = if test_request {
            self.engine.send_test_request(p.id)
        } else {
            self.engine.send_heartbeat(p.id)
        };
        match res {
            Ok(()) => self.set_ok(if test_request {
                "Sent TestRequest (35=1)."
            } else {
                "Sent Heartbeat (35=0)."
            }),
            Err(err) => self.set_err(err.to_string()),
        }
        let _ = self.reload();
    }

    fn cycle_automation_preset(&mut self) {
        let Some(p) = self.current_profile().cloned() else {
            return;
        };
        if p.role != "acceptor" {
            self.set_err("Automation applies to Acceptor profiles only.");
            return;
        }
        let presets = &self.snap.automation_presets;
        if presets.is_empty() {
            return;
        }
        let preset = presets[self.preset_idx % presets.len()].clone();
        self.preset_idx = (self.preset_idx + 1) % presets.len();
        match preset
            .settings
            .to_settings()
            .and_then(|s| self.engine.set_automation(p.id, s))
        {
            Ok(()) => self.set_ok(format!("Automation preset: {}", preset.name)),
            Err(err) => self.set_err(err.to_string()),
        }
        let _ = self.reload();
    }

    fn quick_blotter_action(&mut self, action: &str) {
        let Some(p) = self.current_profile().cloned() else {
            return;
        };
        if p.role != "acceptor" {
            return;
        }
        let Some(order) = self
            .visible_blotter()
            .get(self.blotter_idx)
            .copied()
            .cloned()
        else {
            self.set_err("Select an incoming order in the queue.");
            return;
        };
        let px = (order.price != "MKT").then_some(order.price);
        let req = QuickExecutionRequest {
            entry_id: order.working_order_entry_id,
            action: action.to_owned(),
            quantity: None,
            price: px,
            text: None,
            skip_validation: false,
        };
        match self.engine.send_quick_execution(p.id, &req) {
            Ok(()) => self.set_ok(format!("Sent {action} for {}.", order.symbol)),
            Err(err) => self.set_err(err.to_string()),
        }
        let _ = self.reload();
    }

    fn cancel_selected_order(&mut self) {
        let Some(p) = self.current_profile().cloned() else {
            return;
        };
        if p.role == "acceptor" {
            return;
        }
        let Some(order) = self
            .visible_blotter()
            .get(self.blotter_idx)
            .copied()
            .cloned()
        else {
            self.set_err("Select an order in the blotter to cancel.");
            return;
        };
        match self.engine.send_order_action_from_entry(
            p.id,
            order.latest_order_entry_id,
            OrderKind::Cancel,
            None,
            None,
            "",
        ) {
            Ok(()) => self.set_ok(format!("Sent Cancel for {}.", order.latest_cl_ord_id)),
            Err(err) => self.set_err(err.to_string()),
        }
        let _ = self.reload();
    }

    fn open_new_order_modal(&mut self) {
        if self.current_profile().is_some_and(|p| !p.standard_orders) {
            self.set_err(
                "The dictionary of this session changes the order fields. Press 't' for Raw FIX.",
            );
            return;
        }
        let draft = self.snap.last_order_draft.clone();
        let symbol = draft
            .as_ref()
            .filter(|d| !d.symbol.is_empty())
            .map_or_else(|| "AAPL".into(), |d| d.symbol.clone());
        let side = draft
            .as_ref()
            .filter(|d| !d.side.is_empty())
            .map_or_else(|| "1".into(), |d| d.side.clone());
        let order_type = draft
            .as_ref()
            .filter(|d| !d.order_type.is_empty())
            .map_or_else(|| "2".into(), |d| d.order_type.clone());
        let handl_inst = draft
            .as_ref()
            .and_then(|d| d.optional.get(&21).cloned())
            .unwrap_or_default();
        let sec_id = draft
            .as_ref()
            .and_then(|d| d.optional.get(&48).cloned())
            .unwrap_or_default();
        let id_source = draft
            .as_ref()
            .and_then(|d| d.optional.get(&22).cloned())
            .unwrap_or_default();
        let quantity = draft
            .as_ref()
            .filter(|d| !d.quantity.is_empty())
            .map_or_else(|| "100".into(), |d| d.quantity.clone());
        let price = draft
            .as_ref()
            .map_or_else(|| "190.50".into(), |d| d.price.clone());
        let customer = draft.as_ref().map_or_default(|d| d.customer.clone());
        let additional = draft.as_ref().map_or_default(|d| d.additional.clone());
        let keep_open = if draft.as_ref().is_some_and(|d| d.keep_open) {
            "y".into()
        } else {
            "n".into()
        };
        self.modal = Some(FormModal {
            kind: ModalKind::NewOrder,
            title: "New Order Single (35=D) — Tab next, Enter send, Esc cancel".into(),
            fields: vec![
                ("Symbol (55)", symbol),
                ("SecurityID (48)", sec_id),
                ("IDSource (22: 4=ISIN 5=RIC 8=Exch)", id_source),
                ("Side (1=Buy 2=Sell 5=Short)", side),
                ("Type (1=Mkt 2=Lmt P=Peg)", order_type),
                ("HandlInst (21: 1=DMA 2=Algo 3=CARE)", handl_inst),
                ("Quantity (38)", quantity),
                ("Price (44)", price),
                ("Customer", customer),
                ("Extra Tags (Tag=Val;)", additional),
                ("Keep open (y/n)", keep_open),
            ],
            active: 0,
        });
    }

    fn open_add_profile_modal(&mut self) {
        self.modal = Some(FormModal {
            kind: ModalKind::AddProfile,
            title: "Add FIX Profile — Tab next, Enter save, Esc cancel".into(),
            fields: vec![
                ("Name", "QA Session".into()),
                ("Version (4.2/4.3/4.4)", "FIX.4.4".into()),
                ("SenderCompID", "CLIENT".into()),
                ("TargetCompID", "BROKER".into()),
                ("Role (initiator/acceptor)", "initiator".into()),
                ("Address (IP:port)", "127.0.0.1:9876".into()),
                ("Heartbeat (s)", "30".into()),
                ("QuickFIX XML (optional)", String::new()),
            ],
            active: 0,
        });
    }

    fn open_raw_tags_modal(&mut self) {
        let sample = if self.current_profile().is_none_or(|p| p.standard_orders) {
            "35=D|11=RAW-1|21=1|55=AAPL|54=1|38=100|40=2|44=195.50|59=0"
        } else {
            "35="
        };
        self.modal = Some(FormModal {
            kind: ModalKind::RawTags,
            title: "Send Raw FIX Message (| delimited) — Tab next, Enter send, Esc cancel".into(),
            fields: vec![
                ("Delimiter (|, soh, ;, tab)", "|".into()),
                ("Raw FIX Message", sample.into()),
                ("Fresh 11 ClOrdID (yes/no)", "no".into()),
                ("Auto 60 TransactTime (yes/no)", "yes".into()),
            ],
            active: 1,
        });
    }

    fn open_search_modal(&mut self) {
        self.modal = Some(FormModal {
            kind: ModalKind::Search,
            title: "Filter Timeline — Enter apply, Esc cancel".into(),
            fields: vec![("Search text", self.filter.text.clone())],
            active: 0,
        });
    }

    fn open_help_modal(&mut self) {
        self.modal = Some(FormModal {
            kind: ModalKind::Help,
            title: "FIXTester TUI Shortcuts — Press Esc or Enter to close".into(),
            fields: Vec::new(),
            active: 0,
        });
    }

    fn handle_modal_key(&mut self, key: KeyEvent) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        if modal.kind == ModalKind::Help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | '?')
            ) {
                self.modal = None;
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if let Some(m) = self.modal.take()
                    && m.kind == ModalKind::NewOrder
                {
                    self.persist_tui_order_draft(&m);
                }
            }
            KeyCode::Tab | KeyCode::Down => {
                if !modal.fields.is_empty() {
                    modal.active = (modal.active + 1) % modal.fields.len();
                }
            }
            KeyCode::BackTab | KeyCode::Up => {
                if !modal.fields.is_empty() {
                    modal.active = (modal.active + modal.fields.len() - 1) % modal.fields.len();
                }
            }
            KeyCode::Backspace => {
                if let Some((_, val)) = modal.fields.get_mut(modal.active) {
                    val.pop();
                }
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some((_, val)) = modal.fields.get_mut(modal.active) {
                    val.push(ch);
                }
            }
            KeyCode::Enter => {
                if let Some(m) = self.modal.take() {
                    self.submit_modal(&m);
                }
            }
            _ => {}
        }
    }

    fn submit_modal(&mut self, modal: &FormModal) {
        match modal.kind {
            ModalKind::Search => {
                self.filter.text = modal_field(modal, 0);
                let _ = self.reload();
                self.set_ok("Timeline filter updated.");
            }
            ModalKind::AddProfile => self.submit_profile_modal(modal),
            ModalKind::NewOrder => self.submit_order_modal(modal),
            ModalKind::RawTags => self.submit_tags_modal(modal),
            ModalKind::LoadConfig => self.submit_load_config_modal(modal),
            ModalKind::Help => {}
        }
    }

    fn sync_load_defaults(&mut self) {
        if self.load_config.initiator_profile_ids.is_empty()
            && let Some(p) = self.snap.profiles.iter().find(|p| p.role == "initiator")
        {
            self.load_config.initiator_profile_ids.push(p.id);
        }
        if self.load_config.acceptor_profile_ids.is_empty()
            && let Some(p) = self.snap.profiles.iter().find(|p| p.role == "acceptor")
        {
            self.load_config.acceptor_profile_ids.push(p.id);
        }
    }

    fn handle_load_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('L') | KeyCode::Esc => {
                self.load_mode = false;
                self.set_ok("Returned to Workstation view.");
            }
            KeyCode::Up => self.load_scroll = self.load_scroll.saturating_sub(1),
            KeyCode::Down => self.load_scroll = self.load_scroll.saturating_add(1),
            KeyCode::Home => self.load_scroll = 0,
            KeyCode::Left | KeyCode::Right => {
                if let Some(dma) = self.load_report.as_ref().and_then(|r| r.dma.as_ref()) {
                    let count = dma.charts.len().max(1);
                    let step = if key.code == KeyCode::Left {
                        count - 1
                    } else {
                        1
                    };
                    self.load_chart = (self.load_chart + step) % count;
                    self.load_scroll = 0;
                }
            }
            KeyCode::Char('c') => self.open_load_config_modal(),
            KeyCode::Char('g') => self.cycle_global_group(),
            KeyCode::Char('s') | KeyCode::Enter => {
                self.load_status = self.engine.load_status();
                if self.load_status.running {
                    self.engine.stop_load_test(false);
                    self.set_ok("Draining in-flight orders…");
                } else {
                    self.sync_load_defaults();
                    match self.engine.start_load_test(self.load_config.clone()) {
                        Ok(()) => {
                            self.load_status = self.engine.load_status();
                            self.load_scroll = 0;
                            self.load_chart = 0;
                            self.set_ok("Load benchmark started!");
                        }
                        Err(err) => self.set_err(err.to_string()),
                    }
                }
            }
            KeyCode::Char('x') => {
                self.engine.stop_load_test(true);
                self.set_ok("Load test aborted.");
            }
            KeyCode::Char('w') => {
                if let Some(rep) = &self.load_report {
                    match self.engine.export_load_report(&rep.id, "html") {
                        Ok((filename, _, bytes)) => {
                            let path = self.export_dir.join(filename);
                            match std::fs::write(&path, bytes) {
                                Ok(()) => self.set_ok(format!("Exported {}", path.display())),
                                Err(err) => self.set_err(err.to_string()),
                            }
                        }
                        Err(err) => self.set_err(err.to_string()),
                    }
                } else {
                    self.set_err("No benchmark report to export yet.");
                }
            }
            _ => {}
        }
    }

    fn cycle_global_group(&mut self) {
        let book = match self.engine.load_globals() {
            Ok(book) => book,
            Err(err) => return self.set_err(err.to_string()),
        };
        if book.groups.is_empty() {
            return self.set_err("No global groups. Save one with [c] → Save as global group.");
        }
        let group = &book.groups[self.global_idx % book.groups.len()];
        self.global_idx = (self.global_idx + 1) % book.groups.len();
        group.apply_to(&mut self.load_config.orders);
        self.set_ok(format!("Applied global group: {}", group.label));
    }

    fn load_count_and_duration(&self) -> (u64, f64) {
        match self.load_config.schedule {
            ScheduleKind::CountInDuration {
                count,
                duration_secs,
            } => (count, duration_secs),
            ScheduleKind::TargetRate {
                rate_per_sec,
                duration_secs,
            } =>
            {
                #[allow(
                    clippy::cast_precision_loss,
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss
                )]
                (
                    ((rate_per_sec as f64) * duration_secs).round() as u64,
                    duration_secs,
                )
            }
            ScheduleKind::MaxBurst { count } => (count, 0.0),
            ScheduleKind::StepLadder {
                end_rate,
                step_secs,
                ..
            } => (end_rate, step_secs),
        }
    }

    fn open_load_config_modal(&mut self) {
        let limit = |v: Option<u64>| v.map_or_else(String::new, |n| n.to_string());
        let sla = &self.load_config.sla;
        let (cnt, dur) = self.load_count_and_duration();
        self.modal = Some(FormModal {
            kind: ModalKind::LoadConfig,
            title: "Configure Load Test (Tab next · Enter Save · Esc Cancel)".into(),
            fields: vec![
                ("Order Count", cnt.to_string()),
                ("Duration (s, 0=Burst)", format!("{dur:.1}")),
                (
                    "Batch Size",
                    self.load_config.batching.batch_size.to_string(),
                ),
                ("Replace %", self.load_config.orders.replace_pct.to_string()),
                ("Cancel %", self.load_config.orders.cancel_pct.to_string()),
                (
                    "Broker Partials",
                    self.load_config.broker.partial_fills.to_string(),
                ),
                (
                    "Venue Delay µs",
                    self.load_config.broker.venue_delay_min_us.to_string(),
                ),
                ("Symbols", self.load_config.orders.symbols.clone()),
                ("Account (1)", self.load_config.orders.account.clone()),
                (
                    "Customers (109/448, comma list)",
                    self.load_config.orders.customer.clone(),
                ),
                (
                    "Additional FIX Tags",
                    self.load_config.orders.additional_tags.clone(),
                ),
                (
                    "Flush µs",
                    self.load_config.batching.flush_interval_us.to_string(),
                ),
                (
                    "Busy poll (1/0)",
                    u8::from(self.load_config.batching.busy_poll).to_string(),
                ),
                (
                    "DMA timing (1/0)",
                    u8::from(self.load_config.dma).to_string(),
                ),
                (
                    "DMA Pending New (1/0)",
                    u8::from(self.load_config.dma_pending_new).to_string(),
                ),
                ("Forward p99 µs", limit(sla.dma_forward_p99_us)),
                ("Ack return p99 µs", limit(sla.dma_ack_p99_us)),
                ("Fill return p99 µs", limit(sla.dma_fill_p99_us)),
                ("Forward + Ack p99 µs", limit(sla.dma_combined_p99_us)),
                ("End-to-end Ack p99 µs", limit(sla.max_p99_ack_us)),
                ("Save as global group", String::new()),
            ],
            active: 0,
        });
    }

    #[allow(clippy::too_many_lines)]
    fn submit_load_config_modal(&mut self, modal: &FormModal) {
        let count = modal_field(modal, 0)
            .trim()
            .parse::<u64>()
            .unwrap_or(1_000)
            .max(1);
        let dur = modal_field(modal, 1)
            .trim()
            .parse::<f64>()
            .unwrap_or(5.0)
            .max(0.0);
        self.load_config.schedule = if dur <= 0.0 {
            ScheduleKind::MaxBurst { count }
        } else {
            ScheduleKind::CountInDuration {
                count,
                duration_secs: dur,
            }
        };
        self.load_config.batching.batch_size = modal_field(modal, 2)
            .trim()
            .parse::<usize>()
            .unwrap_or(16)
            .clamp(1, 2048);
        self.load_config.orders.replace_pct = modal_field(modal, 3)
            .trim()
            .parse::<u8>()
            .unwrap_or(0)
            .min(100);
        self.load_config.orders.cancel_pct = modal_field(modal, 4)
            .trim()
            .parse::<u8>()
            .unwrap_or(0)
            .min(100);
        self.load_config.broker.partial_fills = modal_field(modal, 5)
            .trim()
            .parse::<u8>()
            .unwrap_or(0)
            .min(20);
        let delay = modal_field(modal, 6).trim().parse::<u64>().unwrap_or(0);
        self.load_config.broker.venue_delay_min_us = delay;
        self.load_config.broker.venue_delay_max_us = delay;
        let syms = modal_field(modal, 7);
        if !syms.trim().is_empty() {
            self.load_config.orders.symbols = syms;
        }
        modal_field(modal, 8)
            .trim()
            .clone_into(&mut self.load_config.orders.account);
        modal_field(modal, 9)
            .trim()
            .clone_into(&mut self.load_config.orders.customer);
        self.load_config.orders.additional_tags = modal_field(modal, 10);
        let batching = &mut self.load_config.batching;
        batching.flush_interval_us = modal_field(modal, 11)
            .trim()
            .parse()
            .unwrap_or(batching.flush_interval_us);
        batching.busy_poll = match modal_field(modal, 12).trim() {
            "1" => true,
            "0" => false,
            _ => batching.busy_poll,
        };
        self.load_config.dma = match modal_field(modal, 13).trim() {
            "1" => true,
            "0" => false,
            _ => self.load_config.dma,
        };
        if self.load_config.dma {
            self.load_config.orders.replace_pct = 0;
            self.load_config.orders.cancel_pct = 0;
        }
        self.load_config.dma_pending_new = modal_field(modal, 14).trim() == "1";
        let sla = &mut self.load_config.sla;
        sla.dma_forward_p99_us = modal_field(modal, 15).trim().parse().ok();
        sla.dma_ack_p99_us = modal_field(modal, 16).trim().parse().ok();
        sla.dma_fill_p99_us = modal_field(modal, 17).trim().parse().ok();
        sla.dma_combined_p99_us = modal_field(modal, 18).trim().parse().ok();
        sla.max_p99_ack_us = modal_field(modal, 19).trim().parse().ok();
        let label = modal_field(modal, 20);
        if label.trim().is_empty() {
            self.set_ok("Load configuration updated. Press 's' or Enter to start.");
            return;
        }
        let group = LoadGlobals::from_orders(&label, &self.load_config.orders);
        match self.engine.save_load_globals(group, false) {
            Ok(()) => self.set_ok(format!(
                "Load configuration updated and saved to global group '{}'.",
                label.trim()
            )),
            Err(err) => self.set_err(err.to_string()),
        }
    }

    fn submit_profile_modal(&mut self, modal: &FormModal) {
        let path = modal_field(modal, 7);
        let dictionary = if path.trim().is_empty() {
            Ok(DictionaryInput::Standard)
        } else {
            DictionaryInput::read(&path)
        };
        let dictionary = match dictionary {
            Ok(dictionary) => dictionary,
            Err(err) => return self.set_err(err.to_string()),
        };
        let input = ProfileInput {
            id: None,
            name: modal_field(modal, 0),
            version: modal_field(modal, 1),
            sender: modal_field(modal, 2),
            target: modal_field(modal, 3),
            role: modal_field(modal, 4),
            address: modal_field(modal, 5),
            heartbeat: modal_field(modal, 6).trim().parse().unwrap_or(30),
            dictionary,
        };
        match self.engine.save_profile(&input) {
            Ok(id) => {
                self.selected_profile = Some(id);
                self.set_ok("Profile saved.");
                let _ = self.reload();
            }
            Err(err) => self.set_err(err.to_string()),
        }
    }

    fn persist_tui_order_draft(&self, modal: &FormModal) {
        let Some(pid) = self.selected_profile else {
            return;
        };
        let mut optional = BTreeMap::new();
        for (tag, idx) in [(48, 1), (22, 2), (21, 5)] {
            let val = modal_field(modal, idx);
            if !val.trim().is_empty() {
                optional.insert(tag, val.trim().to_owned());
            }
        }
        let draft = LastOrderDraft {
            symbol: modal_field(modal, 0),
            side: modal_field(modal, 3),
            order_type: modal_field(modal, 4),
            quantity: modal_field(modal, 6),
            price: modal_field(modal, 7),
            customer: modal_field(modal, 8),
            additional: modal_field(modal, 9),
            optional,
            keep_open: parse_yes_no(&modal_field(modal, 10)),
            ..LastOrderDraft::default()
        };
        let _ = self.engine.save_order_draft(pid, &draft);
    }

    fn submit_order_modal(&mut self, modal: &FormModal) {
        let Some(pid) = self.selected_profile else {
            self.set_err("Select a profile first.");
            return;
        };
        let mut optional = BTreeMap::new();
        for (tag, idx) in [(48, 1), (22, 2), (21, 5)] {
            let val = modal_field(modal, idx);
            if !val.trim().is_empty() {
                optional.insert(tag, val.trim().to_owned());
            }
        }
        let keep_open = parse_yes_no(&modal_field(modal, 10));
        let req = OrderRequest {
            kind: "new".into(),
            symbol: modal_field(modal, 0),
            side: modal_field(modal, 3),
            order_type: modal_field(modal, 4),
            quantity: modal_field(modal, 6),
            price: modal_field(modal, 7),
            customer: modal_field(modal, 8),
            optional,
            additional: modal_field(modal, 9),
            keep_open,
            ..OrderRequest::default()
        };
        match self.engine.send_order(pid, req) {
            Ok(()) => {
                self.set_ok("Order sent.");
                if keep_open {
                    self.modal = Some(modal.clone());
                }
                let _ = self.reload();
            }
            Err(err) => {
                self.set_err(err.to_string());
                self.modal = Some(modal.clone());
            }
        }
    }

    fn submit_tags_modal(&mut self, modal: &FormModal) {
        let Some(pid) = self.selected_profile else {
            self.set_err("Select a profile first.");
            return;
        };
        let req = RawFixRequest {
            delimiter: modal_field(modal, 0),
            raw: modal_field(modal, 1),
            auto_cl_ord_id: parse_yes_no(&modal_field(modal, 2)),
            auto_transact_time: parse_yes_no(&modal_field(modal, 3)),
            ..RawFixRequest::default()
        };
        match self.engine.send_raw_fix(pid, &req) {
            Ok(()) => {
                self.set_ok("Raw FIX message sent.");
                let _ = self.reload();
            }
            Err(err) => {
                self.set_err(err.to_string());
                self.modal = Some(modal.clone());
            }
        }
    }
}

fn modal_field(modal: &FormModal, idx: usize) -> String {
    modal.fields.get(idx).map_or_default(|f| f.1.clone())
}

fn parse_yes_no(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "y" | "yes" | "1" | "true"
    )
}

fn step_index(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    if delta < 0 {
        current.saturating_sub(delta.unsigned_abs())
    } else {
        (current + delta.unsigned_abs()).min(len - 1)
    }
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    engine: Engine,
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
        self.engine.shutdown();
    }
}

/// Runs the interactive Terminal UI until `q` or `Ctrl+C`.
pub fn run(engine: &Engine) -> Result<()> {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let mut out = io::stdout();
        let _ = execute!(out, LeaveAlternateScreen);
        prev_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(err) = execute!(stdout, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(err.into());
    }
    let backend = CrosstermBackend::new(stdout);
    let terminal = match Terminal::new(backend) {
        Ok(term) => term,
        Err(err) => {
            let _ = disable_raw_mode();
            let mut out = io::stdout();
            let _ = execute!(out, LeaveAlternateScreen);
            return Err(err.into());
        }
    };
    let mut guard = TerminalGuard {
        terminal,
        engine: engine.clone(),
    };
    run_loop(&mut guard.terminal, engine.clone())
}

fn run_loop(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, engine: Engine) -> Result<()> {
    let mut app = TuiApp::new(engine)?;
    let mut last_purge = Instant::now();
    let mut dirty = true;
    while !app.quit {
        if app.poll() {
            dirty = true;
        }
        if dirty {
            terminal.draw(|frame| render::draw(frame, &app))?;
            dirty = false;
        }
        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) => {
                    app.handle_key(key);
                    dirty = true;
                }
                Event::Resize(_, _) => {
                    dirty = true;
                }
                _ => {}
            }
        }
        if last_purge.elapsed() >= Duration::from_secs(30) {
            let _ = app.engine.purge_tick();
            last_purge = Instant::now();
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn tui_renders_profiles_timeline_inspector_and_modals_on_test_backend() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("tui.sqlite3")).unwrap();
        let _ = engine
            .save_profile(&ProfileInput {
                id: None,
                name: "SSH Client".into(),
                version: "FIX.4.4".into(),
                sender: "SSH_INIT".into(),
                target: "OMS".into(),
                role: "initiator".into(),
                address: "127.0.0.1:9876".into(),
                heartbeat: 30,
                dictionary: crate::engine::DictionaryInput::Keep,
            })
            .unwrap();

        let mut app = TuiApp::new(engine.clone()).unwrap();
        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal.draw(|f| render::draw(f, &app)).unwrap();
        let buffer_text = buffer_to_string(terminal.backend().buffer());
        assert!(buffer_text.contains("FIXTester TUI"));
        assert!(buffer_text.contains("SSH Client"));

        // Open New Order modal, verify rendering, then close with Escape.
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        terminal.draw(|f| render::draw(f, &app)).unwrap();
        let modal_text = buffer_to_string(terminal.backend().buffer());
        assert!(modal_text.contains("New Order Single"));

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.modal.is_none());

        // Open Help modal in both normal and very short terminals (< 18 rows) without panicking.
        app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        terminal.draw(|f| render::draw(f, &app)).unwrap();
        let help_text = buffer_to_string(terminal.backend().buffer());
        for text in ["Shortcuts", crate::VERSION, crate::ABOUT, "Quit cleanly"] {
            assert!(help_text.contains(text), "{text}");
        }

        let mut short_term = Terminal::new(TestBackend::new(60, 10)).unwrap();
        short_term.draw(|f| render::draw(f, &app)).unwrap();

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Open Load & Benchmark Studio (`L`), open its config modal (`c`), render on normal & short terminals.
        app.handle_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::NONE));
        assert!(app.load_mode);
        terminal.draw(|f| render::draw(f, &app)).unwrap();
        let load_text = buffer_to_string(terminal.backend().buffer());
        assert!(load_text.contains("Load & Benchmark"));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        terminal.draw(|f| render::draw(f, &app)).unwrap();
        short_term.draw(|f| render::draw(f, &app)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::NONE));
        assert!(!app.load_mode);

        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(app.quit);
        engine.shutdown();
    }

    #[test]
    fn tui_load_tests_start_from_the_default_group_and_can_switch_or_save_groups() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("tui-globals.sqlite3")).unwrap();
        let group = |label: &str, symbols: &str| LoadGlobals {
            label: label.into(),
            symbols: symbols.into(),
            customer: format!("{label}-CUST"),
            account: String::new(),
            additional_tags: String::new(),
            suite: None,
        };
        engine
            .save_load_globals(group("Perf", "SPY"), false)
            .unwrap();
        engine.save_load_globals(group("UAT", "IBM"), true).unwrap();

        let mut app = TuiApp::new(engine.clone()).unwrap();
        assert_eq!(app.load_config.orders.symbols, "IBM");
        assert_eq!(app.load_config.orders.customer, "UAT-CUST");

        app.handle_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        assert_eq!(app.load_config.orders.symbols, "SPY");
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        assert_eq!(app.load_config.orders.symbols, "IBM");

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        let mut modal = app.modal.take().unwrap();
        modal.fields[7].1 = "TSLA".into();
        modal.fields[20].1 = "Desk".into();
        app.submit_load_config_modal(&modal);
        let book = engine.load_globals().unwrap();
        assert_eq!(book.group("Desk").unwrap().symbols, "TSLA");
        assert_eq!(book.group("UAT").unwrap().symbols, "IBM");
        assert_eq!(book.default_label, "UAT");
        engine.shutdown();
    }

    #[test]
    fn tui_adds_a_profile_with_its_own_dictionary_and_offers_only_raw_fix() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("venue.xml");
        std::fs::write(&file, crate::dialect::tests::VENUE).unwrap();
        let engine = Engine::open(&dir.path().join("venue.sqlite3")).unwrap();
        let mut app = TuiApp::new(engine.clone()).unwrap();

        press(&mut app, KeyCode::Char('p'));
        to_field(&mut app, 7);
        type_text(&mut app, "/missing/venue.xml");
        press(&mut app, KeyCode::Enter);
        assert!(app.notice_error, "{}", app.notice);
        assert!(engine.profiles().unwrap().is_empty());

        press(&mut app, KeyCode::Char('p'));
        to_field(&mut app, 7);
        type_text(&mut app, file.to_str().unwrap());
        press(&mut app, KeyCode::Enter);
        assert!(!app.notice_error, "{}", app.notice);
        let mut terminal = Terminal::new(TestBackend::new(140, 36)).unwrap();
        terminal.draw(|f| render::draw(f, &app)).unwrap();
        let screen = buffer_to_string(terminal.backend().buffer());
        assert!(screen.contains("FIX.4.4 (venue.xml)"), "{screen}");

        press(&mut app, KeyCode::Char('n'));
        assert!(app.modal.is_none() && app.notice_error);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.modal.as_ref().unwrap().fields[1].1, "35=");
        engine.shutdown();
    }

    /// The basic trading path must keep working from the keyboard: connect a loopback pair,
    /// `n` sends a new order, the acceptor acks it with `a`, the blotter shows NEW, `c` cancels.
    #[test]
    fn tui_basic_trading_journey_connect_order_ack_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("journey.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let mut app = TuiApp::new(engine.clone()).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();

        select_profile(&mut app, pair.acceptor_id);
        press(&mut app, KeyCode::Char('s'));
        select_profile(&mut app, pair.initiator_id);
        press(&mut app, KeyCode::Char('s'));
        wait_until(&mut app, |app| {
            app.current_profile().is_some_and(|p| p.active)
        });

        press(&mut app, KeyCode::Char('n'));
        terminal.draw(|f| render::draw(f, &app)).unwrap();
        assert!(buffer_to_string(terminal.backend().buffer()).contains("New Order Single"));
        press(&mut app, KeyCode::Enter);
        assert!(app.modal.is_none());
        assert_eq!(app.notice, "Order sent.");

        select_profile(&mut app, pair.acceptor_id);
        wait_until(&mut app, |app| app.visible_blotter().len() == 1);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('a'));
        assert!(!app.notice_error, "{}", app.notice);

        press(&mut app, KeyCode::BackTab);
        select_profile(&mut app, pair.initiator_id);
        wait_until(&mut app, |app| {
            app.visible_blotter()
                .first()
                .is_some_and(|o| o.ord_status == "0")
        });
        terminal.draw(|f| render::draw(f, &app)).unwrap();
        let screen = buffer_to_string(terminal.backend().buffer());
        assert!(
            screen.lines().any(|line| line.contains("AAPL")
                && line.contains("0/100")
                && line.contains("New")),
            "{screen}"
        );

        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('c'));
        assert!(!app.notice_error, "{}", app.notice);
        let filter = Filter::default();
        wait_until(&mut app, |_| {
            engine
                .snapshot(Some(pair.acceptor_id), &filter, None)
                .unwrap()
                .entries
                .iter()
                .any(|e| e.kind == "F" && e.direction == "RX")
        });
        engine.shutdown();
    }

    fn render(app: &TuiApp, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| render::draw(f, app)).unwrap();
        buffer_to_string(terminal.backend().buffer())
    }

    fn type_text(app: &mut TuiApp, text: &str) {
        for ch in text.chars() {
            press(app, KeyCode::Char(ch));
        }
    }

    /// Empties the active field of the open modal.
    fn clear_field(app: &mut TuiApp) {
        let active = app.modal.as_ref().unwrap().active;
        for _ in 0..app.modal.as_ref().unwrap().fields[active].1.len() {
            press(app, KeyCode::Backspace);
        }
    }

    /// Moves the open modal to field `index`.
    fn to_field(app: &mut TuiApp, index: usize) {
        for _ in 0..app.modal.as_ref().unwrap().fields.len() {
            if app.modal.as_ref().unwrap().active == index {
                return;
            }
            press(app, KeyCode::Tab);
        }
        assert_eq!(app.modal.as_ref().unwrap().active, index);
    }

    /// Starts the loopback acceptor, then the initiator once the acceptor listens.
    fn connect_pair(app: &mut TuiApp, pair: &crate::store::LoopbackPair) {
        select_profile(app, pair.acceptor_id);
        press(app, KeyCode::Char('s'));
        wait_until(app, |app| {
            app.current_profile()
                .is_some_and(|p| p.state == crate::status::SessionState::Listening)
        });
        select_profile(app, pair.initiator_id);
        press(app, KeyCode::Char('s'));
        wait_until(app, |app| app.current_profile().is_some_and(|p| p.active));
    }

    /// Pipe text of each timeline entry that the app shows for the selected profile.
    fn shown_pipes(app: &TuiApp, engine: &Engine) -> Vec<String> {
        let pid = app.selected_profile.unwrap();
        app.snap
            .entries
            .iter()
            .map(|e| engine.inspect_entry(pid, e.id).unwrap().pipe_text)
            .collect()
    }

    /// `p` saves a profile from its dialog; a bad address saves nothing and says why.
    #[test]
    fn tui_profile_dialog_adds_a_profile_and_reports_a_bad_address() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("add.sqlite3")).unwrap();
        let mut app = TuiApp::new(engine.clone()).unwrap();
        press(&mut app, KeyCode::Char('p'));
        assert!(render(&app, 120, 36).contains("Add FIX Profile"));
        clear_field(&mut app);
        type_text(&mut app, "Desk A");
        to_field(&mut app, 5);
        clear_field(&mut app);
        type_text(&mut app, "127.0.0.1:9911");
        press(&mut app, KeyCode::Enter);
        assert!(app.modal.is_none());
        assert_eq!(app.notice, "Profile saved.");
        let profiles = engine.profiles().unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "Desk A");
        assert_eq!(profiles[0].address, "127.0.0.1:9911");
        assert_eq!(app.selected_profile, Some(profiles[0].id));

        press(&mut app, KeyCode::Char('p'));
        to_field(&mut app, 2);
        type_text(&mut app, "2");
        to_field(&mut app, 5);
        clear_field(&mut app);
        type_text(&mut app, "nowhere");
        press(&mut app, KeyCode::Enter);
        assert!(app.notice_error);
        assert!(app.notice.contains("IP:port"), "{}", app.notice);
        assert_eq!(engine.profiles().unwrap().len(), 1);
        engine.shutdown();
    }

    /// `/` keeps only the timeline entries with the search text, and `e` only the errors.
    #[test]
    fn tui_timeline_search_and_errors_only_filter_the_entries() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("filter.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let mut app = TuiApp::new(engine.clone()).unwrap();
        connect_pair(&mut app, &pair);
        for (sent, symbol) in ["TLA", "TLB"].into_iter().enumerate() {
            press(&mut app, KeyCode::Char('n'));
            clear_field(&mut app);
            type_text(&mut app, symbol);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.notice, "Order sent.");
            wait_until(&mut app, |app| app.visible_blotter().len() > sent);
        }
        select_profile(&mut app, pair.acceptor_id);
        wait_until(&mut app, |app| app.visible_blotter().len() == 2);
        press(&mut app, KeyCode::Tab);
        let tlb = app
            .visible_blotter()
            .iter()
            .position(|o| o.symbol == "TLB")
            .unwrap();
        while app.blotter_idx != tlb {
            press(&mut app, KeyCode::Down);
        }
        press(&mut app, KeyCode::Char('x'));
        assert!(!app.notice_error, "{}", app.notice);
        press(&mut app, KeyCode::BackTab);
        select_profile(&mut app, pair.initiator_id);
        wait_until(&mut app, |app| {
            app.visible_blotter().iter().any(|o| o.ord_status == "8")
        });

        let all = app.snap.entries.len();
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "TLB");
        press(&mut app, KeyCode::Enter);
        let found = shown_pipes(&app, &engine);
        assert!(!found.is_empty() && found.len() < all, "{found:?}");
        assert!(found.iter().all(|pipe| pipe.contains("TLB")), "{found:?}");

        press(&mut app, KeyCode::Char('/'));
        clear_field(&mut app);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('e'));
        let errors = shown_pipes(&app, &engine);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("|35=8|") && errors[0].contains("|39=8|"),
            "{errors:?}"
        );
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(app.snap.entries.len(), all);
        engine.shutdown();
    }

    /// The Load Studio opens with `L`, runs with `s`, and `w` writes the HTML report.
    #[test]
    fn tui_load_studio_runs_and_exports_the_html_report() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("studio.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let mut app = TuiApp::new(engine.clone()).unwrap();
        app.export_dir = dir.path().to_owned();
        press(&mut app, KeyCode::Char('L'));
        assert!(app.load_mode);
        press(&mut app, KeyCode::Char('w'));
        assert!(app.notice_error);
        assert_eq!(app.notice, "No benchmark report to export yet.");

        app.load_config.name = "TUI studio run".into();
        app.load_config.initiator_profile_ids = vec![pair.initiator_id];
        app.load_config.acceptor_profile_ids = vec![pair.acceptor_id];
        app.load_config.schedule = ScheduleKind::MaxBurst { count: 20 };
        app.load_config.warmup_secs = 0.0;
        app.load_config.drain_timeout_secs = 3.0;
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.notice, "Load benchmark started!");
        let since = Instant::now();
        while app.load_status.running
            || app
                .load_report
                .as_ref()
                .is_none_or(|r| r.name != "TUI studio run")
        {
            assert!(since.elapsed() < Duration::from_secs(20), "{}", app.notice);
            std::thread::sleep(Duration::from_millis(20));
            app.poll();
        }
        press(&mut app, KeyCode::Char('w'));
        assert!(!app.notice_error, "{}", app.notice);
        let file = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "html"))
            .expect("an exported HTML report");
        assert!(
            app.notice
                .ends_with(&*file.file_name().unwrap().to_string_lossy())
        );
        let html = std::fs::read_to_string(&file).unwrap();
        assert!(html.contains("<html") && html.contains("TUI studio run"));
        engine.shutdown();
    }

    fn press(app: &mut TuiApp, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    /// Moves the Profiles selection to `id`. Focus must be on Profiles.
    fn select_profile(app: &mut TuiApp, id: i64) {
        assert_eq!(app.focus, Focus::Profiles);
        let len = app.snap.profiles.len();
        for step in 0..2 * len {
            if app.selected_profile == Some(id) {
                return;
            }
            press(
                app,
                if step < len {
                    KeyCode::Down
                } else {
                    KeyCode::Up
                },
            );
        }
        assert_eq!(app.selected_profile, Some(id));
    }

    fn wait_until(app: &mut TuiApp, done: impl Fn(&TuiApp) -> bool) {
        let since = Instant::now();
        while !done(app) {
            assert!(
                since.elapsed() < Duration::from_secs(5),
                "timed out: {}",
                app.notice
            );
            std::thread::sleep(Duration::from_millis(20));
            app.poll();
        }
    }

    fn buffer_to_string(buf: &ratatui::buffer::Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }
}
