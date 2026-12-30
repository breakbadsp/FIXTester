//! Shared, thread-safe, UI-agnostic FIXTester engine.
//!
//! Owns the SQLite `Store`, live `Sessions` worker pool, persisted automation
//! settings, and auto-match preferences behind a clean `Clone + Send + Sync`
//! handle so the native CPU GUI, embedded Web UI, Terminal UI (`ratatui`), and
//! future load-generation workers can all drive the exact same FIX core.

mod dto;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use fix_session::SequenceNumbers;

use crate::dialect::Dialect;
use crate::load::{
    BenchmarkReport, LoadConfig, LoadCoordinator, LoadGlobals, LoadGlobalsBook, LoadPreset,
    LoadStatus, globals as load_globals, report as load_report,
};
use crate::model::bulk::{self, BulkAction, BulkGate, BulkJob, BulkPlan, BulkReport};
use crate::model::execution::automation::Settings;
use crate::model::execution::{
    Action, Context, ExecutionDefaults, PopulatedReport, Report, Source,
};
use crate::model::inspect::{
    build_blotter, chain_rows, decode_tree, diagnose, diff_against_chain, export_chain_rows,
    format_pipe,
};
use crate::model::multileg::{MultilegAction, MultilegTicket, fresh_multileg_id};
use crate::model::raw::{RawFixAnalysis, analyze_raw_fix, build_raw_application};
use crate::model::templates::{LastOrderDraft, OrderTemplate, builtin_automation_presets};
use crate::model::{Application, Order, OrderKind, OrderValues, now};
use crate::status::SessionState;
use crate::store::{Entry, Filter, Reset, SavedProfile, Store, escape};
use crate::transport::{Handle, Phase, Send as WireSend, Sessions, StartOptions};
use crate::{Result, invalid};

pub use dto::{
    AutomationPresetDto, AutomationRuleDto, AutomationSettingsDto, BlotterOrderDto, BulkPlanDto,
    BulkReportDto, BulkRequest, BulkRowDto, DiagnosisDto, DictionaryInput, DiffRowDto,
    EngineSnapshot, EntryInspection, ExecutionActionDto, ExecutionChildDto, ExecutionDraftDto,
    ExecutionFieldDto, ExecutionFieldValueDto, ExecutionMenuDto, ExecutionRequest, FieldNodeDto,
    MultilegDraftDto, MultilegOrderRequest, OrderRequest, ProfileInput, ProfileSnapshot,
    QuickExecutionRequest, RawFixRequest, ReplaceOrderDraftDto, ReplaceOverrides, TemplateInput,
    TimelineEntryDto, parse_role, parse_version,
};

#[derive(Debug)]
struct EngineState {
    store: Store,
    sessions: Sessions,
    automation: BTreeMap<i64, Settings>,
    auto_match: BTreeMap<i64, bool>,
    load: LoadCoordinator,
    /// One bulk send per session at a time.
    bulk_gate: BulkGate,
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
                bulk_gate: BulkGate::default(),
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
        let mut profile = input.into_profile()?;
        let id = {
            let mut guard = self.lock();
            if let (Some(id), DictionaryInput::Keep) = (input.id, &input.dictionary) {
                profile.dictionary = find_profile(&guard.store, id)?.profile.dictionary;
            }
            if let Some(id) = input.id {
                require_not_in_load(&guard, id)?;
                guard.sessions.require_stopped(id)?;
            }
            let id = guard.store.save_profile(input.id, &profile)?;
            if !profile.dialect().standard_orders() {
                // The session cannot start with automation on, and the UIs hide its switch.
                let EngineState {
                    automation, store, ..
                } = &mut *guard;
                if let Some(settings) = automation.get_mut(&id) {
                    settings.enabled = false;
                    let _ = store.save_profile_automation(id, settings);
                }
            }
            id
        };
        self.bump();
        Ok(id)
    }

    pub(crate) fn saved_profile(&self, id: i64) -> Result<SavedProfile> {
        find_profile(&self.lock().store, id)
    }

    pub fn delete_profile(&self, id: i64) -> Result<()> {
        let mut guard = self.lock();
        require_not_in_load(&guard, id)?;
        let EngineState {
            sessions, store, ..
        } = &mut *guard;
        sessions.delete_profile(store, id)?;
        guard.automation.remove(&id);
        guard.auto_match.remove(&id);
        drop(guard);
        self.bump();
        Ok(())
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
        self.wait_for_stop(id, Duration::from_millis(500));
    }

    fn wait_for_stop(&self, id: i64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline && self.lock().sessions.is_stopping(id) {
            std::thread::sleep(Duration::from_millis(10));
        }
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
        self.wait_for_stop(id, Duration::from_millis(2500));
        if self.lock().sessions.is_stopping(id) {
            self.force_stop_session(id);
            self.wait_for_stop(id, Duration::from_secs(1));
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
            // A run that ended before this call must not disarm these settings later.
            disarm_finished_sessions(&mut guard);
            guard.sessions.require_stopped(id)?;
            if settings.enabled {
                let _ = settings.compile()?;
                find_profile(&guard.store, id)?
                    .profile
                    .dialect()
                    .require_standard_orders()?;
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
        let order = Order::new(kind, values.clone(), req.original.trim().to_owned());
        order.validate()?;
        let additional = req.additional.trim().to_owned();
        {
            let guard = self.lock();
            find_profile(&guard.store, id)?
                .profile
                .dialect()
                .require_standard_orders()?;
            check_additional_tags(&guard.store, id, &order, &additional)?;
            guard
                .sessions
                .send_with_additional_tags(id, WireSend::Order(order), &additional)?;
            if kind == OrderKind::New {
                let draft = LastOrderDraft::from_values(
                    values,
                    additional,
                    req.template_name.trim().to_owned(),
                    req.keep_open,
                );
                let _ = guard.store.save_order_draft(id, &draft);
            } else if kind == OrderKind::Replace {
                let _ = guard.store.save_replace_keep_open(id, req.keep_open);
            }
        }
        self.bump();
        Ok(())
    }

    pub fn replace_draft_from_entry(&self, id: i64, entry_id: i64) -> Result<ReplaceOrderDraftDto> {
        let guard = self.lock();
        let saved = find_profile(&guard.store, id)?;
        saved.profile.dialect().require_standard_orders()?;
        let row = find_entry(&guard.store, id, entry_id)?;
        let mut decoder = saved.profile.dialect().decoder();
        let msg = decoder
            .decode(&row.raw)
            .map_err(|_| invalid("Cannot decode selected order message."))?;
        let order = Order::from_sent(OrderKind::Replace, saved.profile.version, msg)?;
        let keep_open = guard.store.load_replace_keep_open(id);
        Ok(ReplaceOrderDraftDto {
            entry_id,
            original: order.original.clone(),
            symbol: order.values.symbol.clone(),
            side: order.values.side.clone(),
            order_type: order.values.order_type.clone(),
            quantity: order.values.quantity.clone(),
            price: order.values.price.clone(),
            stop_price: order.values.stop_price.clone(),
            time_in_force: order.values.time_in_force.clone(),
            expire_date: order.values.expire_date.clone(),
            customer: order.values.customer.clone(),
            optional: order.values.optional.clone(),
            carried: order.carried().to_vec(),
            keep_open,
        })
    }

    pub fn send_replace_from_entry(
        &self,
        id: i64,
        entry_id: i64,
        overrides: &ReplaceOverrides,
    ) -> Result<()> {
        let order = {
            let guard = self.lock();
            let saved = find_profile(&guard.store, id)?;
            saved.profile.dialect().require_standard_orders()?;
            let row = find_entry(&guard.store, id, entry_id)?;
            let mut decoder = saved.profile.dialect().decoder();
            let msg = decoder
                .decode(&row.raw)
                .map_err(|_| invalid("Cannot decode selected order message."))?;
            let mut order = Order::from_sent(OrderKind::Replace, saved.profile.version, msg)?;
            apply_replace_overrides(&mut order, overrides);
            order.validate()?;
            order
        };
        {
            let guard = self.lock();
            let additional = overrides.additional.trim();
            check_additional_tags(&guard.store, id, &order, additional)?;
            guard
                .sessions
                .send_with_additional_tags(id, WireSend::Order(order), additional)?;
            if let Some(keep_open) = overrides.keep_open {
                let _ = guard.store.save_replace_keep_open(id, keep_open);
            }
        }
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
        if kind == OrderKind::Replace {
            return self.send_replace_from_entry(
                id,
                entry_id,
                &ReplaceOverrides {
                    quantity: quantity.filter(|q| !q.trim().is_empty()),
                    price: price.filter(|p| !p.trim().is_empty()),
                    additional: additional.to_owned(),
                    ..ReplaceOverrides::default()
                },
            );
        }
        let order = {
            let guard = self.lock();
            let saved = find_profile(&guard.store, id)?;
            saved.profile.dialect().require_standard_orders()?;
            let row = find_entry(&guard.store, id, entry_id)?;
            let mut decoder = saved.profile.dialect().decoder();
            let msg = decoder
                .decode(&row.raw)
                .map_err(|_| invalid("Cannot decode selected order message."))?;
            let order = Order::from_sent(kind, saved.profile.version, msg)?;
            order.validate()?;
            order
        };
        let guard = self.lock();
        check_additional_tags(&guard.store, id, &order, additional.trim())?;
        guard
            .sessions
            .send_with_additional_tags(id, WireSend::Order(order), additional.trim())?;
        drop(guard);
        self.bump();
        Ok(())
    }

    /// Plans a bulk action over the orders this session sent, by root ClOrdID.
    pub fn bulk_preview(&self, id: i64, roots: &[String], action: &BulkAction) -> Result<BulkPlan> {
        let guard = self.lock();
        let dialect = find_profile(&guard.store, id)?.profile.dialect();
        let (_, orders) = bulk::sent_orders(&guard.store, id, dialect)?;
        Ok(bulk::plan(
            &orders,
            &roots.iter().cloned().collect(),
            action,
        ))
    }

    /// Plans a bulk action on the current order state and sends one message for each step.
    pub fn send_bulk(&self, id: i64, roots: &[String], action: &BulkAction) -> Result<BulkReport> {
        self.send_bulk_with(id, roots, action, bulk::send_and_wait)
    }

    /// `send` sends one message and waits for the session to run it. The lock covers only the
    /// plan; other API calls do not wait for the sends.
    fn send_bulk_with(
        &self,
        id: i64,
        roots: &[String],
        action: &BulkAction,
        send: impl Fn(&Handle, WireSend) -> Result<()>,
    ) -> Result<BulkReport> {
        let (job, session) = {
            let guard = self.lock();
            let dialect = find_profile(&guard.store, id)?.profile.dialect();
            let targets = roots.iter().cloned().collect();
            let job = BulkJob::prepare(
                &guard.bulk_gate,
                &guard.store,
                id,
                dialect,
                &targets,
                action,
            )?;
            (job, guard.sessions.handle(id))
        };
        let report = job.run(|message| {
            send(
                session
                    .as_ref()
                    .map_err(|error| invalid(error.to_string()))?,
                message,
            )
        });
        self.bump();
        Ok(report)
    }

    pub fn send_tags(&self, id: i64, kind: &str, tags_text: &str) -> Result<()> {
        let app = {
            let guard = self.lock();
            let saved = find_profile(&guard.store, id)?;
            Application::tags(saved.profile.dialect(), kind.trim(), tags_text)?
        };
        self.lock().sessions.send(id, WireSend::Tags(app))?;
        self.bump();
        Ok(())
    }

    pub fn validate_raw_fix(&self, id: i64, req: &RawFixRequest) -> Result<RawFixAnalysis> {
        let guard = self.lock();
        let saved = find_profile(&guard.store, id)?;
        let options = req.to_options();
        Ok(analyze_raw_fix(
            saved.profile.dialect(),
            &saved.profile.sender,
            &saved.profile.target,
            &req.raw,
            &options,
        ))
    }

    pub fn send_raw_fix(&self, id: i64, req: &RawFixRequest) -> Result<()> {
        let app = {
            let guard = self.lock();
            let saved = find_profile(&guard.store, id)?;
            let options = req.to_options();
            build_raw_application(
                saved.profile.dialect(),
                &saved.profile.sender,
                &saved.profile.target,
                &req.raw,
                &options,
                now(),
            )?
        };
        self.lock().sessions.send(id, WireSend::Tags(app))?;
        self.bump();
        Ok(())
    }

    pub fn send_multileg(&self, id: i64, req: &MultilegOrderRequest) -> Result<()> {
        let app = {
            let guard = self.lock();
            let saved = find_profile(&guard.store, id)?;
            saved.profile.dialect().require_standard_orders()?;
            let time = now();
            let cl_ord_id = fresh_multileg_id(time);
            req.ticket.application_with_additional(
                saved.profile.version,
                cl_ord_id,
                time,
                &req.additional,
            )?
        };
        self.lock().sessions.send(id, WireSend::Tags(app))?;
        self.bump();
        Ok(())
    }

    pub fn multileg_draft_from_entry(
        &self,
        id: i64,
        entry_id: i64,
        action: MultilegAction,
    ) -> Result<MultilegDraftDto> {
        let guard = self.lock();
        let saved = find_profile(&guard.store, id)?;
        saved.profile.dialect().require_standard_orders()?;
        let row = find_entry(&guard.store, id, entry_id)?;
        let mut decoder = saved.profile.dialect().decoder();
        let msg = decoder
            .decode(&row.raw)
            .map_err(|_| invalid("Cannot decode selected multileg message."))?;
        let ticket = MultilegTicket::from_sent(action, saved.profile.version, msg)?;
        Ok(MultilegDraftDto { entry_id, ticket })
    }

    /// Sends a one-click Acceptor execution report (Ack, PartialFill, FullFill, Reject, Cancel)
    /// referencing an incoming order history entry.
    pub fn send_quick_execution(&self, id: i64, req: &QuickExecutionRequest) -> Result<()> {
        let action = req.parse_action()?;
        let session = self.lock().sessions.handle(id)?;
        // Serialize the history read through the Sent update, without blocking other sessions.
        let _execution = session
            .quick_execution
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (report, symbol, mut defaults) = {
            let guard = self.lock();
            let saved = find_profile(&guard.store, id)?;
            let row = find_entry(&guard.store, id, req.entry_id)?;
            let recent = guard.store.history(id, &Filter::default(), None)?;
            let defaults = guard.store.load_execution_defaults(id).unwrap_or_default();
            let (report, symbol) = build_quick_report(
                saved.profile.dialect(),
                &row,
                &recent,
                action,
                req,
                &defaults,
            )?;
            (report, symbol, defaults)
        };
        session.send_confirmed(WireSend::Execution(report.clone()), Duration::from_secs(4))?;
        if !report.skip_validation {
            let guard = self.lock();
            defaults.record_sent(&report, "", &symbol);
            let _ = guard.store.save_execution_defaults(id, &defaults);
        }
        self.bump();
        Ok(())
    }

    /// Builds an editable execution report for any action that applies to the entry.
    pub fn execution_draft(
        &self,
        id: i64,
        entry_id: i64,
        action: &str,
        child: Option<usize>,
    ) -> Result<ExecutionDraftDto> {
        let action = dto::parse_action_key(action)?;
        let populated = {
            let guard = self.lock();
            populate_report(&guard.store, id, entry_id, action, child)?
        };
        let dict = populated.report.version().dictionary();
        let fields = populated
            .report
            .fields()
            .iter()
            .map(|field| ExecutionFieldDto {
                tag: field.tag,
                label: field.label,
                value: field.value.clone(),
                required: field.required,
                detail: field.detail,
                values: matches!(field.tag, 39 | 54 | 102 | 103 | 378 | 434)
                    .then(|| dict.field(field.tag))
                    .flatten()
                    .map_or_else(Vec::new, |def| {
                        def.values
                            .iter()
                            .map(|entry| ExecutionFieldValueDto {
                                value: entry.value,
                                name: entry.name,
                            })
                            .collect()
                    }),
            })
            .collect();
        let computed_exec_type = populated.report.computed_exec_type();
        let raw_fix = populated.report.to_raw_fix(&populated.additional);
        Ok(ExecutionDraftDto {
            entry_id,
            child,
            action: action.key(),
            label: action.label(),
            msg_type: action.msg_type(),
            computed_exec_type,
            summary_hint: populated.summary_hint,
            prior_cum_qty: crate::model::execution::format_qty(populated.calc_base.prior_cum),
            prior_avg_px: populated.calc_base.prior_avg_px,
            fields,
            carried: populated.report.carried_groups().to_vec(),
            additional: populated.additional,
            raw_fix,
        })
    }

    /// Sends an execution report or cancel reject with the operator's field values.
    pub fn send_execution(&self, id: i64, req: &ExecutionRequest) -> Result<()> {
        let action = req.parse_action()?;
        let guard = self.lock();
        let mut populated = populate_report(&guard.store, id, req.entry_id, action, req.child)?;
        populated.report.skip_validation = req.skip_validation;
        for (tag, value) in &req.fields {
            let field = populated
                .report
                .fields_mut()
                .iter_mut()
                .find(|field| field.tag == *tag)
                .ok_or_else(|| invalid(format!("Tag {tag} is not part of this report.")))?;
            value.trim().clone_into(&mut field.value);
        }
        populated.report.validate()?;
        let additional = req.additional.trim();
        guard.sessions.send_with_additional_tags(
            id,
            WireSend::Execution(populated.report.clone()),
            additional,
        )?;
        if !req.skip_validation {
            let mut defaults = guard.store.load_execution_defaults(id).unwrap_or_default();
            defaults.record_sent(&populated.report, additional, &populated.symbol);
            let _ = guard.store.save_execution_defaults(id, &defaults);
        }
        drop(guard);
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

    pub fn save_order_draft(&self, id: i64, draft: &LastOrderDraft) -> Result<()> {
        {
            let guard = self.lock();
            let _ = find_profile(&guard.store, id)?;
            guard.store.save_order_draft(id, draft)?;
        }
        self.bump();
        Ok(())
    }

    /// The state for one page view. `chain`, a root ClOrdID, limits the entries to that order.
    pub fn snapshot(
        &self,
        selected_profile: Option<i64>,
        filter: &Filter,
        chain: Option<&str>,
    ) -> Result<EngineSnapshot> {
        let mut guard = self.lock();
        disarm_finished_sessions(&mut guard);
        let profiles = build_profile_snapshots(&guard)?;
        let selected_id = selected_profile
            .filter(|id| profiles.iter().any(|p| p.id == *id))
            .or_else(|| profiles.first().map(|p| p.id));

        let (entries, blotter, last_order_draft) = if let Some(pid) = selected_id {
            let saved = find_profile(&guard.store, pid)?;
            let blotter_rows = guard.store.history(pid, &Filter::default(), None)?;
            let orders = build_blotter(saved.profile.dialect(), &blotter_rows);
            let filter = Filter {
                chain: chain.and_then(|root| chain_rows(&orders, root)),
                ..filter.clone()
            };
            let rows = guard.store.history(pid, &filter, None)?;
            let blotter = orders.into_iter().map(BlotterOrderDto::from).collect();
            let entries = rows
                .iter()
                .map(|row| TimelineEntryDto::from_entry(saved.profile.dialect(), row))
                .collect();
            let last_order_draft = guard.store.load_order_draft(pid).unwrap_or(None);
            (entries, blotter, last_order_draft)
        } else {
            (Vec::new(), Vec::new(), None)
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
            last_order_draft,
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

        let dialect = saved.profile.dialect();
        let diagnosis = diagnose(dialect, &row);
        let highlight_tag = diagnosis.as_ref().and_then(|d| d.ref_tag.map(|(t, _)| t));
        let fields = decode_tree(dialect, &row.raw, highlight_tag)
            .unwrap_or_default()
            .into_iter()
            .map(FieldNodeDto::from_node)
            .collect();
        let diff = diff_against_chain(dialect, &row, &rows).map(|d| {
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
            entry: TimelineEntryDto::from_entry(dialect, &row),
            pipe_text: format_pipe(&row.raw),
            reply_pipe_text: crate::model::raw::raw_reply_from_wire(
                dialect,
                &row.raw,
                crate::model::raw::RawDelimiter::Pipe,
                "",
            ),
            raw_escaped: escape(&row.raw),
            diagnosis: diagnosis.map(DiagnosisDto::from),
            fields,
            diff_base_id,
            diff_base_label,
            diff_rows,
            execution: execution_menu(dialect, &row),
        })
    }

    /// Exports the rows of `filter`; `chain`, a root ClOrdID, limits them to that order.
    pub fn export_history_bytes(
        &self,
        id: i64,
        filter: &Filter,
        chain: Option<&str>,
    ) -> Result<(usize, Vec<u8>)> {
        let guard = self.lock();
        let mut filter = filter.clone();
        if let Some(root) = chain {
            let dialect = find_profile(&guard.store, id)?.profile.dialect();
            let rows = guard.store.history(id, &Filter::default(), None)?;
            filter.chain = Some(export_chain_rows(&build_blotter(dialect, &rows), root)?);
        }
        guard.store.export_bytes(id, &filter)
    }

    pub fn purge_tick(&self) -> Result<bool> {
        self.lock().store.purge()
    }

    pub fn create_loopback_pair(&self) -> Result<crate::store::LoopbackPair> {
        let guard = self.lock();
        if guard.load.is_running() {
            return Err(invalid(
                "Stop the load test before creating a loopback pair.",
            ));
        }
        let pair = guard.store.create_loopback_pair()?;
        drop(guard);
        self.bump();
        Ok(pair)
    }

    pub fn connect_load_sessions(
        &self,
        initiator_profile_ids: &[i64],
        acceptor_profile_ids: &[i64],
    ) -> Result<()> {
        {
            let mut guard = self.lock();
            ensure_workstation_idle(
                &guard,
                initiator_profile_ids
                    .iter()
                    .chain(acceptor_profile_ids.iter()),
            )?;
            let EngineState { store, load, .. } = &mut *guard;
            load.connect_sessions(store, initiator_profile_ids, acceptor_profile_ids)?;
        }
        self.bump();
        Ok(())
    }

    pub fn disconnect_load_sessions(&self) {
        self.lock().load.disconnect_sessions();
        self.bump();
    }

    pub fn start_smoke_test(&self, config: LoadConfig) -> Result<()> {
        {
            let mut guard = self.lock();
            ensure_workstation_idle(
                &guard,
                config
                    .initiator_profile_ids
                    .iter()
                    .chain(config.acceptor_profile_ids.iter()),
            )?;
            let EngineState { store, load, .. } = &mut *guard;
            load.start_smoke_test(store, config)?;
        }
        self.bump();
        Ok(())
    }

    pub fn start_load_test(&self, config: LoadConfig) -> Result<()> {
        {
            let mut guard = self.lock();
            ensure_workstation_idle(
                &guard,
                config
                    .initiator_profile_ids
                    .iter()
                    .chain(config.acceptor_profile_ids.iter()),
            )?;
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
        let open_store = self.lock().store.connector();
        load_report::export_report(&open_store()?, id, format)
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

    pub fn new_load_config(&self) -> LoadConfig {
        load_globals::new_config(&self.lock().store)
    }

    pub fn load_globals(&self) -> Result<LoadGlobalsBook> {
        load_globals::load_book(&self.lock().store)
    }

    pub fn save_load_globals(&self, group: LoadGlobals, make_default: bool) -> Result<()> {
        load_globals::save_group(&self.lock().store, group, make_default)?;
        self.bump();
        Ok(())
    }

    pub fn delete_load_globals(&self, label: &str) -> Result<()> {
        load_globals::delete_group(&self.lock().store, label)?;
        self.bump();
        Ok(())
    }

    pub fn shutdown(&self) {
        let mut guard = self.lock();
        guard.store.lab.stop();
        guard.load.shutdown();
        if let Ok(profiles) = guard.store.profiles() {
            for saved in profiles {
                guard.sessions.stop(saved.id);
            }
        }
        guard.sessions = Sessions::default();
    }
}

fn apply_replace_overrides(order: &mut Order, overrides: &ReplaceOverrides) {
    if let Some(orig) = &overrides.original
        && !orig.trim().is_empty()
    {
        orig.trim().clone_into(&mut order.original);
    }
    if let Some(sym) = &overrides.symbol
        && !sym.trim().is_empty()
    {
        sym.trim().clone_into(&mut order.values.symbol);
    }
    if let Some(side) = &overrides.side
        && !side.trim().is_empty()
    {
        side.trim().clone_into(&mut order.values.side);
    }
    if let Some(ot) = &overrides.order_type
        && !ot.trim().is_empty()
    {
        ot.trim().clone_into(&mut order.values.order_type);
    }
    if let Some(qty) = &overrides.quantity {
        qty.trim().clone_into(&mut order.values.quantity);
    }
    if let Some(px) = &overrides.price {
        px.trim().clone_into(&mut order.values.price);
    }
    if let Some(stop) = &overrides.stop_price {
        stop.trim().clone_into(&mut order.values.stop_price);
    }
    if let Some(tif) = &overrides.time_in_force {
        tif.trim().clone_into(&mut order.values.time_in_force);
    }
    if let Some(exp) = &overrides.expire_date {
        exp.trim().clone_into(&mut order.values.expire_date);
    }
    if let Some(opt) = &overrides.optional {
        order.values.optional = opt
            .iter()
            .filter_map(|(&tag, val)| {
                let trimmed = val.trim();
                (!trimmed.is_empty()).then(|| (tag, trimmed.to_owned()))
            })
            .collect();
    }
}

fn require_not_in_load(guard: &EngineState, id: i64) -> Result<()> {
    if guard.load.uses_profile(id) {
        return Err(invalid(format!(
            "Profile {id} is currently in use by Load Studio. Stop the load test or disconnect Load sessions first."
        )));
    }
    Ok(())
}

fn ensure_workstation_idle<'a>(
    guard: &EngineState,
    ids: impl IntoIterator<Item = &'a i64>,
) -> Result<()> {
    for &id in ids {
        if guard.sessions.is_running(id) {
            let profile = find_profile(&guard.store, id)?.profile;
            if guard.sessions.is_stopping(id) {
                return Err(invalid(format!(
                    "Workstation is stopping {}. Wait for it to stop or force a disconnect.",
                    profile.name
                )));
            }
            return Err(invalid(format!(
                "Workstation is using {} ({}). Stop it in Workstation or deselect it in Load Test.",
                profile.name, profile.address
            )));
        }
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

/// Disarms automation once when a run ends, so the operator can arm it again after a Stop.
fn disarm_finished_sessions(guard: &mut EngineState) {
    let EngineState {
        store,
        automation,
        sessions,
        ..
    } = guard;
    let finished = sessions.take_finished();
    for id in finished {
        if let Some(settings) = automation.get_mut(&id)
            && settings.enabled
        {
            settings.enabled = false;
            let _ = store.save_profile_automation(id, settings);
        }
    }
}

/// Rejects additional tags that the session would reject, so a send that cannot happen
/// fails here and not later in the session worker. The worker applies the same rule.
fn check_additional_tags(store: &Store, id: i64, order: &Order, additional: &str) -> Result<()> {
    if additional.is_empty() {
        return Ok(());
    }
    let version = find_profile(store, id)?.profile.version;
    order
        .application(version, "CHECK".into(), now())?
        .with_additional_tags(additional)
        .map(drop)
}

fn find_profile(store: &Store, id: i64) -> Result<SavedProfile> {
    store
        .profiles()?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| invalid("Profile not found."))
}

fn populate_report(
    store: &Store,
    id: i64,
    entry_id: i64,
    action: Action,
    child: Option<usize>,
) -> Result<PopulatedReport> {
    let saved = find_profile(store, id)?;
    let row = find_entry(store, id, entry_id)?;
    let history = store.history(id, &Filter::default(), None)?;
    let defaults = store.load_execution_defaults(id).unwrap_or_default();
    let context = Context::read(saved.profile.dialect(), &row)?;
    Report::draft_populated(&context, child, action, &history, &defaults)
}

fn execution_menu(dialect: Dialect, row: &Entry) -> Option<ExecutionMenuDto> {
    let context = Context::read(dialect, row).ok()?;
    let recommended = context.source().actions();
    Some(ExecutionMenuDto {
        actions: crate::model::execution::ALL_ACTIONS
            .iter()
            .copied()
            .map(|action| ExecutionActionDto::new(action, recommended.contains(&action)))
            .collect(),
        children: context
            .children()
            .filter(|_| context.source() == Source::List)
            .map(|(index, label)| ExecutionChildDto { index, label })
            .collect(),
    })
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
        let state = SessionState::of(phase, guard.sessions.is_stopping(saved.id));
        let seq = status.as_ref().map_or(cp.seq, |s| s.seq);
        let notice = status
            .as_ref()
            .map_or_else(String::new, |s| s.notice.clone());
        let send_error = status.as_ref().and_then(|s| s.send_error.clone());
        let automation = guard.automation.get(&saved.id).cloned().unwrap_or_default();
        let auto_match = guard.auto_match.get(&saved.id).copied().unwrap_or(false);
        out.push(ProfileSnapshot {
            id: saved.id,
            standard_orders: saved.profile.dialect().standard_orders(),
            name: saved.profile.name,
            version: saved.profile.version.begin_string().to_owned(),
            dictionary: saved
                .profile
                .dictionary
                .as_ref()
                .map(|dictionary| dictionary.name().to_owned()),
            sender: saved.profile.sender,
            target: saved.profile.target,
            role: match saved.profile.role {
                fix_session::Role::Initiator => "initiator".into(),
                fix_session::Role::Acceptor => "acceptor".into(),
            },
            address: saved.profile.address.to_string(),
            heartbeat: saved.profile.heartbeat,
            running,
            phase: state.label().to_owned(),
            state,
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
    dialect: Dialect,
    row: &Entry,
    recent: &[Entry],
    action: Action,
    req: &QuickExecutionRequest,
    defaults: &ExecutionDefaults,
) -> Result<(Report, String)> {
    let ctx = Context::read(dialect, row)?;
    let mut populated = Report::draft_populated(&ctx, None, action, recent, defaults)?;
    populated.report.skip_validation = req.skip_validation;
    let mut edited = BTreeSet::new();
    let mut needs_recalc = false;

    if action == Action::PartialFill
        && let Some(qty) = req
            .quantity
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        set_report_field(&mut populated.report, 32, qty);
        edited.insert(32);
        needs_recalc = true;
    }
    if matches!(action, Action::PartialFill | Action::FullFill)
        && let Some(px) = req
            .price
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        set_report_field(&mut populated.report, 31, px);
        edited.insert(31);
        needs_recalc = true;
    }
    if needs_recalc {
        populated.report.recalculate(&populated.calc_base, &edited);
    }
    if let Some(text) = req.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        set_report_field(&mut populated.report, 58, text);
    }
    if !populated.report.skip_validation
        && matches!(action, Action::PartialFill | Action::FullFill)
        && populated.report.value(31).trim().is_empty()
    {
        return Err(invalid("Enter a fill price for a Market order."));
    }
    populated.report.validate()?;
    Ok((populated.report, populated.symbol))
}

fn set_report_field(report: &mut Report, tag: u32, value: &str) {
    if let Some(field) = report.fields_mut().iter_mut().find(|f| f.tag == tag) {
        value.clone_into(&mut field.value);
    }
}

impl Engine {
    pub fn counterparty_lab(&self) -> crate::counterparty::Lab {
        self.lock().store.lab.clone()
    }
    pub fn counterparty(&self, command: crate::counterparty::Command) -> Result<()> {
        let state = self.lock();
        state
            .store
            .counterparty(&state.sessions, &state.load, command)
    }
    pub fn preview_test(
        &self,
        id: i64,
        scenario: fixreagent::Scenario,
        reply_ms: u64,
    ) -> Result<crate::counterparty::Preview> {
        self.lock().store.preview_test(id, scenario, reply_ms)
    }
    pub fn preview_faults(
        &self,
        config: &crate::counterparty::session_faults::Config,
    ) -> Result<crate::counterparty::session_faults::Preview> {
        self.lock().store.preview_faults(config)
    }
    pub fn preview_fuzz(
        &self,
        config: &crate::counterparty::fuzz::Config,
    ) -> Result<crate::counterparty::fuzz::Preview> {
        self.lock().store.preview_fuzz(config)
    }
    pub fn preview_all(
        &self,
        id: i64,
        include_isolated: bool,
        reply_ms: u64,
    ) -> Result<crate::counterparty::Preview> {
        self.lock()
            .store
            .preview_all(id, include_isolated, reply_ms)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::model::execution::automation::{Response, Rule};
    use std::net::TcpListener;

    fn unfiltered(engine: &Engine, id: i64) -> EngineSnapshot {
        engine.snapshot(Some(id), &Filter::default(), None).unwrap()
    }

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
                dictionary: crate::engine::DictionaryInput::Keep,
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
                dictionary: crate::engine::DictionaryInput::Keep,
            })
            .unwrap();
        (acc, init)
    }

    fn use_venue_dictionary(engine: &Engine, id: i64) {
        let saved = engine.saved_profile(id).unwrap().profile;
        assert!(saved.dictionary.is_none());
        let mut input = ProfileInput {
            id: Some(id),
            name: saved.name,
            version: "FIX.4.4".into(),
            sender: saved.sender,
            target: saved.target,
            role: match saved.role {
                fix_session::Role::Initiator => "initiator".into(),
                fix_session::Role::Acceptor => "acceptor".into(),
            },
            address: saved.address.to_string(),
            heartbeat: 30,
            dictionary: DictionaryInput::Quickfix {
                name: "venue.xml".into(),
                xml: crate::dialect::tests::VENUE.into(),
            },
        };
        engine.save_profile(&input).unwrap();
        // An edit that does not name a dictionary keeps it.
        input.dictionary = DictionaryInput::Keep;
        engine.save_profile(&input).unwrap();
    }

    /// Gives both sessions of a pair the dictionary of a venue that uses standard tags for other
    /// purposes.
    fn setup_venue_pair(engine: &Engine) -> (i64, i64) {
        let (acc, init) = setup_pair(engine);
        for id in [acc, init] {
            use_venue_dictionary(engine, id);
        }
        let venue = |p: &ProfileSnapshot| {
            p.dictionary.as_deref() == Some("venue.xml") && !p.standard_orders
        };
        assert!(engine.profiles().unwrap().iter().all(venue));
        (acc, init)
    }

    fn send_raw(engine: &Engine, id: i64, raw: &str, skip_dict_validation: bool) {
        let raw = RawFixRequest {
            raw: raw.into(),
            skip_dict_validation,
            ..RawFixRequest::default()
        };
        engine.send_raw_fix(id, &raw).unwrap();
    }

    /// The first `kind` message that session `id` receives.
    fn received(engine: &Engine, id: i64, kind: &str) -> EntryInspection {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = unfiltered(engine, id);
            let row = snap
                .entries
                .iter()
                .find(|row| row.kind == kind && row.status == "Received");
            if let Some(row) = row {
                assert!(snap.blotter.is_empty());
                return engine.inspect_entry(id, row.id).unwrap();
            }
            assert!(Instant::now() < deadline, "no {kind}");
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn a_session_with_its_own_dictionary_sends_and_reads_venue_messages() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("venue.sqlite3")).unwrap();
        let (acc, init) = setup_venue_pair(&engine);
        start_active(&engine, acc, init);
        send_raw(
            &engine,
            init,
            "35=D|11=B7|54=2|55=2330|38=1000|95=T01|96=Taipei|50=P9",
            false,
        );
        let read = received(&engine, acc, "D");
        for value in ["|50=P9|", "|95=T01|96=Taipei|"] {
            assert!(read.pipe_text.contains(value), "{}", read.pipe_text);
        }
        assert!(read.execution.is_none() && read.diagnosis.is_none());
        assert!(read.fields.iter().any(|node| matches!(
            node,
            FieldNodeDto::Scalar { tag: 96, name, value, .. }
                if name == "BranchName" && value == "Taipei"
        )));
        assert!(unfiltered(&engine, init).blotter.is_empty());

        // An ExecutionReport with OrdStatus Rejected in the standard dictionary.
        send_raw(&engine, init, "35=8|55=2330|38=1000|39=8", false);
        let read = received(&engine, acc, "8");
        assert_eq!(read.entry.severity, "normal");
        assert_eq!(read.entry.badge, None);
        let errors = Filter {
            errors_only: true,
            ..Filter::default()
        };
        let snap = engine.snapshot(Some(acc), &errors, None).unwrap();
        assert!(snap.entries.is_empty(), "{:?}", snap.entries);
        engine.shutdown();
    }

    /// The conformance checks use the venue rules: they accept the venue messages, and name the
    /// venue field that a message lacks.
    #[test]
    fn conformance_checks_a_venue_session_with_its_own_rules() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("rules.sqlite3")).unwrap();
        let (acc, init) = setup_venue_pair(&engine);
        start_active(&engine, acc, init);
        send_raw(
            &engine,
            init,
            "35=D|11=B7|54=2|55=2330|38=1000|95=T01",
            false,
        );
        received(&engine, acc, "D");
        send_raw(&engine, init, "35=U1|11=B7", true);
        received(&engine, acc, "U1");
        let lab = engine.counterparty_lab();
        engine
            .counterparty(crate::counterparty::Command::History {
                profile: acc,
                focus: None,
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lab.status().busy || lab.report().is_none() {
            assert!(Instant::now() < deadline, "{:?}", lab.status());
            std::thread::sleep(Duration::from_millis(15));
        }
        let titles: Vec<_> = lab
            .report()
            .unwrap()
            .problems
            .iter()
            .filter(|p| p.rule.starts_with("field."))
            .map(|p| p.title.clone())
            .collect();
        assert_eq!(titles.len(), 1, "{titles:?}");
        assert!(titles[0].contains("ResultCode"), "{titles:?}");
        engine.shutdown();
    }

    /// Automation that was on before the venue dictionary must not block the start.
    #[test]
    fn a_venue_dictionary_disarms_automation() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("disarm.sqlite3")).unwrap();
        let (acc, _) = setup_pair(&engine);
        let mut rules = Settings {
            enabled: true,
            ..Settings::default()
        };
        rules.rules[0].response = crate::model::execution::automation::Response::Acknowledge;
        engine.set_automation(acc, rules).unwrap();
        let armed = || {
            let profiles = engine.profiles().unwrap();
            profiles
                .iter()
                .find(|p| p.id == acc)
                .unwrap()
                .automation
                .enabled
        };
        assert!(armed());
        use_venue_dictionary(&engine, acc);
        assert!(!armed());
        engine.start_session(acc, false).unwrap();
        engine.shutdown();
    }

    #[test]
    fn order_features_refuse_a_session_without_standard_orders() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("refuse.sqlite3")).unwrap();
        let (acc, init) = setup_venue_pair(&engine);
        let refused = |result: Result<()>| {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("another meaning"), "{error}");
        };
        let mut rules = Settings {
            enabled: true,
            ..Settings::default()
        };
        rules.rules[0].response = crate::model::execution::automation::Response::Acknowledge;
        refused(engine.set_automation(acc, rules));
        let mut config = engine.new_load_config();
        config.initiator_profile_ids = vec![init];
        config.acceptor_profile_ids = vec![acc];
        refused(engine.start_load_test(config));
        refused(
            engine.counterparty(crate::counterparty::Command::DmaHistory {
                client: init,
                venue: acc,
            }),
        );

        start_active(&engine, acc, init);
        let order = OrderRequest {
            kind: "new".into(),
            symbol: "2330".into(),
            side: "1".into(),
            order_type: "2".into(),
            quantity: "100".into(),
            price: "10.00".into(),
            ..OrderRequest::default()
        };
        refused(engine.send_order(init, order));
        // The actions of a timeline row go another way to the wire.
        send_raw(&engine, init, "35=D|11=B7|54=2|55=2330|38=1000", false);
        let row = received(&engine, acc, "D").entry.id;
        refused(
            engine
                .execution_draft(acc, row, "acknowledge", None)
                .map(|_| ()),
        );
        let sent = unfiltered(&engine, init).entries;
        let sent = sent.iter().find(|row| row.kind == "D").unwrap().id;
        refused(engine.send_order_action_from_entry(init, sent, OrderKind::Cancel, None, None, ""));
        engine.shutdown();
    }

    /// Starts both sessions of `pair` and waits until they are active.
    fn start_active(engine: &Engine, acc: i64, init: i64) {
        engine.start_session(acc, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !engine
            .profiles()
            .unwrap()
            .iter()
            .any(|p| p.id == acc && p.state == SessionState::Listening)
        {
            assert!(Instant::now() < deadline, "acceptor did not listen");
            std::thread::sleep(Duration::from_millis(15));
        }
        engine.start_session(init, false).unwrap();
        while !engine.profiles().unwrap().iter().all(|p| p.active) {
            assert!(Instant::now() < deadline, "sessions did not log on");
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn a_bulk_send_waiting_on_the_session_does_not_block_other_engine_calls() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("engine.sqlite3")).unwrap();
        let (acc, init) = setup_pair(&engine);
        start_active(&engine, acc, init);
        engine
            .send_order(
                init,
                OrderRequest {
                    kind: "new".into(),
                    symbol: "AAPL".into(),
                    side: "1".into(),
                    order_type: "2".into(),
                    quantity: "100".into(),
                    price: "10.00".into(),
                    ..OrderRequest::default()
                },
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let root = loop {
            let snap = unfiltered(&engine, init);
            if let Some(order) = snap.blotter.iter().find(|o| !o.incoming) {
                break order.root_cl_ord_id.clone();
            }
            assert!(Instant::now() < deadline, "order not stored");
            std::thread::sleep(Duration::from_millis(15));
        };

        // The session never confirms: the send waits until the test releases it, or 2 s.
        let (entered, on_entered) = std::sync::mpsc::channel();
        let (release, on_release) = std::sync::mpsc::channel::<()>();
        let on_release = Mutex::new(on_release);
        let bound = Duration::from_millis(500);
        std::thread::scope(|scope| {
            let bulk = scope.spawn(|| {
                engine.send_bulk_with(init, &[root], &BulkAction::Cancel, |_, _| {
                    entered.send(()).unwrap();
                    let wait = on_release.lock().unwrap();
                    let _ = wait.recv_timeout(Duration::from_secs(2));
                    Err(invalid("The session did not confirm the send."))
                })
            });
            on_entered.recv().unwrap();
            let begin = Instant::now();
            unfiltered(&engine, init);
            let waited = begin.elapsed();
            let _ = release.send(());
            let report = bulk.join().unwrap().unwrap();
            assert!(waited < bound, "snapshot waited {waited:?} for a bulk send");
            assert_eq!((report.sent, report.failed.len()), (0, 1));
        });
    }

    /// Sends `count` limit orders from `init` and returns their root ClOrdIDs once sent.
    fn sent_roots(engine: &Engine, init: i64, count: usize) -> Vec<String> {
        for n in 0..count {
            let request = OrderRequest {
                kind: "new".into(),
                symbol: format!("S{n}"),
                side: "1".into(),
                order_type: "2".into(),
                quantity: "100".into(),
                price: "10.00".into(),
                ..OrderRequest::default()
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while let Err(error) = engine.send_order(init, request.clone()) {
                assert!(Instant::now() < deadline, "{error}");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = unfiltered(engine, init);
            let roots: Vec<String> = snap
                .blotter
                .iter()
                .filter(|o| !o.incoming)
                .map(|o| o.root_cl_ord_id.clone())
                .collect();
            // The blotter includes reservations. Export includes only transferred bytes.
            let sent = snap
                .entries
                .iter()
                .filter(|e| e.kind == "D" && e.status == "Sent")
                .count();
            if roots.len() == count && sent == count {
                return roots;
            }
            assert!(Instant::now() < deadline, "orders not sent");
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// An order chain whose order is no longer known exports nothing and says so, instead of
    /// exporting every row; the snapshot drops it and shows every row.
    #[test]
    fn export_of_an_unknown_order_chain_exports_nothing_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("engine.sqlite3")).unwrap();
        let (acc, init) = setup_pair(&engine);
        start_active(&engine, acc, init);
        let roots = sent_roots(&engine, init, 2);
        let filter = Filter::default();
        let (count, _) = engine
            .export_history_bytes(init, &filter, Some(&roots[0]))
            .unwrap();
        assert!(count >= 1, "the known chain exported {count} rows");
        let error = engine
            .export_history_bytes(init, &filter, Some("GONE"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no longer known"), "{error}");
        let all = unfiltered(&engine, init).entries.len();
        let stale = engine.snapshot(Some(init), &filter, Some("GONE")).unwrap();
        assert_eq!(stale.entries.len(), all);
    }

    #[test]
    fn a_second_bulk_send_on_a_busy_session_is_rejected_and_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("engine.sqlite3")).unwrap();
        let (acc, init) = setup_pair(&engine);
        start_active(&engine, acc, init);
        let roots = sent_roots(&engine, init, 2);

        let (entered, on_entered) = std::sync::mpsc::channel();
        let (release, on_release) = std::sync::mpsc::channel::<()>();
        let on_release = Mutex::new(on_release);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                engine.send_bulk_with(init, &roots, &BulkAction::Cancel, |session, message| {
                    let _ = entered.send(());
                    let _ = on_release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2));
                    bulk::send_and_wait(session, message)
                })
            });
            on_entered.recv().unwrap();
            let second = engine.send_bulk(init, &roots, &BulkAction::Cancel);
            let _ = release.send(());
            let first = first.join().unwrap().unwrap();
            assert!(second.is_err(), "the second bulk send ran: {second:?}");
            assert_eq!(first.sent, 2, "{}", first.notice());
        });
        let snap = unfiltered(&engine, init);
        let cancels = snap.entries.iter().filter(|e| e.kind == "F").count();
        assert_eq!(cancels, 2, "one Cancel for each eligible order");
    }

    #[test]
    fn another_send_on_the_session_cannot_confirm_a_failed_bulk_step() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("engine.sqlite3")).unwrap();
        let (acc, init) = setup_pair(&engine);
        start_active(&engine, acc, init);
        let session = engine.lock().sessions.handle(init).unwrap();
        let order = |symbol: &str| {
            let values = OrderValues {
                symbol: symbol.into(),
                side: "1".into(),
                order_type: "2".into(),
                quantity: "100".into(),
                price: "10.00".into(),
                ..OrderValues::default()
            };
            WireSend::Order(Order::new(OrderKind::New, values, String::new()))
        };
        for _ in 0..20 {
            // Another sender's valid order is in flight when the step (no symbol) is queued.
            session.queue(order("AAPL")).unwrap();
            let step = bulk::send_and_wait(&session, order(""));
            assert!(step.is_err(), "a step the session rejected was confirmed");
        }
    }

    #[test]
    fn deletion_requires_a_stopped_session_and_never_reuses_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("engine.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let id = pair.acceptor_id;
        engine.start_session(id, false).unwrap();
        assert!(engine.delete_profile(id).is_err());
        engine.stop_session(id);
        engine.delete_profile(id).unwrap();
        assert_eq!(engine.profiles().unwrap().len(), 1);
        let next = engine.create_loopback_pair().unwrap();
        assert!(next.initiator_id > id);
        assert!(engine.start_session(id, false).is_err());
    }

    #[test]
    fn workstation_conflict_names_the_session_and_stop_releases_it() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("engine.sqlite3")).unwrap();
        let (acc, _) = setup_pair(&engine);
        engine.start_session(acc, false).unwrap();
        let config = LoadConfig {
            acceptor_profile_ids: vec![acc],
            ..LoadConfig::default()
        };
        let error = engine
            .start_load_test(config.clone())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Broker") && error.contains("Workstation"),
            "{error}"
        );
        engine.stop_session(acc);
        engine.start_load_test(config).unwrap();
        engine.shutdown();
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
                .any(|p| p.id == acc && p.state == SessionState::Listening)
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
            let snap = unfiltered(&engine, init);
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
