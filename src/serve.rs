//! Remote HTTP/TLS MCP server for MemPalace.
//!
//! Ported from the HTTP transport security surface in upstream
//! `mempalace/mcp_server/http.py` and the turnkey wrapper in
//! `mempalace/cli/cmd_serve.py` at MemPalace/mempalace develop v3.13.0.
//! `/mcp` reuses the full Rust MCP JSON-RPC dispatcher, while `/mcp/light`
//! reuses the lightweight three-tool implementation added for upstream parity.
//!
//! `/logstream/stream` emits durable coordination events after an optional
//! cursor and then tails live appends, with SSE keep-alives. `/sync/*` exposes
//! the RFC 004 pull-based anti-entropy surface for peer replicas.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;
use tower_service::Service;

use crate::config::MempalaceConfig;
use crate::events::EventFilter;
use crate::mcp_server::McpServer;

#[allow(dead_code)]
#[path = "bin/mempalace_light_mcp.rs"]
mod light_mcp_impl;

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 8765;
const TOKEN_ENV: &str = "MEMPALACE_MCP_HTTP_TOKEN";
const TOKEN_FILE_ENV: &str = "MEMPALACE_MCP_HTTP_TOKEN_FILE";
const TLS_CERT_ENV: &str = "MEMPALACE_MCP_TLS_CERT";
const TLS_KEY_ENV: &str = "MEMPALACE_MCP_TLS_KEY";
const SSE_HEARTBEAT_SECONDS: u64 = 15;
const HTTP_MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const SSE_MAX_CLIENTS_DEFAULT: usize = 8;
const SSE_MAX_CLIENTS_ENV: &str = "MEMPALACE_SSE_MAX_CLIENTS";
const EXTRA_ALLOWED_HOSTS_ENV: &str = "MEMPALACE_MCP_EXTRA_ALLOWED_HOSTS";

/// Configuration for the remote HTTP/TLS MCP server.
#[derive(Clone)]
pub struct ServeConfig {
    pub mempalace: MempalaceConfig,
    pub host: String,
    pub port: u16,
    /// Explicit bearer token. Prefer `MEMPALACE_MCP_HTTP_TOKEN` or the token
    /// file in production so the secret is not visible in process argv.
    pub token: Option<String>,
    pub read_only: bool,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Generate/reuse a development self-signed certificate under the
    /// MemPalace config directory. Never use this as a production identity
    /// without pinning/distributing the certificate to clients.
    pub tls_self_signed: bool,
    pub ui: bool,
}

impl ServeConfig {
    pub fn new(mempalace: MempalaceConfig) -> Self {
        Self {
            mempalace,
            host: DEFAULT_HOST.to_string(),
            port: DEFAULT_PORT,
            token: None,
            read_only: false,
            tls_cert: None,
            tls_key: None,
            tls_self_signed: false,
            ui: false,
        }
    }

    pub fn with_bind(mut self, host: impl Into<String>, port: u16) -> Self {
        self.host = host.into();
        self.port = port;
        self
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn with_ui(mut self, ui: bool) -> Self {
        self.ui = ui;
        self
    }
}

/// Running server handle used by tests and by the foreground CLI entrypoint.
pub struct ServeHandle {
    pub addr: SocketAddr,
    pub scheme: &'static str,
    pub token: String,
    pub read_only: bool,
    task: tokio::task::JoinHandle<Result<()>>,
    shutdown_notify: Arc<Notify>,
}

impl ServeHandle {
    pub async fn shutdown(self) {
        self.shutdown_notify.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_secs(3), self.task).await;
    }

    pub async fn wait(self) -> Result<()> {
        match self.task.await {
            Ok(result) => result,
            Err(err) => Err(err.into()),
        }
    }
}

pub(crate) struct ServeState {
    pub(crate) full_mcp: Arc<McpServer>,
    light_mcp: Arc<light_mcp_impl::LightMcpServer>,
    pub(crate) token: Arc<String>,
    pub(crate) read_only: bool,
    started: Instant,
    pub(crate) tls: bool,
    ui: bool,
    sse_clients: Arc<AtomicUsize>,
    sse_max_clients: usize,
    enforce_host_pin: bool,
    allowed_hosts: HashSet<String>,
}

struct SseClientPermit {
    clients: Arc<AtomicUsize>,
}

impl Drop for SseClientPermit {
    fn drop(&mut self) {
        self.clients.fetch_sub(1, Ordering::SeqCst);
    }
}

fn try_acquire_sse_client(state: &ServeState) -> Option<SseClientPermit> {
    loop {
        let current = state.sse_clients.load(Ordering::SeqCst);
        if current >= state.sse_max_clients {
            return None;
        }
        if state
            .sse_clients
            .compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Some(SseClientPermit {
                clients: Arc::clone(&state.sse_clients),
            });
        }
    }
}

fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    crate::secret_file::write_private_file(path, contents)
}

fn generated_token_path(config: &MempalaceConfig) -> PathBuf {
    config.config_dir.join("serve").join("token")
}

fn load_or_create_token(config: &MempalaceConfig) -> Result<String> {
    let env_token = std::env::var(TOKEN_ENV)
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty());
    let file = std::env::var(TOKEN_FILE_ENV)
        .ok()
        .map(|file| file.trim().to_string())
        .filter(|file| !file.is_empty());
    if env_token.is_some() && file.is_some() {
        anyhow::bail!("{TOKEN_ENV} and {TOKEN_FILE_ENV} are mutually exclusive; unset one of them");
    }
    if let Some(token) = env_token {
        return Ok(token);
    }
    if let Some(file) = file {
        return crate::secret_file::read_token(&PathBuf::from(file));
    }
    crate::secret_file::load_or_create_hex_token(&generated_token_path(config))
}

fn resolve_token(config: &ServeConfig) -> Result<String> {
    if let Some(token) = config
        .token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        return Ok(token.to_string());
    }
    load_or_create_token(&config.mempalace)
}

fn tls_paths(config: &ServeConfig) -> Result<Option<(PathBuf, PathBuf)>> {
    if config.tls_self_signed {
        return Ok(Some(generate_or_load_self_signed(&config.mempalace)?));
    }
    let cert = config
        .tls_cert
        .clone()
        .or_else(|| std::env::var(TLS_CERT_ENV).ok().map(PathBuf::from));
    let key = config
        .tls_key
        .clone()
        .or_else(|| std::env::var(TLS_KEY_ENV).ok().map(PathBuf::from));
    match (cert, key) {
        (Some(cert), Some(key)) => {
            if !cert.is_file() {
                anyhow::bail!("--tls-cert file not found: {}", cert.display());
            }
            if !key.is_file() {
                anyhow::bail!("--tls-key file not found: {}", key.display());
            }
            Ok(Some((cert, key)))
        }
        (None, None) => Ok(None),
        _ => anyhow::bail!("TLS requires both --tls-cert and --tls-key"),
    }
}

fn generate_or_load_self_signed(config: &MempalaceConfig) -> Result<(PathBuf, PathBuf)> {
    let dir = config.config_dir.join("serve").join("tls");
    let cert_path = dir.join("dev-cert.pem");
    let key_path = dir.join("dev-key.pem");
    if cert_path.is_file() && key_path.is_file() {
        return Ok((cert_path, key_path));
    }
    std::fs::create_dir_all(&dir)?;
    let subject_alt_names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(subject_alt_names)
            .map_err(|err| anyhow!("generate development self-signed TLS certificate: {err}"))?;
    write_private_file(&cert_path, &cert.pem())?;
    write_private_file(&key_path, &signing_key.serialize_pem())?;
    Ok((cert_path, key_path))
}

fn rustls_server_config(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|err| anyhow!("read TLS certificate {}: {err}", cert.display()))?
        .collect::<std::result::Result<_, _>>()
        .map_err(|err| anyhow!("parse TLS certificate {}: {err}", cert.display()))?;
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|err| anyhow!("read TLS private key {}: {err}", key.display()))?;
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let mut server_config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("configure safe TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("invalid TLS certificate/private key pair")?;
    server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(server_config))
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    )
}

fn allowed_host_values(bind_host: &str, port: u16) -> HashSet<String> {
    let mut names: HashSet<String> = ["127.0.0.1", "localhost", "::1", "[::1]"]
        .into_iter()
        .map(str::to_string)
        .collect();
    if !bind_host.trim().is_empty() {
        names.insert(bind_host.trim().to_ascii_lowercase());
    }
    let mut values = HashSet::new();
    for name in names {
        values.insert(name.clone());
        values.insert(format!("{name}:{port}"));
        if name == "::1" {
            values.insert(format!("[::1]:{port}"));
        }
    }
    if let Ok(extra) = std::env::var(EXTRA_ALLOWED_HOSTS_ENV) {
        for raw in extra.split(',').map(str::trim).filter(|v| !v.is_empty()) {
            let entry = raw.to_ascii_lowercase();
            values.insert(entry.clone());
            if !entry.contains(':') {
                values.insert(format!("{entry}:{port}"));
            }
        }
    }
    values
}

fn origin_allowed(origin: &str) -> bool {
    reqwest::Url::parse(origin.trim().trim_end_matches('/'))
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1"))
}

pub(crate) fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(json!({"error":"forbidden"})),
    )
        .into_response()
}

/// Host/Origin policy ported from upstream `mcp_server/http.py`. Host pinning
/// is enforced only for loopback binds; network-exposed binds are explicitly
/// the operator's/proxy's responsibility. Browser Origins, when present, must
/// be loopback regardless of bind because bearer tokens can otherwise be
/// abused by a cross-site page in some local client configurations.
pub(crate) fn request_rejected(state: &ServeState, headers: &HeaderMap) -> bool {
    if state.enforce_host_pin {
        let host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !state.allowed_hosts.contains(&host) {
            return true;
        }
    }
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        return !origin_allowed(origin);
    }
    false
}

pub(crate) fn constant_time_token_eq(left: &str, right: &str) -> bool {
    let left_hash = Sha256::digest(left.as_bytes());
    let right_hash = Sha256::digest(right.as_bytes());
    left_hash
        .iter()
        .zip(right_hash.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

pub(crate) fn authorized(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|presented| constant_time_token_eq(presented, token))
}

pub(crate) fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(json!({"error":"unauthorized"})),
    )
        .into_response()
}

fn json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
        .unwrap_or(false)
}

fn unsupported_media_type() -> Response {
    (
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        axum::Json(json!({"error":"POST MCP endpoints require application/json"})),
    )
        .into_response()
}

fn read_only_refusal(id: Value, tool_name: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32000,
            "message": format!("read-only mode refuses mutating tool '{tool_name}'"),
            "data": {
                "refusal": "read_only",
                "tool": tool_name
            }
        }
    })
}

fn read_only_tool_refused(tool_name: &str) -> bool {
    crate::tool_capabilities::read_only_refused(tool_name)
}

fn read_only_intercept(body: &str, light: bool, read_only: bool) -> Option<Value> {
    if !read_only {
        return None;
    }
    let request: Value = serde_json::from_str(body).ok()?;
    if request.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    let tool_name = request
        .get("params")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)?;
    let refused = if light {
        tool_name != "palace_query"
    } else {
        read_only_tool_refused(tool_name)
    };
    refused.then(|| read_only_refusal(request.get("id").cloned().unwrap_or(Value::Null), tool_name))
}

async fn healthz(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    if request_rejected(&state, &headers) {
        return forbidden();
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "ok\n",
    )
        .into_response()
}

async fn statusz(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    if request_rejected(&state, &headers) {
        return forbidden();
    }
    if !authorized(&headers, &state.token) {
        return unauthorized();
    }
    let mut endpoints = vec![
        "/mcp",
        "/mcp/light",
        "/healthz",
        "/statusz",
        "/logstream/stream",
    ];
    if state.ui {
        endpoints.extend(["/ui/", "/api/overview", "/api/search", "/api/drawers"]);
    }
    axum::Json(json!({
        "ok": true,
        "server": "mempalace-rs",
        "version": env!("CARGO_PKG_VERSION"),
        "read_only": state.read_only,
        "tls": state.tls,
        "ui": state.ui,
        "uptime_seconds": state.started.elapsed().as_secs(),
        "endpoints": endpoints,
    }))
    .into_response()
}

fn json_rpc_response(body: Option<String>) -> Response {
    match body {
        Some(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        None => (StatusCode::ACCEPTED, Body::empty()).into_response(),
    }
}

async fn mcp_endpoint(
    State(state): State<Arc<ServeState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if request_rejected(&state, &headers) {
        return forbidden();
    }
    if !authorized(&headers, &state.token) {
        return unauthorized();
    }
    if !json_content_type(&headers) {
        return unsupported_media_type();
    }
    if let Some(refusal) = read_only_intercept(&body, false, state.read_only) {
        return json_rpc_response(Some(refusal.to_string()));
    }
    json_rpc_response(state.full_mcp.process_json_rpc_line(&body).await)
}

async fn light_mcp_endpoint(
    State(state): State<Arc<ServeState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if request_rejected(&state, &headers) {
        return forbidden();
    }
    if !authorized(&headers, &state.token) {
        return unauthorized();
    }
    if !json_content_type(&headers) {
        return unsupported_media_type();
    }
    if let Some(refusal) = read_only_intercept(&body, true, state.read_only) {
        return json_rpc_response(Some(refusal.to_string()));
    }
    let response = state.light_mcp.handle_line(&body).await;
    json_rpc_response(response.map(|value| value.to_string()))
}

fn sync_rejected_or_unauthorized(state: &ServeState, headers: &HeaderMap) -> Option<Response> {
    if request_rejected(state, headers) {
        return Some(forbidden());
    }
    if !authorized(headers, &state.token) {
        return Some(unauthorized());
    }
    None
}

async fn sync_version_vector(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    if let Some(response) = sync_rejected_or_unauthorized(&state, &headers) {
        return response;
    }
    let ls = state.full_mcp.logstream();
    let version_vector = match ls.version_vector() {
        Ok(vector) => vector,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error": err.to_string()})),
            )
                .into_response()
        }
    };
    let profile = state.full_mcp.node_profile();
    let profiles = state
        .full_mcp
        .mesh_estate()
        .profiles_snapshot(ls.replica_id(), &profile);
    axum::Json(json!({
        "replica_id": ls.replica_id(),
        "version_vector": version_vector,
        "profile": profile,
        "profiles": profiles,
    }))
    .into_response()
}

async fn sync_ops(
    State(state): State<Arc<ServeState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(response) = sync_rejected_or_unauthorized(&state, &headers) {
        return response;
    }
    let origin = query.get("origin").cloned().unwrap_or_default();
    let after = match query
        .get("after")
        .map(String::as_str)
        .unwrap_or("0")
        .parse::<i64>()
    {
        Ok(value) => value,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "after must be an integer"})),
            )
                .into_response()
        }
    };
    let limit = match query
        .get("limit")
        .map(String::as_str)
        .unwrap_or("500")
        .parse::<usize>()
    {
        Ok(value) => value,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "limit must be an integer"})),
            )
                .into_response()
        }
    };
    match state.full_mcp.logstream().list_ops(&origin, after, limit) {
        Ok(events) => {
            let count = events.len();
            axum::Json(json!({
                "origin": origin,
                "events": events,
                "count": count,
            }))
            .into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

async fn sync_artifact(
    State(state): State<Arc<ServeState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(response) = sync_rejected_or_unauthorized(&state, &headers) {
        return response;
    }
    let artifact_id = query.get("id").cloned().unwrap_or_default();
    match state.full_mcp.logstream().get_artifact(&artifact_id) {
        Ok(Some(artifact)) => axum::Json(json!({"artifact": artifact})).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("artifact {artifact_id:?} not found")})),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

async fn sync_peers(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    if let Some(response) = sync_rejected_or_unauthorized(&state, &headers) {
        return response;
    }
    match state.full_mcp.mempalace_mesh_peers().await {
        Ok(payload) => axum::Json(payload).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

struct LogstreamSseState {
    ls: crate::events::Logstream,
    filter: EventFilter,
    cursor: Option<String>,
    pending: std::collections::VecDeque<Value>,
    done: bool,
    _permit: SseClientPermit,
}

fn sse_filter(query: &HashMap<String, String>) -> EventFilter {
    EventFilter {
        stream: query.get("stream").cloned(),
        room: query.get("room").cloned(),
        topic: query.get("topic").cloned(),
        event_type: query.get("type").cloned(),
        to_agent: query.get("to_agent").cloned(),
        from_agent: query.get("from_agent").cloned(),
        correlation_id: query.get("correlation_id").cloned(),
        status: query.get("status").cloned(),
        order: Some("asc".into()),
        ..Default::default()
    }
}

async fn logstream_stream(
    State(state): State<Arc<ServeState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if request_rejected(&state, &headers) {
        return forbidden();
    }
    if !authorized(&headers, &state.token) {
        return unauthorized();
    }
    let ls = state.full_mcp.logstream();
    let filter = sse_filter(&query);
    let explicit_cursor = query.get("since_event_id").cloned().or_else(|| {
        headers
            .get("last-event-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    });
    let mut cursor = match explicit_cursor {
        Some(cursor) => Some(cursor),
        None => match ls.latest_event_id() {
            Ok(cursor) => cursor,
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({"error": err.to_string()})),
                )
                    .into_response()
            }
        },
    };
    let validation_filter = EventFilter {
        since_event_id: cursor.clone(),
        ..filter.clone()
    };
    if let Err(err) = ls.list_events(&validation_filter, 1) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": err.to_string()})),
        )
            .into_response();
    }
    let Some(permit) = try_acquire_sse_client(&state) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "5")],
            Body::empty(),
        )
            .into_response();
    };
    let stream_state = LogstreamSseState {
        ls,
        filter,
        cursor: cursor.take(),
        pending: std::collections::VecDeque::new(),
        done: false,
        _permit: permit,
    };
    let stream = futures::stream::unfold(stream_state, |mut stream_state| async move {
        loop {
            if stream_state.done {
                return None;
            }
            if let Some(event) = stream_state.pending.pop_front() {
                let event_id = event
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .replace(['\r', '\n'], " ");
                stream_state.cursor = Some(event_id.clone());
                let frame = Event::default()
                    .id(event_id)
                    .event("logstream")
                    .data(event.to_string());
                return Some((Ok::<Event, Infallible>(frame), stream_state));
            }
            let filter = EventFilter {
                since_event_id: stream_state.cursor.clone(),
                ..stream_state.filter.clone()
            };
            match stream_state
                .ls
                .wait_events(SSE_HEARTBEAT_SECONDS * 1000, &filter, 500)
                .await
            {
                Ok(result) => {
                    if let Some(events) = result.get("events").and_then(Value::as_array) {
                        stream_state.pending.extend(events.iter().cloned());
                    }
                    // A timeout just loops; axum's SSE keep-alive owns `: ping`.
                }
                Err(err) => {
                    stream_state.done = true;
                    let frame = Event::default()
                        .event("logstream-error")
                        .data(json!({"error": err.to_string()}).to_string());
                    return Some((Ok::<Event, Infallible>(frame), stream_state));
                }
            }
        }
    });
    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(SSE_HEARTBEAT_SECONDS))
                .text("ping"),
        )
        .into_response()
}

async fn mcp_method_not_allowed(
    State(state): State<Arc<ServeState>>,
    headers: HeaderMap,
) -> Response {
    if request_rejected(&state, &headers) {
        return forbidden();
    }
    if !authorized(&headers, &state.token) {
        return unauthorized();
    }
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        Body::empty(),
    )
        .into_response()
}

fn build_router(state: Arc<ServeState>) -> Router {
    let router = Router::new()
        .route("/healthz", get(healthz))
        .route("/statusz", get(statusz))
        .route(
            "/mcp",
            post(mcp_endpoint)
                .get(mcp_method_not_allowed)
                .delete(mcp_method_not_allowed),
        )
        .route(
            "/mcp/light",
            post(light_mcp_endpoint)
                .get(mcp_method_not_allowed)
                .delete(mcp_method_not_allowed),
        )
        .route("/logstream/stream", get(logstream_stream))
        .route("/sync/version_vector", get(sync_version_vector))
        .route("/sync/ops", get(sync_ops))
        .route("/sync/artifact", get(sync_artifact))
        .route("/sync/peers", get(sync_peers));
    let router = if state.ui {
        crate::webui::add_routes(router)
    } else {
        router
    };
    router
        .layer(DefaultBodyLimit::max(HTTP_MAX_REQUEST_BYTES))
        .with_state(state)
}

async fn serve_hyper_connection<S>(stream: S, tower_service: Router)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let stream = TokioIo::new(stream);
    let hyper_service = hyper::service::service_fn(move |request: Request<Incoming>| {
        tower_service.clone().call(request)
    });
    if let Err(err) = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
        .serve_connection_with_upgrades(stream, hyper_service)
        .await
    {
        tracing::debug!("HTTP connection closed: {}", err);
    }
}

async fn accept_loop(
    listener: TcpListener,
    app: Router,
    tls_acceptor: Option<TlsAcceptor>,
    shutdown: Arc<Notify>,
) -> Result<()> {
    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!("HTTP accept failed: {}", err);
                        continue;
                    }
                };
                let tower_service = app.clone();
                let tls_acceptor = tls_acceptor.clone();
                tokio::spawn(async move {
                    if let Some(acceptor) = tls_acceptor {
                        match acceptor.accept(stream).await {
                            Ok(tls_stream) => serve_hyper_connection(tls_stream, tower_service).await,
                            Err(err) => tracing::debug!("TLS handshake from {} failed: {}", peer, err),
                        }
                    } else {
                        serve_hyper_connection(stream, tower_service).await;
                    }
                });
            }
        }
    }
    Ok(())
}

/// Start the remote MCP server. Port 0 is supported for tests; the resolved
/// loopback/port is returned in the handle.
pub async fn start_serve(config: ServeConfig) -> Result<ServeHandle> {
    let full_mcp = Arc::new(McpServer::new(config.mempalace.clone()).await?);
    start_serve_with_mcp(config, full_mcp).await
}

/// Start the remote MCP server with an already-constructed full MCP backend.
///
/// This is public but hidden for integration tests, which need the lightweight
/// `McpServer::new_test` constructor to avoid downloading an embedding model.
#[doc(hidden)]
pub async fn start_serve_with_mcp(
    config: ServeConfig,
    full_mcp: Arc<McpServer>,
) -> Result<ServeHandle> {
    let token = resolve_token(&config)?;
    let tls = tls_paths(&config)?;
    let tls_acceptor = if let Some((cert, key)) = tls.as_ref() {
        Some(TlsAcceptor::from(rustls_server_config(cert, key)?))
    } else {
        None
    };

    let bind = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&bind)
        .await
        .with_context(|| format!("bind MemPalace MCP HTTP server to {bind}"))?;
    let addr = listener.local_addr()?;

    let light_mcp = Arc::new(light_mcp_impl::LightMcpServer::new(
        config.mempalace.clone(),
        config.read_only,
    )?);
    let state = Arc::new(ServeState {
        full_mcp,
        light_mcp,
        token: Arc::new(token.clone()),
        read_only: config.read_only,
        started: Instant::now(),
        tls: tls_acceptor.is_some(),
        ui: config.ui,
        sse_clients: Arc::new(AtomicUsize::new(0)),
        sse_max_clients: std::env::var(SSE_MAX_CLIENTS_ENV)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(SSE_MAX_CLIENTS_DEFAULT),
        enforce_host_pin: is_loopback_host(&config.host),
        allowed_hosts: allowed_host_values(&config.host, addr.port()),
    });
    let app = build_router(state.clone());
    let shutdown_notify = Arc::new(Notify::new());

    // RFC 004 pull loop: the HTTP transport is the hub that converges
    // peers.json replicas. CLI/stdin processes read the estate through the
    // shared in-process handle; cross-process estate publishing remains a
    // documented later parity piece.
    if !crate::mesh_sync::load_peers(&config.mempalace.palace_dir())
        .unwrap_or_default()
        .is_empty()
    {
        let sync_ls = state.full_mcp.logstream();
        let sync_estate = state.full_mcp.mesh_estate();
        let sync_palace = config.mempalace.palace_dir();
        let sync_shutdown = Arc::clone(&shutdown_notify);
        tokio::spawn(async move {
            let interval = std::env::var("MEMPALACE_SYNC_INTERVAL")
                .ok()
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|seconds| *seconds > 0.0)
                .unwrap_or(15.0);
            loop {
                match crate::mesh_sync::sync_all(&sync_ls, &sync_palace).await {
                    Ok(results) => {
                        for stats in &results {
                            sync_estate.record_peer_sync(stats);
                        }
                    }
                    Err(err) => tracing::warn!("mesh sync round failed: {}", err),
                }
                tokio::select! {
                    _ = sync_shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs_f64(interval)) => {}
                }
            }
        });
    }

    let scheme = if tls_acceptor.is_some() {
        "https"
    } else {
        "http"
    };
    let task = tokio::spawn(accept_loop(
        listener,
        app,
        tls_acceptor,
        Arc::clone(&shutdown_notify),
    ));
    Ok(ServeHandle {
        addr,
        scheme,
        token,
        read_only: config.read_only,
        task,
        shutdown_notify,
    })
}

/// Run the remote MCP server in the foreground. Tokens are never printed;
/// local clients read the generated token file or use their configured secret.
pub async fn run_serve(config: ServeConfig) -> Result<()> {
    let ui_enabled = config.ui;
    let handle = start_serve(config).await?;
    println!(
        "MemPalace MCP server listening on {}://{}:{}/mcp{}",
        handle.scheme,
        handle.addr.ip(),
        handle.addr.port(),
        if handle.read_only { " (read-only)" } else { "" }
    );
    println!("  token: configured bearer token (value intentionally not printed)");
    println!(
        "  GET {}://{}:{}/healthz is unauthenticated liveness",
        handle.scheme,
        handle.addr.ip(),
        handle.addr.port()
    );
    if ui_enabled {
        println!(
            "  palace explorer: {}://{}:{}/ui/ (login at /ui/login with the bearer token)",
            handle.scheme,
            handle.addr.ip(),
            handle.addr.port()
        );
    }
    handle.wait().await
}
