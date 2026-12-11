//! REST JSON API handlers for the embedded FIXTester Web UI.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::engine::{
    AutomationSettingsDto, EngineSnapshot, EntryInspection, OrderRequest, ProfileInput,
    QuickExecutionRequest, TemplateInput,
};
use crate::model::OrderKind;
use crate::store::{Direction, Filter};
use crate::{Error, invalid};

use super::WebState;

#[derive(Debug, Serialize)]
pub struct ApiError {
    pub error: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, Json(self)).into_response()
    }
}

impl From<Error> for ApiError {
    fn from(err: Error) -> Self {
        Self {
            error: err.to_string(),
        }
    }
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
    #[serde(default)]
    pub app_only: bool,
    #[serde(default)]
    pub hide_hb: bool,
    #[serde(default)]
    pub errors_only: bool,
}

impl SnapshotQuery {
    fn into_filter(self) -> Filter {
        let direction = match self.dir.trim().to_ascii_lowercase().as_str() {
            "tx" | "sent" => Some(Direction::Sent),
            "rx" | "received" => Some(Direction::Received),
            _ => None,
        };
        Filter {
            direction,
            text: self.q,
            application_only: self.app_only,
            hide_heartbeats: self.hide_hb,
            errors_only: self.errors_only,
        }
    }
}

pub async fn get_snapshot(
    State(state): State<WebState>,
    Query(query): Query<SnapshotQuery>,
) -> std::result::Result<Json<EngineSnapshot>, ApiError> {
    let selected = query.profile;
    let filter = query.into_filter();
    state
        .engine
        .snapshot(selected, &filter)
        .map(Json)
        .map_err(ApiError::from)
}

#[derive(Debug, Serialize)]
pub struct SaveProfileResponse {
    pub id: i64,
}

pub async fn save_profile(
    State(state): State<WebState>,
    Json(input): Json<ProfileInput>,
) -> std::result::Result<Json<SaveProfileResponse>, ApiError> {
    let id = state.engine.save_profile(&input).map_err(ApiError::from)?;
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
    state
        .engine
        .start_session(id, auto_match_once)
        .map_err(ApiError::from)?;
    Ok(ok_msg("Session started."))
}

pub async fn stop_session(State(state): State<WebState>, Path(id): Path<i64>) -> Json<OkResponse> {
    state.engine.stop_session(id);
    ok_msg("Stop requested.")
}

pub async fn force_stop_session(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> Json<OkResponse> {
    state.engine.force_stop_session(id);
    ok_msg("Force disconnect requested.")
}

pub async fn clean_start_session(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let engine = state.engine.clone();
    tokio::task::spawn_blocking(move || engine.clean_start_session(id))
        .await
        .map_err(|err| ApiError::from(invalid(format!("Task failed: {err}"))))?
        .map_err(ApiError::from)?;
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
    let seq = state
        .engine
        .set_sequences(id, body.outbound, body.inbound)
        .map_err(ApiError::from)?;
    Ok(ok_msg(format!(
        "Sequences set to TX {} / RX {}.",
        seq.next_sender, seq.next_target
    )))
}

pub async fn reset_local(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let seq = state.engine.reset_local(id).map_err(ApiError::from)?;
    Ok(ok_msg(format!(
        "Reset locally to TX {} / RX {}.",
        seq.next_sender, seq.next_target
    )))
}

pub async fn arm_reset(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    state.engine.arm_reset(id).map_err(ApiError::from)?;
    Ok(ok_msg("Coordinated 141=Y reset armed."))
}

pub async fn keep_reset(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    state
        .engine
        .keep_reset_numbers(id)
        .map_err(ApiError::from)?;
    Ok(ok_msg("Kept reserved reset sequence numbers."))
}

pub async fn clear_history(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    let removed = state.engine.clear_history(id).map_err(ApiError::from)?;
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
    state
        .engine
        .set_auto_match(id, body.enabled)
        .map_err(ApiError::from)?;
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
    state
        .engine
        .set_automation(id, settings)
        .map_err(ApiError::from)?;
    Ok(ok_msg("Automation settings updated."))
}

pub async fn send_test_request(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    state.engine.send_test_request(id).map_err(ApiError::from)?;
    Ok(ok_msg("TestRequest (35=1) sent."))
}

pub async fn send_heartbeat(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    state.engine.send_heartbeat(id).map_err(ApiError::from)?;
    Ok(ok_msg("Heartbeat (35=0) sent."))
}

pub async fn send_order(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<OrderRequest>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    state.engine.send_order(id, body).map_err(ApiError::from)?;
    Ok(ok_msg("Order sent."))
}

#[derive(Debug, Deserialize)]
pub struct OrderActionBody {
    pub entry_id: i64,
    pub kind: String,
    #[serde(default)]
    pub quantity: Option<String>,
    #[serde(default)]
    pub price: Option<String>,
    #[serde(default)]
    pub additional: String,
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
    state
        .engine
        .send_order_action_from_entry(
            id,
            body.entry_id,
            kind,
            body.quantity,
            body.price,
            &body.additional,
        )
        .map_err(ApiError::from)?;
    Ok(ok_msg(format!("{kind:?} sent.")))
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
    state
        .engine
        .send_tags(id, &body.kind, &body.tags)
        .map_err(ApiError::from)?;
    Ok(ok_msg("Raw FIX message sent."))
}

pub async fn send_quick_execution(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Json(body): Json<QuickExecutionRequest>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    state
        .engine
        .send_quick_execution(id, &body)
        .map_err(ApiError::from)?;
    Ok(ok_msg("Execution report sent."))
}

pub async fn inspect_entry(
    State(state): State<WebState>,
    Path((id, entry_id)): Path<(i64, i64)>,
) -> std::result::Result<Json<EntryInspection>, ApiError> {
    state
        .engine
        .inspect_entry(id, entry_id)
        .map(Json)
        .map_err(ApiError::from)
}

pub async fn export_history(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Query(query): Query<SnapshotQuery>,
) -> std::result::Result<Response, ApiError> {
    let filter = query.into_filter();
    let (_, bytes) = state
        .engine
        .export_history_bytes(id, &filter)
        .map_err(ApiError::from)?;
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
    state.engine.save_template(body).map_err(ApiError::from)?;
    Ok(ok_msg("Template saved."))
}

pub async fn delete_template(
    State(state): State<WebState>,
    Path(name): Path<String>,
) -> std::result::Result<Json<OkResponse>, ApiError> {
    state
        .engine
        .delete_template(&name)
        .map_err(ApiError::from)?;
    Ok(ok_msg("Template deleted."))
}
