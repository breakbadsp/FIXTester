mod additional;
mod automation;
mod bulk;
pub(super) mod execution;
mod grouped;
mod multileg;
mod order;
mod raw;
mod templates;

use std::path::PathBuf;
use std::sync::mpsc::sync_channel;

use egui::{self, Key, Modifiers, RichText};
use fix_dict::Version;
use fix_session::Role;
use fixtester_desktop::design::{field, radius, space};
use fixtester_desktop::dialect::SessionDictionary;
use fixtester_desktop::model::inspect::export_chain_rows;
use fixtester_desktop::model::multileg::{MultilegAction, MultilegAssetClass, MultilegTicket};
use fixtester_desktop::model::raw::RawFixOptions;
use fixtester_desktop::model::templates::{LastOrderDraft, OrderTemplate};
use fixtester_desktop::model::{Order, OrderKind, OrderValues, Profile};
use fixtester_desktop::store::{Direction, Reset, SavedProfile};
use fixtester_desktop::transport::Send;
use fixtester_desktop::{Result, invalid};

use super::Workspace;
use super::kit::{self, ButtonKind};
use super::theme::{self, Palette};

pub(super) use bulk::{BulkReplaceDraft, CancelAllDraft};

pub(super) enum Dialog {
    Profile(ProfileDraft),
    Order(Box<OrderDraft>),
    Multileg(Box<multileg::MultilegDraft>),
    Raw(Box<raw::RawDraft>),
    Grouped(grouped::GroupedDraft),
    Execution(Box<execution::ExecutionDraft>),
    Automation(i64),
    Reset(i64),
    Export(String),
    SaveLayout(String),
    ExportTemplates(String),
    ImportTemplates(String),
    BulkReplace(Box<BulkReplaceDraft>),
    CancelAll(Box<CancelAllDraft>),
}

pub(super) struct ProfileDraft {
    id: Option<i64>,
    name: String,
    version: Version,
    sender: String,
    target: String,
    role: Role,
    address: String,
    heartbeat: String,
    /// The profile uses a loaded dictionary: `path`, or `dictionary` when `path` is empty.
    custom: bool,
    path: String,
    dictionary: Option<SessionDictionary>,
}

impl Default for ProfileDraft {
    fn default() -> Self {
        Self {
            id: None,
            name: String::new(),
            version: Version::Fix44,
            sender: String::new(),
            target: String::new(),
            role: Role::Initiator,
            address: "127.0.0.1:9876".into(),
            heartbeat: "30".into(),
            custom: false,
            path: String::new(),
            dictionary: None,
        }
    }
}

impl From<&SavedProfile> for ProfileDraft {
    fn from(saved: &SavedProfile) -> Self {
        let profile = &saved.profile;
        Self {
            id: Some(saved.id),
            name: profile.name.clone(),
            version: profile.version,
            sender: profile.sender.clone(),
            target: profile.target.clone(),
            role: profile.role,
            address: profile.address.to_string(),
            heartbeat: profile.heartbeat.to_string(),
            custom: profile.dictionary.is_some(),
            path: String::new(),
            dictionary: profile.dictionary.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum OrderPanelMode {
    #[default]
    None,
    Customize,
    SaveTemplate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PresetInput {
    #[default]
    Preset,
    Custom,
}

pub(super) struct OrderDraft {
    pub(super) id: i64,
    pub(super) version: Version,
    pub(super) order: Order,
    pub(super) additional: String,
    pub(super) recalled_symbol: String,
    pub(super) selected_reference: bool,
    pub(super) focus: bool,
    pub(super) waiting: Option<u64>,
    pub(super) keep_open: bool,
    pub(super) handl_inst_input: PresetInput,
    pub(super) id_source_input: PresetInput,
    pub(super) panel: OrderPanelMode,
    pub(super) template_name: String,
    pub(super) save_name: String,
}

pub(super) fn handl_inst_input(values: &OrderValues) -> PresetInput {
    let custom = values.optional.get(&21).is_some_and(|val| {
        let trimmed = val.trim();
        !trimmed.is_empty() && !matches!(trimmed, "1" | "2" | "3")
    });
    if custom {
        PresetInput::Custom
    } else {
        PresetInput::Preset
    }
}

pub(super) fn id_source_input(values: &OrderValues) -> PresetInput {
    let custom = values.optional.get(&22).is_some_and(|val| {
        let trimmed = val.trim();
        !trimmed.is_empty() && !matches!(trimmed, "1" | "2" | "4" | "5" | "8" | "A")
    });
    if custom {
        PresetInput::Custom
    } else {
        PresetInput::Preset
    }
}

impl Workspace {
    pub(super) fn open_order(&mut self, kind: OrderKind, from_row: bool) {
        if !self.standard_orders() {
            return;
        }
        if from_row
            && kind != OrderKind::New
            && let Some(action) = match kind {
                OrderKind::Replace => Some(MultilegAction::Replace),
                OrderKind::Cancel => Some(MultilegAction::Cancel),
                OrderKind::New => None,
            }
            && self.try_open_multileg_from_row(action)
        {
            return;
        }
        let Some(saved) = self.selected() else {
            return;
        };
        let (id, version) = (saved.id, saved.profile.version);
        self.notice.clear();
        let mut order = Order::new(kind, OrderValues::default(), String::new());
        let mut selected_reference = false;
        let mut additional = String::new();
        let mut keep_open = false;
        let (mut template_name, mut save_name) = (String::new(), String::new());
        if kind == OrderKind::New {
            self.reload_templates();
            match self.store.load_order_draft(id) {
                Ok(Some(saved)) => {
                    additional.clone_from(&saved.additional);
                    keep_open = saved.keep_open;
                    template_name.clone_from(&saved.template_name);
                    save_name.clone_from(&saved.template_name);
                    order.values = saved.into_values();
                }
                Ok(None) => {}
                Err(error) => self.notice = error.to_string(),
            }
        } else {
            if kind == OrderKind::Replace {
                keep_open = self.store.load_replace_keep_open(id);
            }
            if from_row {
                match self.order_from_row(kind) {
                    Ok(Some(selected)) => {
                        order = selected;
                        selected_reference = true;
                    }
                    Ok(None) => {}
                    Err(error) => self.notice = error.to_string(),
                }
            }
        }
        let handl_inst_input = handl_inst_input(&order.values);
        let id_source_input = id_source_input(&order.values);
        self.open_dialog(Dialog::Order(Box::new(OrderDraft {
            id,
            version,
            recalled_symbol: order.values.symbol.clone(),
            selected_reference,
            order,
            additional,
            focus: true,
            waiting: None,
            keep_open,
            handl_inst_input,
            id_source_input,
            panel: OrderPanelMode::None,
            template_name,
            save_name,
        })));
    }

    pub(super) fn open_order_template(&mut self, tpl: &OrderTemplate) {
        if !self.standard_orders() {
            return;
        }
        let Some(saved) = self.selected() else {
            return;
        };
        let id = saved.id;
        let version = saved.profile.version;
        self.notice.clear();
        self.reload_templates();
        let keep_open = self
            .store
            .load_order_draft(id)
            .ok()
            .flatten()
            .is_some_and(|draft| draft.keep_open);
        let order = Order::new(OrderKind::New, tpl.values.clone(), String::new());
        let handl_inst_input = handl_inst_input(&order.values);
        let id_source_input = id_source_input(&order.values);
        self.open_dialog(Dialog::Order(Box::new(OrderDraft {
            id,
            version,
            recalled_symbol: order.values.symbol.clone(),
            selected_reference: false,
            order,
            additional: tpl.additional.clone(),
            focus: true,
            waiting: None,
            keep_open,
            handl_inst_input,
            id_source_input,
            panel: OrderPanelMode::None,
            template_name: tpl.name.clone(),
            save_name: tpl.name.clone(),
        })));
    }

    pub(super) fn persist_order_draft(&self, draft: &OrderDraft) {
        match draft.order.kind {
            OrderKind::New => {
                let state = LastOrderDraft::from_values(
                    draft.order.values.clone(),
                    draft.additional.clone(),
                    draft.template_name.clone(),
                    draft.keep_open,
                );
                let _ = self.store.save_order_draft(draft.id, &state);
            }
            OrderKind::Replace => {
                let _ = self.store.save_replace_keep_open(draft.id, draft.keep_open);
            }
            OrderKind::Cancel => {}
        }
    }

    fn order_from_row(&self, kind: OrderKind) -> Result<Option<Order>> {
        let Some(saved) = self.selected() else {
            return Ok(None);
        };
        let Some(entry) = self.selected_row.and_then(|id| self.history_row(id)) else {
            return Ok(None);
        };
        if entry.direction != Direction::Sent
            || entry.status != "Sent"
            || !matches!(entry.kind.as_str(), "D" | "G")
        {
            return Ok(None);
        }
        let mut decoder = saved.profile.dialect().decoder();
        let message = decoder
            .decode(&entry.raw)
            .map_err(|error| invalid(format!("Cannot read selected order: {error:?}")))?;
        Order::from_sent(kind, saved.profile.version, message).map(Some)
    }

    pub(super) fn open_multileg(
        &mut self,
        asset_class: MultilegAssetClass,
        action: MultilegAction,
    ) {
        if !self.standard_orders() {
            return;
        }
        let Some(saved) = self.selected() else {
            return;
        };
        if saved.profile.version == Version::Fix42 {
            return;
        }
        let mut ticket = MultilegTicket::default_for(asset_class);
        ticket.action = action;
        self.open_dialog(Dialog::Multileg(Box::new(multileg::MultilegDraft {
            id: saved.id,
            version: saved.profile.version,
            ticket,
            additional: String::new(),
            keep_open: false,
            waiting: None,
        })));
        self.notice.clear();
    }

    fn try_open_multileg_from_row(&mut self, action: MultilegAction) -> bool {
        let Some(saved) = self.selected() else {
            return false;
        };
        if saved.profile.version == Version::Fix42 {
            return false;
        }
        let Some(entry) = self.selected_row.and_then(|id| self.history_row(id)) else {
            return false;
        };
        if entry.direction != Direction::Sent
            || entry.status != "Sent"
            || !matches!(entry.kind.as_str(), "AB" | "AC")
        {
            return false;
        }
        let mut decoder = saved.profile.dialect().decoder();
        let Ok(message) = decoder.decode(&entry.raw) else {
            return false;
        };
        let Ok(ticket) = MultilegTicket::from_sent(action, saved.profile.version, message) else {
            return false;
        };
        self.open_dialog(Dialog::Multileg(Box::new(multileg::MultilegDraft {
            id: saved.id,
            version: saved.profile.version,
            ticket,
            additional: String::new(),
            keep_open: false,
            waiting: None,
        })));
        self.notice.clear();
        true
    }

    pub(super) fn open_raw(&mut self) {
        self.open_raw_with(String::new(), RawFixOptions::default());
    }

    pub(super) fn open_raw_with(&mut self, text: String, options: RawFixOptions) {
        if let Some(saved) = self.selected() {
            self.open_dialog(Dialog::Raw(Box::new(raw::RawDraft {
                id: saved.id,
                dialect: saved.profile.dialect(),
                sender: saved.profile.sender.clone(),
                target: saved.profile.target.clone(),
                text,
                options,
                keep_open: false,
                focus: true,
                waiting: None,
            })));
            self.notice.clear();
        }
    }

    pub(super) fn show_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        if self.send_finished(&mut dialog) {
            self.refresh = true;
            if let Dialog::Order(draft) = &dialog {
                self.persist_order_draft(draft);
            }
            let keep_open = matches!(&dialog, Dialog::Order(draft) if draft.keep_open)
                || matches!(&dialog, Dialog::Multileg(draft) if draft.keep_open)
                || matches!(&dialog, Dialog::Raw(draft) if draft.keep_open);
            if !keep_open {
                return;
            }
        }
        let p = self.palette();
        let pending = is_pending(&dialog);
        let title = dialog_title(&dialog);
        let width = dialog_width(&dialog);
        let glow_t = theme::flash_factor(self.motion.dialog_opened_at, 240.0);
        let border = theme::lerp_color(p.border_strong, p.accent, glow_t * 0.85);
        let frame = egui::Frame::window(&ctx.global_style())
            .fill(p.surface)
            .stroke(egui::Stroke::new(1.0 + glow_t * 0.6, border))
            .corner_radius(radius::LG);
        let mut window_open = true;
        let mut body_open = true;
        egui::Window::new(title)
            .id(egui::Id::unique("floating-dialog"))
            .frame(frame)
            .open(&mut window_open)
            .collapsible(false)
            .resizable(true)
            .default_width(width)
            .default_pos(default_dialog_pos(ctx, width))
            .show(ctx, |ui| {
                ui.set_min_width(width);
                if pending {
                    ui.heading("Sending message");
                    ui.spinner();
                    return;
                }
                body_open = self.render_dialog_body(ui, &mut dialog);
                if !self.notice.is_empty() && additional::error(&self.notice).is_none() {
                    ui.label(RichText::new(&self.notice).color(p.sell_bright));
                }
            });
        let open = window_open && body_open;
        if open
            && (pending || !ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)))
        {
            self.dialog = Some(dialog);
        } else {
            if let Dialog::Execution(draft) = &dialog {
                self.persist_execution_edits(draft);
            } else if let Dialog::Order(draft) = &dialog {
                self.persist_order_draft(draft);
            }
            if self.dialog.is_none() {
                self.notice.clear();
            }
        }
    }

    fn render_dialog_body(&mut self, ui: &mut egui::Ui, dialog: &mut Dialog) -> bool {
        match dialog {
            Dialog::Order(draft) => self.order_dialog(ui, draft),
            Dialog::Multileg(draft) => self.multileg_dialog(ui, draft),
            Dialog::Raw(draft) => self.raw_dialog(ui, draft),
            Dialog::Grouped(draft) => self.grouped_dialog(ui, draft),
            Dialog::Execution(draft) => self.execution_dialog(ui, draft),
            Dialog::Profile(draft) => self.profile_dialog(ui, draft),
            Dialog::Automation(id) => self.automation_dialog(ui, *id),
            Dialog::Reset(id) => self.reset_dialog(ui, *id),
            Dialog::Export(path) => self.export_dialog(ui, path),
            Dialog::SaveLayout(name) => self.save_layout_dialog(ui, name),
            Dialog::ExportTemplates(path) => self.export_templates_dialog(ui, path),
            Dialog::ImportTemplates(path) => self.import_templates_dialog(ui, path),
            Dialog::BulkReplace(draft) => self.bulk_replace_dialog(ui, draft),
            Dialog::CancelAll(draft) => self.cancel_all_dialog(ui, draft),
        }
    }

    fn send_finished(&mut self, dialog: &mut Dialog) -> bool {
        let (id, waiting) = match dialog {
            Dialog::Order(draft) => (draft.id, &mut draft.waiting),
            Dialog::Multileg(draft) => (draft.id, &mut draft.waiting),
            Dialog::Raw(draft) => (draft.id, &mut draft.waiting),
            Dialog::Grouped(draft) => (draft.id, &mut draft.waiting),
            Dialog::Execution(draft) => (draft.id, &mut draft.waiting),
            _ => return false,
        };
        let (Some(previous), Some(status)) = (*waiting, self.sessions.status(id)) else {
            return false;
        };
        if status.completed > previous {
            *waiting = None;
            if let Some(error) = status.send_error {
                self.notice = error;
                return false;
            }
            self.notice.clear();
            return true;
        }
        if !self.sessions.is_running(id) {
            *waiting = None;
            self.notice = status.notice;
        }
        false
    }

    pub(super) fn queue(&self, id: i64, message: Send, additional: &str) -> Result<u64> {
        let epoch = self
            .sessions
            .status(id)
            .map_or(0, |status| status.completed);
        self.sessions
            .send_with_additional_tags(id, message, additional)?;
        Ok(epoch)
    }

    fn profile_dialog(&mut self, ui: &mut egui::Ui, draft: &mut ProfileDraft) -> bool {
        profile_fields(ui, &self.palette(), draft);
        match submit(ui, &self.palette(), "Save profile") {
            Some(false) => false,
            Some(true) => match self.save_profile(draft) {
                Ok(()) => false,
                Err(error) => {
                    self.notice = error.to_string();
                    true
                }
            },
            None => true,
        }
    }

    fn save_profile(&mut self, draft: &ProfileDraft) -> Result<()> {
        if let Some(id) = draft.id {
            self.sessions.require_stopped(id)?;
        }
        let dictionary = match (draft.custom, draft.path.trim()) {
            (false, _) => None,
            (true, "") => Some(draft.dictionary.clone().ok_or_else(|| {
                invalid("Enter the path of the QuickFIX XML dictionary, or select Standard.")
            })?),
            (true, path) => Some(SessionDictionary::read(draft.version, path)?),
        };
        let profile = Profile {
            name: draft.name.trim().into(),
            version: draft.version,
            sender: draft.sender.trim().into(),
            target: draft.target.trim().into(),
            role: draft.role,
            address: draft.address.trim().parse().map_err(|_| {
                invalid("Enter a numeric address and port, for example 127.0.0.1:9876.")
            })?,
            heartbeat: draft
                .heartbeat
                .parse()
                .map_err(|_| invalid("Enter the heartbeat in whole seconds."))?,
            dictionary,
        };
        let id = self.store.save_profile(draft.id, &profile)?;
        self.profiles = self.store.profiles()?;
        self.disarm_automation(id);
        self.select(id);
        Ok(())
    }

    fn reset_dialog(&mut self, ui: &mut egui::Ui, id: i64) -> bool {
        let unconfirmed = self
            .store
            .checkpoint(id)
            .is_ok_and(|checkpoint| checkpoint.reset == Reset::Unconfirmed);
        if unconfirmed {
            ui.label("The peer did not confirm the last reset Logon. If the peer applied that reset, keep the reserved numbers. If not, reset to 1 again.");
            if ui.button("Keep reserved numbers").clicked() {
                let kept = self.sessions.keep_reset_numbers(&self.store, id);
                return self.finish_reset(id, kept);
            }
        }
        ui.label("This sets the next send and receive numbers to 1. Set up the peer to use ResetSeqNumFlag=Y on the next Logon.");
        match submit(ui, &self.palette(), "Reset to 1") {
            Some(false) => false,
            Some(true) => {
                let reset = self.sessions.reset(&self.store, id);
                self.finish_reset(id, reset)
            }
            None => true,
        }
    }

    /// Returns true to keep the dialog open after an error.
    fn finish_reset(&mut self, id: i64, result: Result<()>) -> bool {
        match result {
            Ok(()) => {
                self.disarm_automation(id);
                false
            }
            Err(error) => {
                self.notice = error.to_string();
                true
            }
        }
    }

    fn export_dialog(&mut self, ui: &mut egui::Ui, filename: &mut String) -> bool {
        ui.label("Exports captured bytes in timeline order to a new file.");
        ui.add(
            egui::TextEdit::singleline(filename)
                .desired_width(field::XXL)
                .char_limit(4096)
                .hint_text("Path to a new .fix file"),
        );
        match submit(ui, &self.palette(), "Export") {
            Some(false) => false,
            Some(true) => match self.begin_export(filename) {
                Ok(()) => false,
                Err(error) => {
                    self.notice = error.to_string();
                    true
                }
            },
            None => true,
        }
    }

    fn begin_export(&mut self, filename: &str) -> Result<()> {
        let id = self.selected.ok_or_else(|| invalid("Select a profile."))?;
        if filename.trim().is_empty() {
            return Err(invalid("Enter an export path."));
        }
        let file = PathBuf::from(filename);
        let open = self.store.connector();
        let mut filter = self.filter.clone();
        if let Some(root) = self.order_chain.clone() {
            match export_chain_rows(&self.blotter, &root) {
                Ok(rows) => filter.chain = Some(rows),
                Err(error) => {
                    self.show_order_chain(None);
                    return Err(error);
                }
            }
        }
        let (tx, rx) = sync_channel(1);
        std::thread::Builder::new()
            .name("fix-export".into())
            .spawn(move || {
                let _ = tx.send(open().and_then(|store| store.export(id, &filter, &file)));
            })?;
        self.exporting = Some(rx);
        Ok(())
    }
}

fn is_pending(dialog: &Dialog) -> bool {
    match dialog {
        Dialog::Order(draft) => draft.waiting.is_some(),
        Dialog::Multileg(draft) => draft.waiting.is_some(),
        Dialog::Raw(draft) => draft.waiting.is_some(),
        Dialog::Grouped(draft) => draft.waiting.is_some(),
        Dialog::Execution(draft) => draft.waiting.is_some(),
        _ => false,
    }
}

fn dialog_title(dialog: &Dialog) -> &'static str {
    match dialog {
        Dialog::Order(draft) => match draft.order.kind {
            OrderKind::New => "New order (35=D)",
            OrderKind::Replace => "Replace order (35=G)",
            OrderKind::Cancel => "Cancel order (35=F)",
        },
        Dialog::Multileg(draft) => match (draft.ticket.asset_class, draft.ticket.action) {
            (MultilegAssetClass::Options, MultilegAction::New) => "Multileg Options — New (35=AB)",
            (MultilegAssetClass::Options, MultilegAction::Replace) => {
                "Multileg Options — Replace (35=AC)"
            }
            (MultilegAssetClass::Options, MultilegAction::Cancel) => {
                "Multileg Options — Cancel (35=F)"
            }
            (MultilegAssetClass::Futures, MultilegAction::New) => "Multileg Futures — New (35=AB)",
            (MultilegAssetClass::Futures, MultilegAction::Replace) => {
                "Multileg Futures — Replace (35=AC)"
            }
            (MultilegAssetClass::Futures, MultilegAction::Cancel) => {
                "Multileg Futures — Cancel (35=F)"
            }
        },
        Dialog::Raw(_) => "Send Raw FIX message",
        Dialog::Grouped(_) => "Grouped order",
        Dialog::Execution(_) => "Execution report",
        Dialog::Profile(draft) => {
            if draft.id.is_some() {
                "Edit profile"
            } else {
                "Add session profile"
            }
        }
        Dialog::Automation(_) => "Acceptor automation",
        Dialog::Reset(_) => "Reset sequence numbers?",
        Dialog::Export(_) => "Export matching FIX bytes",
        Dialog::SaveLayout(_) => "Save workspace layout",
        Dialog::ExportTemplates(_) => "Export order templates",
        Dialog::ImportTemplates(_) => "Import order templates",
        Dialog::BulkReplace(draft) if draft.scope == "all" => "Replace all orders",
        Dialog::BulkReplace(_) => "Replace selected orders",
        Dialog::CancelAll(_) => "Cancel all orders?",
    }
}

fn dialog_width(dialog: &Dialog) -> f32 {
    match dialog {
        Dialog::BulkReplace(_) => fixtester_desktop::design::dialog::MD,
        Dialog::Multileg(_) => 720.0,
        Dialog::Raw(_) => 680.0,
        Dialog::Order(draft) if draft.order.kind != OrderKind::Cancel => 620.0,
        Dialog::Order(_) => 460.0,
        Dialog::Grouped(_) | Dialog::Execution(_) => 410.0,
        _ => 380.0,
    }
}

pub(super) fn default_dialog_pos(ctx: &egui::Context, width: f32) -> egui::Pos2 {
    let rect = ctx.content_rect();
    egui::pos2((rect.center().x - width * 0.5).max(16.0), rect.top() + 56.0)
}

fn profile_fields(ui: &mut egui::Ui, p: &Palette, draft: &mut ProfileDraft) {
    egui::Grid::new("profile")
        .num_columns(2)
        .spacing([space::XL, space::MD])
        .show(ui, |ui| {
            field(ui, "Name", &mut draft.name, 80);
            ui.label("Role");
            let roles = [(Role::Initiator, "Initiator"), (Role::Acceptor, "Acceptor")];
            kit::segmented(ui, p, &mut draft.role, &roles);
            ui.end_row();
            ui.label("FIX version");
            ui.add_enabled_ui(draft.id.is_none(), |ui| {
                let versions = Version::ALL.map(|version| (version, version.begin_string()));
                kit::segmented(ui, p, &mut draft.version, &versions);
            });
            ui.end_row();
            let sender = ui.label("SenderCompID");
            ui.add_enabled(
                draft.id.is_none(),
                egui::TextEdit::singleline(&mut draft.sender)
                    .char_limit(64)
                    .desired_width(field::LG),
            )
            .labelled_by(sender.id);
            ui.end_row();
            let target = ui.label("TargetCompID");
            ui.add_enabled(
                draft.id.is_none(),
                egui::TextEdit::singleline(&mut draft.target)
                    .char_limit(64)
                    .desired_width(field::LG),
            )
            .labelled_by(target.id);
            ui.end_row();
            field(
                ui,
                if draft.role == Role::Acceptor {
                    "Listen address"
                } else {
                    "Peer address"
                },
                &mut draft.address,
                64,
            );
            field(ui, "Heartbeat (s)", &mut draft.heartbeat, 4);
            ui.label("Dictionary").on_hover_text(
                "What the tags and messages mean. A QuickFIX XML file replaces the standard \
                 dictionary for this session. The session messages and header tags stay standard.",
            );
            let choices = [(false, "Standard"), (true, "QuickFIX XML")];
            kit::segmented(ui, p, &mut draft.custom, &choices);
            ui.end_row();
            if draft.custom {
                let label = ui.label("Dictionary file");
                let hint = draft.dictionary.as_ref().map_or_else(
                    || "/path/to/venue.xml".to_owned(),
                    |saved| format!("Keep {}", saved.name()),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut draft.path)
                        .desired_width(field::XL)
                        .hint_text(hint),
                )
                .labelled_by(label.id);
                ui.end_row();
            }
        });
}

fn field(ui: &mut egui::Ui, label: &str, value: &mut String, limit: usize) -> egui::Response {
    let label = ui.label(label);
    let response = text(ui, value, limit).labelled_by(label.id);
    ui.end_row();
    response
}

fn text(ui: &mut egui::Ui, value: &mut String, limit: usize) -> egui::Response {
    ui.add(
        egui::TextEdit::singleline(value)
            .desired_width(field::XL)
            .char_limit(limit),
    )
}

fn submit(ui: &mut egui::Ui, p: &Palette, label: &str) -> Option<bool> {
    ui.add_space(space::MD);
    ui.horizontal(|ui| {
        if ui
            .add(kit::button(
                p,
                ButtonKind::Primary,
                RichText::new(label).strong(),
            ))
            .clicked()
        {
            return Some(true);
        }
        if ui.button("Close").clicked() {
            return Some(false);
        }
        None
    })
    .inner
}
