use std::collections::BTreeMap;

use rusqlite::params;

use crate::model::OrderValues;
use crate::model::execution::ExecutionDefaults;
use crate::model::execution::automation::Settings;
use crate::model::templates::{
    AutomationPreset, LastOrderDraft, OrderTemplate, WorkspaceLayout, decode_automation_rules,
    decode_layout, decode_optional_tags, encode_automation_rules, encode_layout,
    encode_optional_tags, export_templates_json, import_templates_json,
};
use crate::{Result, invalid};

use super::Store;

const KIND_ORDER_TEMPLATE: &str = "order_template";
const KIND_AUTO_PRESET: &str = "automation_preset";
const KIND_PROFILE_AUTO: &str = "profile_automation";
const KIND_PROFILE_AUTO_MATCH: &str = "profile_auto_match";
const KIND_LAYOUT: &str = "workspace_layout";
const KIND_UI_STATE: &str = "ui_state";
const KIND_EXEC_DEFAULTS: &str = "execution_defaults";
const KIND_ORDER_DRAFT: &str = "order_draft";
const KIND_REPLACE_KEEP_OPEN: &str = "replace_keep_open";

impl Store {
    pub(crate) fn delete_profile(&self, id: i64) -> Result<()> {
        self.lab.available(id)?;
        let tx = self.write_transaction()?;
        tx.execute("DELETE FROM history WHERE profile=?1", [id])?;
        tx.execute("DELETE FROM order_values WHERE profile=?1", [id])?;
        tx.execute("DELETE FROM profile_dictionary WHERE profile=?1", [id])?;
        tx.execute(
            "DELETE FROM workstation_store WHERE name=?1 AND kind IN (?2,?3,?4,?5,?6)",
            params![
                id.to_string(),
                KIND_PROFILE_AUTO,
                KIND_PROFILE_AUTO_MATCH,
                KIND_EXEC_DEFAULTS,
                KIND_ORDER_DRAFT,
                KIND_REPLACE_KEEP_OPEN
            ],
        )?;
        if tx.execute("DELETE FROM profile WHERE id=?1", [id])? != 1 {
            return Err(invalid("Profile not found."));
        }
        // Saved load presets and open clients can still reference deleted IDs.
        tx.execute(
            "INSERT INTO workstation_store VALUES('profile_ids','deleted',?1)
            ON CONFLICT(kind,name) DO UPDATE SET payload=max(CAST(payload AS INTEGER),?1)",
            [id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn order_templates(&self) -> Result<Vec<OrderTemplate>> {
        let mut query = self
            .connection
            .prepare("SELECT name,payload FROM workstation_store WHERE kind=?1 ORDER BY name")?;
        let rows = query.query_map([KIND_ORDER_TEMPLATE], |row| {
            let name: String = row.get(0)?;
            let payload: String = row.get(1)?;
            Ok((name, payload))
        })?;
        let mut out = Vec::new();
        for (idx, item) in rows.enumerate() {
            let (name, payload) = item?;
            if let Ok(mut parsed) = import_templates_json(&payload)
                && let Some(mut tpl) = parsed.pop()
            {
                tpl.id = i64::try_from(idx + 1).ok();
                tpl.name = name;
                out.push(tpl);
            }
        }
        Ok(out)
    }

    pub fn save_order_template(&self, template: &OrderTemplate) -> Result<i64> {
        template.validate()?;
        let name = template.name.trim().to_owned();
        let normalized = OrderTemplate {
            id: None,
            name: name.clone(),
            values: OrderValues {
                symbol: template.values.symbol.trim().into(),
                side: template.values.side.clone(),
                order_type: template.values.order_type.clone(),
                quantity: template.values.quantity.trim().into(),
                price: template.values.price.trim().into(),
                stop_price: template.values.stop_price.trim().into(),
                time_in_force: template.values.time_in_force.clone(),
                expire_date: template.values.expire_date.trim().into(),
                customer: template.values.customer.trim().into(),
                optional: decode_optional_tags(&encode_optional_tags(&template.values.optional)),
            },
            additional: template.additional.trim().into(),
        };
        let payload = export_templates_json(&[normalized]);
        self.put_kv(KIND_ORDER_TEMPLATE, &name, &payload)?;
        Ok(1)
    }

    pub fn delete_order_template_by_name(&self, name: &str) -> Result<()> {
        self.delete_kv(KIND_ORDER_TEMPLATE, name)
    }

    pub fn delete_order_template(&self, id: i64) -> Result<()> {
        let all = self.order_templates()?;
        if let Some(target) = all.into_iter().find(|t| t.id == Some(id)) {
            self.delete_order_template_by_name(&target.name)?;
        }
        Ok(())
    }

    pub fn load_profile_automation(&self) -> Result<BTreeMap<i64, Settings>> {
        let mut query = self
            .connection
            .prepare("SELECT name,payload FROM workstation_store WHERE kind=?1")?;
        let rows = query.query_map([KIND_PROFILE_AUTO], |row| {
            let name: String = row.get(0)?;
            let payload: String = row.get(1)?;
            Ok((name, payload))
        })?;
        let mut map = BTreeMap::new();
        for item in rows {
            let (name, payload) = item?;
            if let Ok(profile) = name.parse::<i64>() {
                let mut lines = payload.splitn(2, '\n');
                let enabled = lines.next().is_some_and(|v| v == "1");
                let rules_raw = lines.next().unwrap_or_default();
                map.insert(
                    profile,
                    Settings {
                        enabled,
                        rules: decode_automation_rules(rules_raw),
                    },
                );
            }
        }
        Ok(map)
    }

    pub fn save_profile_automation(&self, profile: i64, settings: &Settings) -> Result<()> {
        let payload = format!(
            "{}\n{}",
            u8::from(settings.enabled),
            encode_automation_rules(&settings.rules)
        );
        self.put_kv(KIND_PROFILE_AUTO, &profile.to_string(), &payload)
    }

    pub fn load_profile_auto_match(&self) -> Result<BTreeMap<i64, bool>> {
        let mut query = self
            .connection
            .prepare("SELECT name,payload FROM workstation_store WHERE kind=?1")?;
        let rows = query.query_map([KIND_PROFILE_AUTO_MATCH], |row| {
            let name: String = row.get(0)?;
            let payload: String = row.get(1)?;
            Ok((name, payload))
        })?;
        let mut map = BTreeMap::new();
        for item in rows {
            let (name, payload) = item?;
            if let Ok(profile) = name.parse::<i64>() {
                map.insert(profile, payload.trim() == "1");
            }
        }
        Ok(map)
    }

    pub fn save_profile_auto_match(&self, profile: i64, enabled: bool) -> Result<()> {
        self.put_kv(
            KIND_PROFILE_AUTO_MATCH,
            &profile.to_string(),
            if enabled { "1" } else { "0" },
        )
    }

    pub fn load_execution_defaults(&self, profile: i64) -> Result<ExecutionDefaults> {
        let Some(raw) = self.get_kv(KIND_EXEC_DEFAULTS, &profile.to_string()) else {
            return Ok(ExecutionDefaults::default());
        };
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub fn load_all_execution_defaults(&self) -> Result<BTreeMap<i64, ExecutionDefaults>> {
        let mut query = self
            .connection
            .prepare("SELECT name,payload FROM workstation_store WHERE kind=?1")?;
        let rows = query.query_map([KIND_EXEC_DEFAULTS], |row| {
            let name: String = row.get(0)?;
            let payload: String = row.get(1)?;
            Ok((name, payload))
        })?;
        let mut map = BTreeMap::new();
        for item in rows {
            let (name, payload) = item?;
            if let Ok(profile) = name.parse::<i64>()
                && let Ok(parsed) = serde_json::from_str::<ExecutionDefaults>(&payload)
            {
                map.insert(profile, parsed);
            }
        }
        Ok(map)
    }

    pub fn save_execution_defaults(
        &self,
        profile: i64,
        defaults: &ExecutionDefaults,
    ) -> Result<()> {
        let payload = serde_json::to_string(defaults)
            .map_err(|err| invalid(format!("Cannot serialize execution defaults: {err}")))?;
        self.put_kv(KIND_EXEC_DEFAULTS, &profile.to_string(), &payload)
    }

    pub fn load_order_draft(&self, profile: i64) -> Result<Option<LastOrderDraft>> {
        if let Some(raw) = self.get_kv(KIND_ORDER_DRAFT, &profile.to_string())
            && let Ok(parsed) = serde_json::from_str::<LastOrderDraft>(&raw)
        {
            return Ok(Some(parsed));
        }
        Ok(self
            .last_values(profile, None)?
            .map(|values| LastOrderDraft::from_values(values, String::new(), String::new(), false)))
    }

    pub fn save_order_draft(&self, profile: i64, draft: &LastOrderDraft) -> Result<()> {
        let normalized = LastOrderDraft {
            optional: draft
                .optional
                .iter()
                .filter_map(|(&tag, val)| {
                    let trimmed = val.trim();
                    (!trimmed.is_empty()).then(|| (tag, trimmed.to_owned()))
                })
                .collect(),
            ..draft.clone()
        };
        let payload = serde_json::to_string(&normalized)
            .map_err(|err| invalid(format!("Cannot serialize order draft: {err}")))?;
        self.put_kv(KIND_ORDER_DRAFT, &profile.to_string(), &payload)
    }

    pub fn load_replace_keep_open(&self, profile: i64) -> bool {
        self.get_kv(KIND_REPLACE_KEEP_OPEN, &profile.to_string())
            .is_some_and(|raw| raw.trim() == "1")
    }

    pub fn save_replace_keep_open(&self, profile: i64, keep_open: bool) -> Result<()> {
        self.put_kv(
            KIND_REPLACE_KEEP_OPEN,
            &profile.to_string(),
            if keep_open { "1" } else { "0" },
        )
    }

    pub fn automation_presets(&self) -> Result<Vec<AutomationPreset>> {
        let mut query = self
            .connection
            .prepare("SELECT name,payload FROM workstation_store WHERE kind=?1 ORDER BY name")?;
        let rows = query.query_map([KIND_AUTO_PRESET], |row| {
            let name: String = row.get(0)?;
            let payload: String = row.get(1)?;
            Ok((name, payload))
        })?;
        let mut out = Vec::new();
        for (idx, item) in rows.enumerate() {
            let (name, payload) = item?;
            out.push(AutomationPreset {
                id: i64::try_from(idx + 1).ok(),
                name,
                settings: Settings {
                    enabled: true,
                    rules: decode_automation_rules(&payload),
                },
            });
        }
        Ok(out)
    }

    pub fn save_automation_preset(&self, name: &str, settings: &Settings) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() || name.len() > 64 {
            return Err(invalid("Enter a preset name (1 to 64 characters)."));
        }
        let encoded = encode_automation_rules(&settings.rules);
        self.put_kv(KIND_AUTO_PRESET, name, &encoded)?;
        Ok(1)
    }

    pub fn delete_automation_preset(&self, id: i64) -> Result<()> {
        let all = self.automation_presets()?;
        if let Some(target) = all.into_iter().find(|p| p.id == Some(id)) {
            self.delete_kv(KIND_AUTO_PRESET, &target.name)?;
        }
        Ok(())
    }

    pub fn workspace_layouts(&self) -> Result<Vec<WorkspaceLayout>> {
        let mut query = self
            .connection
            .prepare("SELECT name,payload FROM workstation_store WHERE kind=?1 ORDER BY name")?;
        let rows = query.query_map([KIND_LAYOUT], |row| {
            let name: String = row.get(0)?;
            let payload: String = row.get(1)?;
            Ok((name, payload))
        })?;
        let mut out = Vec::new();
        for (idx, item) in rows.enumerate() {
            let (name, config) = item?;
            out.push(decode_layout(i64::try_from(idx + 1).ok(), name, &config));
        }
        Ok(out)
    }

    pub fn save_workspace_layout(&self, layout: &WorkspaceLayout) -> Result<i64> {
        let name = layout.name.trim();
        if name.is_empty() || name.len() > 64 {
            return Err(invalid("Enter a layout name (1 to 64 characters)."));
        }
        let encoded = encode_layout(layout);
        self.put_kv(KIND_LAYOUT, name, &encoded)?;
        Ok(1)
    }

    pub fn delete_workspace_layout(&self, id: i64) -> Result<()> {
        let all = self.workspace_layouts()?;
        if let Some(target) = all.into_iter().find(|l| l.id == Some(id)) {
            self.delete_kv(KIND_LAYOUT, &target.name)?;
        }
        Ok(())
    }

    pub fn load_active_layout(&self) -> Result<WorkspaceLayout> {
        let row = self.get_kv(KIND_UI_STATE, "active_layout");
        let name = self
            .get_kv(KIND_UI_STATE, "active_layout_name")
            .unwrap_or_else(|| WorkspaceLayout::default().name);
        Ok(row.map_or_else(WorkspaceLayout::default, |raw| {
            decode_layout(None, name, &raw)
        }))
    }

    pub fn save_active_layout(&self, layout: &WorkspaceLayout) -> Result<()> {
        let encoded = encode_layout(layout);
        let tx = self.write_transaction()?;
        tx.execute(
            "INSERT INTO workstation_store(kind,name,payload) VALUES(?1,?2,?3)
             ON CONFLICT(kind,name) DO UPDATE SET payload=excluded.payload",
            params![KIND_UI_STATE, "active_layout", encoded],
        )?;
        tx.execute(
            "INSERT INTO workstation_store(kind,name,payload) VALUES(?1,?2,?3)
             ON CONFLICT(kind,name) DO UPDATE SET payload=excluded.payload",
            params![KIND_UI_STATE, "active_layout_name", layout.name.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn session_error_counts(&self) -> Result<BTreeMap<i64, usize>> {
        let mut query = self.connection.prepare(
            "SELECT profile, count(*) FROM history
             WHERE time_ms>=?1 AND (
                 kind IN ('3','j','9')
                 OR status NOT IN ('Sent','Received')
                 OR (kind='8' AND (
                     instr(CAST(raw AS TEXT), char(1)||'39=8'||char(1))>0
                     OR instr(CAST(raw AS TEXT), char(1)||'150=8'||char(1))>0
                 ))
             )
             GROUP BY profile",
        )?;
        let rows = query.query_map([super::retention_cutoff()], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, usize>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn list_kv(&self, kind: &str) -> Result<Vec<(String, String)>> {
        let mut query = self.connection.prepare(
            "SELECT name,payload FROM workstation_store WHERE kind=?1 ORDER BY name DESC",
        )?;
        let rows = query.query_map([kind], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn get_kv(&self, kind: &str, name: &str) -> Option<String> {
        self.connection
            .query_row(
                "SELECT payload FROM workstation_store WHERE kind=?1 AND name=?2",
                params![kind, name],
                |row| row.get(0),
            )
            .ok()
    }

    pub(crate) fn put_kv(&self, kind: &str, name: &str, payload: &str) -> Result<()> {
        let tx = self.write_transaction()?;
        tx.execute(
            "INSERT INTO workstation_store(kind,name,payload) VALUES(?1,?2,?3)
             ON CONFLICT(kind,name) DO UPDATE SET payload=excluded.payload",
            params![kind, name, payload],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn delete_kv(&self, kind: &str, name: &str) -> Result<()> {
        let tx = self.write_transaction()?;
        tx.execute(
            "DELETE FROM workstation_store WHERE kind=?1 AND name=?2",
            params![kind, name],
        )?;
        tx.commit()?;
        Ok(())
    }
}
