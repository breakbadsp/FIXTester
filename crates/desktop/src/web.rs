//! Embedded local & remote Web UI server (Axum + SSE + token auth + optional rustls TLS).
//!
//! Zero external runtime dependencies: static HTML/CSS/JS is compiled directly into
//! the binary via `include_str!`, and optional HTTPS uses pure-Rust `rustls` (`ring`).

mod api;
mod tls;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};

use crate::engine::Engine;
use crate::{Result, invalid};

const APP_HTML: &str = include_str!("web/app.html");
const COOKIE_NAME: &str = "fixtester_token";

#[derive(Debug, Clone)]
pub struct WebConfig {
    pub listen: SocketAddr,
    pub auth_token: Option<String>,
    pub no_auth: bool,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
}

impl WebConfig {
    pub fn resolve(mut self) -> Result<(Self, bool)> {
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            return Err(invalid(
                "Pass both --tls-cert and --tls-key to enable HTTPS.",
            ));
        }
        let mut generated = false;
        if self.no_auth {
            self.auth_token = None;
        } else if self.auth_token.is_none() && !self.listen.ip().is_loopback() {
            self.auth_token = Some(generate_token()?);
            generated = true;
        }
        Ok((self, generated))
    }

    pub fn scheme(&self) -> &'static str {
        if self.tls_cert.is_some() {
            "https"
        } else {
            "http"
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct WebState {
    pub(crate) engine: Engine,
    auth_token: Option<Arc<String>>,
    events: broadcast::Sender<u64>,
    tls: bool,
}

impl WebState {
    pub(crate) fn new(engine: Engine, auth_token: Option<String>, tls: bool) -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            engine,
            auth_token: auth_token.map(Arc::new),
            events,
            tls,
        }
    }
}

/// Runs the embedded Web UI server until Ctrl-C / SIGTERM.
pub fn run(engine: Engine, config: WebConfig) -> Result<()> {
    let (config, generated) = config.resolve()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("fixtester-web")
        .build()?;
    rt.block_on(async move {
        let tls_acceptor = match (&config.tls_cert, &config.tls_key) {
            (Some(cert), Some(key)) => Some(tls::load_tls_acceptor(cert, key)?),
            _ => None,
        };
        let listener = TcpListener::bind(config.listen).await?;
        let bound = listener.local_addr()?;
        print_startup_banner(&config, bound, generated);

        let state = WebState::new(
            engine.clone(),
            config.auth_token.clone(),
            tls_acceptor.is_some(),
        );
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        spawn_background_tasks(engine.clone(), state.events.clone(), shutdown_rx.clone());
        let app = build_router(state);

        let signal_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            let _ = signal_tx.send(true);
        });

        let result = if let Some(acceptor) = tls_acceptor {
            tls::serve_tls(listener, acceptor, app, shutdown_rx).await
        } else {
            let mut rx = shutdown_rx;
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await
                .map_err(Into::into)
        };
        let _ = shutdown_tx.send(true);
        engine.shutdown();
        result
    })
}

fn print_startup_banner(config: &WebConfig, bound: SocketAddr, generated: bool) {
    let scheme = config.scheme();
    let display_host = if bound.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        bound.ip().to_string()
    };
    println!("FIXTester Web UI listening on {scheme}://{bound}");
    if let Some(token) = &config.auth_token {
        if generated {
            println!("External bind detected — generated one-time access token:");
        } else {
            println!("Access token authentication enabled:");
        }
        println!("  Token: {token}");
        println!(
            "  URL:   {scheme}://{display_host}:{}/?token={token}",
            bound.port()
        );
    } else {
        println!("  URL:   {scheme}://{display_host}:{}/", bound.port());
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = async {
                if let Some(sig) = sigterm.as_mut() {
                    sig.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn spawn_background_tasks(
    engine: Engine,
    events: broadcast::Sender<u64>,
    mut shutdown: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut last_fp = engine.state_fingerprint();
        let mut tick = tokio::time::interval(Duration::from_millis(120));
        let mut purge_ticks: u32 = 0;
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = tick.tick() => {
                    let fp = engine.state_fingerprint();
                    if fp != last_fp {
                        last_fp = fp;
                        let _ = events.send(fp);
                    }
                    purge_ticks = purge_ticks.wrapping_add(1);
                    if purge_ticks.is_multiple_of(250) {
                        let _ = engine.purge_tick();
                    }
                }
            }
        }
    });
}

pub(crate) fn build_router(state: WebState) -> Router {
    let protected = Router::new()
        .route("/api/events", get(sse_events))
        .route("/api/snapshot", get(api::get_snapshot))
        .route("/api/profiles", post(api::save_profile))
        .route("/api/sessions/{id}/start", post(api::start_session))
        .route("/api/sessions/{id}/stop", post(api::stop_session))
        .route(
            "/api/sessions/{id}/force-stop",
            post(api::force_stop_session),
        )
        .route(
            "/api/sessions/{id}/clean-start",
            post(api::clean_start_session),
        )
        .route("/api/sessions/{id}/sequences", post(api::set_sequences))
        .route("/api/sessions/{id}/reset-local", post(api::reset_local))
        .route("/api/sessions/{id}/arm-reset", post(api::arm_reset))
        .route("/api/sessions/{id}/keep-reset", post(api::keep_reset))
        .route("/api/sessions/{id}/clear-history", post(api::clear_history))
        .route("/api/sessions/{id}/auto-match", post(api::set_auto_match))
        .route("/api/sessions/{id}/automation", post(api::set_automation))
        .route(
            "/api/sessions/{id}/test-request",
            post(api::send_test_request),
        )
        .route("/api/sessions/{id}/heartbeat", post(api::send_heartbeat))
        .route("/api/sessions/{id}/order", post(api::send_order))
        .route(
            "/api/sessions/{id}/order-action",
            post(api::send_order_action),
        )
        .route("/api/sessions/{id}/tags", post(api::send_tags))
        .route(
            "/api/sessions/{id}/execute",
            post(api::send_quick_execution),
        )
        .route(
            "/api/sessions/{id}/entries/{entry_id}",
            get(api::inspect_entry),
        )
        .route("/api/sessions/{id}/export", get(api::export_history))
        .route("/api/templates", post(api::save_template))
        .route("/api/templates/{name}", delete(api::delete_template))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    Router::new()
        .route("/", get(index_handler))
        .route("/api/health", get(health_handler))
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/logout", post(auth_logout))
        .merge(protected)
        .with_state(state)
}

#[derive(Debug, Deserialize, Default)]
struct IndexQuery {
    token: Option<String>,
}

async fn index_handler(State(state): State<WebState>, Query(query): Query<IndexQuery>) -> Response {
    if let (Some(expected), Some(provided)) = (&state.auth_token, query.token.as_deref())
        && constant_time_eq(expected.as_bytes(), provided.as_bytes())
    {
        let mut resp = Redirect::to("/").into_response();
        set_auth_cookie(resp.headers_mut(), provided, state.tls);
        return resp;
    }
    Html(APP_HTML).into_response()
}

async fn health_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

#[derive(Debug, Serialize)]
struct AuthStatus {
    auth_required: bool,
    authenticated: bool,
}

async fn auth_status(State(state): State<WebState>, headers: HeaderMap) -> Json<AuthStatus> {
    let auth_required = state.auth_token.is_some();
    let authenticated = is_authorized(&state, &headers);
    Json(AuthStatus {
        auth_required,
        authenticated,
    })
}

#[derive(Debug, Deserialize)]
struct LoginBody {
    token: String,
}

async fn auth_login(State(state): State<WebState>, Json(body): Json<LoginBody>) -> Response {
    let Some(expected) = &state.auth_token else {
        return Json(serde_json::json!({ "ok": true })).into_response();
    };
    if !constant_time_eq(expected.as_bytes(), body.token.trim().as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Invalid access token." })),
        )
            .into_response();
    }
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    set_auth_cookie(resp.headers_mut(), body.token.trim(), state.tls);
    resp
}

async fn auth_logout(State(state): State<WebState>) -> Response {
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    let secure = if state.tls { "; Secure" } else { "" };
    if let Ok(val) = HeaderValue::from_str(&format!(
        "{COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{secure}"
    )) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

async fn auth_middleware(State(state): State<WebState>, request: Request, next: Next) -> Response {
    if !is_authorized(&state, request.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Authentication required." })),
        )
            .into_response();
    }
    next.run(request).await
}

fn is_authorized(state: &WebState, headers: &HeaderMap) -> bool {
    let Some(expected) = &state.auth_token else {
        return true;
    };
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(token) = auth.strip_prefix("Bearer ").map(str::trim)
        && constant_time_eq(expected.as_bytes(), token.as_bytes())
    {
        return true;
    }
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=')
                && k.trim() == COOKIE_NAME
                && constant_time_eq(expected.as_bytes(), v.trim().as_bytes())
            {
                return true;
            }
        }
    }
    false
}

fn set_auth_cookie(headers: &mut HeaderMap, token: &str, tls: bool) {
    let secure = if tls { "; Secure" } else { "" };
    if let Ok(val) = HeaderValue::from_str(&format!(
        "{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/{secure}"
    )) {
        headers.insert(header::SET_COOKIE, val);
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn generate_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| invalid(format!("RNG failed: {err}")))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

async fn sse_events(
    State(state): State<WebState>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let rx = state.events.subscribe();
    let initial = Some(state.engine.state_fingerprint());
    let stream = futures_util::stream::unfold((initial, rx), |(mut init, mut rx)| async move {
        if let Some(fp) = init.take() {
            return Some((
                Ok(Event::default().event("sync").data(fp.to_string())),
                (None, rx),
            ));
        }
        match rx.recv().await {
            Ok(fp) => Some((
                Ok(Event::default().event("sync").data(fp.to_string())),
                (None, rx),
            )),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                Some((Ok(Event::default().event("sync").data("0")), (None, rx)))
            }
            Err(broadcast::error::RecvError::Closed) => None,
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    #[test]
    fn external_bind_auto_generates_auth_token_unless_no_auth() {
        let cfg = WebConfig {
            listen: "0.0.0.0:8080".parse().unwrap(),
            auth_token: None,
            no_auth: false,
            tls_cert: None,
            tls_key: None,
        };
        let (resolved, generated) = cfg.resolve().unwrap();
        assert!(generated);
        assert_eq!(resolved.auth_token.as_ref().unwrap().len(), 32);

        let local = WebConfig {
            listen: "127.0.0.1:8080".parse().unwrap(),
            auth_token: None,
            no_auth: false,
            tls_cert: None,
            tls_key: None,
        };
        let (resolved_local, gen_local) = local.resolve().unwrap();
        assert!(!gen_local);
        assert!(resolved_local.auth_token.is_none());
    }

    #[tokio::test]
    async fn web_api_enforces_auth_and_drives_live_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web.sqlite3")).unwrap();
        let state = WebState::new(engine.clone(), Some("secret-qa-token".into()), false);
        let app = build_router(state);

        // Unauthenticated request to protected endpoint must fail with 401.
        let unauth = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Login with valid token sets HttpOnly cookie.
        let login = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"token":"secret-qa-token"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let cookie = login
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(cookie.contains("fixtester_token=secret-qa-token"));

        // Create a profile with Bearer auth and fetch snapshot with cookie auth.
        let create = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/profiles")
                    .header(header::AUTHORIZATION, "Bearer secret-qa-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"id":null,"name":"QA Client","version":"FIX.4.4","sender":"QA1","target":"OMS1","role":"initiator","address":"127.0.0.1:9876","heartbeat":30}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create.status(), StatusCode::OK);

        let snap = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/snapshot")
                    .header(header::COOKIE, "fixtester_token=secret-qa-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(snap.status(), StatusCode::OK);

        // Root page serves embedded offline HTML.
        let html = app
            .oneshot(HttpRequest::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(html.status(), StatusCode::OK);
        engine.shutdown();
    }
}
