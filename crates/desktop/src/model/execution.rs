mod action;
pub mod automation;
mod context;
mod defaults;

pub use action::{ALL as ALL_ACTIONS, Action, ActionGroup, catalog_json as actions_catalog_json};
pub use context::{Context, Source};
pub use defaults::{
    ExecutionActionDefaults, ExecutionDefaults, OrderCalculationBase, PopulatedReport,
};
pub(crate) use defaults::{format_qty, parse_qty};

use fix_codec::UtcMillis;
use fix_dict::Version;

use super::{Application, retained, sendable};
use crate::{Result, invalid};

#[derive(Debug, Clone)]
pub struct ReportField {
    pub tag: u32,
    pub label: &'static str,
    pub value: String,
    pub required: bool,
    pub detail: bool,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub action: Action,
    pub skip_validation: bool,
    version: Version,
    fields: Vec<ReportField>,
    groups: Vec<(u32, String)>,
    multileg: bool,
}

impl Report {
    /// Creates an execution draft for any action on any decoded order/request/trade context,
    /// enabling both standard lifecycles and negative/out-of-sequence QA scenarios.
    pub fn draft(context: &Context, child: Option<usize>, action: Action) -> Result<Self> {
        let order = context.order(child)?;
        let order_id = if context.source.assigns_order_id() {
            context.order_id(child)
        } else {
            order.value(37).to_owned()
        };
        let list_id = if context.source == Source::List {
            &context.list_id
        } else {
            order.value(66)
        };
        Ok(Self::for_order(
            context.version,
            context.source,
            order,
            &order_id,
            list_id,
            action,
        ))
    }

    fn for_order(
        version: Version,
        source: Source,
        order: &context::OrderContext,
        order_id: &str,
        list_id: &str,
        action: Action,
    ) -> Self {
        let mut report = Self {
            action,
            skip_validation: false,
            version,
            fields: Vec::new(),
            groups: Vec::new(),
            multileg: order.value(442) == "3" || (order.multileg && order.value(442) != "2"),
        };
        report.field(37, order_id, true, false);
        report.field(11, order.value(11), true, false);
        let needs_orig_field = source.request_chain()
            || matches!(
                action,
                Action::Replace
                    | Action::Cancel
                    | Action::PendingReplace
                    | Action::PendingCancel
                    | Action::RejectReplace
                    | Action::RejectCancel
            );
        if needs_orig_field {
            let orig_val = if !order.value(41).is_empty() {
                order.value(41)
            } else if action.cancel_reject().is_some()
                || matches!(
                    action,
                    Action::Replace | Action::PendingReplace | Action::PendingCancel
                )
            {
                order.value(11)
            } else {
                ""
            };
            let orig_required = source.request_chain() || action.cancel_reject().is_some();
            report.field(41, orig_val, orig_required, false);
        }
        report.field(39, action.status(version), true, false);
        report.field(66, list_id, !list_id.is_empty(), true);
        if let Some(response_to) = action.cancel_reject() {
            report.field(102, "", false, false);
            report.field(434, response_to, false, true);
        } else {
            report.execution_fields(source, order);
            // Editable overrides in detail fields: blank keeps automatic assignment/computation.
            report.field(17, "", false, true);
            report.field(150, "", false, true);
        }
        report.field(58, "", false, true);
        report
    }

    fn execution_fields(&mut self, source: Source, order: &context::OrderContext) {
        use Action::{
            Acknowledge, Calculated, Cancel, DoneForDay, Expire, FullFill, PendingNew,
            PendingReplace, Reject, Restate, Status, Stopped,
        };
        let action = self.action;
        let initial = matches!(action, Acknowledge | PendingNew | Reject);
        let new_terms = action != PendingReplace;
        self.field(54, order.value(54), true, false);
        self.field(55, order.value(55), self.version == Version::Fix42, false);
        self.field(
            38,
            if new_terms { order.value(38) } else { "" },
            false,
            false,
        );
        let leaves = match action {
            Acknowledge | PendingNew => order.value(38),
            FullFill | Reject | Cancel | Expire | DoneForDay | Calculated => "0",
            _ => "",
        };
        let initial_value = if initial { "0" } else { "" };
        self.field(14, initial_value, true, false);
        self.field(151, leaves, true, false);
        self.field(6, initial_value, true, false);
        if action.has_trade_values() || action == Stopped {
            self.field(32, "", action.has_trade_values(), false);
            self.field(31, "", action.has_trade_values(), false);
        }
        if action.references_trade() {
            let reference = if source == Source::Trade {
                order.value(17)
            } else {
                ""
            };
            self.field(19, reference, true, false);
        }
        if action == Reject {
            self.field(103, "", false, false);
        }
        if matches!(action, Restate | Cancel) {
            self.field(378, "", action == Restate, false);
        }
        if action == Status && !order.value(790).is_empty() {
            self.field(790, order.value(790), true, true);
        }
        self.order_details(order, new_terms);
    }

    fn order_details(&mut self, order: &context::OrderContext, new_terms: bool) {
        for tag in [
            22, 48, 65, 167, 200, 201, 202, 205, 206, 207, 223, 231, 460, 461, 541, 762,
        ] {
            let value = order.value(tag);
            if !value.is_empty() || matches!(tag, 22 | 48) {
                self.field(tag, value, false, true);
            }
        }
        for tag in [1, 15, 40, 44, 59, 99, 126, 152, 432, 468] {
            let value = if new_terms || tag == 1 {
                order.value(tag)
            } else {
                ""
            };
            if !value.is_empty() || matches!(tag, 44 | 59 | 126 | 152 | 432 | 468) {
                self.field(tag, value, false, true);
            }
        }
        if !order.value(442).is_empty() {
            self.field(442, order.value(442), false, true);
        } else if self.multileg {
            self.field(442, "3", true, true);
        }
        if new_terms {
            self.groups.clone_from(&order.groups);
        }
    }

    fn field(&mut self, tag: u32, value: impl Into<String>, required: bool, detail: bool) {
        let dict = self.version.dictionary();
        if let Some(definition) = dict.field(tag)
            && dict
                .message(self.action.msg_type())
                .is_some_and(|msg| msg.body.contains(tag))
        {
            self.fields.push(ReportField {
                tag,
                label: definition.name,
                value: value.into(),
                required,
                detail,
            });
        }
    }

    pub fn fields(&self) -> &[ReportField] {
        &self.fields
    }

    pub fn fields_mut(&mut self) -> &mut [ReportField] {
        &mut self.fields
    }

    pub fn carried_groups(&self) -> &[(u32, String)] {
        &self.groups
    }

    pub fn version(&self) -> Version {
        self.version
    }

    fn set(&mut self, tag: u32, value: impl Into<String>) {
        if let Some(field) = self.fields.iter_mut().find(|field| field.tag == tag) {
            field.value = value.into();
        }
    }

    pub fn value(&self, tag: u32) -> &str {
        self.fields
            .iter()
            .find(|field| field.tag == tag)
            .map_or("", |field| &field.value)
    }

    pub fn validate(&self) -> Result<()> {
        if self.skip_validation {
            for field in &self.fields {
                if !field.value.is_empty() && !sendable(&field.value) {
                    return Err(invalid(format!(
                        "Tag {} ({}) must contain printable ASCII characters.",
                        field.tag, field.label
                    )));
                }
            }
            return Ok(());
        }
        self.validate_strict()
    }

    /// Strict FIX dictionary and semantic validation (always callable for preview warnings).
    pub fn validate_strict(&self) -> Result<()> {
        for field in &self.fields {
            if field.required && field.value.is_empty() {
                return Err(invalid(format!("Enter {} ({}).", field.label, field.tag)));
            }
            if !field.value.is_empty()
                && retained(self.version, field.tag, field.value.as_bytes()).is_none()
            {
                return Err(invalid(format!("Check {} ({}).", field.label, field.tag)));
            }
        }
        if self.action.cancel_reject().is_none() {
            self.validate_execution()?;
        }
        Ok(())
    }

    fn validate_execution(&self) -> Result<()> {
        if self.value(48).is_empty() != self.value(22).is_empty() {
            return Err(invalid("Enter SecurityID and IDSource together."));
        }
        if self.value(55).is_empty() && self.value(48).is_empty() && !self.multileg {
            return Err(invalid("Enter a symbol or a security identifier."));
        }
        let quantity_required = !self.multileg
            && !(matches!(
                self.action,
                Action::Acknowledge | Action::PendingNew | Action::Reject
            ) && (!self.value(152).is_empty() || !self.value(468).is_empty()));
        if quantity_required && self.value(38).is_empty() {
            return Err(invalid("Enter OrderQty (38)."));
        }
        for tag in [14, 32, 38, 151, 152, 468] {
            if self.value(tag).starts_with('-') {
                return Err(invalid(format!("Tag {tag} needs a nonnegative quantity.")));
            }
        }
        if self.action.has_trade_values() && !nonzero(self.value(32)) {
            return Err(invalid("Enter a positive last quantity (32)."));
        }
        if self.action == Action::FullFill {
            if nonzero(self.value(151)) {
                return Err(invalid("A full fill requires zero LeavesQty."));
            }
            if !self.value(38).is_empty() && !self.order_filled() {
                return Err(invalid("A full fill requires CumQty to equal OrderQty."));
            }
        }
        if self.value(59) == "6" && self.value(126).is_empty() && self.value(432).is_empty() {
            return Err(invalid(
                "Good Till Date requires ExpireDate (432) or ExpireTime (126).",
            ));
        }
        if self.action == Action::PartialFill && !nonzero(self.value(151)) {
            return Err(invalid("A partial fill requires positive LeavesQty."));
        }
        Ok(())
    }

    fn order_filled(&self) -> bool {
        decimal_parts(self.value(14)) == decimal_parts(self.value(38))
    }

    pub fn computed_exec_type(&self) -> String {
        let override_val = self.value(150).trim();
        if !override_val.is_empty() {
            return override_val.to_owned();
        }
        let status = self.value(39);
        // Appendix D34 uses the resulting fill type. D35 keeps a partial fill
        // type when the canceled order status takes precedence.
        let fill_type = match status {
            "0" if self.action == Action::Bust => "0",
            "1" | "2" => status,
            _ if !self.value(38).is_empty() && self.order_filled() => "2",
            _ => "1",
        };
        self.action.exec_type(self.version, status, fill_type)
    }

    /// Formats the current draft (even if incomplete or invalid) into pipe-delimited raw FIX
    /// for one-click handoff to the Raw FIX editor.
    pub fn to_raw_fix(&self, additional: &str) -> String {
        let mut parts = vec![format!("35={}", self.action.msg_type())];
        let mut has_17 = false;
        let mut has_150 = false;
        let mut has_434 = false;
        for field in &self.fields {
            let val = field.value.trim();
            if val.is_empty() {
                continue;
            }
            if field.tag == 17 {
                has_17 = true;
            } else if field.tag == 150 {
                has_150 = true;
            } else if field.tag == 434 {
                has_434 = true;
            }
            parts.push(format!("{}={val}", field.tag));
        }
        if let Some(response_to) = self.action.cancel_reject() {
            if !has_434 {
                parts.push(format!("434={response_to}"));
            }
        } else {
            if !has_17 {
                let id = if self.action == Action::Status {
                    "0"
                } else {
                    "{{EXEC_ID}}"
                };
                parts.push(format!("17={id}"));
            }
            if !has_150 {
                let et = self.computed_exec_type();
                if !et.is_empty() {
                    parts.push(format!("150={et}"));
                }
            }
            if self.version == Version::Fix42 {
                parts.push(format!("20={}", self.action.transaction()));
                if self.action != Action::Status {
                    for tag in [31, 32] {
                        if self.value(tag).trim().is_empty() {
                            parts.push(format!("{tag}=0"));
                        }
                    }
                }
            }
            for (tag, val) in &self.groups {
                parts.push(format!("{tag}={val}"));
            }
        }
        let extra = additional.trim().trim_end_matches(';');
        if !extra.is_empty() {
            for pair in extra.split(';') {
                let pair = pair.trim();
                if !pair.is_empty() {
                    parts.push(pair.to_owned());
                }
            }
        }
        parts.join("|")
    }

    pub(crate) fn application(&self, time: UtcMillis, exec_id: String) -> Result<Application> {
        self.validate()?;
        let action = self.action;
        let mut fields = self
            .fields
            .iter()
            .filter(|field| !field.value.is_empty())
            .map(|field| (field.tag, field.value.clone()))
            .collect::<Vec<_>>();
        let has_tag = |list: &[(u32, String)], tag: u32| list.iter().any(|(t, _)| *t == tag);
        if let Some(response_to) = action.cancel_reject() {
            if !has_tag(&fields, 434) {
                fields.push((434, response_to.into()));
            }
        } else {
            if !has_tag(&fields, 17) && !exec_id.is_empty() {
                fields.push((17, exec_id));
            }
            if !has_tag(&fields, 150) {
                let et = self.computed_exec_type();
                if !et.is_empty() {
                    fields.push((150, et));
                }
            }
            if self.version == Version::Fix42 {
                if !has_tag(&fields, 20) {
                    fields.push((20, action.transaction().into()));
                }
                if action != Action::Status && !self.skip_validation {
                    for tag in [31, 32] {
                        if self.value(tag).is_empty() {
                            fields.push((tag, "0".into()));
                        }
                    }
                }
            }
            fields.extend_from_slice(&self.groups);
        }
        let mut timestamp = [0; 21];
        let timestamp = fix_codec::write_utc_timestamp(time, &mut timestamp);
        fields.push((60, String::from_utf8_lossy(timestamp).into_owned()));
        Application::new(self.version, action.msg_type(), fields)
    }

    pub(crate) fn exec_id(&self) -> Option<&str> {
        let custom = self.value(17).trim();
        if !custom.is_empty() {
            return Some(custom);
        }
        match self.action {
            Action::Status => Some("0"),
            action if action.cancel_reject().is_some() => Some(""),
            _ => None,
        }
    }
}

fn decimal_parts(value: &str) -> (&str, &str) {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    (
        whole.trim_start_matches('0'),
        fraction.trim_end_matches('0'),
    )
}

fn nonzero(value: &str) -> bool {
    value.bytes().any(|byte| (b'1'..=b'9').contains(&byte))
}

#[cfg(test)]
mod tests;
