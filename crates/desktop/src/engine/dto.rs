//! Serializable DTOs for the shared FIXTester engine (used by Web UI & TUI).

use std::collections::BTreeMap;
use std::net::SocketAddr;

use fix_dict::Version;
use fix_session::Role;
use serde::{Deserialize, Serialize};

use crate::dialect::{Dialect, SessionDictionary, read_file};
use crate::model::bulk::{self, BulkAction, BulkPlan, BulkReport, ReplaceTicket, Step};
use crate::model::execution::Action;
use crate::model::execution::automation::{Response, Rule, Settings};
use crate::model::inspect::{
    BlotterOrder, Diagnosis, DiffKind, DiffRow, FieldNode, Severity, entry_badge, entry_severity,
};
use crate::model::multileg::MultilegTicket;
use crate::model::raw::{RawDelimiter, RawFixOptions};
use crate::model::templates::{AutomationPreset, LastOrderDraft, OrderTemplate};
use crate::model::{OrderKind, Profile};
use crate::status::{SessionState, Unreported};
use crate::store::{Direction, Entry};
use crate::{Result, invalid};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileInput {
    pub id: Option<i64>,
    pub name: String,
    pub version: String,
    pub sender: String,
    pub target: String,
    pub role: String,
    pub address: String,
    pub heartbeat: u16,
    #[serde(default)]
    pub dictionary: DictionaryInput,
}

/// The dictionary of a saved profile.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DictionaryInput {
    /// The one that the profile has. A new profile has the standard dictionary.
    #[default]
    Keep,
    Standard,
    /// A complete QuickFIX XML dictionary. `name` is a label.
    Quickfix {
        name: String,
        xml: String,
    },
}

impl DictionaryInput {
    /// Reads a dictionary file of this computer. Never call it with a path from the web API.
    pub(crate) fn read(path: &str) -> Result<Self> {
        let (name, xml) = read_file(path)?;
        Ok(Self::Quickfix { name, xml })
    }
}

impl ProfileInput {
    pub fn into_profile(&self) -> Result<Profile> {
        let version = parse_version(&self.version)?;
        let role = parse_role(&self.role)?;
        let address: SocketAddr =
            self.address.trim().parse().map_err(|_| {
                invalid("Enter a valid numeric IP:port address (e.g. 127.0.0.1:9876).")
            })?;
        let profile = Profile {
            name: self.name.trim().to_owned(),
            version,
            sender: self.sender.trim().to_owned(),
            target: self.target.trim().to_owned(),
            role,
            address,
            heartbeat: self.heartbeat,
            dictionary: match &self.dictionary {
                DictionaryInput::Keep | DictionaryInput::Standard => None,
                DictionaryInput::Quickfix { name, xml } => {
                    Some(SessionDictionary::load(version, name, xml)?)
                }
            },
        };
        profile.validate()?;
        Ok(profile)
    }
}

pub fn parse_version(text: &str) -> Result<Version> {
    match text.trim().to_ascii_uppercase().as_str() {
        "FIX.4.2" | "4.2" | "42" => Ok(Version::Fix42),
        "FIX.4.3" | "4.3" | "43" => Ok(Version::Fix43),
        "FIX.4.4" | "4.4" | "44" => Ok(Version::Fix44),
        _ => Err(invalid("Select FIX.4.2, FIX.4.3, or FIX.4.4.")),
    }
}

pub fn parse_role(text: &str) -> Result<Role> {
    match text.trim().to_ascii_lowercase().as_str() {
        "initiator" | "client" => Ok(Role::Initiator),
        "acceptor" | "server" | "broker" => Ok(Role::Acceptor),
        _ => Err(invalid("Role must be initiator or acceptor.")),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationRuleDto {
    pub response: String,
    pub quantity: String,
    pub price: String,
    pub text: String,
}

impl AutomationRuleDto {
    fn from_rule(rule: &Rule) -> Self {
        Self {
            response: response_to_str(rule.response).to_owned(),
            quantity: rule.quantity.clone(),
            price: rule.price.clone(),
            text: rule.text.clone(),
        }
    }

    pub fn to_rule(&self) -> Result<Rule> {
        Ok(Rule {
            response: parse_response(&self.response)?,
            quantity: self.quantity.clone(),
            price: self.price.clone(),
            text: self.text.clone(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationSettingsDto {
    pub enabled: bool,
    pub new_rule: AutomationRuleDto,
    pub replace_rule: AutomationRuleDto,
    pub cancel_rule: AutomationRuleDto,
}

impl AutomationSettingsDto {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            enabled: settings.enabled,
            new_rule: AutomationRuleDto::from_rule(&settings.rules[0]),
            replace_rule: AutomationRuleDto::from_rule(&settings.rules[1]),
            cancel_rule: AutomationRuleDto::from_rule(&settings.rules[2]),
        }
    }

    pub fn to_settings(&self) -> Result<Settings> {
        Ok(Settings {
            enabled: self.enabled,
            rules: [
                self.new_rule.to_rule()?,
                self.replace_rule.to_rule()?,
                self.cancel_rule.to_rule()?,
            ],
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationPresetDto {
    pub name: String,
    pub settings: AutomationSettingsDto,
}

impl AutomationPresetDto {
    pub fn from_preset(preset: AutomationPreset) -> Self {
        Self {
            name: preset.name,
            settings: AutomationSettingsDto::from_settings(&preset.settings),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // Independent facts.
pub struct ProfileSnapshot {
    pub id: i64,
    pub name: String,
    pub version: String,
    /// The name of the loaded dictionary; none for the standard one.
    pub dictionary: Option<String>,
    /// False when the dictionary gives the order messages or fields another meaning.
    pub standard_orders: bool,
    pub sender: String,
    pub target: String,
    pub role: String,
    pub address: String,
    pub heartbeat: u16,
    pub running: bool,
    /// Label of `state`.
    pub phase: String,
    pub state: SessionState,
    pub active: bool,
    pub next_sender: u64,
    pub next_target: u64,
    pub reset_state: String,
    pub notice: String,
    pub send_error: Option<String>,
    pub auto_match: bool,
    pub automation: AutomationSettingsDto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrderRequest {
    #[serde(default = "default_order_kind")]
    pub kind: String,
    #[serde(default)]
    pub symbol: String,
    #[serde(default = "default_side")]
    pub side: String,
    #[serde(default = "default_order_type")]
    pub order_type: String,
    #[serde(default)]
    pub quantity: String,
    #[serde(default)]
    pub price: String,
    #[serde(default)]
    pub stop_price: String,
    #[serde(default)]
    pub time_in_force: String,
    #[serde(default)]
    pub expire_date: String,
    #[serde(default)]
    pub customer: String,
    #[serde(default)]
    pub original: String,
    #[serde(default)]
    pub optional: BTreeMap<u32, String>,
    #[serde(default)]
    pub additional: String,
    #[serde(default)]
    pub template_name: String,
    #[serde(default)]
    pub keep_open: bool,
}

fn default_order_kind() -> String {
    "new".into()
}

fn default_side() -> String {
    "1".into()
}

fn default_order_type() -> String {
    "2".into()
}

impl OrderRequest {
    pub fn parse_kind(&self) -> Result<OrderKind> {
        match self.kind.trim().to_ascii_lowercase().as_str() {
            "" | "new" | "d" => Ok(OrderKind::New),
            "replace" | "g" => Ok(OrderKind::Replace),
            "cancel" | "f" => Ok(OrderKind::Cancel),
            _ => Err(invalid("Order kind must be new, replace, or cancel.")),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct QuickExecutionRequest {
    pub entry_id: i64,
    pub action: String,
    #[serde(default)]
    pub quantity: Option<String>,
    #[serde(default)]
    pub price: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub skip_validation: bool,
}

impl QuickExecutionRequest {
    pub fn parse_action(&self) -> Result<Action> {
        match self.action.trim().to_ascii_lowercase().as_str() {
            "ack" | "acknowledge" => Ok(Action::Acknowledge),
            "part" | "partial" | "partial_fill" => Ok(Action::PartialFill),
            "fill" | "full_fill" => Ok(Action::FullFill),
            "reject" => Ok(Action::Reject),
            "rpld" | "replace" => Ok(Action::Replace),
            "rej_rpl" | "reject_replace" => Ok(Action::RejectReplace),
            "pend_rpl" | "pending_replace" => Ok(Action::PendingReplace),
            "cxld" | "cancel" => Ok(Action::Cancel),
            "rej_cxl" | "reject_cancel" => Ok(Action::RejectCancel),
            "pend_cxl" | "pending_cancel" => Ok(Action::PendingCancel),
            "pend_new" | "pending_new" => Ok(Action::PendingNew),
            other => Action::from_key(other)
                .ok_or_else(|| invalid(format!("Unknown execution action: {other}."))),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExecutionRequest {
    pub entry_id: i64,
    pub action: String,
    #[serde(default)]
    pub child: Option<usize>,
    #[serde(default)]
    pub fields: BTreeMap<u32, String>,
    #[serde(default)]
    pub additional: String,
    #[serde(default)]
    pub skip_validation: bool,
}

impl ExecutionRequest {
    pub fn parse_action(&self) -> Result<Action> {
        parse_action_key(&self.action)
    }
}

pub fn parse_action_key(key: &str) -> Result<Action> {
    Action::from_key(key.trim())
        .ok_or_else(|| invalid(format!("Unknown execution action: {}.", key.trim())))
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionActionDto {
    pub key: &'static str,
    pub label: &'static str,
    pub short_label: &'static str,
    pub tone: &'static str,
    pub group: &'static str,
    pub tooltip: &'static str,
    pub primary: bool,
    pub less_common: bool,
    pub recommended: bool,
}

impl ExecutionActionDto {
    pub fn new(action: Action, recommended: bool) -> Self {
        Self {
            key: action.key(),
            label: action.label(),
            short_label: action.short_label(),
            tone: action.tone().key(),
            group: action.group().key(),
            tooltip: action.tooltip(),
            primary: action.primary(),
            less_common: action.less_common(),
            recommended,
        }
    }
}

impl From<Action> for ExecutionActionDto {
    fn from(action: Action) -> Self {
        Self::new(action, true)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionChildDto {
    pub index: usize,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionMenuDto {
    pub actions: Vec<ExecutionActionDto>,
    pub children: Vec<ExecutionChildDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionFieldValueDto {
    pub value: &'static str,
    pub name: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionFieldDto {
    pub tag: u32,
    pub label: &'static str,
    pub value: String,
    pub required: bool,
    pub detail: bool,
    pub values: Vec<ExecutionFieldValueDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionDraftDto {
    pub entry_id: i64,
    pub child: Option<usize>,
    pub action: &'static str,
    pub label: &'static str,
    pub msg_type: &'static str,
    pub computed_exec_type: String,
    pub summary_hint: Option<String>,
    pub prior_cum_qty: String,
    pub prior_avg_px: Option<String>,
    pub fields: Vec<ExecutionFieldDto>,
    pub carried: Vec<(u32, String)>,
    pub additional: String,
    pub raw_fix: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TemplateInput {
    pub name: String,
    pub symbol: String,
    #[serde(default = "default_side")]
    pub side: String,
    #[serde(default = "default_order_type")]
    pub order_type: String,
    pub quantity: String,
    #[serde(default)]
    pub price: String,
    #[serde(default)]
    pub stop_price: String,
    #[serde(default)]
    pub time_in_force: String,
    #[serde(default)]
    pub expire_date: String,
    #[serde(default)]
    pub customer: String,
    #[serde(default)]
    pub optional: BTreeMap<u32, String>,
    #[serde(default)]
    pub additional: String,
}

impl TemplateInput {
    pub fn from_template(tpl: OrderTemplate) -> Self {
        Self {
            name: tpl.name,
            symbol: tpl.values.symbol,
            side: tpl.values.side,
            order_type: tpl.values.order_type,
            quantity: tpl.values.quantity,
            price: tpl.values.price,
            stop_price: tpl.values.stop_price,
            time_in_force: tpl.values.time_in_force,
            expire_date: tpl.values.expire_date,
            customer: tpl.values.customer,
            optional: tpl.values.optional,
            additional: tpl.additional,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineEntryDto {
    pub details: crate::model::blotter::MessageDetails,
    pub id: i64,
    pub time_ms: u64,
    pub direction: String,
    pub kind: String,
    pub seq: String,
    pub summary: String,
    pub status: String,
    pub severity: String,
    pub badge: Option<String>,
    /// Tone key of `badge`.
    pub badge_tone: Option<&'static str>,
}

impl TimelineEntryDto {
    pub fn from_entry(dialect: impl Into<Dialect>, row: &Entry) -> Self {
        let dialect = dialect.into();
        let sev = entry_severity(dialect, row);
        let badge = entry_badge(dialect, row);
        Self {
            id: row.id,
            time_ms: row.time.0,
            direction: match row.direction {
                Direction::Sent => "TX".into(),
                Direction::Received => "RX".into(),
            },
            kind: row.kind.clone(),
            seq: row.seq.clone(),
            summary: row.summary.clone(),
            status: row.status.clone(),
            details: crate::model::blotter::message_details(dialect, row),
            severity: severity_str(sev).into(),
            badge: badge.map(|(text, _)| text.to_owned()),
            badge_tone: badge.map(|(_, tone)| tone.key()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BlotterOrderDto {
    pub root_cl_ord_id: String,
    pub latest_cl_ord_id: String,
    pub latest_order_entry_id: i64,
    pub working_order_entry_id: i64,
    pub latest_replace_entry_id: Option<i64>,
    pub latest_cancel_entry_id: Option<i64>,
    pub latest_trade_entry_id: Option<i64>,
    pub pending_incoming_kind: Option<String>,
    pub latest_entry_id: i64,
    pub symbol: String,
    pub customer: String,
    pub side: String,
    pub order_type: String,
    pub quantity: String,
    pub price: String,
    pub cum_qty: String,
    pub leaves_qty: String,
    pub unreported: Unreported,
    pub incoming: bool,
    pub multileg: bool,
    pub mleg_asset: Option<String>,
    pub order_id: String,
    pub orig_cl_ord_id: String,
    pub account: String,
    pub tif: String,
    pub ord_status: String,
    pub exec_type: String,
    pub avg_px: String,
    pub last_px: String,
    pub text: String,
    pub first_time_ms: u64,
    pub last_time_ms: u64,
    /// Open and not pending: a bulk action may act on it.
    pub eligible: bool,
}

impl From<BlotterOrder> for BlotterOrderDto {
    fn from(o: BlotterOrder) -> Self {
        let eligible = bulk::is_eligible(&o);
        Self {
            root_cl_ord_id: o.root_cl_ord_id,
            latest_cl_ord_id: o.latest_cl_ord_id,
            latest_order_entry_id: o.latest_order_entry_id,
            working_order_entry_id: o.working_order_entry_id,
            latest_replace_entry_id: o.latest_replace_entry_id,
            latest_cancel_entry_id: o.latest_cancel_entry_id,
            latest_trade_entry_id: o.latest_trade_entry_id,
            pending_incoming_kind: o.pending_incoming_kind,
            latest_entry_id: o.latest_entry_id,
            symbol: o.symbol,
            customer: o.customer,
            side: o.side,
            order_type: o.order_type,
            quantity: o.quantity,
            price: o.price,
            cum_qty: o.cum_qty,
            leaves_qty: o.leaves_qty,
            unreported: o.unreported,
            incoming: o.incoming,
            multileg: o.multileg,
            mleg_asset: o.mleg_asset,
            order_id: o.order_id,
            orig_cl_ord_id: o.orig_cl_ord_id,
            account: o.account,
            tif: o.tif,
            ord_status: o.ord_status,
            exec_type: o.exec_type,
            avg_px: o.avg_px,
            last_px: o.last_px,
            text: o.text,
            first_time_ms: o.first_time.0,
            last_time_ms: o.last_time.0,
            eligible,
        }
    }
}

/// A bulk Cancel or Replace over the orders with these root ClOrdIDs.
#[derive(Debug, Clone, Deserialize)]
pub struct BulkRequest {
    pub action: String,
    pub roots: Vec<String>,
    #[serde(default)]
    pub ticket: Option<ReplaceTicket>,
}

impl BulkRequest {
    pub fn parse_action(&self) -> Result<BulkAction> {
        match (self.action.trim(), &self.ticket) {
            ("cancel", _) => Ok(BulkAction::Cancel),
            ("replace", Some(ticket)) => Ok(BulkAction::Replace(ticket.clone())),
            _ => Err(invalid(
                "Bulk action must be cancel, or replace with a ticket.",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BulkRowDto {
    pub root_cl_ord_id: String,
    pub cl_ord_id: String,
    pub symbol: String,
    pub action: &'static str,
    pub old_price: String,
    pub new_price: Option<String>,
    pub old_qty: String,
    pub new_qty: Option<String>,
    pub skip: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BulkPlanDto {
    pub rows: Vec<BulkRowDto>,
}

impl From<&BulkPlan> for BulkPlanDto {
    fn from(plan: &BulkPlan) -> Self {
        let rows = plan
            .rows
            .iter()
            .map(|row| {
                let (action, new_price, new_qty, skip) = match &row.outcome {
                    Ok(Step::Cancel { .. }) => ("cancel", None, None, None),
                    Ok(Step::Replace { price, qty }) => {
                        ("replace", price.clone(), qty.clone(), None)
                    }
                    Err(reason) => ("skip", None, None, Some(reason.label())),
                };
                BulkRowDto {
                    root_cl_ord_id: row.root_cl_ord_id.clone(),
                    cl_ord_id: row.cl_ord_id.clone(),
                    symbol: row.symbol.clone(),
                    action,
                    old_price: row.old_price.clone(),
                    new_price,
                    old_qty: row.old_qty.clone(),
                    new_qty,
                    skip,
                }
            })
            .collect();
        Self { rows }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BulkReportDto {
    pub notice: String,
    pub total: usize,
    pub sent: usize,
    pub skipped: usize,
    pub failed: usize,
}

impl From<&BulkReport> for BulkReportDto {
    fn from(report: &BulkReport) -> Self {
        Self {
            notice: report.notice(),
            total: report.total,
            sent: report.sent,
            skipped: report.skipped.len(),
            failed: report.failed.len(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosisDto {
    pub title: String,
    pub severity: String,
    pub ref_seq: Option<String>,
    pub ref_tag: Option<String>,
    pub reason: Option<String>,
    pub text: Option<String>,
    pub orig_cl_ord_id: Option<String>,
}

impl From<Diagnosis> for DiagnosisDto {
    fn from(d: Diagnosis) -> Self {
        Self {
            title: d.title,
            severity: severity_str(d.severity).into(),
            ref_seq: d.ref_seq,
            ref_tag: d.ref_tag.map(|(t, name)| format!("{t} ({name})")),
            reason: d.reason,
            text: d.text,
            orig_cl_ord_id: d.orig_cl_ord_id,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldNodeDto {
    Scalar {
        tag: u32,
        name: String,
        value: String,
        highlight: bool,
    },
    Group {
        count_tag: u32,
        name: String,
        count: String,
        entries: Vec<Vec<Self>>,
    },
}

impl FieldNodeDto {
    pub fn from_node(node: FieldNode) -> Self {
        match node {
            FieldNode::Scalar {
                tag,
                name,
                value,
                highlight,
            } => Self::Scalar {
                tag,
                name: name.to_owned(),
                value,
                highlight,
            },
            FieldNode::Group {
                count_tag,
                name,
                count,
                entries,
            } => Self::Group {
                count_tag,
                name: name.to_owned(),
                count,
                entries: entries
                    .into_iter()
                    .map(|g| g.into_iter().map(Self::from_node).collect())
                    .collect(),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffRowDto {
    pub tag: u32,
    pub name: String,
    pub left: String,
    pub right: String,
    pub kind: String,
}

impl From<DiffRow> for DiffRowDto {
    fn from(r: DiffRow) -> Self {
        Self {
            tag: r.tag,
            name: r.name.to_owned(),
            left: r.left,
            right: r.right,
            kind: match r.kind {
                DiffKind::Same => "same",
                DiffKind::Changed => "changed",
                DiffKind::Added => "added",
                DiffKind::Removed => "removed",
            }
            .into(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EntryInspection {
    pub entry: TimelineEntryDto,
    pub pipe_text: String,
    pub reply_pipe_text: String,
    pub raw_escaped: String,
    pub diagnosis: Option<DiagnosisDto>,
    pub fields: Vec<FieldNodeDto>,
    pub diff_base_id: Option<i64>,
    pub diff_base_label: Option<String>,
    pub diff_rows: Vec<DiffRowDto>,
    pub execution: Option<ExecutionMenuDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplaceOrderDraftDto {
    pub entry_id: i64,
    pub original: String,
    pub symbol: String,
    pub side: String,
    pub order_type: String,
    pub quantity: String,
    pub price: String,
    pub stop_price: String,
    pub time_in_force: String,
    pub expire_date: String,
    pub customer: String,
    pub optional: BTreeMap<u32, String>,
    pub carried: Vec<(u32, String)>,
    pub keep_open: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ReplaceOverrides {
    pub original: Option<String>,
    pub symbol: Option<String>,
    pub side: Option<String>,
    pub order_type: Option<String>,
    pub quantity: Option<String>,
    pub price: Option<String>,
    pub stop_price: Option<String>,
    pub time_in_force: Option<String>,
    pub expire_date: Option<String>,
    pub optional: Option<BTreeMap<u32, String>>,
    pub additional: String,
    pub keep_open: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // Independent raw FIX generator flags.
pub struct RawFixRequest {
    #[serde(default)]
    pub raw: String,
    #[serde(default)]
    pub delimiter: String,
    #[serde(default)]
    pub custom_delimiter: String,
    #[serde(default)]
    pub auto_cl_ord_id: bool,
    #[serde(default)]
    pub auto_exec_id: bool,
    #[serde(default)]
    pub auto_order_id: bool,
    #[serde(default = "default_raw_true")]
    pub auto_transact_time: bool,
    #[serde(default)]
    pub auto_tags: String,
    #[serde(default)]
    pub skip_dict_validation: bool,
}

const fn default_raw_true() -> bool {
    true
}

impl Default for RawFixRequest {
    fn default() -> Self {
        Self {
            raw: String::new(),
            delimiter: "pipe".into(),
            custom_delimiter: String::new(),
            auto_cl_ord_id: false,
            auto_exec_id: false,
            auto_order_id: false,
            auto_transact_time: true,
            auto_tags: String::new(),
            skip_dict_validation: false,
        }
    }
}

impl RawFixRequest {
    pub fn to_options(&self) -> RawFixOptions {
        let delimiter = RawDelimiter::parse_name(&self.delimiter);
        let custom_delimiter = if delimiter == RawDelimiter::Custom
            && self.custom_delimiter.is_empty()
            && !self.delimiter.trim().eq_ignore_ascii_case("custom")
        {
            self.delimiter.clone()
        } else {
            self.custom_delimiter.clone()
        };
        RawFixOptions {
            delimiter,
            custom_delimiter,
            auto_cl_ord_id: self.auto_cl_ord_id,
            auto_exec_id: self.auto_exec_id,
            auto_order_id: self.auto_order_id,
            auto_transact_time: self.auto_transact_time,
            auto_tags: self.auto_tags.clone(),
            skip_dict_validation: self.skip_dict_validation,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MultilegOrderRequest {
    #[serde(flatten)]
    pub ticket: MultilegTicket,
    #[serde(default)]
    pub additional: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MultilegDraftDto {
    pub entry_id: i64,
    #[serde(flatten)]
    pub ticket: MultilegTicket,
}

#[derive(Debug, Clone, Serialize)]
pub struct EngineSnapshot {
    pub revision: u64,
    pub selected_profile: Option<i64>,
    pub profiles: Vec<ProfileSnapshot>,
    pub entries: Vec<TimelineEntryDto>,
    pub blotter: Vec<BlotterOrderDto>,
    pub templates: Vec<TemplateInput>,
    pub automation_presets: Vec<AutomationPresetDto>,
    pub last_order_draft: Option<LastOrderDraft>,
}

fn severity_str(s: Severity) -> &'static str {
    match s {
        Severity::Normal => "normal",
        Severity::Success => "success",
        Severity::Warning => "warning",
        Severity::Error => "error",
    }
}

fn response_to_str(r: Response) -> &'static str {
    match r {
        Response::Manual => "manual",
        Response::Acknowledge => "acknowledge",
        Response::Reject => "reject",
        Response::PartialFill => "partial_fill",
        Response::FullFill => "full_fill",
    }
}

fn parse_response(text: &str) -> Result<Response> {
    match text.trim().to_ascii_lowercase().as_str() {
        "" | "manual" => Ok(Response::Manual),
        "ack" | "acknowledge" => Ok(Response::Acknowledge),
        "reject" => Ok(Response::Reject),
        "partial" | "partial_fill" => Ok(Response::PartialFill),
        "fill" | "full_fill" => Ok(Response::FullFill),
        _ => Err(invalid(
            "Automation response must be manual, acknowledge, reject, partial_fill, or full_fill.",
        )),
    }
}
