//! Embedded local & remote Web UI server (Axum + SSE + token auth + CSRF/DNS-rebinding defense + optional rustls TLS).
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
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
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
use crate::{Result, invalid, logging};

const APP_HTML: &str = include_str!("web/app.html");
const COOKIE_NAME: &str = "fixtester_token";
const CSP_HEADER: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'";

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
        } else if let Some(ref mut tok) = self.auth_token {
            let trimmed = tok.trim().to_owned();
            validate_token(&trimmed)?;
            *tok = trimmed;
        } else if !self.listen.ip().is_loopback() {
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

fn validate_token(token: &str) -> Result<()> {
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',' | b'"' | b'\\'))
    {
        return Err(invalid(
            "Access token must contain visible ASCII characters without whitespace, ';', ',', '\"', or '\\'.",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct WebState {
    pub(crate) engine: Engine,
    auth_token: Option<Arc<String>>,
    events: broadcast::Sender<u64>,
    tls: bool,
    loopback_only: bool,
}

impl WebState {
    pub(crate) fn new(
        engine: Engine,
        auth_token: Option<String>,
        tls: bool,
        loopback_only: bool,
    ) -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            engine,
            auth_token: auth_token.map(Arc::new),
            events,
            tls,
            loopback_only,
        }
    }

    pub(crate) fn has_token(&self) -> bool {
        self.auth_token.is_some()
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
            bound.ip().is_loopback(),
        );
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        spawn_background_tasks(engine.clone(), state.events.clone(), shutdown_rx.clone());
        let app = build_router(state);

        let signal_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            let _ = signal_tx.send(true);
        });

        let mut deadline = shutdown_rx.clone();
        let serve = async {
            if let Some(acceptor) = tls_acceptor {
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
            }
        };
        // Open event streams can keep HTTP graceful shutdown pending indefinitely.
        let result = tokio::select! {
            result = serve => result,
            () = async {
                let _ = deadline.changed().await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            } => Ok(()),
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
            println!("Generated access token: {token}");
        } else {
            println!("Access token authentication enabled.");
        }
    }
    if bound.ip().is_unspecified() {
        println!("Local URL: {scheme}://{display_host}:{}/", bound.port());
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
                        let eng = engine.clone();
                        let _ = tokio::task::spawn_blocking(move || eng.purge_tick()).await;
                    }
                }
            }
        }
    });
}

#[allow(clippy::too_many_lines)]
pub(crate) fn build_router(state: WebState) -> Router {
    let protected = Router::new()
        .route("/api/events", get(sse_events))
        .route(
            "/api/tests",
            get(api::tests_status).post(api::tests_command),
        )
        .route("/api/tests/results", get(api::tests_results))
        .route("/api/tests/oms", get(api::tests_oms))
        .route("/api/tests/oms/preview", post(api::tests_oms_preview))
        .route("/api/tests/oms/profile", post(api::tests_oms_profile))
        .route("/api/tests/detail", get(api::tests_detail))
        .route("/api/tests/preview", get(api::tests_preview))
        .route("/api/tests/faults", get(api::tests_faults))
        .route("/api/tests/faults/preview", post(api::tests_faults_preview))
        .route("/api/tests/fuzz", get(api::tests_fuzz))
        .route("/api/tests/fuzz/preview", post(api::tests_fuzz_preview))
        .route(
            "/api/tests/import/{version}",
            post(api::tests_import).layer(axum::extract::DefaultBodyLimit::max(
                crate::counterparty::MAX_BYTES,
            )),
        )
        .route("/api/tests/recording", get(api::tests_save))
        .route("/api/snapshot", get(api::get_snapshot))
        .route(
            "/api/profiles",
            post(api::save_profile).layer(axum::extract::DefaultBodyLimit::max(
                // The XML is in a JSON string, which escapes its quotes and line ends.
                2 * crate::dialect::XML_MAX + 64 * 1024,
            )),
        )
        .route("/api/profiles/{id}", delete(api::delete_profile))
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
            "/api/sessions/{id}/order-draft",
            post(api::save_order_draft),
        )
        .route(
            "/api/sessions/{id}/order-action",
            post(api::send_order_action),
        )
        .route("/api/sessions/{id}/bulk", post(api::send_bulk))
        .route("/api/sessions/{id}/bulk/preview", post(api::bulk_preview))
        .route("/api/sessions/{id}/tags", post(api::send_tags))
        .route(
            "/api/sessions/{id}/raw/validate",
            post(api::validate_raw_fix),
        )
        .route("/api/sessions/{id}/raw/send", post(api::send_raw_fix))
        .route("/api/sessions/{id}/multileg", post(api::send_multileg))
        .route(
            "/api/sessions/{id}/execute",
            post(api::send_quick_execution),
        )
        .route("/api/sessions/{id}/execution", post(api::send_execution))
        .route(
            "/api/sessions/{id}/entries/{entry_id}",
            get(api::inspect_entry),
        )
        .route(
            "/api/sessions/{id}/entries/{entry_id}/execution-draft",
            get(api::execution_draft),
        )
        .route(
            "/api/sessions/{id}/entries/{entry_id}/replace-draft",
            get(api::replace_draft),
        )
        .route(
            "/api/sessions/{id}/entries/{entry_id}/multileg-draft",
            get(api::multileg_draft),
        )
        .route("/api/sessions/{id}/export", get(api::export_history))
        .route("/api/templates", post(api::save_template))
        .route("/api/templates/{name}", delete(api::delete_template))
        .route("/api/load/status", get(api::load_status))
        .route("/api/load/loopback", post(api::create_loopback_pair))
        .route("/api/load/connect", post(api::load_connect))
        .route("/api/load/disconnect", post(api::load_disconnect))
        .route("/api/load/smoke", post(api::load_smoke))
        .route("/api/load/start", post(api::load_start))
        .route("/api/load/stop", post(api::load_stop))
        .route("/api/load/reports", get(api::load_reports))
        .route(
            "/api/load/reports/{id}",
            get(api::load_report_get).delete(api::load_report_delete),
        )
        .route(
            "/api/load/reports/{id}/export",
            get(api::load_report_export),
        )
        .route(
            "/api/load/presets",
            get(api::load_presets).post(api::load_preset_save),
        )
        .route("/api/load/presets/{name}", delete(api::load_preset_delete))
        .route(
            "/api/load/globals",
            get(api::load_globals).post(api::load_globals_save),
        )
        .route(
            "/api/load/globals/{label}",
            delete(api::load_globals_delete),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    Router::new()
        .route("/", get(index_handler))
        .route("/favicon.svg", get(favicon_handler))
        .route("/api/health", get(health_handler))
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/logout", post(auth_logout))
        .merge(protected)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_and_csrf_middleware,
        ))
        .with_state(state)
}

async fn security_and_csrf_middleware(
    State(state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    if state.loopback_only
        && let Some(host) = request
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
        && !is_loopback_host(host)
    {
        tracing::warn!(target: logging::WEB, "Request blocked: its Host header is not a loopback name");
        return forbidden("Host header is not permitted for loopback binding.");
    }

    if is_mutating_method(request.method()) && is_cross_site_request(request.headers()) {
        tracing::warn!(target: logging::WEB, "Request blocked: another site sent it");
        return forbidden("Cross-site state-changing request rejected.");
    }

    let mut resp = next.run(request).await;
    apply_security_headers(resp.headers_mut());
    resp
}

fn forbidden(msg: &str) -> Response {
    let mut resp = (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({ "error": msg })),
    )
        .into_response();
    apply_security_headers(resp.headers_mut());
    resp
}

fn apply_security_headers(headers: &mut HeaderMap) {
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_HEADER),
    );
}

fn is_mutating_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    )
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    let bare = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    bare.eq_ignore_ascii_case("localhost") || bare == "127.0.0.1" || bare == "::1"
}

fn is_cross_site_request(headers: &HeaderMap) -> bool {
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && site.trim().eq_ignore_ascii_case("cross-site")
    {
        return true;
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let origin_host = origin
            .trim()
            .strip_prefix("http://")
            .or_else(|| origin.trim().strip_prefix("https://"))
            .map(|rest| rest.split('/').next().unwrap_or(""));
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
        match (origin_host, host) {
            (Some(oh), Some(h)) if oh.eq_ignore_ascii_case(h.trim()) => {}
            _ => return true,
        }
    }
    false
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
    let guide = crate::load::report::html_esc(include_str!("load/guide.txt"));
    Html(
        APP_HTML
            .replace("/*TOKENS*/", &crate::design::css())
            .replace(
                "/*BLOTTER_COLUMNS*/[]",
                &crate::model::blotter::catalog_json(),
            )
            .replace(
                "/*MESSAGE_COLUMNS*/[]",
                &crate::model::blotter::columns_json::<crate::model::blotter::MessageColumn>(),
            )
            .replace("/*STATUS*/{}", &crate::status::vocabulary_json())
            .replace(
                "/*EXECUTION_ACTIONS*/[]",
                &crate::model::execution::actions_catalog_json(),
            )
            .replace("<!--BRAND_MARK-->", &crate::design::brand_mark_svg())
            .replace("<!--VERSION-->", crate::VERSION)
            .replace("<!--LOAD_GUIDE-->", &guide)
            .replace("<!--TESTS-->", include_str!("web/tests.html"))
            .replace("/*BENCHMARK_CHARTS*/", crate::load::charts::SCRIPT)
            .replace("/*TESTS*/", include_str!("web/tests.js"))
            .replace("/*FAULTS*/", include_str!("web/faults.js"))
            .replace("/*FUZZ*/", include_str!("web/fuzz.js"))
            .replace("/*DOCK*/", include_str!("web/dock.js")),
    )
    .into_response()
}

async fn favicon_handler() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("image/svg+xml; charset=utf-8"),
        )],
        crate::design::BRAND_SVG,
    )
        .into_response()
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
        tracing::warn!(target: logging::WEB, "Login refused: the access token is wrong");
        tokio::time::sleep(Duration::from_millis(250)).await;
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
    use std::time::Instant;
    use tower::ServiceExt;

    #[test]
    fn external_bind_auto_generates_auth_token_and_validates_cookie_chars() {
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

        let bad = WebConfig {
            listen: "127.0.0.1:8080".parse().unwrap(),
            auth_token: Some("bad;token".into()),
            no_auth: false,
            tls_cert: None,
            tls_key: None,
        };
        assert!(bad.resolve().is_err());
    }

    #[tokio::test]
    async fn web_api_blocks_csrf_and_dns_rebinding_and_sets_security_headers() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("csrf.sqlite3")).unwrap();
        let state = WebState::new(engine.clone(), None, false, true);
        let app = build_router(state);

        // DNS rebinding Host must be rejected on loopback bind.
        let rebind = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/snapshot")
                    .header(header::HOST, "evil.example:8080")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rebind.status(), StatusCode::FORBIDDEN);

        // Cross-origin POST must be rejected even with no auth token.
        let csrf = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/sessions/1/stop")
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::ORIGIN, "https://attacker.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf.status(), StatusCode::FORBIDDEN);

        // Same-origin response carries hardening headers.
        let ok = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/")
                    .header(header::HOST, "127.0.0.1:8080")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
        assert!(ok.headers().get(header::CONTENT_SECURITY_POLICY).is_some());
        let page = axum::body::to_bytes(ok.into_body(), usize::MAX)
            .await
            .unwrap();
        let page = String::from_utf8(page.to_vec()).unwrap();
        assert!(page.contains(&crate::design::css()));
        assert!(!page.contains("/*TOKENS*/"));
        assert!(page.contains(r#"<link rel="icon" type="image/svg+xml" href="/favicon.svg">"#));
        assert!(!page.contains("<!--BRAND_MARK-->"));
        assert_eq!(page.matches(&crate::design::brand_mark_svg()).count(), 2);
        let catalog = crate::model::blotter::catalog_json();
        assert!(page.contains(&format!("const BLOTTER_COLUMNS = {catalog};")));
        assert!(!page.contains("/*BLOTTER_COLUMNS*/"));
        let vocabulary = crate::status::vocabulary_json();
        assert!(page.contains(&format!("const STATUS = {vocabulary};")));
        engine.shutdown();
    }

    #[tokio::test]
    async fn favicon_svg_is_served_publicly_with_svg_content_type() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("favicon.sqlite3")).unwrap();
        let app = build_router(WebState::new(
            engine.clone(),
            Some("secret-token".into()),
            false,
            true,
        ));
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/favicon.svg")
                    .header(header::HOST, "127.0.0.1:8080")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/svg+xml; charset=utf-8"
        );
        assert_eq!(
            resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), crate::design::BRAND_SVG.as_bytes());
        engine.shutdown();
    }

    /// The page renders blotter columns only from the injected catalog: no blotter-only
    /// column label is written in the page code.
    #[test]
    fn web_page_has_no_second_blotter_column_list() {
        use crate::model::blotter::{BlotterColumn, Column};
        // Labels that other tables of the page (timeline, tickets) also use.
        let shared = [
            "Time", "ClOrdID", "Symbol", "Side", "Qty", "Price", "Status",
        ];
        for column in BlotterColumn::ALL {
            let label = column.label();
            if shared.contains(&label) {
                continue;
            }
            for form in [
                format!(">{label}<"),
                format!("'{label}'"),
                format!("\"{label}\""),
            ] {
                assert!(!APP_HTML.contains(&form), "app.html names column {label}");
            }
        }
        assert!(APP_HTML.contains("const BLOTTER_COLUMNS = /*BLOTTER_COLUMNS*/[];"));
        assert!(!APP_HTML.contains("rows.slice(0, 30)"));
    }

    /// The page shows session states, sides, and order statuses only from the injected
    /// vocabulary: no status label is written in the page code.
    #[test]
    fn web_page_has_no_second_status_map() {
        use crate::status::{OrdStatus, SessionState, Side, Unreported};
        assert!(APP_HTML.contains("const STATUS = /*STATUS*/{};"));
        let labels = SessionState::ALL
            .iter()
            .map(|s| s.status().0)
            .chain(Side::ALL.iter().map(|s| s.status().0))
            .chain(OrdStatus::ALL.iter().map(|s| s.status().0))
            .chain(Unreported::ALL.iter().map(|s| s.status().0))
            .chain([
                "BUY", "SELL", "SHORT", "SHRT-EX", "AS-DEF", "OPP", "Logon", "Logout",
            ]);
        // Load smoke outcomes (src/load.rs) are their own states, set by the load engine.
        let smoke = ["Filled", "Rejected"];
        for label in labels.filter(|label| !smoke.contains(label)) {
            for form in [format!("'{label}'"), format!("\"{label}\"")] {
                assert!(!APP_HTML.contains(&form), "app.html names status {form}");
            }
        }
    }

    /// The kit rule (src/ui/kit.rs) on the web: a select of 2-5 short static choices is a
    /// segmented control (`data-seg`), and only such a select may be one.
    #[test]
    fn web_selects_follow_the_control_type_rule() {
        const SHORT: usize = 24;
        // TimeInForce is a dropdown by the rule even with few choices.
        const DROPDOWN: [&str; 2] = ["lt-tif", "ml-tif"];
        for page in [APP_HTML, include_str!("web/tests.html")] {
            for block in page.split("<select").skip(1) {
                let block = &block[..block.find("</select>").unwrap()];
                let tag = &block[..block.find('>').unwrap()];
                let id = tag
                    .split("id=\"")
                    .nth(1)
                    .and_then(|rest| rest.split('"').next())
                    .unwrap_or(tag);
                let labels: Vec<&str> = block
                    .split("<option")
                    .skip(1)
                    .filter_map(|option| option.split_once('>'))
                    .map(|(_, rest)| rest.split("</option>").next().unwrap())
                    .collect();
                let fits = (2..=5).contains(&labels.len())
                    && labels
                        .iter()
                        .all(|label| !label.contains("${") && label.chars().count() <= SHORT);
                let segmented = tag.contains("data-seg");
                if segmented {
                    assert!(fits, "{id} is segmented but has {labels:?}");
                } else {
                    assert!(
                        !fits || DROPDOWN.contains(&id),
                        "{id} has 2-5 short choices {labels:?} and must be segmented"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn web_api_saves_global_groups_and_built_in_presets_carry_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("globals.sqlite3")).unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, true));
        let send = |method: &str, uri: &str, body: &str| {
            app.clone().oneshot(
                HttpRequest::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
        };
        let json = |resp: axum::response::Response| async move {
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };

        for (label, symbols, make_default) in [("UAT", "IBM", false), ("Perf", "SPY,QQQ", true)] {
            let body = serde_json::json!({
                "label": label, "symbols": symbols, "customer": "C1,C2",
                "account": "ACC", "additional_tags": "100=XNYS", "make_default": make_default,
            });
            let resp = send("POST", "/api/load/globals", &body.to_string())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        let bad = send(
            "POST",
            "/api/load/globals",
            r#"{"label":"X","symbols":"","customer":"","account":"","additional_tags":""}"#,
        )
        .await
        .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        let book = json(send("GET", "/api/load/globals", "").await.unwrap()).await;
        assert_eq!(book["default_label"], "Perf");
        assert_eq!(book["groups"].as_array().unwrap().len(), 2);

        let presets = json(send("GET", "/api/load/presets", "").await.unwrap()).await;
        let builtin = &presets[0]["config"]["orders"];
        assert_eq!(builtin["symbols"], "SPY,QQQ");
        assert_eq!(builtin["customer"], "C1,C2");
        assert_eq!(builtin["additional_tags"], "100=XNYS");

        let del = send("DELETE", "/api/load/globals/Perf", "").await.unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        let book = json(send("GET", "/api/load/globals", "").await.unwrap()).await;
        assert_eq!(book["default_label"], "");
        assert_eq!(book["groups"][0]["label"], "UAT");
        engine.shutdown();
    }

    #[tokio::test]
    async fn web_api_enforces_auth_and_drives_live_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web.sqlite3")).unwrap();
        let state = WebState::new(engine.clone(), Some("secret-qa-token".into()), false, false);
        let app = build_router(state);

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
        engine.shutdown();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn web_api_runs_load_benchmark_and_exports_reports() {
        use crate::load::{LoadConfig, ScheduleKind};
        use axum::body::to_bytes;

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_load.sqlite3")).unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let response = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/load/loopback")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
        let pair: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let init = pair["initiator_id"].as_i64().unwrap();
        let acc = pair["acceptor_id"].as_i64().unwrap();
        assert!(!engine.load_status().running);

        let mut cfg = LoadConfig {
            name: "Web API Load Check".into(),
            initiator_profile_ids: vec![init],
            acceptor_profile_ids: vec![acc],
            schedule: ScheduleKind::MaxBurst { count: 120 },
            warmup_secs: 0.0,
            drain_timeout_secs: 3.0,
            ..LoadConfig::default()
        };
        cfg.orders.additional_tags = "58=WEBQA".into();
        cfg.orders.cancel_pct = 0;
        cfg.orders.replace_pct = 0;
        cfg.broker.reject_pct = 0;

        let start = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/load/start")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&cfg).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);

        let mut report_id = None;
        for _ in 0..120 {
            let st_resp = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .uri("/api/load/status")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(st_resp.status(), StatusCode::OK);
            let bytes = to_bytes(st_resp.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if !val["running"].as_bool().unwrap_or(true) {
                assert_eq!(val["acked"], 120);
                assert_eq!(val["full_fills"], 120);
                report_id = val["latest_report"]["id"].as_str().map(str::to_owned);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let report_id = report_id.expect("expected benchmark report id");

        let html_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/load/reports/{report_id}/export?format=html"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(html_resp.status(), StatusCode::OK);
        let html_bytes = to_bytes(html_resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let html = String::from_utf8(html_bytes.to_vec()).unwrap();
        assert!(html.contains("Web API Load Check"));
        assert!(html.contains("<svg"));

        for format in ["raw", "advanced"] {
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .uri(format!(
                            "/api/load/reports/{report_id}/export?format={format}"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{format}");
            let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            if format == "raw" {
                let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(data["report"]["id"], report_id);
                let session = &data["measurements"]["initiators"][0];
                assert_eq!(session["profile_id"], init);
                let bins = session["latency_us"]["ack_service"].as_array().unwrap();
                assert_eq!(
                    bins.iter().map(|bin| bin[1].as_u64().unwrap()).sum::<u64>(),
                    120
                );
            } else {
                let page = std::str::from_utf8(&bytes).unwrap();
                assert!(page.contains("Advanced benchmark report"));
                assert!(page.contains("Slowest seconds"));
                assert!(page.contains(&report_id));
            }
        }

        let csv_resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/load/reports/{report_id}/export?format=csv"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csv_resp.status(), StatusCode::OK);
        engine.shutdown();
    }

    #[tokio::test]
    async fn web_api_rejects_a_bad_load_config_with_the_field_or_the_validation_message() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("bad_load.sqlite3")).unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let pair = engine.create_loopback_pair().unwrap();
        let config = serde_json::to_value(crate::load::LoadConfig {
            initiator_profile_ids: vec![pair.initiator_id],
            acceptor_profile_ids: vec![pair.acceptor_id],
            ..crate::load::LoadConfig::default()
        })
        .unwrap();
        // A smoke test sets its own schedule and order mix, so it checks only the JSON shape.
        for (path, value, message, smoke) in [
            (
                "/sla/max_p99_ack_us",
                serde_json::json!(0.001),
                "sla.max_p99_ack_us",
                true,
            ),
            (
                "/orders/replace_pct",
                serde_json::json!(-5),
                "orders.replace_pct",
                true,
            ),
            (
                "/orders/replace_pct",
                serde_json::json!(150),
                "Replace % and Cancel % must be between 0 and 100.",
                false,
            ),
            (
                "/schedule/count",
                serde_json::json!(0),
                "Order count must be > 0",
                false,
            ),
        ] {
            let mut body = config.clone();
            *body.pointer_mut(path).unwrap() = value;
            for uri in ["/api/load/start", "/api/load/smoke"] {
                if uri.ends_with("smoke") && !smoke {
                    continue;
                }
                let (status, error) = call(&app, "POST", uri, Some(body.clone())).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {path}");
                let text = error["error"].as_str().unwrap();
                assert!(text.contains(message), "{uri} {path}: {text}");
            }
        }
        assert!(!engine.load_status().running);
        engine.shutdown();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // One request after another, as the form sends them.
    async fn web_api_lists_oms_scenarios_and_accepts_the_suite_command_shape() {
        use axum::body::to_bytes;

        async fn call(app: &Router, method: &str, uri: &str, body: String) -> (StatusCode, String) {
            let resp = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_oms.sqlite3")).unwrap();
        let app = build_router(WebState::new(engine, None, false, false));
        let mut ids = Vec::new();
        for (name, role, port) in [("Client", "initiator", 9876), ("Venue", "acceptor", 9877)] {
            let body = format!(
                r#"{{"id":null,"name":"{name}","version":"FIX.4.4","sender":"S{port}","target":"T{port}","role":"{role}","address":"127.0.0.1:{port}","heartbeat":30}}"#
            );
            let (status, text) = call(&app, "POST", "/api/profiles", body).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            let created: serde_json::Value = serde_json::from_str(&text).unwrap();
            ids.push(created["id"].as_i64().unwrap());
        }

        let (status, text) = call(&app, "GET", "/api/tests/oms", String::new()).await;
        assert_eq!(status, StatusCode::OK);
        let oms: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            oms["catalogue"].as_array().unwrap().len(),
            crate::counterparty::oms::Scenario::ALL.len()
        );
        assert_eq!(oms["catalogue"][0]["scenario"], "new_ack");
        assert!(oms["report"].is_null());

        // The same JSON shape that tests.js posts.
        let body = format!(
            r#"{{"op":"suite","client":{},"venue":{},"symbol":"AAPL","side":"1","qty":100,"price":"100.25","extra":"1=ACC","reply_ms":5000,"only":"full_fill"}}"#,
            ids[0], ids[1]
        );
        let (status, text) = call(&app, "POST", "/api/tests", body).await;
        assert!(
            status.is_client_error() && status != StatusCode::UNPROCESSABLE_ENTITY,
            "{status}"
        );
        assert!(
            text.contains("Start the session in Workstation first."),
            "{text}"
        );

        // The form saves its working copy and gets it back, blank levels removed.
        assert_eq!(oms["new_profile"]["suite"]["system"]["normal"], "AAPL");
        assert_eq!(oms["inputs"]["layer"][0]["key"], "instrument");
        let mut profile = oms["new_profile"].clone();
        profile["label"] = "UAT".into();
        profile["suite"]["groups"] =
            serde_json::json!({"cancel": {"account": "ACC-2"}, "race": {"qty": ""}});
        profile["suite"]["scenarios"] = serde_json::json!({"new_ack": {"side": "2"}});
        let (status, text) = call(&app, "POST", "/api/load/globals", profile.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let (_, text) = call(&app, "GET", "/api/tests/oms", String::new()).await;
        let oms: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(oms["default_label"], "UAT");
        let saved = &oms["profiles"][0];
        assert_eq!(saved["symbols"], "AAPL");
        assert_eq!(
            saved["suite"]["groups"],
            serde_json::json!({"cancel": {"account": "ACC-2"}})
        );
        let check = "/api/tests/oms/profile";
        let (status, text) = call(&app, "POST", check, saved.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(
            &serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            saved
        );
        let wrong = saved.to_string().replace("\"qty\"", "\"quantity\"");
        let (status, text) = call(&app, "POST", check, wrong).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(text.contains("quantity"), "{text}");

        // A run takes a saved label or the whole working copy.
        for (profile, error) in [
            (serde_json::json!("UAT"), "Start the session"),
            (saved.clone(), "Start the session"),
            (serde_json::json!("Other"), "There is no test profile"),
        ] {
            let body = serde_json::json!({
                "op": "suite", "client": ids[0], "venue": ids[1], "profile": profile,
                "preflight": true, "only": null,
            });
            let (status, text) = call(&app, "POST", "/api/tests", body.to_string()).await;
            assert!(status.is_client_error() && text.contains(error), "{text}");
        }
    }

    #[tokio::test]
    async fn only_a_web_server_with_a_token_changes_or_runs_the_restart_command() {
        const TOKEN: &str = "secret-qa-token";
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("restart.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let open = build_router(WebState::new(engine.clone(), None, false, true));
        let locked = build_router(WebState::new(
            engine.clone(),
            Some(TOKEN.into()),
            false,
            true,
        ));
        let post = async |app: &Router, uri: &str, body: &serde_json::Value| {
            let request = HttpRequest::builder()
                .method("POST")
                .uri(uri)
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = app.clone().oneshot(request).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await;
            let text = String::from_utf8_lossy(&bytes.unwrap()).into_owned();
            (status, text)
        };
        let group = |label: &str, command: &str, qty: &str| {
            serde_json::json!({"label": label, "symbols": "ACME", "suite": {
                "system": {"restart_command": command}, "all": {"qty": qty, "price": "10.25"}}})
        };
        let refused = |(status, text): (StatusCode, String)| {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
            assert!(text.contains("a web server with an access token"), "{text}");
        };
        let save = "/api/load/globals";
        refused(post(&open, save, &group("UAT", "restart-oms", "100")).await);
        let (status, text) = post(&open, save, &group("UAT", " ", "100")).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        refused(post(&open, save, &group("UAT", "restart-oms", "100")).await);

        let (status, text) = post(&locked, save, &group("UAT", "restart-oms", "100")).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        // Without a token, the other settings still change and the command stays.
        let (status, text) = post(&open, save, &group("UAT", "restart-oms", "200")).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        refused(post(&open, save, &group("UAT", "restart-oms; id", "200")).await);
        refused(post(&open, save, &group("Copy", "restart-oms", "200")).await);
        let book = engine.load_globals().unwrap();
        assert_eq!(book.groups.len(), 1);
        assert_eq!(book.groups[0].restart_command(), "restart-oms");

        // The sessions do not run, so the accepted request stops at the next check.
        for profile in [serde_json::json!("UAT"), group("Mine", "id", "100")] {
            let run = serde_json::json!({"op": "suite", "client": pair.initiator_id,
                "venue": pair.acceptor_id, "profile": profile, "outage": "restart_command"});
            refused(post(&open, "/api/tests", &run).await);
            let (_, text) = post(&locked, "/api/tests", &run).await;
            assert!(text.contains("Start the session"), "{text}");
            let mut own = run.clone();
            own["outage"] = "restart".into();
            let (_, text) = post(&open, "/api/tests", &own).await;
            assert!(text.contains("Start the session"), "{text}");
        }
    }

    async fn json_call(
        app: &Router,
        method: &str,
        uri: &str,
        body: &serde_json::Value,
    ) -> (StatusCode, String) {
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn web_api_previews_session_faults_and_runs_only_the_approved_plan() {
        use json_call as call;

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_faults.sqlite3")).unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let id = engine
            .save_profile(&crate::engine::ProfileInput {
                id: None,
                name: "Fault client".into(),
                version: "FIX.4.4".into(),
                sender: "CLIENT".into(),
                target: "VENUE".into(),
                role: "initiator".into(),
                address: "127.0.0.1:1".into(),
                heartbeat: 30,
                dictionary: crate::engine::DictionaryInput::Keep,
            })
            .unwrap();
        let none = serde_json::Value::Null;
        let (status, text) = call(&app, "GET", "/api/tests/faults", &none).await;
        assert_eq!(status, StatusCode::OK);
        let faults: serde_json::Value = serde_json::from_str(&text).unwrap();
        let catalogue = faults["catalogue"].as_array().unwrap();
        assert_eq!(
            catalogue.len(),
            crate::counterparty::session_faults::Scenario::ALL.len()
        );
        // The fields that faults.js reads.
        for key in [
            "scenario",
            "title",
            "group",
            "client",
            "venue",
            "disruptive",
        ] {
            assert!(!catalogue[0][key].is_null(), "{key}");
        }
        assert!(faults["report"].is_null());

        // The same JSON shape that faults.js posts.
        let mut plan = serde_json::json!({
            "profile": id, "only": "bad_checksum", "disruptive": false, "reply_ms": 200,
            "connect_ms": 1000, "first_seq": 1, "username": "desk", "password": "OPEN-SESAME",
        });
        let (status, text) = call(&app, "POST", "/api/tests/faults/preview", &plan).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!text.contains("OPEN-SESAME"));
        let preview: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(preview["isolated"], true);
        plan["op"] = "session_faults".into();
        plan["target"] = preview["target"].clone();
        plan["only"] = "sequence_gap".into();
        let (status, text) = call(&app, "POST", "/api/tests", &plan).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert!(text.contains("Preview the test again"), "{text}");
        plan["only"] = "bad_checksum".into();
        let (status, text) = call(&app, "POST", "/api/tests", &plan).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        for _ in 0..200 {
            if !engine.counterparty_lab().status().busy {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let (_, text) = call(&app, "GET", "/api/tests/faults", &none).await;
        assert!(!text.contains("OPEN-SESAME"));
        let faults: serde_json::Value = serde_json::from_str(&text).unwrap();
        let result = &faults["report"]["results"][0];
        assert_eq!(faults["report"]["side"], "client");
        assert_eq!(result["outcome"], "Inconclusive", "{text}");
        assert!(result["transcript"].is_array() && result["notes"].is_array());
        engine.shutdown();
    }

    #[tokio::test]
    async fn web_api_persists_order_draft_and_templates_with_handl_inst() {
        use axum::body::to_bytes;

        async fn post_json(app: &Router, uri: &str, body: &'static str) -> serde_json::Value {
            let resp = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let bytes = to_bytes(resp.into_body(), 65536).await.unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_order_draft.sqlite3")).unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));

        let created = post_json(
            &app,
            "/api/profiles",
            r#"{"id":null,"name":"Order QA","version":"FIX.4.4","sender":"QA_BUY","target":"OMS_SELL","role":"initiator","address":"127.0.0.1:9876","heartbeat":30}"#,
        )
        .await;
        let profile_id = created["id"].as_i64().unwrap();

        post_json(
            &app,
            "/api/templates",
            r#"{"name":"Algo VWAP","symbol":"MSFT","side":"1","order_type":"2","quantity":"500","price":"410.25","time_in_force":"0","customer":"DESK1","optional":{"21":"2"},"additional":"58=Algo"}"#,
        )
        .await;

        post_json(
            &app,
            &format!("/api/sessions/{profile_id}/order-draft"),
            r#"{"symbol":"AAPL","side":"2","order_type":"2","quantity":"150","price":"191.00","time_in_force":"3","customer":"DESK2","optional":{"21":"3"},"additional":"58=Care","template_name":"Algo VWAP","keep_open":true}"#,
        )
        .await;

        let snap_resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/snapshot?profile={profile_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(snap_resp.status(), StatusCode::OK);
        let snap_bytes = to_bytes(snap_resp.into_body(), 1024 * 1024).await.unwrap();
        let snap: serde_json::Value = serde_json::from_slice(&snap_bytes).unwrap();
        assert_eq!(snap["templates"][0]["name"], "Algo VWAP");
        assert_eq!(snap["templates"][0]["optional"]["21"], "2");
        assert_eq!(snap["last_order_draft"]["symbol"], "AAPL");
        assert_eq!(snap["last_order_draft"]["optional"]["21"], "3");
        assert_eq!(snap["last_order_draft"]["additional"], "58=Care");
        assert_eq!(snap["last_order_draft"]["template_name"], "Algo VWAP");
        assert_eq!(snap["last_order_draft"]["keep_open"], true);
        engine.shutdown();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn web_api_replace_draft_and_full_replace_with_22_48_and_common_tags() {
        use axum::body::to_bytes;

        async fn call_json(
            app: &Router,
            method: &str,
            uri: &str,
            body: Option<String>,
        ) -> serde_json::Value {
            let req = HttpRequest::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{method} {uri}");
            let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_replace.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        engine.start_session(pair.acceptor_id, false).unwrap();
        engine.start_session(pair.initiator_id, false).unwrap();
        for _ in 0..80 {
            if engine.profiles().unwrap().iter().all(|p| p.active) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(engine.profiles().unwrap().iter().all(|p| p.active));

        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let init = pair.initiator_id;
        call_json(
            &app,
            "POST",
            &format!("/api/sessions/{init}/order"),
            Some(r#"{"kind":"new","symbol":"AAPL","side":"1","order_type":"2","quantity":"100","price":"190.00","time_in_force":"0","customer":"DESK1","optional":{"21":"1","22":"4","48":"US0378331005","1":"ACC1","18":"6","110":"10","528":"A"}}"#.into()),
        )
        .await;

        let mut new_entry_id = None;
        for _ in 0..60 {
            let snap = call_json(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
            if let Some(row) = snap["entries"].as_array().and_then(|arr| {
                arr.iter()
                    .find(|e| e["kind"] == "D" && e["status"] == "Sent")
            }) {
                new_entry_id = row["id"].as_i64();
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let entry_id = new_entry_id.expect("expected sent 35=D entry");

        let draft = call_json(
            &app,
            "GET",
            &format!("/api/sessions/{init}/entries/{entry_id}/replace-draft"),
            None,
        )
        .await;
        assert_eq!(draft["optional"]["21"], "1");
        assert_eq!(draft["optional"]["22"], "4");
        assert_eq!(draft["optional"]["48"], "US0378331005");
        assert_eq!(draft["optional"]["18"], "6");
        assert_eq!(draft["optional"]["528"], "A");

        call_json(
            &app,
            "POST",
            &format!("/api/sessions/{init}/order-action"),
            Some(format!(
                r#"{{"entry_id":{entry_id},"kind":"replace","order_type":"2","quantity":"200","price":"191.50","time_in_force":"0","optional":{{"21":"3","22":"4","48":"US0378331005","1":"ACC1","18":"1","110":"20","111":"50","528":"A"}},"keep_open":true}}"#
            )),
        )
        .await;

        let mut rpl_entry_id = None;
        for _ in 0..60 {
            let snap = call_json(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
            if let Some(row) = snap["entries"].as_array().and_then(|arr| {
                arr.iter()
                    .find(|e| e["kind"] == "G" && e["status"] == "Sent")
            }) {
                rpl_entry_id = row["id"].as_i64();
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let rpl_id = rpl_entry_id.expect("expected sent 35=G entry");
        let insp = call_json(
            &app,
            "GET",
            &format!("/api/sessions/{init}/entries/{rpl_id}"),
            None,
        )
        .await;
        let pipe = insp["pipe_text"].as_str().unwrap();
        for expected in [
            "35=G",
            "21=3",
            "22=4",
            "48=US0378331005",
            "18=1",
            "110=20",
            "111=50",
            "528=A",
            "38=200",
            "44=191.50",
        ] {
            assert!(pipe.contains(expected), "missing {expected} in {pipe}");
        }
        assert_eq!(pipe.matches("|21=").count(), 1, "duplicate tag 21: {pipe}");
        assert_eq!(pipe.matches("|22=").count(), 1, "duplicate tag 22: {pipe}");
        assert_eq!(pipe.matches("|48=").count(), 1, "duplicate tag 48: {pipe}");

        let draft_after = call_json(
            &app,
            "GET",
            &format!("/api/sessions/{init}/entries/{rpl_id}/replace-draft"),
            None,
        )
        .await;
        assert_eq!(draft_after["keep_open"], true);
        engine.shutdown();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn web_api_acceptor_sends_every_execution_action_including_suspend_and_bust() {
        use axum::body::to_bytes;

        async fn call_json(
            app: &Router,
            method: &str,
            uri: &str,
            body: Option<String>,
        ) -> serde_json::Value {
            let req = HttpRequest::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{method} {uri}: {bytes:?}");
            serde_json::from_slice(&bytes).unwrap()
        }

        async fn pipes(app: &Router, profile: i64, kind: &str, status: &str) -> Vec<(i64, String)> {
            let snap = call_json(
                app,
                "GET",
                &format!("/api/snapshot?profile={profile}"),
                None,
            )
            .await;
            let mut out = Vec::new();
            for row in snap["entries"].as_array().unwrap() {
                if row["kind"] == kind && row["status"] == status {
                    let id = row["id"].as_i64().unwrap();
                    let insp = call_json(
                        app,
                        "GET",
                        &format!("/api/sessions/{profile}/entries/{id}"),
                        None,
                    )
                    .await;
                    out.push((id, insp["pipe_text"].as_str().unwrap().to_owned()));
                }
            }
            out
        }

        async fn wait_for(
            app: &Router,
            profile: i64,
            kind: &str,
            status: &str,
            needle: &str,
        ) -> i64 {
            for _ in 0..80 {
                if let Some((id, _)) = pipes(app, profile, kind, status)
                    .await
                    .into_iter()
                    .find(|(_, pipe)| pipe.contains(needle))
                {
                    return id;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("no {kind}/{status} entry with {needle}");
        }

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_execution.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        engine.start_session(pair.acceptor_id, false).unwrap();
        engine.start_session(pair.initiator_id, false).unwrap();
        for _ in 0..80 {
            if engine.profiles().unwrap().iter().all(|p| p.active) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(engine.profiles().unwrap().iter().all(|p| p.active));

        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let (init, acc) = (pair.initiator_id, pair.acceptor_id);
        call_json(
            &app,
            "POST",
            &format!("/api/sessions/{init}/order"),
            Some(r#"{"kind":"new","symbol":"AAPL","side":"1","order_type":"2","quantity":"100","price":"190.00","time_in_force":"0"}"#.into()),
        )
        .await;
        let order = wait_for(&app, acc, "D", "Received", "55=AAPL").await;

        let insp = call_json(
            &app,
            "GET",
            &format!("/api/sessions/{acc}/entries/{order}"),
            None,
        )
        .await;
        let keys: Vec<&str> = insp["execution"]["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["key"].as_str().unwrap())
            .collect();
        for key in [
            "acknowledge",
            "expire",
            "done_for_day",
            "stopped",
            "suspended",
            "restate",
        ] {
            assert!(keys.contains(&key), "missing {key} in {keys:?}");
        }

        let draft = call_json(
            &app,
            "GET",
            &format!("/api/sessions/{acc}/entries/{order}/execution-draft?action=suspended"),
            None,
        )
        .await;
        assert_eq!(draft["label"], "Suspended");
        assert!(
            draft["fields"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["tag"] == 39 && f["value"] == "9")
        );
        call_json(
            &app,
            "POST",
            &format!("/api/sessions/{acc}/execution"),
            Some(format!(r#"{{"entry_id":{order},"action":"suspended","fields":{{"58":"Halted"}},"additional":""}}"#)),
        )
        .await;
        wait_for(&app, init, "8", "Received", "|39=9|").await;

        call_json(
            &app,
            "POST",
            &format!("/api/sessions/{acc}/execution"),
            Some(format!(
                r#"{{"entry_id":{order},"action":"full_fill","fields":{{"31":"190.00"}}}}"#
            )),
        )
        .await;
        let fill = wait_for(&app, acc, "8", "Sent", "|39=2|").await;
        let insp = call_json(
            &app,
            "GET",
            &format!("/api/sessions/{acc}/entries/{fill}"),
            None,
        )
        .await;
        let keys: Vec<&str> = insp["execution"]["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys.len(), 20);
        let recommended: Vec<&str> = insp["execution"]["actions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["recommended"].as_bool() == Some(true))
            .map(|a| a["key"].as_str().unwrap())
            .collect();
        assert_eq!(recommended, ["correct", "bust"]);

        call_json(
            &app,
            "POST",
            &format!("/api/sessions/{acc}/execution"),
            Some(format!(r#"{{"entry_id":{fill},"action":"bust","fields":{{"39":"0","14":"0","151":"100","6":"0"}}}}"#)),
        )
        .await;
        let bust = wait_for(&app, init, "8", "Received", "|150=H|").await;
        let (_, pipe) = pipes(&app, init, "8", "Received")
            .await
            .into_iter()
            .find(|(id, _)| *id == bust)
            .unwrap();
        assert!(pipe.contains("|19="), "bust needs ExecRefID: {pipe}");
        // The peer can have the bust before the sender records it, and only a recorded bust counts.
        wait_for(&app, acc, "8", "Sent", "|150=H|").await;

        let rejected = HttpRequest::builder()
            .method("POST")
            .uri(format!("/api/sessions/{acc}/execution"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{"entry_id":{order},"action":"bust"}}"#
            )))
            .unwrap();
        let resp = app.clone().oneshot(rejected).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        engine.shutdown();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn web_api_raw_fix_validate_and_send_with_delimiters() {
        use axum::body::to_bytes;

        async fn call_raw(
            app: &Router,
            method: &str,
            uri: &str,
            body: Option<String>,
        ) -> (StatusCode, serde_json::Value) {
            let req = HttpRequest::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_raw_fix.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        engine.start_session(pair.acceptor_id, false).unwrap();
        engine.start_session(pair.initiator_id, false).unwrap();
        for _ in 0..80 {
            if engine.profiles().unwrap().iter().all(|p| p.active) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(engine.profiles().unwrap().iter().all(|p| p.active));

        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let init = pair.initiator_id;

        // Invalid raw FIX fails validation and is rejected by /raw/send with 400.
        let (st, val) = call_raw(
            &app,
            "POST",
            &format!("/api/sessions/{init}/raw/validate"),
            Some(r#"{"raw":"35=D|11=BAD1|55=AAPL|54=Z|38=100|40=2"}"#.into()),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(val["can_send"], false);
        assert!(val["error_count"].as_u64().unwrap() >= 2);

        let (st, _) = call_raw(
            &app,
            "POST",
            &format!("/api/sessions/{init}/raw/send"),
            Some(r#"{"raw":"35=D|11=BAD1|55=AAPL|54=Z|38=100|40=2"}"#.into()),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // Valid pipe-delimited raw FIX (default delimiter) with full pasted header/trailer passes & sends.
        let valid_body = r#"{"raw":"8=FIX.4.4|9=120|35=D|49=OLD|56=PEER|34=99|52=20250101-10:00:00.000|11=RAW-WEB-1|21=1|55=TSLA|54=1|38=75|40=2|44=250.50|59=0|10=012|"}"#;
        let (st, val) = call_raw(
            &app,
            "POST",
            &format!("/api/sessions/{init}/raw/validate"),
            Some(valid_body.into()),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(val["can_send"], true);
        assert_eq!(val["msg_type"], "D");

        let (st, _) = call_raw(
            &app,
            "POST",
            &format!("/api/sessions/{init}/raw/send"),
            Some(valid_body.into()),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // Wait for the session worker to commit the first order before queuing the second.
        let mut first_sent = false;
        for _ in 0..60 {
            let (_, snap) =
                call_raw(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
            if snap["entries"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|e| e["kind"] == "D" && e["status"] == "Sent")
            }) {
                first_sent = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(first_sent, "expected first raw 35=D order to be sent");

        // Custom delimiter (`~`) + Fresh 11 also sends cleanly.
        let custom_body = r#"{"raw":"35=D~21=1~55=AMD~54=2~38=40~40=1","delimiter":"custom","custom_delimiter":"~","auto_cl_ord_id":true}"#;
        let (st, resp) = call_raw(
            &app,
            "POST",
            &format!("/api/sessions/{init}/raw/send"),
            Some(custom_body.into()),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "custom send failed: {resp}");

        let mut sent_d = 0usize;
        for _ in 0..60 {
            let (_, snap) =
                call_raw(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
            sent_d = snap["entries"].as_array().map_or(0, |arr| {
                arr.iter()
                    .filter(|e| e["kind"] == "D" && e["status"] == "Sent")
                    .count()
            });
            if sent_d >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(sent_d >= 2, "expected 2 sent raw 35=D orders, got {sent_d}");
        engine.shutdown();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn web_api_multileg_options_and_futures_new_replace_cancel_and_blotter() {
        use axum::body::to_bytes;

        async fn call_api(
            app: &Router,
            method: &str,
            uri: &str,
            body: Option<String>,
        ) -> (StatusCode, serde_json::Value) {
            let req = HttpRequest::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_mleg.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        engine.start_session(pair.acceptor_id, false).unwrap();
        engine.start_session(pair.initiator_id, false).unwrap();
        for _ in 0..80 {
            if engine.profiles().unwrap().iter().all(|p| p.active) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(engine.profiles().unwrap().iter().all(|p| p.active));

        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let init = pair.initiator_id;

        // 1. Send Options MLEG (35=AB)
        let opt_new = serde_json::json!({
            "action": "new",
            "asset_class": "options",
            "symbol": "AAPL",
            "side": "1",
            "quantity": "2",
            "order_type": "2",
            "price": "-1.25",
            "time_in_force": "0",
            "strategy_sub_type": "VERT",
            "rpt_type_req": "1",
            "order_capacity": "A",
            "account": "OPT-ACC",
            "legs": [
                { "kind": "call", "symbol": "AAPL", "maturity": "20270115", "strike": "190", "ratio": "1", "side": "1", "position_effect": "O" },
                { "kind": "call", "symbol": "AAPL", "maturity": "20270115", "strike": "200", "ratio": "1", "side": "2", "position_effect": "O" }
            ]
        });
        let (st, resp) = call_api(
            &app,
            "POST",
            &format!("/api/sessions/{init}/multileg"),
            Some(opt_new.to_string()),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "options new failed: {resp}");

        let mut new_entry_id = None;
        for _ in 0..60 {
            let (_, snap) =
                call_api(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
            if let Some(row) = snap["blotter"]
                .as_array()
                .and_then(|arr| arr.iter().find(|o| o["multileg"] == true))
            {
                assert_eq!(row["mleg_asset"], "options");
                new_entry_id = row["latest_order_entry_id"].as_i64();
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let new_id = new_entry_id.expect("expected Options MLEG in blotter");

        // The blotter row carries the bulk fields; a bulk plan cancels a multileg order on
        // the multileg path and skips it for a bulk Replace.
        let (_, snap) = call_api(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
        let row = snap["blotter"]
            .as_array()
            .and_then(|arr| arr.iter().find(|o| o["multileg"] == true))
            .unwrap();
        assert_eq!(row["eligible"], true);
        for key in [
            "order_id",
            "orig_cl_ord_id",
            "account",
            "tif",
            "ord_status",
            "exec_type",
        ] {
            assert!(row[key].is_string(), "{key}");
        }
        assert!(row["first_time_ms"].as_u64().unwrap() > 0);
        let roots = serde_json::json!([row["root_cl_ord_id"]]);
        let preview_uri = format!("/api/sessions/{init}/bulk/preview");
        let body = serde_json::json!({"action": "cancel", "roots": roots});
        let (st, plan) = call_api(&app, "POST", &preview_uri, Some(body.to_string())).await;
        assert_eq!(st, StatusCode::OK, "{plan}");
        assert_eq!(plan["rows"][0]["action"], "cancel");
        let ticket = serde_json::json!({"price_mode": "amount", "price": "0.05"});
        let body = serde_json::json!({"action": "replace", "roots": roots, "ticket": ticket});
        let (_, plan) = call_api(&app, "POST", &preview_uri, Some(body.to_string())).await;
        assert_eq!(plan["rows"][0]["skip"], "multileg");
        let body = serde_json::json!({"action": "replace", "roots": roots});
        let (st, _) = call_api(&app, "POST", &preview_uri, Some(body.to_string())).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 2. Fetch Replace draft (35=AC) and send Replace
        let (st, mut draft) = call_api(
            &app,
            "GET",
            &format!("/api/sessions/{init}/entries/{new_id}/multileg-draft?action=replace"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(draft["asset_class"], "options");
        assert_eq!(draft["legs"].as_array().unwrap().len(), 2);
        draft["price"] = serde_json::json!("-1.05");
        draft["quantity"] = serde_json::json!("3");
        let (st, resp) = call_api(
            &app,
            "POST",
            &format!("/api/sessions/{init}/multileg"),
            Some(draft.to_string()),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "options replace failed: {resp}");

        let mut replace_entry_id = None;
        for _ in 0..60 {
            let (_, snap) =
                call_api(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
            if let Some(row) = snap["entries"].as_array().and_then(|arr| {
                arr.iter()
                    .find(|e| e["kind"] == "AC" && e["status"] == "Sent")
            }) {
                replace_entry_id = row["id"].as_i64();
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let rpl_id = replace_entry_id.expect("expected sent 35=AC entry");

        // 3. Fetch Cancel draft (35=F) and send Cancel
        let (st, cxl_draft) = call_api(
            &app,
            "GET",
            &format!("/api/sessions/{init}/entries/{rpl_id}/multileg-draft?action=cancel"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(cxl_draft["action"], "cancel");
        let (st, resp) = call_api(
            &app,
            "POST",
            &format!("/api/sessions/{init}/multileg"),
            Some(cxl_draft.to_string()),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "options cancel failed: {resp}");

        // Wait for cancel to commit, then send a Futures MLEG calendar spread (35=AB)
        for _ in 0..60 {
            let (_, snap) =
                call_api(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
            if snap["entries"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|e| e["kind"] == "F" && e["status"] == "Sent")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let fut_new = serde_json::json!({
            "action": "new",
            "asset_class": "futures",
            "symbol": "ES-SPREAD",
            "side": "B",
            "quantity": "5",
            "order_type": "2",
            "price": "-0.50",
            "time_in_force": "0",
            "strategy_sub_type": "SP",
            "ex_destination": "XCME",
            "legs": [
                { "kind": "future", "symbol": "ES", "maturity": "202703", "ratio": "1", "side": "1", "leg_exchange": "XCME" },
                { "kind": "future", "symbol": "ES", "maturity": "202706", "ratio": "1", "side": "2", "leg_exchange": "XCME" }
            ]
        });
        let (st, resp) = call_api(
            &app,
            "POST",
            &format!("/api/sessions/{init}/multileg"),
            Some(fut_new.to_string()),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "futures new failed: {resp}");

        let mut saw_fut_blotter = false;
        for _ in 0..60 {
            let (_, snap) =
                call_api(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
            if snap["blotter"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|o| o["mleg_asset"] == "futures"))
            {
                saw_fut_blotter = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saw_fut_blotter, "expected Futures MLEG row in blotter");
        engine.shutdown();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn web_api_connects_persistent_sessions_runs_smoke_and_repeats_benchmarks() {
        use crate::load::{LoadConfig, ScheduleKind};
        use axum::body::to_bytes;

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_persist.sqlite3")).unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));

        let call = |method: &'static str, uri: String, body: Option<String>| {
            let app = app.clone();
            async move {
                let mut builder = HttpRequest::builder().method(method).uri(&uri);
                if body.is_some() {
                    builder = builder.header(header::CONTENT_TYPE, "application/json");
                }
                let req = builder
                    .body(body.map_or_else(Body::empty, Body::from))
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
                let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                (status, json)
            }
        };

        let (st, pair) = call("POST", "/api/load/loopback".into(), None).await;
        assert_eq!(st, StatusCode::OK);
        let init = pair["initiator_id"].as_i64().unwrap();
        let acc = pair["acceptor_id"].as_i64().unwrap();

        // 1. Connect persistent Load Studio sessions.
        let connect_body = serde_json::json!({
            "initiator_profile_ids": [init],
            "acceptor_profile_ids": [acc],
        })
        .to_string();
        let (st, resp) = call("POST", "/api/load/connect".into(), Some(connect_body)).await;
        assert_eq!(st, StatusCode::OK, "{resp}");

        // Wait for both sessions to report Active.
        let mut both_active = false;
        for _ in 0..80 {
            let (_, status) = call("GET", "/api/load/status".into(), None).await;
            if status["sessions"].as_array().is_some_and(|arr| {
                arr.len() == 2 && arr.iter().all(|s| s["active"].as_bool() == Some(true))
            }) {
                both_active = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(both_active, "expected persistent sessions to reach Active");

        // 2. Run a manual DMA Smoke Test (1 order per unique symbol).
        let mut cfg = LoadConfig {
            name: "Web Smoke & Repeat".into(),
            dma: true,
            initiator_profile_ids: vec![init],
            acceptor_profile_ids: vec![acc],
            schedule: ScheduleKind::MaxBurst { count: 15 },
            warmup_secs: 0.0,
            drain_timeout_secs: 3.0,
            ..LoadConfig::default()
        };
        cfg.orders.symbols = "AAPL,MSFT,NVDA".into();
        cfg.orders.account = "ACCT-WEB".into();
        cfg.orders.customer = "CUST-WEB".into();
        cfg.orders.replace_pct = 0;
        cfg.orders.cancel_pct = 0;

        let (st, resp) = call(
            "POST",
            "/api/load/smoke".into(),
            Some(serde_json::to_string(&cfg).unwrap()),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{resp}");

        let mut smoke = serde_json::Value::Null;
        for _ in 0..120 {
            let (_, status) = call("GET", "/api/load/status".into(), None).await;
            if status["running"].as_bool() == Some(false) && !status["latest_smoke"].is_null() {
                smoke = status["latest_smoke"].clone();
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(smoke["passed"].as_bool(), Some(true), "{smoke}");
        assert_eq!(smoke["orders_sent"].as_u64(), Some(3), "{smoke}");

        // 3. Run two full benchmarks back-to-back on the exact same live sessions.
        for run_idx in 0..2 {
            cfg.name = format!("Repeat Run {run_idx}");
            let (st, resp) = call(
                "POST",
                "/api/load/start".into(),
                Some(serde_json::to_string(&cfg).unwrap()),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "run {run_idx}: {resp}");

            let mut report = serde_json::Value::Null;
            for _ in 0..120 {
                let (_, status) = call("GET", "/api/load/status".into(), None).await;
                if status["running"].as_bool() == Some(false) && !status["latest_report"].is_null()
                {
                    report = status["latest_report"].clone();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(
                report["funnel"]["orders_sent"].as_u64(),
                Some(15),
                "{report}"
            );
            assert_eq!(report["funnel"]["acked"].as_u64(), Some(15), "{report}");
            assert_eq!(report["funnel"]["rejected"].as_u64(), Some(0), "{report}");
        }

        // 4. Disconnect persistent sessions cleanly.
        let (st, _) = call("POST", "/api/load/disconnect".into(), None).await;
        assert_eq!(st, StatusCode::OK);
        let (_, status) = call("GET", "/api/load/status".into(), None).await;
        assert_eq!(
            status["connected_profile_ids"].as_array().map(Vec::len),
            Some(0)
        );
        engine.shutdown();
    }

    /// Calls the API; a reply that is not JSON comes back as a JSON string.
    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = HttpRequest::builder().method(method).uri(uri);
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let req = req
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20)
            .await
            .unwrap();
        let text = || serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned());
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or_else(|_| text()),
        )
    }

    #[tokio::test]
    async fn web_api_saves_a_dictionary_larger_than_the_usual_request_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("dictionary.sqlite3")).unwrap();
        let app = build_router(WebState::new(engine.clone(), None, true, false));
        // The dictionary of a venue can be larger than the 2 MiB that the server takes by default.
        let xml = format!(
            "{}<!--{}-->",
            crate::dialect::tests::VENUE,
            "\"\n".repeat(1_500_000)
        );
        let input = |id: Option<i64>, dictionary: serde_json::Value| {
            serde_json::json!({
                "id": id, "name": "Venue", "version": "FIX.4.4", "sender": "A", "target": "B",
                "role": "initiator", "address": "127.0.0.1:9876", "heartbeat": 30,
                "dictionary": dictionary,
            })
        };
        let file = serde_json::json!({"kind": "quickfix", "name": "venue.xml", "xml": xml});
        let (status, reply) = call(&app, "POST", "/api/profiles", Some(input(None, file))).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let id = reply["id"].as_i64().unwrap();
        assert_eq!(profile(&app, id).await["dictionary"], "venue.xml");
        assert_eq!(profile(&app, id).await["standard_orders"], false);

        let keep = serde_json::json!({"kind": "keep"});
        post_ok(&app, "/api/profiles", Some(input(Some(id), keep))).await;
        assert_eq!(profile(&app, id).await["dictionary"], "venue.xml");

        let bad = serde_json::json!({"kind": "quickfix", "name": "venue.xml", "xml": "<fix>"});
        let (status, reply) = call(&app, "POST", "/api/profiles", Some(input(Some(id), bad))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
        assert_eq!(profile(&app, id).await["dictionary"], "venue.xml");

        let standard = serde_json::json!({"kind": "standard"});
        post_ok(&app, "/api/profiles", Some(input(Some(id), standard))).await;
        assert!(profile(&app, id).await["dictionary"].is_null());
        assert_eq!(profile(&app, id).await["standard_orders"], true);
        engine.shutdown();
    }

    async fn post_ok(app: &Router, uri: &str, body: Option<serde_json::Value>) {
        let (status, reply) = call(app, "POST", uri, body).await;
        assert_eq!(status, StatusCode::OK, "POST {uri}: {reply}");
    }

    async fn profile(app: &Router, id: i64) -> serde_json::Value {
        let (_, snap) = call(app, "GET", "/api/snapshot", None).await;
        snap["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .unwrap()
            .clone()
    }

    async fn wait_profile(
        app: &Router,
        id: i64,
        what: &str,
        check: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let p = profile(app, id).await;
            if check(&p) {
                return p;
            }
            assert!(Instant::now() < deadline, "{what}: {p}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The id and pipe text of each `kind` entry with `status` (Sent or Received), oldest first.
    async fn messages(app: &Router, id: i64, kind: &str, status: &str) -> Vec<(i64, String)> {
        let (_, snap) = call(app, "GET", &format!("/api/snapshot?profile={id}"), None).await;
        let mut out = Vec::new();
        for row in snap["entries"].as_array().unwrap() {
            if row["kind"] == kind && row["status"] == status {
                let entry = row["id"].as_i64().unwrap();
                let uri = format!("/api/sessions/{id}/entries/{entry}");
                let (_, insp) = call(app, "GET", &uri, None).await;
                out.push((entry, insp["pipe_text"].as_str().unwrap().to_owned()));
            }
        }
        out.sort_unstable();
        out
    }

    /// Waits for a `kind` entry newer than `after` whose pipe text contains `needle`.
    async fn wait_message(
        app: &Router,
        id: i64,
        kind: &str,
        status: &str,
        after: i64,
        needle: &str,
    ) -> (i64, String) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let found = messages(app, id, kind, status).await;
            if let Some(hit) = found
                .iter()
                .find(|(entry, pipe)| *entry > after && pipe.contains(needle))
            {
                return hit.clone();
            }
            assert!(
                Instant::now() < deadline,
                "no {kind}/{status} after {after} with {needle}: {found:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Starts the acceptor, then at once the initiator, and waits until both are active.
    async fn start_pair(app: &Router, acc: i64, init: i64, init_body: Option<serde_json::Value>) {
        post_ok(app, &format!("/api/sessions/{acc}/start"), None).await;
        post_ok(app, &format!("/api/sessions/{init}/start"), init_body).await;
        for id in [init, acc] {
            wait_profile(app, id, "not active", |p| p["active"] == true).await;
        }
    }

    async fn stop(app: &Router, id: i64) {
        post_ok(app, &format!("/api/sessions/{id}/stop"), None).await;
        wait_profile(app, id, "still running", |p| p["running"] == false).await;
    }

    #[tokio::test]
    async fn invalid_order_tags_return_an_error_and_do_not_reach_the_peer() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("tags.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let (acc, init) = (pair.acceptor_id, pair.initiator_id);
        start_pair(&app, acc, init, None).await;
        let uri = format!("/api/sessions/{init}/order");
        let order = |additional: &str| {
            Some(serde_json::json!({
                "kind": "new", "symbol": "AAPL", "side": "1", "order_type": "2",
                "quantity": "100", "price": "10.00", "additional": additional,
            }))
        };
        for bad in ["foo", "35=Z", "55=XX", "9001=a;;", "0=1", "abc=def"] {
            let (status, reply) = call(&app, "POST", &uri, order(bad)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {reply}");
            assert!(
                reply["error"]
                    .as_str()
                    .unwrap()
                    .contains("Additional FIX tags")
            );
        }
        post_ok(&app, &uri, order("9001=ok")).await;
        wait_message(&app, acc, "D", "Received", 0, "|9001=ok|").await;
        assert_eq!(messages(&app, acc, "D", "Received").await.len(), 1);
        engine.shutdown();
    }

    /// A Stop never leaves an acceptor unable to arm automation, and Stop still disarms it.
    #[tokio::test]
    async fn web_acceptor_automation_arms_after_a_stop_and_answers_orders() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_automation.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let (acc, init) = (pair.acceptor_id, pair.initiator_id);
        let (_, snap) = call(&app, "GET", "/api/snapshot", None).await;
        let preset = snap["automation_presets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "Instant Full Fill")
            .unwrap()["settings"]
            .clone();
        let automation = format!("/api/sessions/{acc}/automation");

        // The acceptor has run once: Listen, then Stop.
        post_ok(&app, &format!("/api/sessions/{acc}/start"), None).await;
        stop(&app, acc).await;
        post_ok(&app, &automation, Some(preset.clone())).await;
        for _ in 0..3 {
            assert_eq!(profile(&app, acc).await["automation"]["enabled"], true);
        }

        start_pair(&app, acc, init, None).await;
        let order = serde_json::json!({"kind": "new", "symbol": "AAPL", "side": "1",
            "order_type": "2", "quantity": "100", "price": "190.00", "time_in_force": "0"});
        post_ok(&app, &format!("/api/sessions/{init}/order"), Some(order)).await;
        let (_, fill) = wait_message(&app, init, "8", "Received", 0, "|39=2|").await;
        assert!(fill.contains("|14=100|"), "{fill}");

        // Stop disarms automation; arming again after an automated run works.
        stop(&app, acc).await;
        assert_eq!(profile(&app, acc).await["automation"]["enabled"], false);
        post_ok(&app, &automation, Some(preset)).await;
        assert_eq!(profile(&app, acc).await["automation"]["enabled"], true);
        engine.shutdown();
    }

    /// Sequences, Reset, and Arm 141=Y set the next Logon; TestRequest and Heartbeat reach
    /// the peer; Clear History keeps the numbers; Force Drop closes the link with no Logout.
    #[tokio::test]
    async fn web_session_controls_set_the_next_logon_and_probe_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_controls.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let (acc, init) = (pair.acceptor_id, pair.initiator_id);
        let session = |action: &str| format!("/api/sessions/{init}/{action}");
        let numbers = |p: &serde_json::Value| (p["next_sender"].clone(), p["next_target"].clone());

        let seq = serde_json::json!({"outbound": 40, "inbound": 15});
        post_ok(&app, &session("sequences"), Some(seq.clone())).await;
        assert_eq!(numbers(&profile(&app, init).await), (40.into(), 15.into()));
        post_ok(&app, &session("reset-local"), None).await;
        assert_eq!(numbers(&profile(&app, init).await), (1.into(), 1.into()));

        // The acceptor takes a reset Logon only when it is armed too.
        for id in [init, acc] {
            post_ok(&app, &format!("/api/sessions/{id}/arm-reset"), None).await;
        }
        assert_eq!(profile(&app, init).await["reset_state"], "armed");
        start_pair(&app, acc, init, None).await;
        let (_, logon) = wait_message(&app, init, "A", "Sent", 0, "|34=1|").await;
        assert!(logon.contains("|141=Y|"), "{logon}");
        assert_eq!(profile(&app, init).await["reset_state"], "none");
        let (status, _) = call(&app, "POST", &session("sequences"), Some(seq)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        post_ok(&app, &session("test-request"), None).await;
        let (_, request) = wait_message(&app, acc, "1", "Received", 0, "|112=").await;
        let id = request
            .split("|112=")
            .nth(1)
            .unwrap()
            .split('|')
            .next()
            .unwrap();
        wait_message(&app, init, "0", "Received", 0, &format!("|112={id}|")).await;
        let heartbeats = messages(&app, acc, "0", "Received").await;
        let last = heartbeats.last().map_or(0, |(entry, _)| *entry);
        post_ok(&app, &session("heartbeat"), None).await;
        let (_, beat) = wait_message(&app, acc, "0", "Received", last, "|35=0|").await;
        assert!(!beat.contains("|112="), "{beat}");
        // The peer can have the Heartbeat before the sender records it.
        wait_profile(&app, init, "Heartbeat not recorded", |p| {
            p["next_sender"] == 4
        })
        .await;

        // The peer can receive the heartbeat before the sender publishes its new sequence.
        let sent = wait_profile(&app, init, "heartbeat not committed", |p| {
            p["next_sender"] == 4
        })
        .await;
        let kept = numbers(&sent);
        post_ok(&app, &session("clear-history"), None).await;
        let (_, snap) = call(&app, "GET", &format!("/api/snapshot?profile={init}"), None).await;
        assert_eq!(snap["entries"].as_array().unwrap().len(), 0, "{snap}");
        assert_eq!(numbers(&profile(&app, init).await), kept);

        post_ok(&app, &session("force-stop"), None).await;
        wait_profile(&app, init, "still running", |p| p["running"] == false).await;
        wait_profile(&app, acc, "not listening", |p| {
            p["running"] == true && p["active"] == false
        })
        .await;
        assert_eq!(messages(&app, acc, "5", "Received").await, []);
        engine.shutdown();
    }

    /// Match Peer lets an initiator take the peer's Logon number once; Auto-Match lets an
    /// acceptor take a Logon below the number it expects, on every connect.
    #[tokio::test]
    async fn web_match_peer_and_auto_match_adopt_the_peer_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_match.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let (acc, init) = (pair.acceptor_id, pair.initiator_id);
        let expect_inbound = |id: i64, inbound: u64| {
            let uri = format!("/api/sessions/{id}/sequences");
            let app = app.clone();
            async move {
                let outbound = profile(&app, id).await["next_sender"].clone();
                let body = serde_json::json!({"outbound": outbound, "inbound": inbound});
                post_ok(&app, &uri, Some(body)).await;
            }
        };
        let matched = || async {
            let sender = profile(&app, acc).await["next_sender"].clone();
            let target = profile(&app, init).await["next_target"].clone();
            (sender, target)
        };

        // The initiator expects 30; the acceptor sends its Logon with 1.
        expect_inbound(init, 30).await;
        let once = serde_json::json!({"auto_match_once": true});
        start_pair(&app, acc, init, Some(once)).await;
        let (sender, target) = matched().await;
        assert_eq!(sender, target);
        assert_eq!(profile(&app, init).await["auto_match"], false);
        stop(&app, init).await;
        stop(&app, acc).await;

        // The acceptor expects 80; the initiator sends its Logon with a lower number.
        expect_inbound(acc, 80).await;
        post_ok(
            &app,
            &format!("/api/sessions/{acc}/auto-match"),
            Some(serde_json::json!({"enabled": true})),
        )
        .await;
        assert_eq!(profile(&app, acc).await["auto_match"], true);
        start_pair(&app, acc, init, None).await;
        let (sender, target) = (
            profile(&app, init).await["next_sender"].as_u64().unwrap(),
            profile(&app, acc).await["next_target"].as_u64().unwrap(),
        );
        assert_eq!(sender, target);
        assert!(target < 80, "{target}");
        engine.shutdown();
    }

    /// The acceptor's Ack, Part, Fill, and Rej buttons send the reports, and no report
    /// lowers the CumQty (14) of an order: an Ack after a partial fill keeps it.
    #[tokio::test]
    async fn web_acceptor_quick_actions_never_lower_cum_qty() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web_quick.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let app = build_router(WebState::new(engine.clone(), None, false, false));
        let (acc, init) = (pair.acceptor_id, pair.initiator_id);
        start_pair(&app, acc, init, None).await;
        let execute = format!("/api/sessions/{acc}/execute");
        let order = |symbol: &str| {
            serde_json::json!({"kind": "new", "symbol": symbol, "side": "1",
                "order_type": "2", "quantity": "100", "price": "190.00", "time_in_force": "0"})
        };

        post_ok(
            &app,
            &format!("/api/sessions/{init}/order"),
            Some(order("AAPL")),
        )
        .await;
        let (aapl, _) = wait_message(&app, acc, "D", "Received", 0, "|55=AAPL|").await;
        let actions = [
            ("ack", None, ["|39=0|", "|14=0|", "|151=100|"]),
            ("partial", Some("30"), ["|39=1|", "|14=30|", "|151=70|"]),
            ("ack", None, ["|150=0|", "|14=30|", "|151=70|"]),
            ("fill", None, ["|39=2|", "|14=100|", "|151=0|"]),
        ];
        // A successful response must let the next action use the previous fill immediately.
        for (action, quantity, _) in actions {
            let body = serde_json::json!({"entry_id": aapl, "action": action,
                "quantity": quantity, "price": "190.00"});
            post_ok(&app, &execute, Some(body)).await;
        }
        let mut last = 0;
        for (action, _, expected) in actions {
            let (entry, pipe) = wait_message(&app, init, "8", "Received", last, "|35=8|").await;
            for needle in expected {
                assert!(pipe.contains(needle), "{action}: no {needle} in {pipe}");
            }
            last = entry;
        }

        post_ok(
            &app,
            &format!("/api/sessions/{init}/order"),
            Some(order("MSFT")),
        )
        .await;
        let (msft, _) = wait_message(&app, acc, "D", "Received", 0, "|55=MSFT|").await;
        let body = serde_json::json!({"entry_id": msft, "action": "reject", "text": "No"});
        post_ok(&app, &execute, Some(body)).await;
        let (_, pipe) = wait_message(&app, init, "8", "Received", last, "|39=8|").await;
        assert!(
            pipe.contains("|55=MSFT|") && pipe.contains("|14=0|"),
            "{pipe}"
        );
        engine.shutdown();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn web_api_raw_fix_fresh_17_placeholders_and_negative_execution_skip_validation() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web-qa-flex.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let (acc, init) = (pair.acceptor_id, pair.initiator_id);
        let app = build_router(WebState::new(engine.clone(), None, false, false));
        start_pair(&app, acc, init, None).await;

        post_ok(
            &app,
            &format!("/api/sessions/{init}/order"),
            Some(serde_json::json!({
                "kind": "new", "symbol": "AAPL", "side": "1",
                "order_type": "2", "quantity": "100", "price": "190.00", "time_in_force": "0"
            })),
        )
        .await;
        let (order_id, _) = wait_message(&app, acc, "D", "Received", 0, "|55=AAPL|").await;

        // Inspection includes a ready-to-edit reply_pipe_text with {{EXEC_ID}}.
        let (st, raw_insp) = json_call(
            &app,
            "GET",
            &format!("/api/sessions/{acc}/entries/{order_id}"),
            &serde_json::Value::Null,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{raw_insp}");
        let insp: serde_json::Value = serde_json::from_str(&raw_insp).unwrap();
        assert!(
            insp["reply_pipe_text"]
                .as_str()
                .unwrap()
                .contains("|17={{EXEC_ID}}|")
        );

        // Negative execution via /execution with skip_validation: overfill + custom 17 + custom 150.
        post_ok(
            &app,
            &format!("/api/sessions/{acc}/execution"),
            Some(serde_json::json!({
                "entry_id": order_id,
                "action": "full_fill",
                "skip_validation": true,
                "fields": {
                    "32": "150",
                    "31": "190.00",
                    "14": "150",
                    "151": "5",
                    "6": "190.00",
                    "17": "NEG-EX-1",
                    "150": "0"
                }
            })),
        )
        .await;
        let (e1, pipe1) = wait_message(&app, init, "8", "Received", 0, "|17=NEG-EX-1|").await;
        assert!(
            pipe1.contains("|14=150|") && pipe1.contains("|151=5|") && pipe1.contains("|150=0|")
        );

        // Raw FIX with auto_exec_id (Fresh 17) + custom auto_tags + {{SEQ}} sends unique ExecIDs.
        let raw_body = serde_json::json!({
            "raw": "35=8|37=ORD-1|11=RAW-O1|150=0|39=0|55=AAPL|54=1|38=100|151=100|14=0|6=0|58=RUN-{{SEQ}}",
            "delimiter": "pipe",
            "auto_exec_id": true,
            "auto_tags": "9001"
        });
        post_ok(
            &app,
            &format!("/api/sessions/{acc}/raw/send"),
            Some(raw_body.clone()),
        )
        .await;
        let (e2, pipe2) = wait_message(&app, init, "8", "Received", e1, "|11=RAW-O1|").await;
        post_ok(
            &app,
            &format!("/api/sessions/{acc}/raw/send"),
            Some(raw_body),
        )
        .await;
        let (_, pipe3) = wait_message(&app, init, "8", "Received", e2, "|11=RAW-O1|").await;

        let tag_val = |pipe: &str, tag: &str| {
            pipe.split('|')
                .find_map(|p| p.strip_prefix(&format!("{tag}=")))
                .unwrap()
                .to_owned()
        };
        assert_ne!(tag_val(&pipe2, "17"), tag_val(&pipe3, "17"));
        assert_ne!(tag_val(&pipe2, "9001"), tag_val(&pipe3, "9001"));
        assert_ne!(tag_val(&pipe2, "58"), tag_val(&pipe3, "58"));

        engine.shutdown();
    }

    #[tokio::test]
    async fn tests_fuzz_endpoints_expose_catalogue_preview_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(&dir.path().join("web-fuzz.sqlite3")).unwrap();
        let pair = engine.create_loopback_pair().unwrap();
        let profile = pair.initiator_id;
        let app = build_router(WebState::new(engine.clone(), None, false, true));

        let (st, meta_raw) =
            json_call(&app, "GET", "/api/tests/fuzz", &serde_json::Value::Null).await;
        assert_eq!(st, StatusCode::OK, "{meta_raw}");
        let meta: serde_json::Value = serde_json::from_str(&meta_raw).unwrap();
        assert_eq!(meta["categories"].as_array().unwrap().len(), 7);
        assert_eq!(meta["presets"].as_array().unwrap().len(), 4);
        assert_eq!(meta["strategies"].as_array().unwrap().len(), 4);

        let (st, prev_raw) = json_call(
            &app,
            "POST",
            "/api/tests/fuzz/preview",
            &serde_json::json!({
                "profile": profile,
                "preset": "aggressive_fuzz",
                "random_count": 25,
                "seed": 123_456,
                "custom_tags": "9001",
                "custom_values": "BAD_VAL"
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{prev_raw}");
        let prev: serde_json::Value = serde_json::from_str(&prev_raw).unwrap();
        assert_eq!(prev["seed"].as_u64(), Some(123_456));
        assert!(prev["total_cases"].as_u64().unwrap() >= 200);
        assert!(prev["disruptive_cases"].as_u64().unwrap() > 0);
        assert_ne!(prev["sample_cases"].as_array().unwrap().len(), 0);

        let (st, one_raw) = json_call(
            &app,
            "POST",
            "/api/tests/fuzz/preview",
            &serde_json::json!({
                "profile": profile,
                "preset": "aggressive_fuzz",
                "random_count": 25,
                "seed": 123_456,
                "replay_case": 5
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{one_raw}");
        let one: serde_json::Value = serde_json::from_str(&one_raw).unwrap();
        assert_eq!(one["total_cases"].as_u64(), Some(1));
        engine.shutdown();
    }
}
