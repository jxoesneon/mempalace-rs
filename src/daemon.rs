//! Daemon / background worker for Mempalace.
//!
//! A minimal, in-process background worker that persists a PID file under the
//! Mempalace config directory and runs a periodic maintenance loop. This is a
//! Rust port of the long-running daemon concept from upstream `mempalace.daemon`,
//! stripped down to the essentials: start, stop, status, restart, and a periodic
//! heartbeat / maintenance task.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};
use tracing;

const DEFAULT_INTERVAL_SECONDS: u64 = 60;
const PID_FILE_NAME: &str = "pid";

/// Synchronous maintenance task that is invoked on every tick of the daemon loop.
pub type MaintenanceTask = Arc<dyn Fn() -> Result<()> + Send + Sync>;

/// Configuration for a [`Daemon`].
pub struct DaemonConfig {
    /// Path to the palace that this daemon serves.
    pub palace_path: PathBuf,
    /// Mempalace config directory (PID/state files are written underneath).
    pub config_dir: PathBuf,
    /// Interval between maintenance/heartbeat ticks.
    pub interval: Duration,
    /// Optional maintenance task to run each tick.
    pub maintenance: Option<MaintenanceTask>,
    /// Local HTTP bind address for the authenticated queue listener.
    pub bind_addr: String,
    /// Cooldown before a lock-refused job is eligible to be claimed again.
    pub lock_defer_backoff: Duration,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            palace_path: PathBuf::from("~/.mempalace/palace"),
            config_dir: default_config_dir(),
            interval: Duration::from_secs(DEFAULT_INTERVAL_SECONDS),
            maintenance: None,
            bind_addr: "127.0.0.1:0".to_string(),
            lock_defer_backoff: default_lock_defer_backoff(),
        }
    }
}

impl DaemonConfig {
    /// Create a new daemon config for the given palace and config directories.
    pub fn new(palace_path: impl AsRef<Path>, config_dir: impl AsRef<Path>) -> Self {
        Self {
            palace_path: palace_path.as_ref().to_path_buf(),
            config_dir: config_dir.as_ref().to_path_buf(),
            interval: Duration::from_secs(DEFAULT_INTERVAL_SECONDS),
            maintenance: None,
            bind_addr: "127.0.0.1:0".to_string(),
            lock_defer_backoff: default_lock_defer_backoff(),
        }
    }

    /// Set the tick interval.
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Set the periodic maintenance task.
    pub fn with_maintenance(mut self, task: MaintenanceTask) -> Self {
        self.maintenance = Some(task);
        self
    }

    /// Set the local queue listener bind address.
    pub fn with_bind_addr(mut self, bind_addr: impl Into<String>) -> Self {
        self.bind_addr = bind_addr.into();
        self
    }

    /// Set the post-lock-refusal cooldown.
    pub fn with_lock_defer_backoff(mut self, backoff: Duration) -> Self {
        self.lock_defer_backoff = backoff;
        self
    }
}

/// Snapshot of daemon state returned by [`Daemon::status`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DaemonStatus {
    /// Whether the daemon background task is currently running.
    pub running: bool,
    /// PID read from the PID file, if present.
    pub pid: Option<u32>,
    /// Canonical palace path served by the daemon.
    pub palace_path: String,
    /// Configured tick interval in seconds.
    pub interval_seconds: u64,
}

/// A single pending daemon job.
///
/// This is a placeholder for the upstream job queue. It is intentionally
/// minimal so the CLI can expose `daemon jobs` without blocking the build.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DaemonJob {
    pub id: String,
    pub kind: String,
    pub status: String,
}

// ---------------------------------------------------------------------------
// Persistent authenticated job queue
// ---------------------------------------------------------------------------

const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_LOCK_DEFER_BACKOFF_SECONDS: u64 = 60;
const MAX_JOB_ATTEMPTS: i64 = 3;

fn default_lock_defer_backoff() -> Duration {
    std::env::var("MEMPALACE_DAEMON_LOCK_BACKOFF_SECONDS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(Duration::from_secs_f64)
        .unwrap_or(Duration::from_secs(DEFAULT_LOCK_DEFER_BACKOFF_SECONDS))
}

/// Durable job record mirroring the upstream daemon queue schema
/// (`mempalace/daemon.py::QueueStore`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JobRecord {
    pub id: String,
    pub kind: String,
    pub payload: Value,
    pub state: String,
    pub priority: i64,
    pub dedupe_key: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub result: Option<Value>,
    pub error: Option<Value>,
    pub attempts: i64,
}

impl JobRecord {
    pub fn terminal(&self) -> bool {
        matches!(self.state.as_str(), "succeeded" | "failed" | "cancelled")
    }
}

#[derive(Clone)]
pub struct QueueStore {
    path: PathBuf,
}

impl QueueStore {
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let store = Self { path };
        let conn = store.connect()?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                state TEXT NOT NULL,
                priority INTEGER NOT NULL DEFAULT 0,
                dedupe_key TEXT,
                created_at TEXT NOT NULL,
                started_at TEXT,
                finished_at TEXT,
                result_json TEXT,
                error_json TEXT,
                attempts INTEGER NOT NULL DEFAULT 0
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_dedupe_active
            ON jobs(dedupe_key) WHERE state IN ('queued', 'running');",
        )?;
        Ok(store)
    }

    fn connect(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)
            .with_context(|| format!("failed to open daemon queue {}", self.path.display()))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 5000;")?;
        Ok(conn)
    }

    fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobRecord> {
        let payload_json: String = row.get(2)?;
        let result_json: Option<String> = row.get(9)?;
        let error_json: Option<String> = row.get(10)?;
        Ok(JobRecord {
            id: row.get(0)?,
            kind: row.get(1)?,
            payload: serde_json::from_str(&payload_json).unwrap_or(Value::Null),
            state: row.get(3)?,
            priority: row.get(4)?,
            dedupe_key: row.get(5)?,
            created_at: row.get(6)?,
            started_at: row.get(7)?,
            finished_at: row.get(8)?,
            result: result_json.and_then(|s| serde_json::from_str(&s).ok()),
            error: error_json.and_then(|s| serde_json::from_str(&s).ok()),
            attempts: row.get(11)?,
        })
    }

    fn get_with_conn(conn: &Connection, job_id: &str) -> rusqlite::Result<JobRecord> {
        conn.query_row(
            "SELECT id, kind, payload_json, state, priority, dedupe_key, created_at, started_at, finished_at, result_json, error_json, attempts FROM jobs WHERE id = ?1",
            params![job_id],
            Self::row_to_job,
        )
    }

    pub fn enqueue(
        &self,
        kind: &str,
        payload: Value,
        dedupe_key: Option<&str>,
        priority: i64,
    ) -> Result<JobRecord> {
        if kind.trim().is_empty() {
            bail!("daemon job kind must not be empty");
        }
        let conn = self.connect()?;
        if let Some(key) = dedupe_key.filter(|k| !k.is_empty()) {
            if let Ok(job) = conn.query_row(
                "SELECT id, kind, payload_json, state, priority, dedupe_key, created_at, started_at, finished_at, result_json, error_json, attempts FROM jobs WHERE dedupe_key = ?1 AND state IN ('queued','running') ORDER BY created_at DESC LIMIT 1",
                params![key],
                Self::row_to_job,
            ) {
                return Ok(job);
            }
        }

        let id = new_job_id();
        let payload_json = serde_json::to_string(&payload)?;
        let created_at = chrono::Utc::now().to_rfc3339();
        let inserted = conn.execute(
            "INSERT INTO jobs (id, kind, payload_json, state, priority, dedupe_key, created_at, attempts) VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, 0)",
            params![id, kind, payload_json, priority, dedupe_key, created_at],
        );
        match inserted {
            Ok(_) => Ok(Self::get_with_conn(&conn, &id)?),
            Err(rusqlite::Error::SqliteFailure(_, _)) if dedupe_key.is_some() => {
                let key = dedupe_key.unwrap_or_default();
                let job = conn.query_row(
                    "SELECT id, kind, payload_json, state, priority, dedupe_key, created_at, started_at, finished_at, result_json, error_json, attempts FROM jobs WHERE dedupe_key = ?1 AND state IN ('queued','running') ORDER BY created_at DESC LIMIT 1",
                    params![key],
                    Self::row_to_job,
                )?;
                Ok(job)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn recover_running(&self) -> Result<usize> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE jobs SET state = 'failed', finished_at = ?1, error_json = COALESCE(error_json, ?2) WHERE state = 'running' AND attempts >= ?3",
            params![
                chrono::Utc::now().to_rfc3339(),
                serde_json::json!({"error_class":"MaxAttemptsExceeded","message":"max attempts exceeded"}).to_string(),
                MAX_JOB_ATTEMPTS
            ],
        )?;
        let changed = conn.execute(
            "UPDATE jobs SET state = 'queued', started_at = NULL WHERE state = 'running' AND attempts < ?1",
            params![MAX_JOB_ATTEMPTS],
        )?;
        Ok(changed)
    }

    pub fn claim_next(&self, exclude: &HashSet<String>) -> Result<Option<JobRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id FROM jobs WHERE state = 'queued' ORDER BY priority DESC, created_at ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![(exclude.len() + 1) as i64], |row| {
            row.get::<_, String>(0)
        })?;
        let mut selected = None;
        for row in rows {
            let id = row?;
            if !exclude.contains(&id) {
                selected = Some(id);
                break;
            }
        }
        let Some(job_id) = selected else {
            return Ok(None);
        };
        let changed = conn.execute(
            "UPDATE jobs SET state = 'running', started_at = ?1, attempts = attempts + 1, error_json = NULL WHERE id = ?2 AND state = 'queued'",
            params![chrono::Utc::now().to_rfc3339(), job_id],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        Ok(Some(Self::get_with_conn(&conn, &job_id)?))
    }

    pub fn finish(
        &self,
        job_id: &str,
        state: &str,
        result: Option<Value>,
        error: Option<Value>,
    ) -> Result<JobRecord> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE jobs SET state = ?1, finished_at = ?2, result_json = ?3, error_json = ?4 WHERE id = ?5 AND state = 'running'",
            params![
                state,
                chrono::Utc::now().to_rfc3339(),
                result.map(|v| v.to_string()),
                error.map(|v| v.to_string()),
                job_id
            ],
        )?;
        Ok(Self::get_with_conn(&conn, job_id)?)
    }

    /// Return a lock-refused job to `queued` and refund the claim attempt,
    /// matching upstream `QueueStore.defer` semantics.
    pub fn defer(
        &self,
        job_id: &str,
        claimed_started_at: Option<&str>,
        error: Value,
    ) -> Result<JobRecord> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE jobs SET state = 'queued', started_at = NULL, attempts = MAX(attempts - 1, 0), error_json = ?1 WHERE id = ?2 AND state = 'running' AND (?3 IS NULL OR started_at = ?3)",
            params![error.to_string(), job_id, claimed_started_at],
        )?;
        Ok(Self::get_with_conn(&conn, job_id)?)
    }

    pub fn get(&self, job_id: &str) -> Result<JobRecord> {
        let conn = self.connect()?;
        Ok(Self::get_with_conn(&conn, job_id)?)
    }

    pub fn list(&self, limit: usize) -> Result<Vec<JobRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, payload_json, state, priority, dedupe_key, created_at, started_at, finished_at, result_json, error_json, attempts FROM jobs ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.max(1) as i64], Self::row_to_job)?;
        let mut jobs = Vec::new();
        for row in rows {
            jobs.push(row?);
        }
        Ok(jobs)
    }

    pub fn counts(&self) -> Result<HashMap<String, i64>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare("SELECT state, COUNT(*) FROM jobs GROUP BY state")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut counts = HashMap::new();
        for row in rows {
            let (state, count) = row?;
            counts.insert(state, count);
        }
        Ok(counts)
    }
}

fn new_job_id() -> String {
    let bytes: [u8; 16] = rand::random();
    hex::encode(bytes)
}

pub fn job_deferred_by_lock(job: &JobRecord) -> bool {
    job.error
        .as_ref()
        .and_then(|e| e.get("error_class"))
        .and_then(Value::as_str)
        == Some(crate::write_routing::LOCK_REFUSAL_ERROR_CLASS)
}

fn generate_token() -> String {
    let bytes: [u8; 32] = rand::random();
    hex::encode(bytes)
}

fn daemon_state_dir(palace_path: &Path, config_dir: &Path) -> PathBuf {
    config_dir.join("daemon").join(palace_key(palace_path))
}

fn chmod_private(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

fn ensure_token(state_dir: &Path) -> Result<String> {
    let path = state_dir.join("token");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let token = existing.trim().to_string();
        if !token.is_empty() {
            chmod_private(&path, 0o600);
            return Ok(token);
        }
    }
    std::fs::create_dir_all(state_dir)?;
    chmod_private(state_dir, 0o700);
    let token = generate_token();
    std::fs::write(&path, format!("{}\n", token))?;
    chmod_private(&path, 0o600);
    Ok(token)
}

fn is_lock_refusal(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<crate::write_routing::WriteLockHeld>()
            .is_some()
    })
}

async fn execute_mine_payload(payload: &Value) -> Result<Value> {
    let source = payload
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("mine job payload missing source"))?
        .to_string();
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("project")
        .to_string();
    let config_dir = payload
        .get("config_dir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("mine job payload missing config_dir"))?;
    let palace_path = payload
        .get("palace_path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("mine job payload missing palace_path"))?
        .to_string();
    // Never trust a queue payload to select the storage file: the daemon is
    // registered for one palace and derives that palace's database itself.
    let storage_path = {
        let p = Path::new(&palace_path);
        if p.is_dir() {
            p.join("palace.db").to_string_lossy().to_string()
        } else {
            palace_path.clone()
        }
    };

    let mut config = crate::config::MempalaceConfig::new(Some(config_dir));
    config.palace_path = palace_path;
    let storage = crate::storage::Storage::new(&storage_path)?;
    let wing = payload
        .get("wing")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty());

    if mode == "convos" {
        crate::convo_miner::mine_convos_direct_sync(&source, &storage, &config, wing.as_deref())?;
    } else {
        let options = crate::miner::MineOptions {
            wing_override: wing,
            no_gitignore: payload
                .get("no_gitignore")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            agent: payload
                .get("agent")
                .and_then(Value::as_str)
                .map(str::to_string),
            limit: payload
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
            dry_run: payload
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        crate::miner::mine_project_direct_sync(&source, &storage, &config, options)?;
    }

    Ok(serde_json::json!({
        "success": true,
        "exit_code": 0,
        "kind": "mine",
        "source": source,
        "mode": mode,
    }))
}

async fn execute_job(job: &JobRecord, palace_path: &Path, config_dir: &Path) -> Value {
    // Override routing-critical fields, never trust client input: an
    // authenticated caller for palace A must not retarget this worker at
    // palace B or at a different vector/config root.
    let mut payload = job.payload.clone();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "palace_path".to_string(),
            Value::String(palace_path.to_string_lossy().to_string()),
        );
        obj.insert(
            "config_dir".to_string(),
            Value::String(config_dir.to_string_lossy().to_string()),
        );
    }
    let result = match job.kind.as_str() {
        "mine" => execute_mine_payload(&payload).await,
        other => Err(anyhow!("unknown daemon job kind: {}", other)),
    };

    match result {
        Ok(value) => value,
        Err(error) if is_lock_refusal(&error) => serde_json::json!({
            "success": false,
            "exit_code": 1,
            "error_class": crate::write_routing::LOCK_REFUSAL_ERROR_CLASS,
            "error": error.to_string(),
        }),
        Err(error) => serde_json::json!({
            "success": false,
            "exit_code": 1,
            "error": error.to_string(),
        }),
    }
}

async fn job_worker_loop(
    store: QueueStore,
    palace_path: PathBuf,
    config_dir: PathBuf,
    lock_defer_backoff: Duration,
    shutdown_flag: Arc<AtomicBool>,
    shutdown: Arc<Notify>,
    job_wake: Arc<Notify>,
) {
    let mut deferred_until: HashMap<String, Instant> = HashMap::new();
    loop {
        if shutdown_flag.load(Ordering::SeqCst) {
            break;
        }
        deferred_until.retain(|_, until| *until > Instant::now());
        let exclude: HashSet<String> = deferred_until.keys().cloned().collect();
        let job = match store.claim_next(&exclude) {
            Ok(job) => job,
            Err(error) => {
                tracing::error!("daemon queue claim failed: {}", error);
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        let Some(job) = job else {
            tokio::select! {
                _ = shutdown.notified() => {
                    if shutdown_flag.load(Ordering::SeqCst) { break; }
                }
                _ = job_wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
            continue;
        };

        let result = execute_job(&job, &palace_path, &config_dir).await;
        let success = result
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let lock_refused = result.get("error_class").and_then(Value::as_str)
            == Some(crate::write_routing::LOCK_REFUSAL_ERROR_CLASS);

        if !success && lock_refused {
            let error = serde_json::json!({
                "error_class": crate::write_routing::LOCK_REFUSAL_ERROR_CLASS,
                "message": result.get("error").and_then(Value::as_str).unwrap_or("palace write lock held by another process"),
            });
            if let Err(e) = store.defer(&job.id, job.started_at.as_deref(), error) {
                tracing::error!("daemon job defer failed: {}", e);
            }
            deferred_until.insert(job.id.clone(), Instant::now() + lock_defer_backoff);
            continue;
        }

        let state = if success { "succeeded" } else { "failed" };
        let error = if success {
            None
        } else {
            Some(serde_json::json!({
                "message": result.get("error").and_then(Value::as_str).unwrap_or("job failed"),
            }))
        };
        if let Err(e) = store.finish(&job.id, state, Some(result), error) {
            tracing::error!("daemon job finish failed: {}", e);
        }
    }
}

struct HttpState {
    token: String,
    palace_path: PathBuf,
    store: QueueStore,
    job_wake: Arc<Notify>,
    shutdown_flag: Arc<AtomicBool>,
    shutdown: Arc<Notify>,
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    let (reader, _) = stream.split();
    let mut reader = BufReader::new(reader);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(None);
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(None);
    }
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches('\n').trim_end_matches('\r');
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(16 * 1024 * 1024);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await?;
    }
    Ok(Some(HttpRequest {
        method: parts[0].to_ascii_uppercase(),
        path: parts[1].to_string(),
        headers,
        body,
    }))
}

fn http_response(status: u16, reason: &str, body: Value) -> String {
    let body = body.to_string();
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        reason,
        body.len(),
        body
    )
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: Value,
) -> Result<()> {
    let response = http_response(status, reason, body);
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

fn job_json(job: &JobRecord, include_payload: bool) -> Value {
    let mut value = serde_json::to_value(job).unwrap_or_else(|_| serde_json::json!({}));
    if !include_payload {
        if let Some(obj) = value.as_object_mut() {
            obj.remove("payload");
        }
    }
    value
}

async fn handle_daemon_http_connection(mut stream: TcpStream, state: Arc<HttpState>) -> Result<()> {
    let Some(request) = read_http_request(&mut stream).await? else {
        return Ok(());
    };
    let authorized = request
        .headers
        .get("authorization")
        .map(|value| value == &format!("Bearer {}", state.token))
        .unwrap_or(false);
    if !authorized {
        return write_http_response(
            &mut stream,
            401,
            "Unauthorized",
            serde_json::json!({"error":"unauthorized"}),
        )
        .await;
    }

    let (path, query) = request
        .path
        .split_once('?')
        .unwrap_or((request.path.as_str(), ""));
    match (request.method.as_str(), path) {
        ("GET", "/health") => {
            let counts = state.store.counts().unwrap_or_default();
            write_http_response(
                &mut stream,
                200,
                "OK",
                serde_json::json!({
                    "ok": true,
                    "pid": std::process::id(),
                    "palace_path": state.palace_path,
                    "counts": counts,
                }),
            )
            .await
        }
        ("GET", "/jobs") => {
            let limit = query
                .split('&')
                .find_map(|part| part.strip_prefix("limit="))
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(20);
            let jobs = state.store.list(limit)?;
            write_http_response(
                &mut stream,
                200,
                "OK",
                serde_json::json!({"jobs": jobs.iter().map(|j| job_json(j, false)).collect::<Vec<_>>() }),
            )
            .await
        }
        ("GET", p) if p.starts_with("/jobs/") => {
            let id = p.rsplit('/').next().unwrap_or_default();
            match state.store.get(id) {
                Ok(job) => {
                    let include_payload = query.contains("include_payload=true")
                        || query.contains("include_payload=1");
                    write_http_response(
                        &mut stream,
                        200,
                        "OK",
                        serde_json::json!({"job": job_json(&job, include_payload)}),
                    )
                    .await
                }
                Err(_) => {
                    write_http_response(
                        &mut stream,
                        404,
                        "Not Found",
                        serde_json::json!({"error":"unknown job id"}),
                    )
                    .await
                }
            }
        }
        ("POST", "/jobs") => {
            let body: Value =
                serde_json::from_slice(&request.body).unwrap_or_else(|_| serde_json::json!({}));
            let kind = body.get("kind").and_then(Value::as_str).unwrap_or("");
            let payload = body
                .get("payload")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let dedupe_key = body.get("dedupe_key").and_then(Value::as_str);
            let priority = body.get("priority").and_then(Value::as_i64).unwrap_or(0);
            match state.store.enqueue(kind, payload, dedupe_key, priority) {
                Ok(job) => {
                    state.job_wake.notify_one();
                    write_http_response(
                        &mut stream,
                        202,
                        "Accepted",
                        serde_json::json!({"job": job_json(&job, true)}),
                    )
                    .await
                }
                Err(error) => {
                    write_http_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        serde_json::json!({"error": error.to_string()}),
                    )
                    .await
                }
            }
        }
        ("POST", "/shutdown") => {
            state.shutdown_flag.store(true, Ordering::SeqCst);
            state.shutdown.notify_waiters();
            write_http_response(&mut stream, 200, "OK", serde_json::json!({"ok": true})).await
        }
        _ => {
            write_http_response(
                &mut stream,
                404,
                "Not Found",
                serde_json::json!({"error":"not found"}),
            )
            .await
        }
    }
}

async fn run_daemon_http_server(listener: TcpListener, state: Arc<HttpState>) -> Result<()> {
    loop {
        if state.shutdown_flag.load(Ordering::SeqCst) {
            break;
        }
        tokio::select! {
            _ = state.shutdown.notified() => {
                if state.shutdown_flag.load(Ordering::SeqCst) { break; }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            if let Err(error) = handle_daemon_http_connection(stream, state).await {
                                tracing::warn!("daemon HTTP connection failed: {}", error);
                            }
                        });
                    }
                    Err(error) => tracing::warn!("daemon HTTP accept failed: {}", error),
                }
            }
        }
    }
    Ok(())
}

/// Authenticated local client for a running daemon.
pub struct DaemonClient {
    base_url: String,
    token: String,
    http: reqwest::Client,
}

impl DaemonClient {
    pub async fn connect(config: &crate::config::MempalaceConfig) -> Result<Self> {
        let state_dir = daemon_state_dir(Path::new(&config.palace_path), &config.config_dir);
        let endpoint_text = std::fs::read_to_string(state_dir.join("endpoint.json"))
            .context("daemon endpoint not found")?;
        let endpoint: Value =
            serde_json::from_str(&endpoint_text).context("invalid daemon endpoint")?;
        let host = endpoint
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("127.0.0.1");
        let port = endpoint
            .get("port")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("daemon endpoint missing port"))?;
        let token = std::fs::read_to_string(state_dir.join("token"))
            .context("daemon token not found")?
            .trim()
            .to_string();
        let client = Self {
            base_url: format!("http://{}:{}", host, port),
            token,
            http: reqwest::Client::new(),
        };
        client.health().await?;
        Ok(client)
    }

    async fn json_response(response: reqwest::Response) -> Result<Value> {
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                .unwrap_or(text);
            bail!("daemon request failed with {}: {}", status, message);
        }
        serde_json::from_str(&text).context("daemon returned non-JSON response")
    }

    pub async fn health(&self) -> Result<Value> {
        let response = self
            .http
            .get(format!("{}/health", self.base_url))
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .context("daemon health request failed")?;
        Self::json_response(response).await
    }

    pub async fn submit(
        &self,
        kind: &str,
        payload: Value,
        dedupe_key: Option<&str>,
        priority: i64,
    ) -> Result<JobRecord> {
        let body = serde_json::json!({
            "kind": kind,
            "payload": payload,
            "dedupe_key": dedupe_key,
            "priority": priority,
        });
        let response = self
            .http
            .post(format!("{}/jobs", self.base_url))
            .bearer_auth(&self.token)
            .json(&body)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .context("daemon job submission failed")?;
        let value = Self::json_response(response).await?;
        let job = value
            .get("job")
            .cloned()
            .ok_or_else(|| anyhow!("daemon response missing job"))?;
        Ok(serde_json::from_value(job)?)
    }

    pub async fn get_job(&self, job_id: &str) -> Result<JobRecord> {
        let response = self
            .http
            .get(format!("{}/jobs/{}", self.base_url, job_id))
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(3))
            .send()
            .await?;
        let value = Self::json_response(response).await?;
        let job = value
            .get("job")
            .cloned()
            .ok_or_else(|| anyhow!("daemon response missing job"))?;
        Ok(serde_json::from_value(job)?)
    }

    pub async fn list_jobs(&self, limit: usize) -> Result<Vec<JobRecord>> {
        let response = self
            .http
            .get(format!("{}/jobs?limit={}", self.base_url, limit))
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(3))
            .send()
            .await?;
        let value = Self::json_response(response).await?;
        let jobs = value
            .get("jobs")
            .cloned()
            .ok_or_else(|| anyhow!("daemon response missing jobs"))?;
        Ok(serde_json::from_value(jobs)?)
    }

    pub async fn wait(
        &self,
        job_id: &str,
        timeout: Duration,
        stop_on_lock_deferral: bool,
    ) -> Result<JobRecord> {
        let started = Instant::now();
        loop {
            let job = self.get_job(job_id).await?;
            if job.terminal() || (stop_on_lock_deferral && job_deferred_by_lock(&job)) {
                return Ok(job);
            }
            if started.elapsed() >= timeout {
                bail!("timed out waiting for daemon job {}", job_id);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

pub async fn daemon_available(config: &crate::config::MempalaceConfig) -> bool {
    DaemonClient::connect(config).await.is_ok()
}

/// Submit a job to the authenticated daemon queue and optionally wait for it.
/// The caller chooses daemon routing first; submission itself never silently
/// falls back to direct writes.
pub async fn submit_job(
    kind: &str,
    payload: Value,
    config: &crate::config::MempalaceConfig,
    wait: bool,
    timeout: Option<Duration>,
) -> Result<JobRecord> {
    let client = DaemonClient::connect(config).await?;
    let job = client.submit(kind, payload, None, 0).await?;
    if !wait {
        return Ok(job);
    }
    client
        .wait(&job.id, timeout.unwrap_or(DEFAULT_WAIT_TIMEOUT), true)
        .await
}

/// In-process background worker for Mempalace.
///
/// `Daemon` manages a PID file under `config_dir/daemon/<palace_key>/pid` and
/// spawns a tokio background task that ticks at a configured interval. Each tick
/// increments a heartbeat counter and optionally runs a caller-supplied
/// maintenance task on the blocking thread pool so that slow sync/prune work
/// does not starve the async runtime.
pub struct Daemon {
    palace_path: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    pid_path: PathBuf,
    interval: Duration,
    maintenance: Option<MaintenanceTask>,
    bind_addr: String,
    lock_defer_backoff: Duration,
    shutdown: Arc<Notify>,
    shutdown_flag: Arc<AtomicBool>,
    job_wake: Arc<Notify>,
    handle: Option<JoinHandle<()>>,
    job_worker_handle: Option<JoinHandle<()>>,
    http_handle: Option<JoinHandle<()>>,
    heartbeat: Arc<AtomicU64>,
}

impl Daemon {
    /// Build a new daemon from the supplied configuration.
    pub fn new(config: DaemonConfig) -> Self {
        let state_dir = config
            .config_dir
            .join("daemon")
            .join(palace_key(&config.palace_path));
        let pid_path = state_dir.join(PID_FILE_NAME);
        Self {
            palace_path: config.palace_path,
            config_dir: config.config_dir,
            state_dir,
            pid_path,
            interval: config.interval,
            maintenance: config.maintenance,
            bind_addr: config.bind_addr,
            lock_defer_backoff: config.lock_defer_backoff,
            shutdown: Arc::new(Notify::new()),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            job_wake: Arc::new(Notify::new()),
            handle: None,
            job_worker_handle: None,
            http_handle: None,
            heartbeat: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Number of heartbeat ticks that have elapsed since the daemon started.
    pub fn heartbeat_count(&self) -> u64 {
        self.heartbeat.load(Ordering::SeqCst)
    }

    /// Start the daemon background loop.
    ///
    /// Idempotent: if the daemon is already running, this returns `Ok(())`
    /// without spawning a second task.
    pub async fn start(&mut self) -> Result<()> {
        if self.handle.as_ref().is_some_and(|h| !h.is_finished()) {
            tracing::warn!("daemon already running for {}", self.palace_path.display());
            return Ok(());
        }

        self.shutdown_flag.store(false, Ordering::SeqCst);
        let pid = std::process::id();
        write_pid_file(&self.pid_path, pid).await?;
        self.heartbeat.store(0, Ordering::SeqCst);

        let shutdown = Arc::clone(&self.shutdown);
        let interval = self.interval;
        let maintenance = self.maintenance.clone();
        let heartbeat = Arc::clone(&self.heartbeat);
        let handle = tokio::spawn(run_loop(shutdown, interval, maintenance, heartbeat));
        self.handle = Some(handle);

        // Durable queue + authenticated local HTTP listener. The queue schema
        // and lock deferral behavior mirror upstream `mempalace/daemon.py`.
        let queue_path = self.state_dir.join("queue.sqlite3");
        let store = QueueStore::new(&queue_path)?;
        store.recover_running()?;
        for path in [
            queue_path.clone(),
            self.state_dir.join("queue.sqlite3-wal"),
            self.state_dir.join("queue.sqlite3-shm"),
        ] {
            if path.exists() {
                chmod_private(&path, 0o600);
            }
        }
        let token = ensure_token(&self.state_dir)?;
        let listener = TcpListener::bind(&self.bind_addr)
            .await
            .with_context(|| format!("failed to bind daemon listener {}", self.bind_addr))?;
        let local_addr = listener.local_addr()?;
        let endpoint = serde_json::json!({
            "host": local_addr.ip().to_string(),
            "port": local_addr.port(),
            "pid": pid,
            "palace_path": self.palace_path,
            "started_at": chrono::Utc::now().to_rfc3339(),
        });
        std::fs::create_dir_all(&self.state_dir)?;
        let endpoint_path = self.state_dir.join("endpoint.json");
        std::fs::write(&endpoint_path, serde_json::to_string_pretty(&endpoint)?)?;
        chmod_private(&endpoint_path, 0o600);

        let http_state = Arc::new(HttpState {
            token,
            palace_path: self.palace_path.clone(),
            store: store.clone(),
            job_wake: Arc::clone(&self.job_wake),
            shutdown_flag: Arc::clone(&self.shutdown_flag),
            shutdown: Arc::clone(&self.shutdown),
        });
        let http_state_task = Arc::clone(&http_state);
        self.http_handle = Some(tokio::spawn(async move {
            if let Err(error) = run_daemon_http_server(listener, http_state_task).await {
                tracing::error!("daemon HTTP server failed: {}", error);
            }
        }));
        self.job_worker_handle = Some(tokio::spawn(job_worker_loop(
            store,
            self.palace_path.clone(),
            self.config_dir.clone(),
            self.lock_defer_backoff,
            Arc::clone(&self.shutdown_flag),
            Arc::clone(&self.shutdown),
            Arc::clone(&self.job_wake),
        )));

        tracing::info!(
            "daemon started (pid {}) for {} on {}",
            pid,
            self.palace_path.display(),
            local_addr
        );
        Ok(())
    }

    /// Stop the daemon background loop and remove the PID file.
    ///
    /// Returns `Ok(())` if the daemon is already stopped.
    pub async fn stop(&mut self) -> Result<()> {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.shutdown.notify_waiters();
        let timeout = Duration::from_secs(5);
        for (label, handle) in [
            ("maintenance", self.handle.take()),
            ("job worker", self.job_worker_handle.take()),
            ("http", self.http_handle.take()),
        ] {
            if let Some(handle) = handle {
                match tokio::time::timeout(timeout, handle).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::error!("daemon {} task failed: {}", label, e),
                    Err(_) => tracing::warn!(
                        "daemon {} task did not stop within {:?}, detaching",
                        label,
                        timeout
                    ),
                }
            }
        }
        remove_pid_file(&self.pid_path).await?;
        let endpoint = self.state_dir.join("endpoint.json");
        if endpoint.exists() {
            let _ = std::fs::remove_file(endpoint);
        }
        tracing::info!("daemon stopped for {}", self.palace_path.display());
        Ok(())
    }

    /// Restart the daemon: stop then start.
    pub async fn restart(&mut self) -> Result<()> {
        self.stop().await?;
        self.start().await
    }

    /// Return the current daemon status.
    pub async fn status(&self) -> Result<DaemonStatus> {
        let pid = read_pid_file(&self.pid_path).await?;
        let running = self.handle.as_ref().is_some_and(|h| !h.is_finished());
        Ok(DaemonStatus {
            running,
            pid,
            palace_path: self.palace_path.to_string_lossy().to_string(),
            interval_seconds: self.interval.as_secs(),
        })
    }

    /// Return recent daemon jobs, newest first.
    pub async fn list_jobs(&self) -> Result<Vec<DaemonJob>> {
        let queue = self.state_dir.join("queue.sqlite3");
        if !queue.exists() {
            return Ok(Vec::new());
        }
        let jobs = QueueStore::new(queue)?.list(20)?;
        Ok(jobs
            .into_iter()
            .map(|job| DaemonJob {
                id: job.id,
                kind: job.kind,
                status: job.state,
            })
            .collect())
    }

    /// Wait until the daemon is running, up to the supplied timeout.
    ///
    /// This is a thin wrapper around [`Daemon::status`] that polls until the
    /// background task is active or the timeout elapses.
    pub async fn wait(&self, timeout: Duration) -> Result<DaemonStatus> {
        let start = std::time::Instant::now();
        let poll = Duration::from_millis(50);
        loop {
            let status = self.status().await?;
            if status.running {
                return Ok(status);
            }
            if start.elapsed() >= timeout {
                anyhow::bail!("daemon did not become running within {:?}", timeout);
            }
            tokio::time::sleep(poll).await;
        }
    }

    /// Path to the palace served by this daemon.
    pub fn palace_path(&self) -> &Path {
        &self.palace_path
    }

    /// Path to the PID file.
    pub fn pid_path(&self) -> &Path {
        &self.pid_path
    }

    /// Directory used for daemon state files.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.handle.is_some() || self.job_worker_handle.is_some() || self.http_handle.is_some() {
            self.shutdown_flag.store(true, Ordering::SeqCst);
            self.shutdown.notify_waiters();
            let _ = std::fs::remove_file(&self.pid_path);
            let _ = std::fs::remove_file(self.state_dir.join("endpoint.json"));
        }
    }
}

async fn run_loop(
    shutdown: Arc<Notify>,
    interval_duration: Duration,
    maintenance: Option<MaintenanceTask>,
    heartbeat: Arc<AtomicU64>,
) {
    let mut ticker = interval(interval_duration);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Skip the immediate first tick so the first maintenance run is after `interval_duration`.
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            _ = ticker.tick() => {
                heartbeat.fetch_add(1, Ordering::SeqCst);
                if let Some(task) = maintenance.as_ref() {
                    let task = Arc::clone(task);
                    match tokio::task::spawn_blocking(move || task()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => tracing::error!("daemon maintenance task failed: {}", e),
                        Err(e) => tracing::error!("daemon maintenance task panicked: {}", e),
                    }
                }
            }
        }
    }
}

async fn write_pid_file(path: &Path, pid: u32) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed to create daemon state dir: {}", parent.display()))?;
    }
    let temp_path = path.with_extension("tmp");
    let mut file = fs::File::create(&temp_path)
        .await
        .with_context(|| format!("failed to create pid temp file: {}", temp_path.display()))?;
    file.write_all(pid.to_string().as_bytes())
        .await
        .with_context(|| "failed to write pid")?;
    file.flush()
        .await
        .with_context(|| "failed to flush pid file")?;
    drop(file);
    fs::rename(&temp_path, path)
        .await
        .with_context(|| format!("failed to rename pid file to {}", path.display()))?;
    Ok(())
}

async fn read_pid_file(path: &Path) -> Result<Option<u32>> {
    if !path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(path)
        .await
        .with_context(|| format!("failed to read pid file: {}", path.display()))?;
    let pid = content
        .trim()
        .parse::<u32>()
        .with_context(|| format!("invalid pid file contents: {}", content))?;
    Ok(Some(pid))
}

async fn remove_pid_file(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_file(path)
            .await
            .with_context(|| format!("failed to remove pid file: {}", path.display()))?;
    }
    Ok(())
}

/// Return the default Mempalace config directory (`~/.mempalace` on Unix,
/// `%USERPROFILE%\.mempalace` on Windows, or `.` if neither is set).
pub fn default_config_dir() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".mempalace")
}

/// Stable key derived from the palace path, used to partition daemon state.
fn palace_key(palace_path: &Path) -> String {
    let normalized = palace_path.to_string_lossy().to_lowercase();
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    let result = hasher.finalize();
    hex::encode(&result[..12])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use tempfile::tempdir;
    use tokio::time::{sleep, Duration};

    #[test]
    fn test_palace_key_is_stable_and_short() {
        let path = Path::new("/home/user/.mempalace/palace");
        let key1 = palace_key(path);
        let key2 = palace_key(path);
        assert_eq!(key1, key2);
        assert_eq!(key1.len(), 24);
        assert!(key1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_palace_key_is_case_insensitive() {
        let lower = palace_key(Path::new("/home/user/.mempalace/palace"));
        let upper = palace_key(Path::new("/HOME/USER/.MEMPALACE/PALACE"));
        assert_eq!(lower, upper);
    }

    #[test]
    fn test_default_config_dir_contains_mempalace() {
        let dir = default_config_dir();
        let s = dir.to_string_lossy();
        assert!(s.contains(".mempalace"), "expected .mempalace in {}", s);
    }

    #[test]
    fn test_daemon_config_builder() {
        let config = DaemonConfig::new(PathBuf::from("/palace"), PathBuf::from("/config"))
            .with_interval(Duration::from_secs(30))
            .with_maintenance(Arc::new(|| Ok(())));
        assert_eq!(config.palace_path, PathBuf::from("/palace"));
        assert_eq!(config.config_dir, PathBuf::from("/config"));
        assert_eq!(config.interval, Duration::from_secs(30));
        assert!(config.maintenance.is_some());
    }

    #[tokio::test]
    async fn test_pid_file_read_write_and_remove() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pid");

        write_pid_file(&path, 42).await.unwrap();
        assert!(path.exists());
        assert_eq!(read_pid_file(&path).await.unwrap(), Some(42));

        remove_pid_file(&path).await.unwrap();
        assert!(!path.exists());
        assert_eq!(read_pid_file(&path).await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_daemon_start_stop_removes_pid_file() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"))
            .with_interval(Duration::from_millis(10));
        let mut daemon = Daemon::new(config);

        daemon.start().await.unwrap();
        assert!(daemon.pid_path().exists());
        let status = daemon.status().await.unwrap();
        assert!(status.running);
        assert_eq!(status.pid, Some(std::process::id()));

        daemon.stop().await.unwrap();
        assert!(!daemon.pid_path().exists());
        let status = daemon.status().await.unwrap();
        assert!(!status.running);
        assert_eq!(status.pid, None);
    }

    #[tokio::test]
    async fn test_daemon_heartbeat_counts_ticks() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"))
            .with_interval(Duration::from_millis(10));
        let mut daemon = Daemon::new(config);

        daemon.start().await.unwrap();
        sleep(Duration::from_millis(120)).await;
        daemon.stop().await.unwrap();

        let count = daemon.heartbeat_count();
        assert!(count >= 2, "expected at least 2 heartbeats, got {}", count);
    }

    #[tokio::test]
    async fn test_daemon_maintenance_task_runs() {
        let dir = tempdir().unwrap();
        let counter = Arc::new(AtomicU64::new(0));
        let counter_clone = Arc::clone(&counter);
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"))
            .with_interval(Duration::from_millis(10))
            .with_maintenance(Arc::new(move || {
                counter_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }));
        let mut daemon = Daemon::new(config);

        daemon.start().await.unwrap();
        sleep(Duration::from_millis(80)).await;
        daemon.stop().await.unwrap();

        let count = counter.load(Ordering::SeqCst);
        assert!(
            count >= 1,
            "expected maintenance to run at least once, got {}",
            count
        );
    }

    #[tokio::test]
    async fn test_daemon_maintenance_failure_is_non_fatal() {
        let dir = tempdir().unwrap();
        let counter = Arc::new(AtomicU64::new(0));
        let counter_clone = Arc::clone(&counter);
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"))
            .with_interval(Duration::from_millis(10))
            .with_maintenance(Arc::new(move || {
                counter_clone.fetch_add(1, Ordering::SeqCst);
                Err(anyhow::anyhow!("maintenance failure"))
            }));
        let mut daemon = Daemon::new(config);

        daemon.start().await.unwrap();
        sleep(Duration::from_millis(80)).await;
        let status = daemon.status().await.unwrap();
        assert!(status.running);
        daemon.stop().await.unwrap();

        let count = counter.load(Ordering::SeqCst);
        assert!(count >= 1, "expected maintenance attempts, got {}", count);
    }

    #[tokio::test]
    async fn test_daemon_double_start_is_idempotent() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"))
            .with_interval(Duration::from_millis(10));
        let mut daemon = Daemon::new(config);

        daemon.start().await.unwrap();
        daemon.start().await.unwrap(); // should not spawn a second task

        let status = daemon.status().await.unwrap();
        assert!(status.running);
        daemon.stop().await.unwrap();
    }

    #[tokio::test]
    async fn test_daemon_stop_when_not_running_is_ok() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"));
        let mut daemon = Daemon::new(config);

        daemon.stop().await.unwrap();
        let status = daemon.status().await.unwrap();
        assert!(!status.running);
        assert_eq!(status.pid, None);
    }

    #[tokio::test]
    async fn test_daemon_restart() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"))
            .with_interval(Duration::from_millis(10));
        let mut daemon = Daemon::new(config);

        daemon.start().await.unwrap();
        let before = daemon.status().await.unwrap();
        assert!(before.running);

        daemon.restart().await.unwrap();
        let after = daemon.status().await.unwrap();
        assert!(after.running);
        assert!(daemon.pid_path().exists());

        daemon.stop().await.unwrap();
    }

    #[tokio::test]
    async fn test_daemon_drop_notifies_shutdown_and_removes_pid() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"))
            .with_interval(Duration::from_millis(10));
        let mut daemon = Daemon::new(config);

        daemon.start().await.unwrap();
        let pid_path = daemon.pid_path().to_path_buf();
        assert!(pid_path.exists());

        drop(daemon);
        assert!(
            !pid_path.exists(),
            "pid file should be removed when daemon is dropped"
        );
    }

    #[tokio::test]
    async fn test_daemon_status_json_roundtrip() {
        let status = DaemonStatus {
            running: true,
            pid: Some(1234),
            palace_path: "/palace".into(),
            interval_seconds: 30,
        };
        let json = serde_json::to_string(&status).unwrap();
        let back: DaemonStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(status, back);
    }

    #[tokio::test]
    async fn test_daemon_list_jobs_empty() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"));
        let daemon = Daemon::new(config);
        let jobs = daemon.list_jobs().await.unwrap();
        assert!(jobs.is_empty());
    }

    #[tokio::test]
    async fn test_daemon_wait_becomes_running() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"))
            .with_interval(Duration::from_millis(10));
        let mut daemon = Daemon::new(config);

        daemon.start().await.unwrap();
        let status = daemon.wait(Duration::from_secs(1)).await.unwrap();
        assert!(status.running);
        daemon.stop().await.unwrap();
    }

    #[tokio::test]
    async fn test_daemon_wait_times_out_when_not_started() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::new(dir.path().join("palace"), dir.path().join("mempalace"));
        let daemon = Daemon::new(config);
        assert!(daemon.wait(Duration::from_millis(50)).await.is_err());
    }

    #[test]
    fn test_queue_store_persists_jobs_and_dedupes_active_work() {
        let dir = tempdir().unwrap();
        let queue_path = dir.path().join("queue.sqlite3");
        let payload = serde_json::json!({"source":"fixture","palace_path":"palace"});
        let store = QueueStore::new(&queue_path).unwrap();
        let job = store
            .enqueue("mine", payload.clone(), Some("dedupe"), 3)
            .unwrap();
        assert_eq!(job.state, "queued");
        assert_eq!(job.priority, 3);

        let duplicate = store
            .enqueue("mine", payload.clone(), Some("dedupe"), 0)
            .unwrap();
        assert_eq!(duplicate.id, job.id);

        let reopened = QueueStore::new(&queue_path).unwrap();
        let persisted = reopened.get(&job.id).unwrap();
        assert_eq!(persisted.payload["source"], "fixture");
        assert_eq!(persisted.state, "queued");
    }

    #[test]
    fn test_queue_defer_refunds_attempt_and_preserves_lock_reason() {
        let dir = tempdir().unwrap();
        let store = QueueStore::new(dir.path().join("queue.sqlite3")).unwrap();
        let job = store
            .enqueue("mine", serde_json::json!({}), None, 0)
            .unwrap();
        let claimed = store.claim_next(&HashSet::new()).unwrap().unwrap();
        assert_eq!(claimed.attempts, 1);

        let deferred = store
            .defer(
                &job.id,
                claimed.started_at.as_deref(),
                serde_json::json!({
                    "error_class": crate::write_routing::LOCK_REFUSAL_ERROR_CLASS,
                    "message": "held",
                }),
            )
            .unwrap();
        assert_eq!(deferred.state, "queued");
        assert_eq!(deferred.attempts, 0);
        assert!(job_deferred_by_lock(&deferred));

        let reclaimed = store.claim_next(&HashSet::new()).unwrap().unwrap();
        assert_eq!(reclaimed.attempts, 1);
        assert!(reclaimed.error.is_none());
    }
}
