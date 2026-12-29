//! Authenticated localhost HTTP job queue for the MemPalace daemon.
//!
//! This module is the Rust port of the queue/listener surface in upstream
//! `mempalace/daemon.py` at MemPalace/mempalace develop v3.13.0. It keeps the
//! upstream semantics that matter to clients: jobs are durable SQLite rows,
//! POST /jobs is idempotent for a live dedupe key, queued work is claimed in
//! priority then FIFO order, payloads are omitted from list/get responses
//! unless explicitly requested, and every endpoint requires the per-palace
//! bearer token.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use axum::extract::DefaultBodyLimit;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

pub const DAEMON_HOST: &str = "127.0.0.1";
pub const TERMINAL_JOB_STATES: [&str; 3] = ["succeeded", "failed", "cancelled"];
const MAX_ATTEMPTS: i64 = 3;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const DEFAULT_LOCK_DEFER_BACKOFF: Duration = Duration::from_secs(60);

/// A queued daemon job, modeled on upstream `mempalace.daemon.QueueStore`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DaemonJob {
    pub id: String,
    pub kind: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
    #[serde(default)]
    pub priority: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedupe_key: Option<String>,
    #[serde(default)]
    pub attempts: i64,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn random_job_id() -> String {
    // Upstream uses uuid4().hex for durable queue ids.
    let bytes: [u8; 16] = rand::random();
    hex::encode(bytes)
}

fn token_file(state_dir: &Path) -> PathBuf {
    state_dir.join("token")
}

fn endpoint_file(state_dir: &Path) -> PathBuf {
    state_dir.join("endpoint.json")
}

fn queue_db_file(state_dir: &Path) -> PathBuf {
    state_dir.join("queue.sqlite3")
}

fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    crate::secret_file::write_private_file(path, contents)
}

/// Create or read the stable bearer token for a palace daemon.
pub fn ensure_daemon_token(state_dir: &Path) -> Result<String> {
    crate::secret_file::load_or_create_hex_token(&token_file(state_dir))
}

/// Read a previously published daemon token.
pub fn read_daemon_token(state_dir: &Path) -> Result<String> {
    crate::secret_file::read_token(&token_file(state_dir))
}

/// Endpoint metadata published by a running daemon listener.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DaemonEndpoint {
    pub host: String,
    pub port: u16,
    pub pid: u32,
    pub palace_path: String,
    pub started_at: String,
}

impl DaemonEndpoint {
    pub fn url(&self, path: &str) -> String {
        format!("http://{}:{}{}", self.host, self.port, path)
    }
}

pub fn daemon_endpoint_path(state_dir: &Path) -> PathBuf {
    endpoint_file(state_dir)
}

pub fn read_daemon_endpoint(state_dir: &Path) -> Result<DaemonEndpoint> {
    let raw = std::fs::read_to_string(endpoint_file(state_dir)).context("read daemon endpoint")?;
    serde_json::from_str(&raw).context("parse daemon endpoint")
}

fn publish_endpoint(state_dir: &Path, addr: SocketAddr, palace_path: &Path) -> Result<()> {
    let endpoint = DaemonEndpoint {
        host: addr.ip().to_string(),
        port: addr.port(),
        pid: std::process::id(),
        palace_path: palace_path.to_string_lossy().to_string(),
        started_at: now_iso(),
    };
    write_private_file(
        &endpoint_file(state_dir),
        &(serde_json::to_string_pretty(&endpoint)? + "\n"),
    )
}

fn remove_endpoint(state_dir: &Path) {
    let _ = std::fs::remove_file(endpoint_file(state_dir));
}

/// SQLite-backed job queue. Payloads persist across daemon restarts; dedupe keys
/// make hook/client retries idempotent, and priority ordering mirrors upstream.
#[derive(Clone)]
pub struct QueueStore {
    conn: Arc<Mutex<Connection>>,
}

impl QueueStore {
    const JOB_COLUMNS: &'static str = "id, kind, state, payload_json, result_json, error_json, priority, dedupe_key, attempts, created_at, started_at, finished_at";

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create queue directory {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open daemon queue {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                state TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                result_json TEXT,
                error_json TEXT,
                priority INTEGER NOT NULL DEFAULT 0,
                dedupe_key TEXT,
                attempts INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                started_at TEXT,
                finished_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_jobs_state
                ON jobs(state, priority);
            CREATE INDEX IF NOT EXISTS idx_jobs_dedupe
                ON jobs(dedupe_key, state);
            CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_dedupe_active
                ON jobs(dedupe_key) WHERE state IN ('queued', 'running');",
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for candidate in [
                path.to_path_buf(),
                path.with_file_name(format!(
                    "{}-wal",
                    path.file_name().unwrap_or_default().to_string_lossy()
                )),
                path.with_file_name(format!(
                    "{}-shm",
                    path.file_name().unwrap_or_default().to_string_lossy()
                )),
            ] {
                if candidate.exists() {
                    let _ =
                        std::fs::set_permissions(candidate, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn parse_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<DaemonJob> {
        let payload_raw: String = row.get(3)?;
        let result_raw: Option<String> = row.get(4)?;
        let error_raw: Option<String> = row.get(5)?;
        Ok(DaemonJob {
            id: row.get(0)?,
            kind: row.get(1)?,
            state: row.get(2)?,
            payload: serde_json::from_str(&payload_raw).unwrap_or(Value::Null),
            result: result_raw.and_then(|raw| serde_json::from_str(&raw).ok()),
            error: error_raw.and_then(|raw| serde_json::from_str(&raw).ok()),
            priority: row.get(6)?,
            dedupe_key: row.get(7)?,
            attempts: row.get(8)?,
            created_at: row.get(9)?,
            started_at: row.get(10)?,
            finished_at: row.get(11)?,
        })
    }

    pub fn enqueue(
        &self,
        kind: &str,
        payload: Value,
        dedupe_key: Option<String>,
        priority: i64,
    ) -> Result<DaemonJob> {
        if kind.trim().is_empty() {
            anyhow::bail!("job kind is required");
        }
        if !payload.is_object() {
            anyhow::bail!("job payload must be a JSON object");
        }
        let conn = self.conn.lock().expect("queue mutex poisoned");
        if let Some(key) = dedupe_key.as_deref().filter(|key| !key.is_empty()) {
            let sql = format!(
                "SELECT {} FROM jobs WHERE dedupe_key = ?1 AND state IN ('queued','running') ORDER BY created_at DESC LIMIT 1",
                Self::JOB_COLUMNS
            );
            if let Some(existing) = conn
                .query_row(&sql, params![key], Self::parse_job)
                .optional()?
            {
                return Ok(existing);
            }
        }
        let now = now_iso();
        let job = DaemonJob {
            id: random_job_id(),
            kind: kind.to_string(),
            state: "queued".to_string(),
            payload,
            result: None,
            error: None,
            priority,
            dedupe_key,
            attempts: 0,
            created_at: now,
            started_at: None,
            finished_at: None,
        };
        let insert = conn.execute(
            "INSERT INTO jobs (id, kind, state, payload_json, result_json, error_json, priority, dedupe_key, attempts, created_at, started_at, finished_at)
             VALUES (?1,?2,?3,?4,NULL,NULL,?5,?6,0,?7,NULL,NULL)",
            params![
                job.id,
                job.kind,
                job.state,
                serde_json::to_string(&job.payload)?,
                job.priority,
                job.dedupe_key,
                job.created_at
            ],
        );
        match insert {
            Ok(_) => Ok(job),
            Err(err) => {
                // The partial unique index is the cross-process source of truth.
                // If another daemon won the insert race, return its live job just
                // as upstream does; otherwise surface the original database error.
                if let Some(key) = job.dedupe_key.as_deref().filter(|key| !key.is_empty()) {
                    let sql = format!(
                        "SELECT {} FROM jobs WHERE dedupe_key = ?1 AND state IN ('queued','running') ORDER BY created_at DESC LIMIT 1",
                        Self::JOB_COLUMNS
                    );
                    if let Some(existing) = conn
                        .query_row(&sql, params![key], Self::parse_job)
                        .optional()?
                    {
                        return Ok(existing);
                    }
                }
                Err(err.into())
            }
        }
    }

    pub fn get(&self, id: &str) -> Result<DaemonJob> {
        let conn = self.conn.lock().expect("queue mutex poisoned");
        Self::get_unlocked(&conn, id)
    }

    fn get_unlocked(conn: &Connection, id: &str) -> Result<DaemonJob> {
        let sql = format!("SELECT {} FROM jobs WHERE id = ?1", Self::JOB_COLUMNS);
        conn.query_row(&sql, params![id], Self::parse_job)
            .optional()?
            .ok_or_else(|| anyhow!("job not found: {id}"))
    }

    pub fn list(&self, limit: usize) -> Result<Vec<DaemonJob>> {
        let conn = self.conn.lock().expect("queue mutex poisoned");
        let sql = format!(
            "SELECT {} FROM jobs ORDER BY created_at DESC LIMIT ?1",
            Self::JOB_COLUMNS
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit as i64], Self::parse_job)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn counts(&self) -> Result<Value> {
        let conn = self.conn.lock().expect("queue mutex poisoned");
        let mut out = serde_json::Map::new();
        for state in ["queued", "running", "succeeded", "failed", "cancelled"] {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM jobs WHERE state = ?1",
                params![state],
                |row| row.get(0),
            )?;
            out.insert(state.to_string(), json!(count));
        }
        Ok(Value::Object(out))
    }

    pub fn claim_next(&self, exclude: &HashSet<String>) -> Result<Option<DaemonJob>> {
        let conn = self.conn.lock().expect("queue mutex poisoned");
        let sql = format!(
            "SELECT {} FROM jobs WHERE state = 'queued' ORDER BY priority DESC, created_at ASC LIMIT ?1",
            Self::JOB_COLUMNS
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![(exclude.len() + 20) as i64], Self::parse_job)?;
        for row in rows {
            let job = row?;
            if exclude.contains(&job.id) {
                continue;
            }
            let now = now_iso();
            let changed = conn.execute(
                "UPDATE jobs SET state='running', attempts=attempts+1, started_at=?2, error_json=NULL WHERE id=?1 AND state='queued'",
                params![job.id, now],
            )?;
            if changed == 1 {
                return Ok(Some(Self::get_unlocked(&conn, &job.id)?));
            }
        }
        Ok(None)
    }

    pub fn finish(&self, id: &str, state: &str, result: Value, error: Option<Value>) -> Result<()> {
        if !TERMINAL_JOB_STATES.contains(&state) {
            anyhow::bail!("invalid terminal job state: {state}");
        }
        let conn = self.conn.lock().expect("queue mutex poisoned");
        conn.execute(
            "UPDATE jobs SET state=?2, result_json=?3, error_json=?4, finished_at=?5 WHERE id=?1 AND state='running'",
            params![
                id,
                state,
                serde_json::to_string(&result)?,
                error.map(|e| serde_json::to_string(&e)).transpose()?,
                now_iso()
            ],
        )?;
        Ok(())
    }

    /// Return a running job to the queued state without consuming an attempt.
    /// This is the upstream daemon's lock-contention deferral: the contended
    /// write is not a terminal failure and is retried after caller-side backoff.
    pub fn defer(&self, id: &str, message: &str, error_class: &str) -> Result<()> {
        let error = serde_json::to_string(&json!({
            "error_class": error_class,
            "message": message,
        }))?;
        let conn = self.conn.lock().expect("queue mutex poisoned");
        conn.execute(
            "UPDATE jobs SET state='queued', attempts=MAX(attempts-1,0), started_at=NULL, error_json=?2 WHERE id=?1 AND state='running'",
            params![id, error],
        )?;
        Ok(())
    }

    pub fn recover_running(&self) -> Result<usize> {
        let conn = self.conn.lock().expect("queue mutex poisoned");
        conn.execute(
            "UPDATE jobs SET state='failed', error_json=COALESCE(error_json, ?1), finished_at=?2 WHERE state='running' AND attempts >= ?3",
            params![
                serde_json::to_string(&json!({"error_class":"MaxAttemptsExceeded","message":"max attempts exceeded"}))?,
                now_iso(),
                MAX_ATTEMPTS
            ],
        )?;
        let changed = conn.execute(
            "UPDATE jobs SET state='queued', started_at=NULL WHERE state='running' AND attempts < ?2",
            params![now_iso(), MAX_ATTEMPTS],
        )?;
        Ok(changed)
    }

    /// Delete terminal jobs older than `older_than_days`. Queued/running jobs
    /// are never touched; this bounds growth of the verbatim payload store.
    pub fn prune_terminal(&self, older_than_days: i64) -> Result<usize> {
        if older_than_days <= 0 {
            return Ok(0);
        }
        let cutoff = chrono::Utc::now() - chrono::Duration::days(older_than_days);
        let conn = self.conn.lock().expect("queue mutex poisoned");
        Ok(conn.execute(
            "DELETE FROM jobs WHERE state IN ('succeeded','failed','cancelled') AND finished_at IS NOT NULL AND finished_at < ?1",
            params![cutoff.to_rfc3339()],
        )?)
    }
}

#[derive(Debug, Deserialize)]
struct SubmitJobRequest {
    kind: String,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    dedupe_key: Option<String>,
    #[serde(default)]
    priority: i64,
}

#[derive(Debug, Default, Deserialize)]
struct JobsQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    include_payload: Option<bool>,
}

#[derive(Clone)]
struct DaemonHttpState {
    store: QueueStore,
    token: Arc<String>,
    palace_path: Arc<PathBuf>,
    worker_wake: Arc<Notify>,
    active_job: Arc<Mutex<Option<String>>>,
    shutdown_notify: Arc<Notify>,
    shutdown_requested: Arc<AtomicBool>,
    config_dir: Option<PathBuf>,
}

fn constant_time_token_eq(left: &str, right: &str) -> bool {
    let left_hash = Sha256::digest(left.as_bytes());
    let right_hash = Sha256::digest(right.as_bytes());
    left_hash
        .iter()
        .zip(right_hash.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn daemon_authorized(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|presented| constant_time_token_eq(presented, token))
}

fn unauthorized() -> (StatusCode, Json<Value>) {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error":"unauthorized"})),
    )
}

async fn daemon_health(
    State(state): State<DaemonHttpState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !daemon_authorized(&headers, &state.token) {
        return unauthorized().into_response();
    }
    let counts = state.store.counts().unwrap_or_else(|_| json!({}));
    Json(json!({
        "ok": true,
        "worker_alive": true,
        "pid": std::process::id(),
        "palace_path": state.palace_path.to_string_lossy(),
        "active_job_id": state.active_job.lock().expect("active job mutex poisoned").clone(),
        "counts": counts,
    }))
    .into_response()
}

fn strip_payload(mut job: DaemonJob, include_payload: bool) -> DaemonJob {
    if !include_payload {
        job.payload = Value::Null;
    }
    job
}

async fn daemon_list_jobs(
    State(state): State<DaemonHttpState>,
    headers: HeaderMap,
    Query(query): Query<JobsQuery>,
) -> impl IntoResponse {
    if !daemon_authorized(&headers, &state.token) {
        return unauthorized().into_response();
    }
    match state.store.list(query.limit.unwrap_or(20).min(500)) {
        Ok(jobs) => Json(json!({
            "jobs": jobs
                .into_iter()
                .map(|job| strip_payload(job, false))
                .collect::<Vec<_>>()
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

async fn daemon_get_job(
    State(state): State<DaemonHttpState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<JobsQuery>,
) -> impl IntoResponse {
    if !daemon_authorized(&headers, &state.token) {
        return unauthorized().into_response();
    }
    match state.store.get(&id) {
        Ok(job) => Json(json!({"job": strip_payload(job, query.include_payload.unwrap_or(false))}))
            .into_response(),
        Err(err) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

async fn daemon_submit_job(
    State(state): State<DaemonHttpState>,
    headers: HeaderMap,
    Json(request): Json<SubmitJobRequest>,
) -> impl IntoResponse {
    if !daemon_authorized(&headers, &state.token) {
        return unauthorized().into_response();
    }
    if serde_json::to_vec(&request.payload)
        .map(|v| v.len())
        .unwrap_or(MAX_BODY_BYTES + 1)
        > MAX_BODY_BYTES
    {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error":"request body too large"})),
        )
            .into_response();
    }
    match state.store.enqueue(
        &request.kind,
        if request.payload.is_null() {
            json!({})
        } else {
            request.payload
        },
        request.dedupe_key,
        request.priority,
    ) {
        Ok(job) => {
            state.worker_wake.notify_one();
            (StatusCode::ACCEPTED, Json(json!({"job": job}))).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

async fn daemon_shutdown(
    State(state): State<DaemonHttpState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !daemon_authorized(&headers, &state.token) {
        return unauthorized().into_response();
    }
    state.shutdown_requested.store(true, Ordering::SeqCst);
    let notify = Arc::clone(&state.shutdown_notify);
    let worker_wake = Arc::clone(&state.worker_wake);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        notify.notify_waiters();
        worker_wake.notify_one();
    });
    Json(json!({"ok": true})).into_response()
}

async fn execute_daemon_job(
    kind: &str,
    payload: Value,
    palace_path: &Path,
    config_dir: Option<&Path>,
) -> Value {
    crate::service::execute_job(kind, payload, palace_path, config_dir).await
}

/// Seconds a lock-refused job cools off before the worker re-claims it.
///
/// Mirrors upstream `LOCK_DEFER_BACKOFF_SECONDS`: positive finite values are
/// honored, while missing, malformed, zero, negative, or non-finite values use
/// the 60-second default so an operator typo cannot spin or strand the queue.
fn lock_defer_backoff() -> Duration {
    std::env::var("MEMPALACE_DAEMON_LOCK_BACKOFF_SECONDS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .and_then(|value| Duration::try_from_secs_f64(value).ok())
        .unwrap_or(DEFAULT_LOCK_DEFER_BACKOFF)
}

async fn daemon_worker(state: DaemonHttpState) {
    let _ = state.store.recover_running();
    let retention_days = std::env::var("MEMPALACE_DAEMON_RETENTION_DAYS")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(7);
    if let Err(err) = state.store.prune_terminal(retention_days) {
        tracing::warn!("daemon terminal-job pruning failed: {}", err);
    }
    let mut deferred_until: HashMap<String, Instant> = HashMap::new();
    loop {
        if state.shutdown_requested.load(Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        deferred_until.retain(|_, until| *until > now);
        let excluded: HashSet<String> = deferred_until.keys().cloned().collect();
        let job = match state.store.claim_next(&excluded) {
            Ok(Some(job)) => job,
            Ok(None) => {
                tokio::select! {
                    _ = state.shutdown_notify.notified() => {
                        state.shutdown_requested.store(true, Ordering::SeqCst);
                    }
                    _ = tokio::time::timeout(Duration::from_millis(500), state.worker_wake.notified()) => {}
                }
                continue;
            }
            Err(err) => {
                tracing::error!("daemon queue claim failed: {}", err);
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        *state.active_job.lock().expect("active job mutex poisoned") = Some(job.id.clone());
        let result = execute_daemon_job(
            &job.kind,
            job.payload.clone(),
            &state.palace_path,
            state.config_dir.as_deref(),
        )
        .await;
        let success = result["success"].as_bool().unwrap_or(false);
        let error_value = result.get("error");
        let error_class = result
            .get("error_class")
            .and_then(Value::as_str)
            .or_else(|| {
                error_value
                    .and_then(|error| error.get("error_class"))
                    .and_then(Value::as_str)
            });
        if !success && error_class == Some(crate::write_routing::LOCK_REFUSAL_ERROR_CLASS) {
            let message = error_value
                .and_then(|error| {
                    if error.is_string() {
                        error.as_str()
                    } else {
                        error.get("message").and_then(Value::as_str)
                    }
                })
                .unwrap_or("palace write lock is held by another process");
            if let Err(err) = state.store.defer(
                &job.id,
                message,
                crate::write_routing::LOCK_REFUSAL_ERROR_CLASS,
            ) {
                tracing::error!("daemon queue lock deferral failed for {}: {}", job.id, err);
            } else {
                deferred_until.insert(job.id.clone(), Instant::now() + lock_defer_backoff());
            }
            *state.active_job.lock().expect("active job mutex poisoned") = None;
            continue;
        }

        let error = if success {
            None
        } else if let Some(error) = error_value.filter(|error| error.is_object()) {
            Some(error.clone())
        } else {
            Some(json!({"message": error_value.and_then(Value::as_str).unwrap_or("job failed")}))
        };
        if let Err(err) = state.store.finish(
            &job.id,
            if success { "succeeded" } else { "failed" },
            result,
            error,
        ) {
            tracing::error!("daemon queue finish failed for {}: {}", job.id, err);
        }
        *state.active_job.lock().expect("active job mutex poisoned") = None;
    }
}

/// Runtime configuration for the authenticated daemon queue listener.
pub struct DaemonHttpConfig {
    pub palace_path: PathBuf,
    pub state_dir: PathBuf,
    pub port: u16,
    /// Optional MemPalace config directory used to construct job runtimes.
    /// CLI wiring always supplies it; tests may use an isolated directory.
    pub config_dir: Option<PathBuf>,
}

/// A running in-process daemon queue listener. Tests use this same server
/// implementation as the hidden CLI `daemon run` entrypoint.
pub struct DaemonHttpHandle {
    pub addr: SocketAddr,
    pub token: String,
    pub state_dir: PathBuf,
    server_task: tokio::task::JoinHandle<std::result::Result<(), std::io::Error>>,
    worker_task: tokio::task::JoinHandle<()>,
    shutdown_notify: Arc<Notify>,
    shutdown_requested: Arc<AtomicBool>,
}

impl DaemonHttpHandle {
    pub async fn shutdown(mut self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
        self.shutdown_notify.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut self.server_task).await;
        if tokio::time::timeout(Duration::from_secs(5), &mut self.worker_task)
            .await
            .is_err()
        {
            self.worker_task.abort();
        }
        remove_endpoint(&self.state_dir);
    }
}

fn build_router(state: DaemonHttpState) -> Router {
    Router::new()
        .route("/health", get(daemon_health))
        .route("/jobs", get(daemon_list_jobs).post(daemon_submit_job))
        .route("/jobs/{id}", get(daemon_get_job))
        .route("/shutdown", post(daemon_shutdown))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

fn build_state(config: &DaemonHttpConfig, token: String) -> Result<DaemonHttpState> {
    Ok(DaemonHttpState {
        store: QueueStore::open(&queue_db_file(&config.state_dir))?,
        token: Arc::new(token),
        palace_path: Arc::new(config.palace_path.clone()),
        worker_wake: Arc::new(Notify::new()),
        active_job: Arc::new(Mutex::new(None)),
        shutdown_notify: Arc::new(Notify::new()),
        shutdown_requested: Arc::new(AtomicBool::new(false)),
        config_dir: config.config_dir.clone(),
    })
}

/// Start the authenticated queue listener on loopback. Port 0 is supported and
/// the resolved port is published in both the handle and endpoint metadata.
pub async fn start_http_queue(config: DaemonHttpConfig) -> Result<DaemonHttpHandle> {
    std::fs::create_dir_all(&config.state_dir)?;
    let token = ensure_daemon_token(&config.state_dir)?;
    let bind = format!("{}:{}", DAEMON_HOST, config.port);
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .with_context(|| format!("bind daemon queue listener to {bind}"))?;
    let addr = listener.local_addr()?;
    let state = build_state(&config, token.clone())?;
    let server_shutdown_notify = Arc::clone(&state.shutdown_notify);
    let handle_shutdown_notify = Arc::clone(&state.shutdown_notify);
    let handle_shutdown_requested = Arc::clone(&state.shutdown_requested);
    let app = build_router(state.clone());
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                server_shutdown_notify.notified().await;
            })
            .await
    });
    let worker_task = tokio::spawn(daemon_worker(state));
    publish_endpoint(&config.state_dir, addr, &config.palace_path)?;
    Ok(DaemonHttpHandle {
        addr,
        token,
        state_dir: config.state_dir,
        server_task,
        worker_task,
        shutdown_notify: handle_shutdown_notify,
        shutdown_requested: handle_shutdown_requested,
    })
}

/// Run the daemon queue in the foreground until `/shutdown` or process
/// termination. This is the hidden child-process entrypoint used by
/// `mempalace daemon start`.
pub async fn run_http_queue_foreground(config: DaemonHttpConfig) -> Result<()> {
    let state_dir = config.state_dir.clone();
    let handle = start_http_queue(config).await?;
    println!(
        "{}",
        serde_json::to_string(&json!({
            "ok": true,
            "pid": std::process::id(),
            "addr": handle.addr.to_string(),
            "state_dir": handle.state_dir.to_string_lossy(),
        }))?
    );
    let result = match handle.server_task.await {
        Ok(server_result) => server_result.map_err(Into::into),
        Err(err) => Err(err.into()),
    };
    if tokio::time::timeout(Duration::from_secs(10), handle.worker_task)
        .await
        .is_err()
    {
        tracing::warn!("daemon worker did not finish within 10 seconds of shutdown");
    }
    remove_endpoint(&state_dir);
    result
}

/// Wait for a queued job to reach a terminal state through an existing daemon.
pub async fn wait_for_job(
    endpoint: &DaemonEndpoint,
    token: &str,
    job_id: &str,
    timeout: Duration,
) -> Result<DaemonJob> {
    let client = reqwest::Client::new();
    let url = format!("http://{}:{}/jobs/{}", endpoint.host, endpoint.port, job_id);
    let started = std::time::Instant::now();
    loop {
        let response = client
            .get(&url)
            .bearer_auth(token)
            .send()
            .await
            .context("query daemon job")?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            anyhow::bail!("job not found: {job_id}");
        }
        response
            .error_for_status_ref()
            .context("daemon job query failed")?;
        let body: Value = response.json().await?;
        let job: DaemonJob = serde_json::from_value(body["job"].clone())?;
        if TERMINAL_JOB_STATES.contains(&job.state.as_str()) {
            return Ok(job);
        }
        if started.elapsed() >= timeout {
            anyhow::bail!("timed out waiting for job {job_id} (state {})", job.state);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
