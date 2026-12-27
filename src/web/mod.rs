//! Authenticated HTTPS control plane and live view.

pub mod auth;

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Form;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path as AxumPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::stream;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, watch};
use tower::ServiceExt;
use tower_http::services::ServeFile;
use tracing::{info, warn};

use crate::config::Config;
use crate::persist::{Job, PersistManager, Recording};
use crate::ring::{RingBuffer, RingStats};
use crate::v4l2::{CaptureCounters, VideoInfo, now_ms};
use crate::web::auth::{
    Auth, SESSION_COOKIE, clear_csrf_cookie, clear_session_cookie, cookie_value, csrf_cookie,
    login_delay, session_cookie,
};

const MAX_CONNECTIONS: usize = 512;
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);

const LOGIN_HTML: &str = include_str!("../../static/login.html");
const DASHBOARD_HTML: &str = include_str!("../../static/index.html");
const STYLE_CSS: &str = include_str!("../../static/style.css");
const APP_JS: &str = include_str!("../../static/app.js");

pub struct AppState {
    pub config: Arc<Config>,
    pub ring: Arc<RingBuffer>,
    pub live_tx: watch::Sender<Option<Bytes>>,
    pub persist: Arc<PersistManager>,
    pub auth: Arc<Auth>,
    pub video_info: VideoInfo,
    pub audio_info: Option<crate::audio::AudioInfo>,
    pub capture_counters: Arc<CaptureCounters>,
    pub audio_errors: Arc<AtomicU64>,
    pub started_at_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct VideoStatus {
    pub device: String,
    pub driver: String,
    pub card: String,
    pub fourcc: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub jpeg_source: &'static str,
    pub frames: u64,
    pub errors: u64,
    pub last_frame_ts_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageStatus {
    pub container: String,
    pub video_encoder: String,
    pub audio_encoder: String,
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub server_time_ms: i64,
    pub started_at_ms: i64,
    pub ring: RingStats,
    pub video: VideoStatus,
    pub audio: Option<crate::audio::AudioInfo>,
    pub audio_errors: u64,
    pub jobs: Vec<Job>,
    pub recordings: Vec<Recording>,
    pub username: String,
    pub storage: StorageStatus,
    pub retention_secs: u64,
}

#[derive(Debug, Deserialize)]
pub struct PersistRequest {
    pub duration_secs: Option<u64>,
    pub label: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RetentionRequest {
    pub retention_secs: u64,
}

#[derive(Debug, Deserialize)]
pub struct RingUpdateRequest {
    pub duration_secs: u64,
    pub max_bytes: usize,
}

#[derive(Debug, Deserialize)]
pub struct LoginForm {
    pub username: String,
    pub password: String,
}

pub fn router(state: Arc<AppState>) -> Router {
    let protected = Router::new()
        .route("/", get(dashboard))
        .route("/logout", post(logout))
        .route("/api/status", get(status))
        .route("/api/stream.mjpeg", get(stream_mjpeg))
        .route("/api/persist", post(persist_now))
        .route("/api/ring", post(update_ring))
        .route("/api/retention", post(update_retention))
        .route("/api/recordings", delete(delete_all_recordings))
        .route(
            "/api/recordings/{name}",
            get(download_recording).delete(delete_recording),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    Router::new()
        .route("/login", get(login_page).post(login_post))
        // Static assets are public so the unauthenticated login page is styled too.
        // They contain no secrets; all sensitive data lives behind require_auth.
        .route("/static/style.css", get(style_css))
        .route("/static/app.js", get(app_js))
        .merge(protected)
        .fallback(not_found)
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

async fn security_headers(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        "strict-transport-security",
        HeaderValue::from_static("max-age=31536000; includeSubDomains"),
    );
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'",
        ),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    resp
}

fn peer_ip(req: &Request<Body>) -> std::net::IpAddr {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]))
}

fn unauthorized(req: &Request<Body>) -> Response {
    if req.uri().path().starts_with("/api/") {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "authentication required" })),
        )
            .into_response()
    } else {
        Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(header::LOCATION, "/login")
            .body(Body::empty())
            .unwrap()
    }
}

async fn require_auth(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let Some(token) = cookie_value(req.headers(), SESSION_COOKIE) else {
        return unauthorized(&req);
    };
    let Some(session) = state.auth.verify_session(&token) else {
        return unauthorized(&req);
    };
    if !is_safe_method(req.method()) && !state.auth.is_valid_mutation(req.headers(), &session) {
        warn!(ip = %peer_ip(&req), "rejected request failing CSRF/origin check");
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "CSRF validation failed" })),
        )
            .into_response();
    }
    let mut req = req;
    req.extensions_mut().insert(session);
    next.run(req).await
}

fn is_safe_method(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

async fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": "not found" })),
    )
        .into_response()
}

async fn login_page() -> Html<String> {
    Html(LOGIN_HTML.replace("__LOGIN_ERROR__", ""))
}

async fn login_post(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let ip = peer.ip();
    if !auth::valid_origin(&headers) {
        return login_failure("Cross-origin login rejected.");
    }
    if state.auth.rate_limited(ip) {
        return login_failure("Too many failed attempts. Try again in a minute.");
    }
    if state
        .auth
        .verify_credentials(&form.username, &form.password)
    {
        state.auth.clear_failures(ip);
        let (token, session) = state.auth.create_session();
        let ttl = state.auth.ttl_secs();
        info!(user = %form.username, ip = %ip, "authenticated session created");
        return Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(header::LOCATION, "/")
            .header(header::SET_COOKIE, session_cookie(&token, ttl))
            .header(header::SET_COOKIE, csrf_cookie(&session.csrf, ttl))
            .body(Body::empty())
            .unwrap();
    }
    login_delay().await;
    state.auth.record_failure(ip);
    warn!(ip = %ip, "failed login attempt");
    login_failure("Invalid username or password.")
}

fn login_failure(message: &str) -> Response {
    let html = LOGIN_HTML.replace("__LOGIN_ERROR__", &escape_html(message));
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )
        .body(Body::from(html))
        .unwrap()
}

async fn logout(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    if let Some(token) = cookie_value(req.headers(), SESSION_COOKIE) {
        state.auth.revoke(&token);
    }
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, "/login")
        .header(header::SET_COOKIE, clear_session_cookie())
        .header(header::SET_COOKIE, clear_csrf_cookie())
        .body(Body::empty())
        .unwrap()
}

async fn dashboard(req: Request<Body>) -> Html<String> {
    let csrf = req
        .extensions()
        .get::<auth::Session>()
        .map(|s| s.csrf.as_str())
        .unwrap_or("");
    Html(DASHBOARD_HTML.replace("__CSRF_TOKEN__", csrf))
}

async fn style_css() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/css; charset=utf-8"),
        )],
        STYLE_CSS,
    )
        .into_response()
}

async fn app_js() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/javascript; charset=utf-8"),
        )],
        APP_JS,
    )
        .into_response()
}

async fn status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    let (jobs, recordings) = state.persist.status().await;
    let video = VideoStatus {
        device: state.video_info.device.clone(),
        driver: state.video_info.driver.clone(),
        card: state.video_info.card.clone(),
        fourcc: state.video_info.fourcc.clone(),
        width: state.video_info.width,
        height: state.video_info.height,
        fps: state.video_info.fps,
        jpeg_source: state.video_info.jpeg_source,
        frames: state.capture_counters.frames.load(Ordering::Relaxed),
        errors: state.capture_counters.errors.load(Ordering::Relaxed),
        last_frame_ts_ms: state
            .capture_counters
            .last_frame_ts_ms
            .load(Ordering::Relaxed),
    };
    Json(StatusResponse {
        server_time_ms: now_ms(),
        started_at_ms: state.started_at_ms,
        ring: state.ring.stats(),
        video,
        audio: state.audio_info.clone(),
        audio_errors: state.audio_errors.load(Ordering::Relaxed),
        jobs,
        recordings,
        username: state.config.web.username.clone(),
        storage: StorageStatus {
            container: state.config.storage.container.clone(),
            video_encoder: state.config.storage.video_encoder.clone(),
            audio_encoder: state.config.storage.audio_encoder.clone(),
        },
        retention_secs: state.persist.retention_secs(),
    })
}

async fn stream_mjpeg(State(state): State<Arc<AppState>>) -> Response {
    let rx = state.live_tx.subscribe();
    let mut interval = tokio::time::interval(Duration::from_millis(66));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let s = stream::unfold(
        (rx, None::<Bytes>, interval, 0u32),
        |(mut rx, last, mut interval, idle_ticks)| async move {
            let mut idle_ticks = idle_ticks;
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let current = rx.borrow_and_update().clone();
                        if let Some(frame) = current.filter(|f| last.as_ref() != Some(f)) {
                            let mut chunk = Vec::with_capacity(frame.len() + 96);
                            chunk.extend_from_slice(
                                b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ",
                            );
                            chunk.extend_from_slice(frame.len().to_string().as_bytes());
                            chunk.extend_from_slice(b"\r\n\r\n");
                            chunk.extend_from_slice(&frame);
                            chunk.extend_from_slice(b"\r\n");
                            return Some((
                                Ok::<Bytes, Infallible>(Bytes::from(chunk)),
                                (rx, Some(frame), interval, 0),
                            ));
                        }
                        idle_ticks += 1;
                        if idle_ticks >= 30 {
                            return Some((
                                Ok(Bytes::from_static(
                                    b"--frame\r\nContent-Type: text/plain\r\n\r\nkeepalive\r\n",
                                )),
                                (rx, last, interval, 0),
                            ));
                        }
                    }
                    changed = rx.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                        // Consume the notification; otherwise rx.changed() would spin
                        // whenever frames arrive faster than the 66 ms pacing interval.
                        let _ = rx.borrow_and_update();
                    }
                }
            }
        },
    );
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/x-mixed-replace; boundary=frame"),
        )
        .header("x-accel-buffering", HeaderValue::from_static("no"))
        .body(Body::from_stream(s))
        .unwrap()
}

async fn persist_now(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PersistRequest>,
) -> Response {
    match state.persist.request(req.duration_secs, req.label).await {
        Ok(job) => (StatusCode::ACCEPTED, Json(job)).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("{:#}", e) })),
        )
            .into_response(),
    }
}

async fn update_ring(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RingUpdateRequest>,
) -> Response {
    if !(1..=3600).contains(&req.duration_secs) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "duration_secs must be 1..=3600" })),
        )
            .into_response();
    }
    if !(1024 * 1024..=4 * 1024 * 1024 * 1024).contains(&req.max_bytes) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "max_bytes must be 1 MiB..=4 GiB" })),
        )
            .into_response();
    }
    state
        .ring
        .set_limits(req.duration_secs * 1000, req.max_bytes);
    (StatusCode::OK, Json(state.ring.stats())).into_response()
}

async fn download_recording(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
    req: Request<Body>,
) -> Response {
    let path = match state.persist.recording_path(&name).await {
        Ok(p) => p,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    match ServeFile::new(path).oneshot(req).await {
        Ok(resp) => resp.map(Body::new),
        Err(e) => {
            warn!("failed to serve recording: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn delete_recording(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    match state.persist.delete_recording(&name).await {
        Ok(()) => (StatusCode::NO_CONTENT, Body::empty()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("{:#}", e) })),
        )
            .into_response(),
    }
}

async fn delete_all_recordings(State(state): State<Arc<AppState>>) -> Response {
    match state.persist.delete_all_recordings().await {
        Ok(deleted) => (
            StatusCode::OK,
            Json(serde_json::json!({ "deleted": deleted })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("{:#}", e) })),
        )
            .into_response(),
    }
}

async fn update_retention(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RetentionRequest>,
) -> Response {
    match state.persist.update_retention(req.retention_secs).await {
        Ok(pruned) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "retention_secs": state.persist.retention_secs(),
                "pruned": pruned,
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("{:#}", e) })),
        )
            .into_response(),
    }
}

/// Hyper service that injects the peer address into each request for rate limiting/auth logs.
#[derive(Clone)]
struct ConnService {
    router: Router,
    peer: SocketAddr,
}

impl hyper::service::Service<http::Request<hyper::body::Incoming>> for ConnService {
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn call(&self, mut req: http::Request<hyper::body::Incoming>) -> Self::Future {
        req.extensions_mut().insert(ConnectInfo(self.peer));
        let router = self.router.clone();
        Box::pin(async move {
            let req = req.map(Body::new);
            Ok(match router.oneshot(req).await {
                Ok(resp) => resp,
                Err(never) => match never {},
            })
        })
    }
}

/// Builds a strict TLS 1.2+ server configuration from PEM files.
pub fn load_tls_config(cert_path: &Path, key_path: &Path) -> Result<rustls::ServerConfig> {
    use rustls::crypto::ring;
    use std::fs::File;
    use std::io::BufReader;

    let cert_file = File::open(cert_path)
        .with_context(|| format!("opening TLS certificate {}", cert_path.display()))?;
    let mut cert_reader = BufReader::new(cert_file);
    let certs = rustls_pemfile::certs(&mut cert_reader)
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("parsing TLS certificate PEM")?;
    if certs.is_empty() {
        anyhow::bail!("no certificates found in {}", cert_path.display());
    }
    let key_file = File::open(key_path)
        .with_context(|| format!("opening TLS private key {}", key_path.display()))?;
    let mut key_reader = BufReader::new(key_file);
    let key = rustls_pemfile::private_key(&mut key_reader)
        .context("parsing TLS private key PEM")?
        .context("no private key found")?;

    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .context("configuring TLS versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("invalid certificate/key pair")?;
    Ok(config)
}

/// Accepts HTTPS connections until `shutdown` fires, then drains active connections briefly.
pub async fn serve_tls(
    state: Arc<AppState>,
    tls_config: rustls::ServerConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let bind = state.config.web.bind.clone();
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .with_context(|| format!("binding HTTPS listener on {bind}"))?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_config));
    let router = router(state);
    let conn_shutdown = watch::channel(false).0;
    let conn_slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut tasks = tokio::task::JoinSet::new();
    info!(bind = %bind, "HTTPS server listening");

    loop {
        tokio::select! {
            res = listener.accept() => {
                let (stream, peer): (TcpStream, SocketAddr) = res?;
                // Reap finished connections without ever blocking the accept loop on live ones
                // (e.g. long-lived MJPEG streams).
                while let Some(res) = tasks.try_join_next() {
                    if let Err(e) = res {
                        tracing::warn!("connection task panicked: {e}");
                    }
                }
                // Bound concurrent connections without waiting for an existing one to end.
                let Ok(permit) = Arc::clone(&conn_slots).try_acquire_owned() else {
                    tracing::warn!(%peer, "connection limit reached; rejecting connection");
                    continue;
                };
                let acceptor = acceptor.clone();
                let router = router.clone();
                let mut shutdown_rx = conn_shutdown.subscribe();
                tasks.spawn(async move {
                    let _permit = permit;
                    let _ = handle_connection(stream, peer, acceptor, router, &mut shutdown_rx).await;
                });
            }
            _ = shutdown.changed() => {
                info!("shutdown requested; stopping HTTPS listener");
                break;
            }
        }
    }
    let _ = conn_shutdown.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    acceptor: tokio_rustls::TlsAcceptor,
    router: Router,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let tls = match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
        Ok(Ok(tls)) => tls,
        Ok(Err(e)) => {
            tracing::debug!(%peer, "TLS handshake failed: {e}");
            return Ok(());
        }
        Err(_) => {
            tracing::debug!(%peer, "TLS handshake timed out");
            return Ok(());
        }
    };
    let io = hyper_util::rt::TokioIo::new(tls);
    let conn = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .serve_connection(io, ConnService { router, peer });
    let mut conn = std::pin::pin!(conn);
    tokio::select! {
        res = &mut conn => {
            if let Err(e) = res {
                tracing::debug!(%peer, "HTTP connection error: {e}");
            }
        }
        _ = shutdown.changed() => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_escaping() {
        assert_eq!(
            escape_html("<a href=\"x\">&'"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
    }

    #[test]
    fn login_and_dashboard_templates_have_no_leftover_placeholders() {
        assert!(LOGIN_HTML.contains("__LOGIN_ERROR__"));
        assert!(DASHBOARD_HTML.contains("__CSRF_TOKEN__"));
        assert!(APP_JS.contains("X-CSRF-Token"));
    }
}
