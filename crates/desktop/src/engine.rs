//! Shared, thread-safe, UI-agnostic FIXTester engine.
//!
//! Owns the SQLite `Store`, live `Sessions` worker pool, persisted automation
//! settings, and auto-match preferences behind a clean `Clone + Send + Sync`
//! handle so the native CPU GUI, embedded Web UI, Terminal UI (`ratatui`), and
//! future load-generation workers can all drive the exact same FIX core.

mod dto;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use fix_codec::Decoder;
use fix_dict::Version;
use fix_session::SequenceNumbers;

use crate::load::{
    BenchmarkReport, LoadConfig, LoadCoordinator, LoadPreset, LoadStatus, report as load_report,
};
use crate::model::execution::automation::Settings;
use crate::model::execution::{Action, Context, Report};
use crate::model::inspect::{
    build_blotter, decode_tree, diagnose, diff_against_chain, format_pipe,
};
use crate::model::templates::{OrderTemplate, builtin_automation_presets};
use crate::model::{Application, FIELDS_MAX, Order, OrderKind, OrderValues};
use crate::store::{Entry, Filter, Reset, SavedProfile, Store, escape};
use crate::transport::{Phase, Send as WireSend, Sessions, StartOptions};
use crate::{Result, invalid};

pub use dto::{
    AutomationPresetDto, AutomationRuleDto, AutomationSettingsDto, BlotterOrderDto, DiagnosisDto,
    DiffRowDto, EngineSnapshot, EntryInspection, FieldNodeDto, OrderRequest, ProfileInput,
    ProfileSnapshot, QuickExecutionRequest, TemplateInput, TimelineEntryDto, parse_role,
    parse_version,
};

#[derive(Debug)]
struct EngineState {
    store: Store,
    sessions: Sessions,
    automation: BTreeMap<i64, Settings>,
    auto_match: BTreeMap<i64, bool>,
    load: LoadCoordinator,
}

/// Thread-safe handle to the FIXTester session & storage engine.
#[derive(Debug, Clone)]
pub struct Engine {
    state: Arc<Mutex<EngineState>>,
    revision: Arc<AtomicU64>,
}

impl Engine {
    pub fn open(database: &Path) -> Result<Self> {
        let store = Store::open(database)?;
        let mut automation = store.load_profile_automation().unwrap_or_default();
        // Safety invariant: automation always starts disarmed on startup.
        for settings in automation.values_mut() {
            settings.enabled = false;
        }
        let auto_match = store.load_profile_auto_match().unwrap_or_default();
        Ok(Self {
            state: Arc::new(Mutex::new(EngineState {
                store,
                sessions: Sessions::default(),
                automation,
                auto_match,
                load: LoadCoordinator::default(),
            })),
            revision: Arc::new(AtomicU64::new(1)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, EngineState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn bump(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Monotonic revision fingerprint combining local mutations and active session updates.
    /// Operates purely in memory (zero SQLite I/O).
    pub fn state_fingerprint(&self) -> u64 {
        let rev = self.revision.load(Ordering::Relaxed);
        let guard = self.lock();
        let worker_fp = guard.sessions.status_fingerprint();
        let load_fp = guard.load.fingerprint();
        rev.wrapping_mul(31)
            .wrapping_add(worker_fp)
            .wrapping_mul(31)
            .wrapping_add(load_fp)
    }

    pub fn profiles(&self) -> Result<Vec<ProfileSnapshot>> {
        let mut guard = self.lock();
        disarm_finished_sessions(&mut guard);
        build_profile_snapshots(&guard)
    }

    pub fn save_profile(&self, input: &ProfileInput) -> Result<i64> {
        let profile = input.into_profile()?;
        let id = {
            let mut guard = self.lock();
            if let Some(id) = input.id {
                require_not_in_load(&guard, id)?;
                guard.sessions.require_stopped(id)?;
            }
            guard.store.save_profile(input.id, &profile)?
        };
        self.bump();
        Ok(id)
    }

    pub fn start_session(&self, id: i64, auto_match_once: bool) -> Result<()> {
        let mut guard = self.lock();
        require_not_in_load(&guard, id)?;
        disarm_finished_sessions(&mut guard);
        start_locked(&mut guard, id, auto_match_once)?;
        drop(guard);
        self.bump();
        Ok(())
    }

    pub fn stop_session(&self, id: i64) {
        {
            let mut guard = self.lock();
            let EngineState {
                store,
                sessions,
                automation,
                ..
            } = &mut *guard;
            sessions.stop(id);
            // Disarm automation on stop for safety, matching desktop behavior.
            if let Some(settings) = automation.get_mut(&id) {
                settings.enabled = false;
                let _ = store.save_profile_automation(id, settings);
            }
        }
        self.bump();
    }

    pub fn force_stop_session(&self, id: i64) {
        {
            let mut guard = self.lock();
            let EngineState {
                store,
                sessions,
                automation,
                ..
            } = &mut *guard;
            sessions.force_stop(id);
            if let Some(settings) = automation.get_mut(&id) {
                settings.enabled = false;
                let _ = store.save_profile_automation(id, settings);
            }
        }
        self.bump();
    }

    pub fn clean_start_session(&self, id: i64) -> Result<()> {
        require_not_in_load(&self.lock(), id)?;
        self.stop_session(id);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !self.lock().sessions.is_running(id) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if self.lock().sessions.is_running(id) {
            self.force_stop_session(id);
            let force_deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < force_deadline && self.lock().sessions.is_running(id) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        {
            let mut guard = self.lock();
            require_not_in_load(&guard, id)?;
            disarm_finished_sessions(&mut guard);
            guard.sessions.require_stopped(id)?;
            let EngineState {
                store, sessions, ..
            } = &mut *guard;
            sessions.clear_history(store, id)?;
            sessions.reset_local(store, id)?;
            start_locked(&mut guard, id, false)?;
        }
        self.bump();
        Ok(())
    }

    pub fn set_sequences(&self, id: i64, outbound: u64, inbound: u64) -> Result<SequenceNumbers> {
        let seq = {
            let mut guard = self.lock();
            require_not_in_load(&guard, id)?;
            let EngineState {
                store, sessions, ..
            } = &mut *guard;
            sessions.set_sequences(store, id, outbound, inbound)?
        };
        self.bump();
        Ok(seq)
    }

    pub fn reset_local(&self, id: i64) -> Result<SequenceNumbers> {
        self.set_sequences(id, 0, 0)
    }

    pub fn arm_reset(&self, id: i64) -> Result<()> {
        {
            let mut guard = self.lock();
            require_not_in_load(&guard, id)?;
            let EngineState {
                store, sessions, ..
            } = &mut *guard;
            sessions.reset(store, id)?;
        }
        self.bump();
        Ok(())
    }

    pub fn keep_reset_numbers(&self, id: i64) -> Result<()> {
        {
            let mut guard = self.lock();
            let EngineState {
                store, sessions, ..
            } = &mut *guard;
            sessions.keep_reset_numbers(store, id)?;
        }
        self.bump();
        Ok(())
    }

    pub fn clear_history(&self, id: i64) -> Result<usize> {
        let removed = {
            let guard = self.lock();
            guard.sessions.clear_history(&guard.store, id)?
        };
        self.bump();
        Ok(removed)
    }

    pub fn set_auto_match(&self, id: i64, enabled: bool) -> Result<()> {
        {
            let mut guard = self.lock();
            guard.store.save_profile_auto_match(id, enabled)?;
            guard.auto_match.insert(id, enabled);
        }
        self.bump();
        Ok(())
    }

    pub fn set_automation(&self, id: i64, settings: Settings) -> Result<()> {
        {
            let mut guard = self.lock();
            guard.sessions.require_stopped(id)?;
            if settings.enabled {
                let _ = settings.compile()?;
            }
            guard.store.save_profile_automation(id, &settings)?;
            guard.automation.insert(id, settings);
        }
        self.bump();
        Ok(())
    }

    pub fn send_test_request(&self, id: i64) -> Result<()> {
        self.lock().sessions.send_test_request(id)?;
        self.bump();
        Ok(())
    }

    pub fn send_heartbeat(&self, id: i64) -> Result<()> {
        self.lock().sessions.send_heartbeat(id)?;
        self.bump();
        Ok(())
    }

    pub fn send_order(&self, id: i64, req: OrderRequest) -> Result<()> {
        let kind = req.parse_kind()?;
        let values = OrderValues {
            symbol: req.symbol.trim().to_owned(),
            side: req.side.trim().to_owned(),
            order_type: if req.order_type.trim().is_empty() {
                "2".into()
            } else {
                req.order_type.trim().to_owned()
            },
            quantity: req.quantity.trim().to_owned(),
            price: req.price.trim().to_owned(),
            stop_price: req.stop_price.trim().to_owned(),
            time_in_force: req.time_in_force.trim().to_owned(),
            expire_date: req.expire_date.trim().to_owned(),
            customer: req.customer.trim().to_owned(),
            optional: req.optional,
        };
        let order = Order::new(kind, values, req.original.trim().to_owned());
        order.validate()?;
        self.lock().sessions.send_with_additional_tags(
            id,
            WireSend::Order(order),
            req.additional.trim(),
        )?;
        self.bump();
        Ok(())
    }

    pub fn send_order_action_from_entry(
        &self,
        id: i64,
        entry_id: i64,
        kind: OrderKind,
        quantity: Option<String>,
        price: Option<String>,
        additional: &str,
    ) -> Result<()> {
        let order = {
            let guard = self.lock();
            let saved = find_profile(&guard.store, id)?;
            let row = find_entry(&guard.store, id, entry_id)?;
            let mut decoder = Decoder::new(FIELDS_MAX);
            let msg = decoder
                .decode(&row.raw)
                .map_err(|_| invalid("Cannot decode selected order message."))?;
            let mut order = Order::from_sent(kind, saved.profile.version, msg)?;
            if let Some(q) = quantity
                && !q.trim().is_empty()
            {
                q.trim().clone_into(&mut order.values.quantity);
            }
            if let Some(p) = price
                && !p.trim().is_empty()
            {
                p.trim().clone_into(&mut order.values.price);
            }
            order.validate()?;
            order
        };
        self.lock().sessions.send_with_additional_tags(
            id,
            WireSend::Order(order),
            additional.trim(),
        )?;
        self.bump();
        Ok(())
    }

    pub fn send_tags(&self, id: i64, kind: &str, tags_text: &str) -> Result<()> {
        let app = {
            let guard = self.lock();
            let saved = find_profile(&guard.store, id)?;
            Application::tags(saved.profile.version, kind.trim(), tags_text)?
        };
        self.lock().sessions.send(id, WireSend::Tags(app))?;
        self.bump();
        Ok(())
    }

    /// Sends a one-click Acceptor execution report (Ack, PartialFill, FullFill, Reject, Cancel)
    /// referencing an incoming order history entry.
    pub fn send_quick_execution(&self, id: i64, req: &QuickExecutionRequest) -> Result<()> {
        let action = req.parse_action()?;
        let report = {
            let guard = self.lock();
            let saved = find_profile(&guard.store, id)?;
            let row = find_entry(&guard.store, id, req.entry_id)?;
            let recent = guard.store.history(id, &Filter::default(), None)?;
            let blotter = build_blotter(saved.profile.version, &recent);
            let chain = blotter
                .iter()
                .find(|o| o.latest_order_entry_id == row.id || o.chain_entry_ids.contains(&row.id));
            build_quick_report(saved.profile.version, &row, chain, action, req)?
        };
        self.lock().sessions.send(id, WireSend::Execution(report))?;
        self.bump();
        Ok(())
    }

    pub fn save_template(&self, input: TemplateInput) -> Result<()> {
        let tpl = OrderTemplate {
            id: None,
            name: input.name,
            values: OrderValues {
                symbol: input.symbol,
                side: input.side,
                order_type: if input.order_type.is_empty() {
                    "2".into()
                } else {
                    input.order_type
                },
                quantity: input.quantity,
                price: input.price,
                stop_price: input.stop_price,
                time_in_force: input.time_in_force,
                expire_date: input.expire_date,
                customer: input.customer,
                optional: input.optional,
            },
            additional: input.additional,
        };
        self.lock().store.save_order_template(&tpl)?;
        self.bump();
        Ok(())
    }

    pub fn delete_template(&self, name: &str) -> Result<()> {
        self.lock().store.delete_order_template_by_name(name)?;
        self.bump();
        Ok(())
    }

    pub fn snapshot(
        &self,
        selected_profile: Option<i64>,
        filter: &Filter,
    ) -> Result<EngineSnapshot> {
        let mut guard = self.lock();
        disarm_finished_sessions(&mut guard);
        let profiles = build_profile_snapshots(&guard)?;
        let selected_id = selected_profile
            .filter(|id| profiles.iter().any(|p| p.id == *id))
            .or_else(|| profiles.first().map(|p| p.id));

        let (entries, blotter) = if let Some(pid) = selected_id {
            let saved = find_profile(&guard.store, pid)?;
            let rows = guard.store.history(pid, filter, None)?;
            let blotter_rows = guard.store.history(pid, &Filter::default(), None)?;
            let blotter = build_blotter(saved.profile.version, &blotter_rows)
                .into_iter()
                .map(BlotterOrderDto::from)
                .collect();
            let entries = rows.iter().map(TimelineEntryDto::from_entry).collect();
            (entries, blotter)
        } else {
            (Vec::new(), Vec::new())
        };

        let templates = guard
            .store
            .order_templates()
            .unwrap_or_default()
            .into_iter()
            .map(TemplateInput::from_template)
            .collect();

        let mut presets: Vec<AutomationPresetDto> = builtin_automation_presets()
            .into_iter()
            .map(AutomationPresetDto::from_preset)
            .collect();
        if let Ok(saved_presets) = guard.store.automation_presets() {
            presets.extend(
                saved_presets
                    .into_iter()
                    .map(AutomationPresetDto::from_preset),
            );
        }

        Ok(EngineSnapshot {
            revision: self.revision.load(Ordering::Relaxed),
            selected_profile: selected_id,
            profiles,
            entries,
            blotter,
            templates,
            automation_presets: presets,
        })
    }

    pub fn inspect_entry(&self, profile_id: i64, entry_id: i64) -> Result<EntryInspection> {
        let guard = self.lock();
        let saved = find_profile(&guard.store, profile_id)?;
        let rows = guard.store.history(profile_id, &Filter::default(), None)?;
        let row = match rows.iter().find(|e| e.id == entry_id).cloned() {
            Some(found) => found,
            None => guard
                .store
                .entry_by_id(profile_id, entry_id)?
                .ok_or_else(|| invalid("Selected message was not found."))?,
        };

        let version = saved.profile.version;
        let diagnosis = diagnose(version, &row);
        let highlight_tag = diagnosis.as_ref().and_then(|d| d.ref_tag.map(|(t, _)| t));
        let fields = decode_tree(version, &row.raw, highlight_tag)
            .unwrap_or_default()
            .into_iter()
            .map(FieldNodeDto::from_node)
            .collect();
        let diff = diff_against_chain(version, &row, &rows).map(|d| {
            (
                d.base_entry_id,
                d.base_label,
                d.rows.into_iter().map(DiffRowDto::from).collect(),
            )
        });
        let (diff_base_id, diff_base_label, diff_rows) = match diff {
            Some((bid, lbl, r)) => (Some(bid), Some(lbl), r),
            None => (None, None, Vec::new()),
        };

        Ok(EntryInspection {
            entry: TimelineEntryDto::from_entry(&row),
            pipe_text: format_pipe(&row.raw),
            raw_escaped: escape(&row.raw),
            diagnosis: diagnosis.map(DiagnosisDto::from),
            fields,
            diff_base_id,
            diff_base_label,
            diff_rows,
        })
    }

    pub fn export_history_bytes(&self, id: i64, filter: &Filter) -> Result<(usize, Vec<u8>)> {
        self.lock().store.export_bytes(id, filter)
    }

    pub fn purge_tick(&self) -> Result<bool> {
        self.lock().store.purge()
    }

    pub fn start_load_test(&self, config: LoadConfig) -> Result<()> {
        {
            let mut guard = self.lock();
            for &id in config
                .initiator_profile_ids
                .iter()
                .chain(config.acceptor_profile_ids.iter())
            {
                if guard.sessions.is_running(id) {
                    return Err(invalid(format!(
                        "Profile {id} is currently running as an interactive session. Stop it before starting a load test."
                    )));
                }
            }
            let EngineState { store, load, .. } = &mut *guard;
            load.start(store, config)?;
        }
        self.bump();
        Ok(())
    }

    pub fn stop_load_test(&self, abort: bool) {
        self.lock().load.stop(abort);
        self.bump();
    }

    pub fn load_status(&self) -> LoadStatus {
        self.lock().load.status()
    }

    pub fn load_reports(&self) -> Result<Vec<BenchmarkReport>> {
        load_report::list_reports(&self.lock().store)
    }

    pub fn load_report(&self, id: &str) -> Result<BenchmarkReport> {
        load_report::get_report(&self.lock().store, id)
    }

    pub fn delete_load_report(&self, id: &str) -> Result<()> {
        load_report::delete_report(&self.lock().store, id)?;
        self.bump();
        Ok(())
    }

    pub fn export_load_report(&self, id: &str, format: &str) -> Result<(String, String, Vec<u8>)> {
        let report = self.load_report(id)?;
        let safe_id: String = report
            .id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        match format.to_ascii_lowercase().as_str() {
            "json" => {
                let bytes = serde_json::to_vec_pretty(&report)
                    .map_err(|err| invalid(format!("Failed to serialize report JSON: {err}")))?;
                Ok((
                    format!("fixtester-load-{safe_id}.json"),
                    "application/json; charset=utf-8".into(),
                    bytes,
                ))
            }
            "csv" => Ok((
                format!("fixtester-load-{safe_id}.csv"),
                "text/csv; charset=utf-8".into(),
                load_report::render_csv_report(&report).into_bytes(),
            )),
            "html" | "" => Ok((
                format!("fixtester-load-{safe_id}.html"),
                "text/html; charset=utf-8".into(),
                load_report::render_html_report(&report).into_bytes(),
            )),
            other => Err(invalid(format!(
                "Unsupported report export format '{other}'. Use html, json, or csv."
            ))),
        }
    }

    pub fn load_presets(&self) -> Result<Vec<LoadPreset>> {
        load_report::list_presets(&self.lock().store)
    }

    pub fn save_load_preset(&self, preset: &LoadPreset) -> Result<()> {
        load_report::save_preset(&self.lock().store, preset)?;
        self.bump();
        Ok(())
    }

    pub fn delete_load_preset(&self, name: &str) -> Result<()> {
        load_report::delete_preset(&self.lock().store, name)?;
        self.bump();
        Ok(())
    }

    pub fn shutdown(&self) {
        let mut guard = self.lock();
        guard.load.shutdown();
        if let Ok(profiles) = guard.store.profiles() {
            for saved in profiles {
                guard.sessions.stop(saved.id);
            }
        }
        guard.sessions = Sessions::default();
    }
}

fn require_not_in_load(guard: &EngineState, id: i64) -> Result<()> {
    if guard.load.uses_profile(id) {
        return Err(invalid(format!(
            "Profile {id} is currently in use by an active load test. Stop the load test first."
        )));
    }
    Ok(())
}

fn start_locked(guard: &mut EngineState, id: i64, auto_match_once: bool) -> Result<()> {
    let saved = find_profile(&guard.store, id)?;
    let automation = guard.automation.get(&id).cloned().unwrap_or_default();
    let auto_match = guard.auto_match.get(&id).copied().unwrap_or(false);
    let options = StartOptions {
        automation,
        auto_match,
        auto_match_once,
    };
    let EngineState {
        store, sessions, ..
    } = guard;
    sessions.start_with_options(store, saved, &options)
}

fn disarm_finished_sessions(guard: &mut EngineState) {
    let finished = guard.sessions.finished_ids();
    let EngineState {
        store, automation, ..
    } = guard;
    for id in finished {
        if let Some(settings) = automation.get_mut(&id)
            && settings.enabled
        {
            settings.enabled = false;
            let _ = store.save_profile_automation(id, settings);
        }
    }
}

fn find_profile(store: &Store, id: i64) -> Result<SavedProfile> {
    store
        .profiles()?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| invalid("Profile not found."))
}

fn find_entry(store: &Store, profile_id: i64, entry_id: i64) -> Result<Entry> {
    store
        .entry_by_id(profile_id, entry_id)?
        .ok_or_else(|| invalid("Message entry not found."))
}

fn build_profile_snapshots(guard: &EngineState) -> Result<Vec<ProfileSnapshot>> {
    let saved_profiles = guard.store.profiles()?;
    let mut out = Vec::with_capacity(saved_profiles.len());
    for saved in saved_profiles {
        let cp = guard.store.checkpoint(saved.id)?;
        let status = guard.sessions.status(saved.id);
        let running = guard.sessions.is_running(saved.id);
        let phase = status.as_ref().map_or(Phase::Stopped, |s| s.phase);
        let seq = status.as_ref().map_or(cp.seq, |s| s.seq);
        let notice = status
            .as_ref()
            .map_or_else(String::new, |s| s.notice.clone());
        let send_error = status.as_ref().and_then(|s| s.send_error.clone());
        let automation = guard.automation.get(&saved.id).cloned().unwrap_or_default();
        let auto_match = guard.auto_match.get(&saved.id).copied().unwrap_or(false);
        out.push(ProfileSnapshot {
            id: saved.id,
            name: saved.profile.name,
            version: saved.profile.version.begin_string().to_owned(),
            sender: saved.profile.sender,
            target: saved.profile.target,
            role: match saved.profile.role {
                fix_session::Role::Initiator => "initiator".into(),
                fix_session::Role::Acceptor => "acceptor".into(),
            },
            address: saved.profile.address.to_string(),
            heartbeat: saved.profile.heartbeat,
            running,
            phase: phase.label().to_owned(),
            active: phase == Phase::Link(fix_session::State::Active),
            next_sender: seq.next_sender,
            next_target: seq.next_target,
            reset_state: match cp.reset {
                Reset::None => "none".into(),
                Reset::Armed => "armed".into(),
                Reset::Unconfirmed => "unconfirmed".into(),
            },
            notice,
            send_error,
            auto_match,
            automation: AutomationSettingsDto::from_settings(&automation),
        });
    }
    Ok(out)
}

fn build_quick_report(
    version: Version,
    row: &Entry,
    chain: Option<&crate::model::inspect::BlotterOrder>,
    action: Action,
    req: &QuickExecutionRequest,
) -> Result<Report> {
    let ctx = Context::read(version, row)?;
    let mut report = Report::draft(&ctx, None, action)?;
    let order_qty_str = chain.map_or_else(
        || report_field(&mut report, 38).to_owned(),
        |c| c.quantity.clone(),
    );
    let prior_cum_str = chain.map_or_else(|| "0".to_owned(), |c| c.cum_qty.clone());
    let order_px = report_field(&mut report, 44).to_owned();
    let fill_px = req
        .price
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&order_px)
        .to_owned();

    let total_scaled = parse_scaled_decimal(&order_qty_str)?;
    let prior_cum = parse_scaled_decimal(&prior_cum_str).unwrap_or(0);
    let remaining = total_scaled.saturating_sub(prior_cum);

    match action {
        Action::FullFill | Action::PartialFill => apply_quick_fill(
            &mut report,
            action,
            total_scaled,
            prior_cum,
            remaining,
            &fill_px,
            req.quantity.as_deref(),
        )?,
        Action::Cancel => {
            let cum_str = format_scaled_decimal(prior_cum);
            let avg_px = if prior_cum == 0 || fill_px.is_empty() {
                "0"
            } else {
                &fill_px
            };
            set_report_field(&mut report, 14, &cum_str);
            set_report_field(&mut report, 151, "0");
            set_report_field(&mut report, 6, avg_px);
        }
        Action::Reject => {
            if let Some(text) = req.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                set_report_field(&mut report, 58, text);
            }
        }
        _ => {}
    }
    report.validate()?;
    Ok(report)
}

fn apply_quick_fill(
    report: &mut Report,
    action: Action,
    total_scaled: u128,
    prior_cum: u128,
    remaining: u128,
    fill_px: &str,
    partial_qty: Option<&str>,
) -> Result<()> {
    if fill_px.is_empty() {
        return Err(invalid("Enter a fill price for a Market order."));
    }
    if action == Action::FullFill {
        if remaining == 0 {
            return Err(invalid("Order is already fully filled."));
        }
        let last_qty = format_scaled_decimal(remaining);
        let total_qty = format_scaled_decimal(total_scaled);
        set_report_field(report, 32, &last_qty);
        set_report_field(report, 31, fill_px);
        set_report_field(report, 14, &total_qty);
        set_report_field(report, 151, "0");
        set_report_field(report, 6, fill_px);
        return Ok(());
    }
    let fill_qty_raw = partial_qty
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("Enter a partial fill quantity."))?;
    let fill_scaled = parse_scaled_decimal(fill_qty_raw)?;
    if fill_scaled == 0 || fill_scaled >= remaining {
        return Err(invalid(
            "Partial fill quantity must be greater than 0 and less than remaining quantity.",
        ));
    }
    let new_cum = format_scaled_decimal(prior_cum + fill_scaled);
    let new_leaves = format_scaled_decimal(remaining - fill_scaled);
    set_report_field(report, 32, fill_qty_raw);
    set_report_field(report, 31, fill_px);
    set_report_field(report, 14, &new_cum);
    set_report_field(report, 151, &new_leaves);
    set_report_field(report, 6, fill_px);
    Ok(())
}

const DEC_SCALE: u128 = 1_000_000;

fn parse_scaled_decimal(text: &str) -> Result<u128> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(invalid("Enter a positive decimal quantity."));
    }
    let (whole_s, frac_s) = trimmed.split_once('.').unwrap_or((trimmed, ""));
    if (whole_s.is_empty() && frac_s.is_empty())
        || !whole_s.bytes().all(|b| b.is_ascii_digit())
        || !frac_s.bytes().all(|b| b.is_ascii_digit())
        || frac_s.len() > 6
    {
        return Err(invalid(
            "Enter a non-negative decimal with up to 6 decimal places.",
        ));
    }
    let whole: u128 = if whole_s.is_empty() {
        0
    } else {
        whole_s
            .parse()
            .map_err(|_| invalid("Decimal value is too large."))?
    };
    let mut frac: u128 = 0;
    for b in frac_s.bytes() {
        frac = frac * 10 + u128::from(b - b'0');
    }
    for _ in frac_s.len()..6 {
        frac *= 10;
    }
    whole
        .checked_mul(DEC_SCALE)
        .and_then(|v| v.checked_add(frac))
        .ok_or_else(|| invalid("Decimal value overflows."))
}

fn format_scaled_decimal(value: u128) -> String {
    let whole = value / DEC_SCALE;
    let frac = value % DEC_SCALE;
    if frac == 0 {
        return whole.to_string();
    }
    let frac_str = format!("{frac:06}");
    format!("{whole}.{}", frac_str.trim_end_matches('0'))
}

fn report_field(report: &mut Report, tag: u32) -> &str {
    report
        .fields_mut()
        .iter()
        .find(|f| f.tag == tag)
        .map_or("", |f| f.value.as_str())
}

fn set_report_field(report: &mut Report, tag: u32, value: &str) {
    if let Some(field) = report.fields_mut().iter_mut().find(|f| f.tag == tag) {
        value.clone_into(&mut field.value);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::model::execution::automation::{Response, Rule};
    use std::net::TcpListener;

    fn free_addr() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().to_string()
    }

    fn setup_pair(engine: &Engine) -> (i64, i64) {
        let addr = free_addr();
        let acc = engine
            .save_profile(&ProfileInput {
                id: None,
                name: "Broker".into(),
                version: "FIX.4.4".into(),
                sender: "BROKER".into(),
                target: "CLIENT".into(),
                role: "acceptor".into(),
                address: addr.clone(),
                heartbeat: 30,
            })
            .unwrap();
        let init = engine
            .save_profile(&ProfileInput {
                id: None,
                name: "Client".into(),
                version: "FIX.4.4".into(),
                sender: "CLIENT".into(),
                target: "BROKER".into(),
                role: "initiator".into(),
                address: addr,
                heartbeat: 30,
            })
            .unwrap();
        (acc, init)
    }

    #[test]
    fn engine_runs_full_loopback_order_and_inspection_flow() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("engine.sqlite3")).unwrap();
        let (acc, init) = setup_pair(&engine);

        engine
            .set_automation(
                acc,
                Settings {
                    enabled: true,
                    rules: [
                        Rule {
                            response: Response::FullFill,
                            ..Rule::default()
                        },
                        Rule::default(),
                        Rule::default(),
                    ],
                },
            )
            .unwrap();

        engine.start_session(acc, false).unwrap();
        let listen_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < listen_deadline
            && !engine
                .profiles()
                .unwrap()
                .iter()
                .any(|p| p.id == acc && p.phase == "Listening")
        {
            std::thread::sleep(Duration::from_millis(15));
        }
        engine.start_session(init, false).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !engine.profiles().unwrap().iter().all(|p| p.active) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(engine.profiles().unwrap().iter().all(|p| p.active));

        engine
            .send_order(
                init,
                OrderRequest {
                    kind: "new".into(),
                    symbol: "AAPL".into(),
                    side: "1".into(),
                    order_type: "2".into(),
                    quantity: "100".into(),
                    price: "192.50".into(),
                    ..OrderRequest::default()
                },
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut exec_entry_id = None;
        while Instant::now() < deadline {
            let snap = engine.snapshot(Some(init), &Filter::default()).unwrap();
            if let Some(row) = snap.entries.iter().find(|e| e.kind == "8")
                && snap
                    .blotter
                    .iter()
                    .any(|b| b.symbol == "AAPL" && b.cum_qty == "100")
            {
                exec_entry_id = Some(row.id);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let inspection = engine.inspect_entry(init, exec_entry_id.unwrap()).unwrap();
        assert!(inspection.pipe_text.contains("35=8"));
        assert!(!inspection.fields.is_empty());

        engine.shutdown();
    }
}
