//! REST JSON API handlers for the embedded FIXTester Web UI.
//!
//! Every blocking `Engine` / SQLite call is offloaded via `tokio::task::spawn_blocking`
//! so async Tokio workers stay non-blocking for SSE streams, health checks, and TLS handshakes.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::engine::{
    AutomationSettingsDto, BulkPlanDto, BulkReportDto, BulkRequest, Engine, EngineSnapshot,
    EntryInspection, ExecutionDraftDto, ExecutionRequest, MultilegDraftDto, MultilegOrderRequest,
    OrderRequest, ProfileInput, QuickExecutionRequest, RawFixRequest, ReplaceOrderDraftDto,
    ReplaceOverrides, TemplateInput,
};
use crate::load::{
    BenchmarkReport, LoadConfig, LoadGlobals, LoadGlobalsBook, LoadPreset, LoadStatus,
};
use crate::model::OrderKind;
use crate::model::multileg::MultilegAction;
use crate::model::raw::RawFixAnalysis;
use crate::model::templates::LastOrderDraft;
use crate::store::{Categories, Direction, Filter};
use crate::{Error, invalid, logging};

use super::WebState;

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

impl From<Error> for ApiError {
    fn from(err: Error) -> Self {
        match err {
            Error::Invalid(message) => Self {
                status: StatusCode::BAD_REQUEST,
                message,
            },
            Error::Io(_) | Error::Database(_) => {
                tracing::error!(target: logging::WEB, "A web request failed: {err}");
                Self {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: err.to_string(),
                }
            }
        }
    }
}

async fn run_blocking<T, F>(engine: &Engine, f: F) -> std::result::Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&Engine) -> crate::Result<T> + Send + 'static,
{
    let engine = engine.clone();
    tokio::task::spawn_blocking(move || f(&engine))
        .await
        .map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("Worker task failed: {err}"),
        })?
        .map_err(ApiError::from)
}

#[derive(Debug, Serialize)]
pub struct OkResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

fn ok_msg(msg: impl Into<String>) -> Json<OkResponse> {
    Json(OkResponse {
        ok: true,
        message: Some(msg.into()),
    })
}

#[derive(Debug, Deserialize, Default)]
pub struct SnapshotQuery {
    pub profile: Option<i64>,
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub dir: String,
    /// [`Categories::encode`]; all categories when absent.
    pub categories: Option<String>,
    #[serde(default)]
    pub errors_only: bool,
    /// Root ClOrdID of the order whose messages to show.
    pub chain: Option<String>,
}

impl SnapshotQuery {
    /// The store filter and the order chain root.
    fn into_filter(self) -> (Filter, Option<String>) {
        let direction = match self.dir.trim().to_ascii_lowercase().as_str() {
            "tx" | "sent" => Some(Direction::Sent),
            "rx" | "received" => Some(Direction::Received),
            _ => None,
        };
        let filter = Filter {
            direction,
            text: self.q,
            categories: self
                .categories
                .as_deref()
                .map_or(Categories::ALL, Categories::parse),
            errors_only: self.errors_only,
            chain: None,
        };
        (filter, self.chain.filter(|root| !root.is_empty()))
    }
}

pub async fn get_snapshot(
    State(state): State<WebState>,
    Query(query): Query<SnapshotQuery>,
) -> std::result::Result<Json<EngineSnapshot>, ApiError> {
    let selected = query.profile;
    let (filter, chain) = query.into_filter();
    run_blocking(&state.engine, move |e| {
        e.snapshot(selected, &filter, chain.as_deref())
    })
    .await
    .map(Json)
}

#[derive(Debug, Serialize)]
pub struct SaveProfileResponse {
    pub id: i64,
}

pub async fn save_profile(
    State(state): State<WebState>,
    Json(input): Json<ProfileInput>,
) -> std::result::Result<Json<SaveProfileResponse>, ApiError> {
    let id = run_blocking(&state.engine, move |e| e.save_profile(&input)).await?;
    Ok(Json(SaveProfileResponse { id }))
}

#[derive(Debug, Deserialize, Default)]
pub struct StartBody {
    #[serde(default)]
    pub auto_match_once: bool,
}

pub async fn start_session(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    body: Option<Json<StartBody>>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let auto_match_once = body.is_some_and(|b| b.0.auto_match_once);
    run_blocking(&state.engine, move |e| e.start_session(id, auto_match_once)).await?;
    Ok(ok_msg("Session started."))
}

pub async fn delete_profile(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.delete_profile(id)).await?;
    Ok(ok_msg("Session deleted."))
}

pub async fn stop_session(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| {
        e.stop_session(id);
        Ok(())
    })
    .await?;
    Ok(ok_msg("Stop requested."))
}

pub async fn force_stop_session(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| {
        e.force_stop_session(id);
        Ok(())
    })
    .await?;
    Ok(ok_msg("Force disconnect requested."))
}

pub async fn clean_start_session(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.clean_start_session(id)).await?;
    Ok(ok_msg("Clean start complete."))
}

#[derive(Debug, Deserialize)]
pub struct SequencesBody {
    pub outbound: u64,
    pub inbound: u64,
}

pub async fn set_sequences(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<SequencesBody>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let seq = run_blocking(&state.engine, move |e| {
        e.set_sequences(id, body.outbound, body.inbound)
    })
    .await?;
    Ok(ok_msg(format!(
        "Sequences set to TX {} / RX {}.",
        seq.next_sender, seq.next_target
    )))
}

pub async fn reset_local(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let seq = run_blocking(&state.engine, move |e| e.reset_local(id)).await?;
    Ok(ok_msg(format!(
        "Reset locally to TX {} / RX {}.",
        seq.next_sender, seq.next_target
    )))
}

pub async fn arm_reset(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.arm_reset(id)).await?;
    Ok(ok_msg("Coordinated 141=Y reset armed."))
}

pub async fn keep_reset(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.keep_reset_numbers(id)).await?;
    Ok(ok_msg("Kept reserved reset sequence numbers."))
}

pub async fn clear_history(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let removed = run_blocking(&state.engine, move |e| e.clear_history(id)).await?;
    Ok(ok_msg(format!("Cleared {removed} history rows.")))
}

#[derive(Debug, Deserialize)]
pub struct AutoMatchBody {
    pub enabled: bool,
}

pub async fn set_auto_match(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<AutoMatchBody>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.set_auto_match(id, body.enabled)).await?;
    Ok(ok_msg(if body.enabled {
        "Auto-match enabled."
    } else {
        "Auto-match disabled."
    }))
}

pub async fn set_automation(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<AutomationSettingsDto>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let settings = body.to_settings().map_err(ApiError::from)?;
    run_blocking(&state.engine, move |e| e.set_automation(id, settings)).await?;
    Ok(ok_msg("Automation settings updated."))
}

pub async fn send_test_request(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.send_test_request(id)).await?;
    Ok(ok_msg("TestRequest (35=1) sent."))
}

pub async fn send_heartbeat(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.send_heartbeat(id)).await?;
    Ok(ok_msg("Heartbeat (35=0) sent."))
}

pub async fn send_order(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<OrderRequest>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.send_order(id, body)).await?;
    Ok(ok_msg("Order sent."))
}

pub async fn save_order_draft(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<LastOrderDraft>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.save_order_draft(id, &body)).await?;
    Ok(ok_msg("Draft saved."))
}

#[derive(Debug, Deserialize)]
pub struct OrderActionBody {
    pub entry_id: i64,
    pub kind: String,
    #[serde(default)]
    pub original: Option<String>,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub side: Option<String>,
    #[serde(default)]
    pub order_type: Option<String>,
    #[serde(default)]
    pub quantity: Option<String>,
    #[serde(default)]
    pub price: Option<String>,
    #[serde(default)]
    pub stop_price: Option<String>,
    #[serde(default)]
    pub time_in_force: Option<String>,
    #[serde(default)]
    pub expire_date: Option<String>,
    #[serde(default)]
    pub optional: Option<BTreeMap<u32, String>>,
    #[serde(default)]
    pub additional: String,
    #[serde(default)]
    pub keep_open: Option<bool>,
}

pub async fn replace_draft(
    State(state): State<WebState>,
    Path((id, entry_id)): Path<(i64, i64)>,
) -> std::result::Result<Json<ReplaceOrderDraftDto>, ApiError> {
    run_blocking(&state.engine, move |e| {
        e.replace_draft_from_entry(id, entry_id)
    })
    .await
    .map(Json)
}

pub async fn send_order_action(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<OrderActionBody>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let kind = match body.kind.trim().to_ascii_lowercase().as_str() {
        "replace" | "g" => OrderKind::Replace,
        "cancel" | "f" => OrderKind::Cancel,
        _ => {
            return Err(ApiError::from(invalid(
                "Action kind must be replace or cancel.",
            )));
        }
    };
    if kind == OrderKind::Replace {
        let overrides = ReplaceOverrides {
            original: body.original,
            symbol: body.symbol,
            side: body.side,
            order_type: body.order_type,
            quantity: body.quantity,
            price: body.price,
            stop_price: body.stop_price,
            time_in_force: body.time_in_force,
            expire_date: body.expire_date,
            optional: body.optional,
            additional: body.additional,
            keep_open: body.keep_open,
        };
        run_blocking(&state.engine, move |e| {
            e.send_replace_from_entry(id, body.entry_id, &overrides)
        })
        .await?;
    } else {
        run_blocking(&state.engine, move |e| {
            e.send_order_action_from_entry(
                id,
                body.entry_id,
                kind,
                body.quantity,
                body.price,
                &body.additional,
            )
        })
        .await?;
    }
    Ok(ok_msg(format!("{kind:?} sent.")))
}

pub async fn bulk_preview(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<BulkRequest>,
) -> std::result::Result<Json<BulkPlanDto>, ApiError> {
    let action = body.parse_action()?;
    run_blocking(&state.engine, move |e| {
        e.bulk_preview(id, &body.roots, &action)
    })
    .await
    .map(|plan| Json(BulkPlanDto::from(&plan)))
}

pub async fn send_bulk(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<BulkRequest>,
) -> std::result::Result<Json<BulkReportDto>, ApiError> {
    let action = body.parse_action()?;
    run_blocking(&state.engine, move |e| {
        e.send_bulk(id, &body.roots, &action)
    })
    .await
    .map(|report| Json(BulkReportDto::from(&report)))
}

#[derive(Debug, Deserialize)]
pub struct TagsBody {
    pub kind: String,
    pub tags: String,
}

pub async fn send_tags(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<TagsBody>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| {
        e.send_tags(id, &body.kind, &body.tags)
    })
    .await?;
    Ok(ok_msg("Raw FIX message sent."))
}

pub async fn validate_raw_fix(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<RawFixRequest>,
) -> std::result::Result<Json<RawFixAnalysis>, ApiError> {
    run_blocking(&state.engine, move |e| e.validate_raw_fix(id, &body))
        .await
        .map(Json)
}

pub async fn send_raw_fix(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<RawFixRequest>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.send_raw_fix(id, &body)).await?;
    Ok(ok_msg("Raw FIX message sent."))
}

pub async fn send_multileg(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<MultilegOrderRequest>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let msg = match body.ticket.action {
        MultilegAction::New => "Multileg order (35=AB) sent.",
        MultilegAction::Replace => "Multileg replace (35=AC) sent.",
        MultilegAction::Cancel => "Multileg cancel (35=F) sent.",
    };
    run_blocking(&state.engine, move |e| e.send_multileg(id, &body)).await?;
    Ok(ok_msg(msg))
}

#[derive(Debug, Deserialize, Default)]
pub struct MultilegDraftQuery {
    #[serde(default)]
    pub action: String,
}

pub async fn multileg_draft(
    State(state): State<WebState>,
    Path((id, entry_id)): Path<(i64, i64)>,
    Query(query): Query<MultilegDraftQuery>,
) -> std::result::Result<Json<MultilegDraftDto>, ApiError> {
    let action = if query.action.trim().is_empty() {
        MultilegAction::Replace
    } else {
        MultilegAction::parse_name(&query.action).map_err(ApiError::from)?
    };
    run_blocking(&state.engine, move |e| {
        e.multileg_draft_from_entry(id, entry_id, action)
    })
    .await
    .map(Json)
}

pub async fn send_quick_execution(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<QuickExecutionRequest>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.send_quick_execution(id, &body)).await?;
    Ok(ok_msg("Execution report sent."))
}

#[derive(Debug, Deserialize)]
pub struct ExecutionDraftQuery {
    pub action: String,
    #[serde(default)]
    pub child: Option<usize>,
}

pub async fn execution_draft(
    State(state): State<WebState>,
    Path((id, entry_id)): Path<(i64, i64)>,
    Query(query): Query<ExecutionDraftQuery>,
) -> std::result::Result<Json<ExecutionDraftDto>, ApiError> {
    run_blocking(&state.engine, move |e| {
        e.execution_draft(id, entry_id, &query.action, query.child)
    })
    .await
    .map(Json)
}

pub async fn send_execution(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<ExecutionRequest>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.send_execution(id, &body)).await?;
    Ok(ok_msg("Execution message sent."))
}

pub async fn inspect_entry(
    State(state): State<WebState>,
    Path((id, entry_id)): Path<(i64, i64)>,
) -> std::result::Result<Json<EntryInspection>, ApiError> {
    run_blocking(&state.engine, move |e| e.inspect_entry(id, entry_id))
        .await
        .map(Json)
}

pub async fn export_history(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Query(query): Query<SnapshotQuery>,
) -> std::result::Result<Response, ApiError> {
    let (filter, chain) = query.into_filter();
    let (_, bytes) = run_blocking(&state.engine, move |e| {
        e.export_history_bytes(id, &filter, chain.as_deref())
    })
    .await?;
    let mut resp = Response::new(axum::body::Body::from(bytes));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(disp) = HeaderValue::from_str(&format!(
        "attachment; filename=\"fixtester-profile-{id}.fix\""
    )) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, disp);
    }
    Ok(resp)
}

pub async fn save_template(
    State(state): State<WebState>,
    Json(body): Json<TemplateInput>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.save_template(body)).await?;
    Ok(ok_msg("Template saved."))
}

pub async fn delete_template(
    State(state): State<WebState>,
    Path(name): Path<String>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.delete_template(&name)).await?;
    Ok(ok_msg("Template deleted."))
}

pub async fn load_status(
    State(state): State<WebState>,
) -> std::result::Result<Json<LoadStatus>, ApiError> {
    run_blocking(&state.engine, |e| Ok(e.load_status()))
        .await
        .map(Json)
}

pub async fn create_loopback_pair(
    State(state): State<WebState>,
) -> std::result::Result<Json<crate::store::LoopbackPair>, ApiError> {
    run_blocking(&state.engine, Engine::create_loopback_pair)
        .await
        .map(Json)
}

#[derive(Debug, Default, Deserialize)]
pub struct LoadConnectBody {
    #[serde(default)]
    pub initiator_profile_ids: Vec<i64>,
    #[serde(default)]
    pub acceptor_profile_ids: Vec<i64>,
}

pub async fn load_connect(
    State(state): State<WebState>,
    Json(body): Json<LoadConnectBody>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| {
        e.connect_load_sessions(&body.initiator_profile_ids, &body.acceptor_profile_ids)
    })
    .await?;
    Ok(ok_msg("Load Studio sessions connected."))
}

pub async fn load_disconnect(
    State(state): State<WebState>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, |e| {
        e.disconnect_load_sessions();
        Ok(())
    })
    .await?;
    Ok(ok_msg("Load Studio sessions disconnected."))
}

/// A load config body that does not fit the types gets a 400 that names the field. Range rules
/// are in [`LoadConfig::validate`], which the CLI uses too.
fn load_config(
    body: std::result::Result<Json<LoadConfig>, JsonRejection>,
) -> std::result::Result<LoadConfig, ApiError> {
    body.map(|Json(config)| config).map_err(|rejection| {
        let text = rejection.body_text();
        let text = text
            .strip_prefix("Failed to deserialize the JSON body into the target type: ")
            .unwrap_or(&text);
        let text = text.rsplit_once(" at line ").map_or(text, |(head, _)| head);
        ApiError {
            status: StatusCode::BAD_REQUEST,
            message: format!("Invalid load config: {text}"),
        }
    })
}

pub async fn load_smoke(
    State(state): State<WebState>,
    body: std::result::Result<Json<LoadConfig>, JsonRejection>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let config = load_config(body)?;
    run_blocking(&state.engine, move |e| e.start_smoke_test(config)).await?;
    Ok(ok_msg("Smoke test started (1 order per symbol)."))
}

pub async fn load_start(
    State(state): State<WebState>,
    body: std::result::Result<Json<LoadConfig>, JsonRejection>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let config = load_config(body)?;
    run_blocking(&state.engine, move |e| e.start_load_test(config)).await?;
    Ok(ok_msg("Load benchmark started."))
}

#[derive(Debug, Default, Deserialize)]
pub struct LoadStopBody {
    #[serde(default)]
    pub abort: bool,
}

pub async fn load_stop(
    State(state): State<WebState>,
    Json(body): Json<LoadStopBody>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let abort = body.abort;
    run_blocking(&state.engine, move |e| {
        e.stop_load_test(abort);
        Ok(())
    })
    .await?;
    Ok(ok_msg(if abort {
        "Load test aborted."
    } else {
        "Load test stopping (draining in-flight orders)…"
    }))
}

pub async fn load_reports(
    State(state): State<WebState>,
) -> std::result::Result<Json<Vec<BenchmarkReport>>, ApiError> {
    run_blocking(&state.engine, Engine::load_reports)
        .await
        .map(Json)
}

pub async fn load_report_get(
    State(state): State<WebState>,
    Path(id): Path<String>,
) -> std::result::Result<Json<BenchmarkReport>, ApiError> {
    run_blocking(&state.engine, move |e| e.load_report(&id))
        .await
        .map(Json)
}

pub async fn load_report_delete(
    State(state): State<WebState>,
    Path(id): Path<String>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.delete_load_report(&id)).await?;
    Ok(ok_msg("Benchmark report deleted."))
}

#[derive(Debug, Default, Deserialize)]
pub struct ExportFormatQuery {
    #[serde(default)]
    pub format: String,
}

pub async fn load_report_export(
    State(state): State<WebState>,
    Path(id): Path<String>,
    Query(query): Query<ExportFormatQuery>,
) -> std::result::Result<Response, ApiError> {
    let format = query.format;
    let (filename, content_type, bytes) =
        run_blocking(&state.engine, move |e| e.export_load_report(&id, &format)).await?;
    let mut resp = Response::new(axum::body::Body::from(bytes));
    if let Ok(ct) = HeaderValue::from_str(&content_type) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(disp) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, disp);
    }
    Ok(resp)
}

pub async fn load_presets(
    State(state): State<WebState>,
) -> std::result::Result<Json<Vec<LoadPreset>>, ApiError> {
    run_blocking(&state.engine, Engine::load_presets)
        .await
        .map(Json)
}

pub async fn load_preset_save(
    State(state): State<WebState>,
    Json(preset): Json<LoadPreset>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.save_load_preset(&preset)).await?;
    Ok(ok_msg("Load preset saved."))
}

pub async fn load_preset_delete(
    State(state): State<WebState>,
    Path(name): Path<String>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.delete_load_preset(&name)).await?;
    Ok(ok_msg("Load preset deleted."))
}

pub async fn load_globals(
    State(state): State<WebState>,
) -> std::result::Result<Json<LoadGlobalsBook>, ApiError> {
    run_blocking(&state.engine, Engine::load_globals)
        .await
        .map(Json)
}

#[derive(Deserialize)]
pub struct SaveLoadGlobals {
    #[serde(flatten)]
    group: LoadGlobals,
    #[serde(default)]
    make_default: bool,
}

/// Any local program can send a request to a server without a token, so it must not be able to
/// run a command of its choice.
const NO_COMMAND: &str = "Only the desktop, the command line, or a web server with an access token can change or run the restart command.";

pub async fn load_globals_save(
    State(state): State<WebState>,
    Json(req): Json<SaveLoadGlobals>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let trusted = state.has_token();
    run_blocking(&state.engine, move |e| {
        let command = req.group.restart_command();
        if !trusted && !command.is_empty() {
            let book = e.load_globals()?;
            let saved = book.group(&req.group.label);
            if saved.is_none_or(|saved| saved.restart_command() != command) {
                return Err(invalid(NO_COMMAND));
            }
        }
        e.save_load_globals(req.group, req.make_default)
    })
    .await?;
    Ok(ok_msg("Global group saved."))
}

pub async fn load_globals_delete(
    State(state): State<WebState>,
    Path(label): Path<String>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    run_blocking(&state.engine, move |e| e.delete_load_globals(&label)).await?;
    Ok(ok_msg("Global group deleted."))
}

pub async fn tests_command(
    State(s): State<WebState>,
    Json(command): Json<crate::counterparty::Command>,
) -> Result<Json<OkResponse>, ApiError> {
    if !s.has_token()
        && let crate::counterparty::Command::Suite(config) = &command
        && config.outage == Some(crate::counterparty::oms::Outage::RestartCommand)
    {
        return Err(invalid(NO_COMMAND).into());
    }
    run_blocking(&s.engine, move |e| e.counterparty(command)).await?;
    Ok(ok_msg("Accepted"))
}

pub async fn tests_status(State(s): State<WebState>) -> Json<crate::counterparty::Status> {
    Json(s.engine.counterparty_lab().status())
}

pub async fn tests_results(State(s): State<WebState>) -> Result<Json<serde_json::Value>, ApiError> {
    run_blocking(&s.engine, |e|{
        let lab=e.counterparty_lab();
        let (generation,report)=lab.snapshot();
        Ok(Json(serde_json::json!({"generation":generation,"results":report.as_deref(),"catalogue":fixreagent::catalogue().collect::<Vec<_>>()})))
    }).await
}

pub async fn tests_oms(State(s): State<WebState>) -> Result<Json<serde_json::Value>, ApiError> {
    use crate::counterparty::oms;
    run_blocking(&s.engine, |e| {
        let report = e.counterparty_lab().suite();
        let groups: Vec<_> = oms::ScenarioGroup::ALL
            .iter()
            .map(|group| serde_json::json!({ "group": group, "title": group.title() }))
            .collect();
        let outages: Vec<_> = oms::Outage::ALL
            .iter()
            .map(|outage| serde_json::json!({ "outage": outage, "title": outage.title() }))
            .collect();
        // An unreadable book must not hide the report.
        let (book, notice) = match e.load_globals() {
            Ok(book) => (book, String::new()),
            Err(err) => (LoadGlobalsBook::default(), err.to_string()),
        };
        let profiles: Vec<_> = book
            .groups
            .into_iter()
            .map(LoadGlobals::for_suite)
            .collect();
        Ok(Json(serde_json::json!({
            "catalogue": oms::Scenario::catalogue(),
            "groups": groups,
            "outages": outages,
            "inputs": { "system": oms::System::INPUTS, "layer": oms::Layer::INPUTS },
            "profiles": profiles,
            "default_label": book.default_label,
            "new_profile": LoadGlobals::default().for_suite(),
            "notice": notice,
            "report": report.as_deref(),
            "summary": report.as_deref().map(oms::SuiteReport::summary),
        })))
    })
    .await
}

pub async fn tests_oms_preview(
    State(s): State<WebState>,
    Json(config): Json<crate::counterparty::oms::Config>,
) -> Result<Json<String>, ApiError> {
    run_blocking(&s.engine, move |e| {
        let client = e.saved_profile(config.client)?;
        let venue = e.saved_profile(config.venue)?;
        config.setup_preview(&client, &venue).map(Json)
    })
    .await
}

/// Checks an exported test profile and returns it as a form edits it. It saves nothing.
pub async fn tests_oms_profile(text: String) -> Result<Json<LoadGlobals>, ApiError> {
    Ok(Json(LoadGlobals::from_json(&text)?.for_suite()))
}

pub async fn tests_faults(State(s): State<WebState>) -> Json<serde_json::Value> {
    use crate::counterparty::session_faults::Scenario;
    let report = s.engine.counterparty_lab().faults();
    Json(serde_json::json!({
        "catalogue": Scenario::catalogue().collect::<Vec<_>>(),
        "report": report.as_deref(),
    }))
}

/// A POST, because the settings hold the Logon password.
pub async fn tests_faults_preview(
    State(s): State<WebState>,
    Json(config): Json<crate::counterparty::session_faults::Config>,
) -> Result<Json<crate::counterparty::session_faults::Preview>, ApiError> {
    run_blocking(&s.engine, move |e| e.preview_faults(&config).map(Json)).await
}

pub async fn tests_fuzz(State(s): State<WebState>) -> Json<serde_json::Value> {
    use crate::counterparty::fuzz::{Category, FuzzStrategy, Preset};
    let report = s.engine.counterparty_lab().fuzz();
    let presets: Vec<_> = Preset::ALL
        .iter()
        .map(|p| serde_json::json!({ "preset": p, "title": p.title() }))
        .collect();
    let strategies: Vec<_> = FuzzStrategy::ALL
        .iter()
        .map(|st| serde_json::json!({ "strategy": st, "title": st.title() }))
        .collect();
    Json(serde_json::json!({
        "categories": Category::catalogue(),
        "presets": presets,
        "strategies": strategies,
        "report": report.as_deref(),
    }))
}

pub async fn tests_fuzz_preview(
    State(s): State<WebState>,
    Json(config): Json<crate::counterparty::fuzz::Config>,
) -> Result<Json<crate::counterparty::fuzz::Preview>, ApiError> {
    run_blocking(&s.engine, move |e| e.preview_fuzz(&config).map(Json)).await
}

#[derive(Deserialize)]
pub struct EvidenceQuery {
    id: u64,
    base: Option<u64>,
    #[serde(default)]
    view: crate::counterparty::View,
    generation: u64,
}

pub async fn tests_detail(
    State(s): State<WebState>,
    Query(q): Query<EvidenceQuery>,
) -> Result<Json<crate::counterparty::Detail>, ApiError> {
    run_blocking(&s.engine, move |e| {
        let lab = e.counterparty_lab();
        let report = lab.report_at(q.generation)?;
        report.inspect(q.id, q.base, q.view).map(Json)
    })
    .await
}

#[derive(Deserialize)]
pub struct PreviewQuery {
    profile: i64,
    scenario: String,
    reply_ms: u64,
}

pub async fn tests_preview(
    State(s): State<WebState>,
    Query(q): Query<PreviewQuery>,
) -> Result<Json<crate::counterparty::Preview>, ApiError> {
    run_blocking(&s.engine, move |e| match q.scenario.as_str() {
        "all_safe" => e.preview_all(q.profile, false, q.reply_ms).map(Json),
        "all" => e.preview_all(q.profile, true, q.reply_ms).map(Json),
        other => {
            let scenario: fixreagent::Scenario =
                serde_json::from_value(serde_json::Value::String(other.to_owned()))
                    .map_err(|_| invalid("Unknown test scenario."))?;
            e.preview_test(q.profile, scenario, q.reply_ms).map(Json)
        }
    })
    .await
}

pub async fn tests_import(
    State(s): State<WebState>,
    Path(version): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<OkResponse>, ApiError> {
    let version = fixreagent::Version::ALL
        .into_iter()
        .find(|v| v.begin_string() == version)
        .ok_or_else(|| invalid("Unknown FIX version"))?;
    s.engine.counterparty_lab().import(body.to_vec(), version)?;
    Ok(ok_msg("Analyzing"))
}

#[derive(Deserialize)]
pub struct SaveQuery {
    generation: u64,
}

pub async fn tests_save(
    State(s): State<WebState>,
    Query(q): Query<SaveQuery>,
) -> Result<Response, ApiError> {
    let data = run_blocking(&s.engine, move |e| e.counterparty_lab().save(q.generation)).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=counterparty.jsonl",
            ),
        ],
        data,
    )
        .into_response())
}
