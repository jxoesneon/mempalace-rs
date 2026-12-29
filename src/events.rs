//! Durable append-only coordination event log (RFC 003) with RFC 004
//! multi-master provenance and replication primitives.
//!
//! Ported from upstream `mempalace/logstream.py`, `mempalace/replica.py`, and
//! `mempalace/tasks.py` at MemPalace/mempalace develop v3.13.0. Storage is a
//! palace-local `logstream.sqlite3` in WAL mode; no vector index is opened.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use rusqlite::{params, params_from_iter, Connection};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::artifacts;
use crate::hlc::{self, HybridLogicalClock};

pub const LOGSTREAM_DB_FILENAME: &str = "logstream.sqlite3";
pub const DEFAULT_MAX_BODY_BYTES: usize = 256 * 1024;
pub const MAX_METADATA_BYTES: usize = 64 * 1024;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 300_000;
pub const MAX_LIST_LIMIT: usize = 500;
pub const DEFAULT_LIST_LIMIT: usize = 50;
pub const MAX_ORIGIN_SEQ: i64 = (1_i64 << 53) - 1;

const EVENT_STATUSES: [&str; 7] = [
    "open",
    "claimed",
    "ready",
    "applied",
    "blocked",
    "failed",
    "superseded",
];

fn utc_now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0_u8; bytes];
    rand::fill(&mut buf);
    hex::encode(buf)
}

fn new_id(prefix: &str) -> String {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S");
    format!("{prefix}_{stamp}_{}", random_hex(6))
}

fn valid_replica_id(value: &str) -> bool {
    let hex_len = value.strip_prefix("rep_").map(str::len) == Some(12)
        || value.strip_prefix("rep_").map(str::len) == Some(32);
    hex_len
        && value.strip_prefix("rep_").is_some_and(|rest| {
            rest.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
}

/// Return this palace's stable RFC 004 replica id, minting `replica.json` on
/// first use. Corrupt identities fail loudly rather than forking provenance.
pub fn get_replica_id(palace_path: &Path) -> Result<String> {
    let path = palace_path.join("replica.json");
    if path.exists() {
        let raw = fs::read_to_string(&path)?;
        let data: Value = serde_json::from_str(&raw).map_err(|err| {
            anyhow!(
                "{} is corrupt ({err}); refusing to mint a second replica identity for this palace — restore or delete the file explicitly",
                path.display()
            )
        })?;
        let replica_id = data.get("replica_id").and_then(Value::as_str).ok_or_else(|| {
            anyhow!(
                "{} is corrupt (missing replica_id); refusing to mint a second replica identity for this palace — restore or delete the file explicitly",
                path.display()
            )
        })?;
        if !valid_replica_id(replica_id) {
            return Err(anyhow!(
                "{} holds an invalid replica_id {replica_id:?}; refusing to mint a second identity — restore or delete the file explicitly",
                path.display()
            ));
        }
        return Ok(replica_id.to_string());
    }
    fs::create_dir_all(palace_path)?;
    let replica_id = format!("rep_{}", random_hex(16));
    let payload = serde_json::to_string_pretty(&json!({
        "replica_id": replica_id,
        "minted_at_note": "RFC 004 step 0"
    }))? + "\n";
    let tmp = palace_path.join("replica.json.tmp");
    fs::write(&tmp, payload)?;
    fs::rename(&tmp, &path)?;
    Ok(replica_id)
}

fn has_control_chars(value: &str) -> bool {
    value.chars().any(|ch| ch.is_control())
}

fn sanitize_routing(value: Option<&str>, field: &str, required: bool) -> Result<Option<String>> {
    let Some(raw) = value else {
        if required {
            return Err(anyhow!("{field} must be a non-empty string"));
        }
        return Ok(None);
    };
    if raw.is_empty() {
        if required {
            return Err(anyhow!("{field} must be a non-empty string"));
        }
        return Ok(None);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("{field} must be a non-empty string"));
    }
    if trimmed.chars().count() > 256 {
        return Err(anyhow!("{field} exceeds maximum length of 256 characters"));
    }
    if has_control_chars(trimmed) {
        return Err(anyhow!("{field} contains control characters"));
    }
    Ok(Some(trimmed.to_string()))
}

fn required_routing(value: &str, field: &str) -> Result<String> {
    sanitize_routing(Some(value), field, true)?
        .ok_or_else(|| anyhow!("{field} must be a non-empty string"))
}

fn sanitize_event_type(value: &str) -> Result<String> {
    let value = value.trim();
    let first_valid = value
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    let valid = !value.is_empty() && value.len() <= 64 && first_valid;
    let valid = valid
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        });
    if !valid {
        return Err(anyhow!(
            "type={value:?} is not a valid event type (lowercase letters, digits, '.', '_', '-'; max 64 chars)"
        ));
    }
    Ok(value.to_string())
}

fn iso_date_valid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
    {
        return false;
    }
    let year = value[0..4].parse::<i32>().ok();
    let month = value[5..7].parse::<u32>().ok();
    let day = value[8..10].parse::<u32>().ok();
    match (year, month, day) {
        (Some(year), Some(month), Some(day)) => {
            year >= 1 && chrono::NaiveDate::from_ymd_opt(year, month, day).is_some()
        }
        _ => false,
    }
}

fn iso_utc_datetime_normalised(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    if bytes.len() != 20 && bytes.len() != 25 {
        return None;
    }
    let suffix = &bytes[19..];
    if suffix != b"Z" && suffix != b"+00:00" {
        return None;
    }
    let stamp = &bytes[..19];
    if stamp[10] != b'T' || stamp[13] != b':' || stamp[16] != b':' {
        return None;
    }
    if !stamp
        .iter()
        .enumerate()
        .all(|(index, byte)| matches!(index, 4 | 7 | 10 | 13 | 16) || byte.is_ascii_digit())
    {
        return None;
    }
    let stamp = std::str::from_utf8(stamp).ok()?;
    if !iso_date_valid(&stamp[..10]) {
        return None;
    }
    let hour = stamp[11..13].parse::<u32>().ok()?;
    let minute = stamp[14..16].parse::<u32>().ok()?;
    let second = stamp[17..19].parse::<u32>().ok()?;
    chrono::NaiveTime::from_hms_opt(hour, minute, second)?;
    Some(format!("{}Z", &stamp[..19]))
}

fn sanitize_iso_temporal(value: Option<&str>, field: &str) -> Result<Option<String>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let value = raw.trim();
    if iso_date_valid(value) {
        return Ok(Some(value.to_string()));
    }
    if let Some(normalised) = iso_utc_datetime_normalised(value) {
        return Ok(Some(normalised));
    }
    Err(anyhow!(
        "{field}={value:?} is not a valid ISO-8601 date or UTC datetime (expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ)"
    ))
}

fn sanitize_status(value: Option<&str>) -> Result<Option<String>> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if EVENT_STATUSES.contains(&value) {
        Ok(Some(value.to_string()))
    } else {
        Err(anyhow!(
            "status={value:?} is not one of: {}",
            EVENT_STATUSES.join(", ")
        ))
    }
}

fn sanitize_body(value: Option<&str>, max_bytes: usize) -> Result<String> {
    let value = value.unwrap_or("");
    if value.contains('\0') {
        return Err(anyhow!("body contains null bytes"));
    }
    let size = value.as_bytes().len();
    if size > max_bytes {
        return Err(anyhow!(
            "body is {size} bytes; maximum is {max_bytes} bytes"
        ));
    }
    Ok(value.to_string())
}

fn sanitize_metadata(value: Option<&Value>) -> Result<String> {
    let Some(value) = value else {
        return Ok("{}".to_string());
    };
    if value.is_null() {
        return Ok("{}".to_string());
    }
    if !value.is_object() {
        return Err(anyhow!("metadata must be an object"));
    }
    let encoded = serde_json::to_string(value)?;
    if encoded.as_bytes().len() > MAX_METADATA_BYTES {
        return Err(anyhow!(
            "metadata exceeds maximum size of {MAX_METADATA_BYTES} bytes"
        ));
    }
    Ok(encoded)
}

fn sanitize_origin_seq(value: &Value) -> Result<i64> {
    let seq = value.as_i64().ok_or_else(|| {
        anyhow!("origin_seq={value} is not an integer between 1 and {MAX_ORIGIN_SEQ}")
    })?;
    if !(1..=MAX_ORIGIN_SEQ).contains(&seq) {
        return Err(anyhow!(
            "origin_seq={value} is not an integer between 1 and {MAX_ORIGIN_SEQ}"
        ));
    }
    Ok(seq)
}

fn sanitize_hlc(value: &str) -> Result<String> {
    let text = required_routing(value, "hlc")?;
    hlc::parse(&text)?;
    Ok(text)
}

fn task_slug(value: &str, fallback: &str) -> String {
    let mut slug = String::new();
    let mut last_underscore = false;
    for ch in value.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            last_underscore = false;
        } else if !last_underscore {
            slug.push('_');
            last_underscore = true;
        }
    }
    let slug = slug.trim_matches('_').chars().take(40).collect::<String>();
    let slug = slug.trim_end_matches('_');
    if slug.is_empty() {
        fallback.to_string()
    } else {
        slug.to_string()
    }
}

pub fn task_handoff(correlation_id: &str, agent: &str) -> String {
    format!(
        "Open MemPalace task {correlation_id} as {agent}. Claim it, follow its exact definition of done, and deliver through the logstream."
    )
}

fn validate_task_base_commit(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(anyhow!("task base commit must not be empty"));
    }
    if !(7..=64).contains(&value.len()) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(anyhow!(
            "task base commit must be a hexadecimal Git object id (at least 7 characters), not a branch or tag"
        ));
    }
    Ok(value.to_lowercase())
}

#[derive(Debug, Clone, Default)]
pub struct EventAppend {
    pub event_type: String,
    pub stream: String,
    pub room: String,
    pub topic: Option<String>,
    pub from_agent: String,
    pub to_agent: Option<String>,
    pub correlation_id: Option<String>,
    pub branch: Option<String>,
    pub base_commit: Option<String>,
    pub status: Option<String>,
    pub body: String,
    pub metadata: Option<Value>,
    pub artifact_ids: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct EventFilter {
    pub stream: Option<String>,
    pub room: Option<String>,
    pub topic: Option<String>,
    pub event_type: Option<String>,
    pub to_agent: Option<String>,
    pub from_agent: Option<String>,
    pub correlation_id: Option<String>,
    pub status: Option<String>,
    pub since_event_id: Option<String>,
    pub before_event_id: Option<String>,
    pub since_created_at: Option<String>,
    pub order: Option<String>,
}

struct Inner {
    conn: Mutex<Connection>,
    clock: Mutex<HybridLogicalClock>,
    notify: Notify,
    replica_id: String,
    max_body_bytes: usize,
    max_artifact_bytes: usize,
}

/// Cloneable handle to one palace-local durable logstream.
#[derive(Clone)]
pub struct Logstream {
    inner: Arc<Inner>,
    pub db_path: PathBuf,
}

impl Logstream {
    pub fn new(db_path: impl Into<PathBuf>) -> Result<Self> {
        Self::with_limits(
            db_path,
            DEFAULT_MAX_BODY_BYTES,
            artifacts::DEFAULT_MAX_ARTIFACT_BYTES,
            None,
        )
    }

    pub fn with_limits(
        db_path: impl Into<PathBuf>,
        max_body_bytes: usize,
        max_artifact_bytes: usize,
        replica_id: Option<String>,
    ) -> Result<Self> {
        let db_path = db_path.into();
        let parent = db_path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let replica_id = match replica_id {
            Some(id) => id,
            None => get_replica_id(parent)?,
        };
        let conn = Connection::open(&db_path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS events (
                id TEXT PRIMARY KEY,
                type TEXT NOT NULL,
                stream TEXT NOT NULL,
                room TEXT NOT NULL,
                topic TEXT,
                from_agent TEXT NOT NULL,
                to_agent TEXT,
                correlation_id TEXT,
                branch TEXT,
                base_commit TEXT,
                status TEXT,
                body TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                metadata_json TEXT NOT NULL DEFAULT '{}',
                origin_replica TEXT,
                origin_seq INTEGER,
                hlc TEXT
            );
            CREATE INDEX IF NOT EXISTS events_stream_created_idx ON events(stream, created_at);
            CREATE INDEX IF NOT EXISTS events_correlation_rowid_idx ON events(correlation_id);
            CREATE INDEX IF NOT EXISTS events_to_agent_rowid_idx ON events(to_agent);
            CREATE INDEX IF NOT EXISTS events_topic_rowid_idx ON events(topic);
            CREATE INDEX IF NOT EXISTS events_type_rowid_idx ON events(type);
            CREATE UNIQUE INDEX IF NOT EXISTS events_origin_seq_idx ON events(origin_replica, origin_seq);
            CREATE INDEX IF NOT EXISTS events_hlc_idx ON events(hlc);

            CREATE TABLE IF NOT EXISTS artifacts (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                sha256 TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                content TEXT NOT NULL,
                created_by TEXT NOT NULL,
                created_at TEXT NOT NULL,
                metadata_json TEXT NOT NULL DEFAULT '{}',
                origin_replica TEXT
            );
            CREATE INDEX IF NOT EXISTS artifacts_sha256_idx ON artifacts(sha256);

            CREATE TABLE IF NOT EXISTS event_artifacts (
                event_id TEXT NOT NULL,
                artifact_id TEXT NOT NULL,
                PRIMARY KEY (event_id, artifact_id)
            );
            ",
        )?;
        let mut newest_valid: Option<String> = None;
        {
            let mut stmt =
                conn.prepare("SELECT hlc FROM events WHERE hlc IS NOT NULL ORDER BY hlc DESC")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for stamp in rows.flatten() {
                if hlc::parse(&stamp).is_ok() {
                    newest_valid = Some(stamp);
                    break;
                }
            }
        }
        let clock = HybridLogicalClock::new(&replica_id, newest_valid.as_deref());
        Ok(Self {
            inner: Arc::new(Inner {
                conn: Mutex::new(conn),
                clock: Mutex::new(clock),
                notify: Notify::new(),
                replica_id,
                max_body_bytes,
                max_artifact_bytes,
            }),
            db_path,
        })
    }

    pub fn for_palace_dir(palace_dir: &Path) -> Result<Self> {
        Self::new(palace_dir.join(LOGSTREAM_DB_FILENAME))
    }

    pub fn replica_id(&self) -> &str {
        &self.inner.replica_id
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.inner
            .conn
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn notify_append(&self) {
        self.inner.notify.notify_waiters();
    }

    fn event_dict(row: &rusqlite::Row<'_>, artifact_ids: Vec<String>) -> rusqlite::Result<Value> {
        let metadata_json: String = row.get("metadata_json")?;
        let metadata = serde_json::from_str(&metadata_json).unwrap_or_else(|_| json!({}));
        Ok(json!({
            "id": row.get::<_, String>("id")?,
            "seq": row.get::<_, i64>("rowid")?,
            "origin_replica": row.get::<_, Option<String>>("origin_replica")?,
            "origin_seq": row.get::<_, Option<i64>>("origin_seq")?,
            "hlc": row.get::<_, Option<String>>("hlc")?,
            "type": row.get::<_, String>("type")?,
            "stream": row.get::<_, String>("stream")?,
            "room": row.get::<_, String>("room")?,
            "topic": row.get::<_, Option<String>>("topic")?,
            "from_agent": row.get::<_, String>("from_agent")?,
            "to_agent": row.get::<_, Option<String>>("to_agent")?,
            "correlation_id": row.get::<_, Option<String>>("correlation_id")?,
            "branch": row.get::<_, Option<String>>("branch")?,
            "base_commit": row.get::<_, Option<String>>("base_commit")?,
            "status": row.get::<_, Option<String>>("status")?,
            "artifact_ids": artifact_ids,
            "body": row.get::<_, String>("body")?,
            "created_at": row.get::<_, String>("created_at")?,
            "metadata": metadata,
        }))
    }

    fn attach_artifact_ids(conn: &Connection, mut events: Vec<Value>) -> Result<Vec<Value>> {
        for event in &mut events {
            let Some(id) = event.get("id").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            let mut stmt = conn.prepare(
                "SELECT artifact_id FROM event_artifacts WHERE event_id = ? ORDER BY artifact_id",
            )?;
            let ids = stmt
                .query_map(params![id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            event["artifact_ids"] = json!(ids);
        }
        Ok(events)
    }

    fn event_by_id(conn: &Connection, event_id: &str) -> Result<Option<Value>> {
        let row = conn.query_row(
            "SELECT rowid, * FROM events WHERE id = ?",
            params![event_id],
            |row| Self::event_dict(row, Vec::new()),
        );
        match row {
            Ok(event) => Ok(Some(
                Self::attach_artifact_ids(conn, vec![event])?.remove(0),
            )),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn append_event(&self, input: EventAppend) -> Result<Value> {
        let event_type = sanitize_event_type(&input.event_type)?;
        let stream = required_routing(&input.stream, "stream")?;
        let room = required_routing(&input.room, "room")?;
        let topic = sanitize_routing(input.topic.as_deref(), "topic", false)?;
        let from_agent = required_routing(&input.from_agent, "from_agent")?;
        let to_agent = sanitize_routing(input.to_agent.as_deref(), "to_agent", false)?;
        let correlation_id =
            sanitize_routing(input.correlation_id.as_deref(), "correlation_id", false)?;
        let branch = sanitize_routing(input.branch.as_deref(), "branch", false)?;
        let base_commit = sanitize_routing(input.base_commit.as_deref(), "base_commit", false)?;
        let status = sanitize_status(input.status.as_deref())?;
        let body = sanitize_body(Some(&input.body), self.inner.max_body_bytes)?;
        let metadata_json = sanitize_metadata(input.metadata.as_ref())?;
        if !input.artifact_ids.iter().all(|id| !id.is_empty()) {
            return Err(anyhow!(
                "artifact_ids must be a list of artifact id strings"
            ));
        }
        let mut artifact_ids = Vec::new();
        for id in input.artifact_ids {
            let id = required_routing(&id, "artifact_id")?;
            if !artifact_ids.contains(&id) {
                artifact_ids.push(id);
            }
        }

        let event_id = new_id("evt");
        let created_at = utc_now_iso();
        let hlc = self
            .inner
            .clock
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .tick();

        let mut conn = self.conn();
        let event = {
            let tx = conn.transaction()?;
            for artifact_id in &artifact_ids {
                let found: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM artifacts WHERE id = ?",
                        params![artifact_id],
                        |row| row.get(0),
                    )
                    .ok();
                if found.is_none() {
                    return Err(anyhow!(
                        "artifact_ids references unknown artifact {artifact_id:?}"
                    ));
                }
            }
            tx.execute(
                "INSERT INTO events (id, type, stream, room, topic, from_agent, to_agent, correlation_id, branch, base_commit, status, body, created_at, metadata_json, origin_replica, hlc) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    event_id,
                    event_type,
                    stream,
                    room,
                    topic,
                    from_agent,
                    to_agent,
                    correlation_id,
                    branch,
                    base_commit,
                    status,
                    body,
                    created_at,
                    metadata_json,
                    self.replica_id(),
                    hlc,
                ],
            )?;
            let rowid = tx.last_insert_rowid();
            tx.execute(
                "UPDATE events SET origin_seq = rowid WHERE rowid = ?",
                params![rowid],
            )?;
            for artifact_id in &artifact_ids {
                tx.execute(
                    "INSERT INTO event_artifacts (event_id, artifact_id) VALUES (?, ?)",
                    params![event_id, artifact_id],
                )?;
            }
            tx.commit()?;
            Self::event_by_id(&conn, &event_id)?
                .ok_or_else(|| anyhow!("appended event disappeared"))?
        };
        drop(conn);
        self.notify_append();
        Ok(event)
    }

    pub fn put_artifact(
        &self,
        kind: &str,
        content: &str,
        created_by: &str,
        metadata: Option<&Value>,
    ) -> Result<Value> {
        artifacts::validate_kind(kind)?;
        artifacts::validate_content(content, self.inner.max_artifact_bytes)?;
        let created_by = required_routing(created_by, "created_by")?;
        let metadata_json = sanitize_metadata(metadata)?;
        let digest = artifacts::sha256_hex(content);
        let size = content.as_bytes().len();
        let artifact_id = new_id("art");
        let created_at = utc_now_iso();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO artifacts (id, kind, sha256, size_bytes, content, created_by, created_at, metadata_json, origin_replica) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                artifact_id,
                kind,
                digest,
                size as i64,
                content,
                created_by,
                created_at,
                metadata_json,
                self.replica_id(),
            ],
        )?;
        drop(conn);
        Ok(artifacts::artifact_record(
            &artifact_id,
            kind,
            &digest,
            size,
            &created_by,
            &created_at,
            self.replica_id(),
            artifacts::patch_content_warnings(kind, content),
        ))
    }

    pub fn get_artifact(&self, artifact_id: &str) -> Result<Option<Value>> {
        let artifact_id = required_routing(artifact_id, "artifact_id")?;
        let conn = self.conn();
        let row = conn.query_row(
            "SELECT * FROM artifacts WHERE id = ?",
            params![artifact_id],
            |row| {
                let metadata_json: String = row.get("metadata_json")?;
                Ok(json!({
                    "id": row.get::<_, String>("id")?,
                    "kind": row.get::<_, String>("kind")?,
                    "sha256": row.get::<_, String>("sha256")?,
                    "size_bytes": row.get::<_, i64>("size_bytes")?,
                    "content": row.get::<_, String>("content")?,
                    "created_by": row.get::<_, String>("created_by")?,
                    "created_at": row.get::<_, String>("created_at")?,
                    "origin_replica": row.get::<_, Option<String>>("origin_replica")?,
                    "metadata": serde_json::from_str::<Value>(&metadata_json).unwrap_or_else(|_| json!({})),
                }))
            },
        );
        match row {
            Ok(artifact) => Ok(Some(artifact)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn ack_event(
        &self,
        event_id: &str,
        from_agent: &str,
        status: Option<&str>,
        body: &str,
        topic: Option<&str>,
    ) -> Result<Value> {
        let event_id = required_routing(event_id, "event_id")?;
        let target = {
            let conn = self.conn();
            Self::event_by_id(&conn, &event_id)?
        }
        .ok_or_else(|| anyhow!("event {event_id:?} not found"))?;
        let resolved_topic = topic.map(str::to_string).or_else(|| {
            target
                .get("topic")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        self.append_event(EventAppend {
            event_type: "event.ack".into(),
            stream: target["stream"].as_str().unwrap_or_default().into(),
            room: target["room"].as_str().unwrap_or_default().into(),
            topic: resolved_topic,
            from_agent: from_agent.into(),
            to_agent: target
                .get("from_agent")
                .and_then(Value::as_str)
                .map(str::to_string),
            correlation_id: target
                .get("correlation_id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or(Some(event_id.clone())),
            status: status.map(str::to_string),
            body: body.into(),
            metadata: Some(json!({"ack_of": event_id})),
            ..Default::default()
        })
    }

    pub fn submit_patch(
        &self,
        content: &str,
        from_agent: &str,
        stream: &str,
        room: Option<&str>,
        to_agent: Option<&str>,
        correlation_id: Option<&str>,
        branch: Option<&str>,
        base_commit: Option<&str>,
        body: &str,
        metadata: Option<&Value>,
        topic: Option<&str>,
    ) -> Result<Value> {
        let artifact = self.put_artifact("patch", content, from_agent, metadata)?;
        let event = self.append_event(EventAppend {
            event_type: "patch.ready".into(),
            stream: stream.into(),
            room: room.unwrap_or("patches").into(),
            topic: topic.map(str::to_string),
            from_agent: from_agent.into(),
            to_agent: to_agent.map(str::to_string),
            correlation_id: correlation_id.map(str::to_string),
            branch: branch.map(str::to_string),
            base_commit: base_commit.map(str::to_string),
            status: Some("ready".into()),
            body: body.into(),
            metadata: metadata.cloned(),
            artifact_ids: vec![artifact["id"].as_str().unwrap_or_default().into()],
        })?;
        Ok(json!({"artifact": artifact, "event": event}))
    }

    pub fn create_task(
        &self,
        project: &str,
        from_agent: &str,
        to_agent: &str,
        goal: &str,
        branch: &str,
        base_commit: &str,
        done: &str,
    ) -> Result<Value> {
        let project = project.trim();
        let from_agent = from_agent.trim();
        let to_agent = to_agent.trim();
        let branch = branch.trim();
        if project.is_empty() {
            return Err(anyhow!("task project must not be empty"));
        }
        if from_agent.is_empty() {
            return Err(anyhow!("task requesting agent must not be empty"));
        }
        if to_agent.is_empty() {
            return Err(anyhow!("task destination agent must not be empty"));
        }
        if branch.is_empty() {
            return Err(anyhow!("task branch must not be empty"));
        }
        if goal.trim().is_empty() {
            return Err(anyhow!("task goal must not be empty"));
        }
        if done.trim().is_empty() {
            return Err(anyhow!("task definition of done must not be empty"));
        }
        let base_commit = validate_task_base_commit(base_commit)?;
        let correlation_id = format!("task_{}_{}", task_slug(goal, "work"), random_hex(4));
        let body = format!(
            "Goal:\n{goal}\n\nDefinition of done:\n{done}\n\nDelivery:\nClose the loop through MemPalace: claim the request, then submit a patch with mempalace_patch_submit or reply with blocked/failed evidence."
        );
        let event = self.append_event(EventAppend {
            event_type: "task.request".into(),
            stream: format!("project/{}", task_slug(project, "project")),
            room: "delegation".into(),
            from_agent: from_agent.into(),
            to_agent: Some(to_agent.into()),
            correlation_id: Some(correlation_id.clone()),
            branch: Some(branch.into()),
            base_commit: Some(base_commit),
            status: Some("open".into()),
            body,
            ..Default::default()
        })?;
        Ok(json!({
            "task": event,
            "handoff": task_handoff(&correlation_id, to_agent)
        }))
    }

    pub fn list_events(&self, filter: &EventFilter, limit: usize) -> Result<Vec<Value>> {
        let stream = sanitize_routing(filter.stream.as_deref(), "stream", false)?;
        let room = sanitize_routing(filter.room.as_deref(), "room", false)?;
        let topic = sanitize_routing(filter.topic.as_deref(), "topic", false)?;
        let event_type = match filter.event_type.as_deref().filter(|v| !v.is_empty()) {
            Some(value) => Some(sanitize_event_type(value)?),
            None => None,
        };
        let to_agent = sanitize_routing(filter.to_agent.as_deref(), "to_agent", false)?;
        let from_agent = sanitize_routing(filter.from_agent.as_deref(), "from_agent", false)?;
        let correlation_id =
            sanitize_routing(filter.correlation_id.as_deref(), "correlation_id", false)?;
        let status = sanitize_status(filter.status.as_deref())?;
        let since_event_id =
            sanitize_routing(filter.since_event_id.as_deref(), "since_event_id", false)?;
        let before_event_id =
            sanitize_routing(filter.before_event_id.as_deref(), "before_event_id", false)?;
        let since_created_at =
            sanitize_iso_temporal(filter.since_created_at.as_deref(), "since_created_at")?;
        let order = filter
            .order
            .as_deref()
            .unwrap_or("asc")
            .trim()
            .to_ascii_lowercase();
        if !matches!(order.as_str(), "asc" | "desc") {
            return Err(anyhow!("order={order:?} must be 'asc' or 'desc'"));
        }
        if limit == 0 {
            return Err(anyhow!("limit must be a positive integer"));
        }
        let limit = limit.min(MAX_LIST_LIMIT);

        let conn = self.conn();
        let mut where_parts = Vec::new();
        let mut values = Vec::new();
        for (column, value) in [
            ("stream", stream),
            ("room", room),
            ("topic", topic),
            ("type", event_type),
            ("from_agent", from_agent),
            ("correlation_id", correlation_id),
            ("status", status),
        ] {
            if let Some(value) = value {
                where_parts.push(format!("{column} = ?"));
                values.push(rusqlite::types::Value::Text(value));
            }
        }
        if let Some(value) = since_created_at {
            where_parts.push("created_at >= ?".to_string());
            values.push(rusqlite::types::Value::Text(value));
        }
        if let Some(cursor) = since_event_id {
            let anchor: Option<i64> = conn
                .query_row(
                    "SELECT rowid FROM events WHERE id = ?",
                    params![cursor.clone()],
                    |row| row.get(0),
                )
                .ok();
            let Some(anchor) = anchor else {
                return Err(anyhow!("since_event_id {cursor:?} not found"));
            };
            where_parts.push("rowid > ?".into());
            values.push(rusqlite::types::Value::Integer(anchor));
        }
        if let Some(cursor) = before_event_id {
            let anchor: Option<i64> = conn
                .query_row(
                    "SELECT rowid FROM events WHERE id = ?",
                    params![cursor.clone()],
                    |row| row.get(0),
                )
                .ok();
            let Some(anchor) = anchor else {
                return Err(anyhow!("before_event_id {cursor:?} not found"));
            };
            where_parts.push("rowid < ?".into());
            values.push(rusqlite::types::Value::Integer(anchor));
        }
        match to_agent.as_deref() {
            None => {}
            Some("*") => {
                where_parts.push("to_agent = '*'".into());
            }
            Some(recipient) => {
                where_parts.push("(to_agent = ? OR to_agent = '*')".into());
                values.push(rusqlite::types::Value::Text(recipient.to_string()));
            }
        }
        let mut sql = "SELECT rowid, * FROM events".to_string();
        if !where_parts.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&where_parts.join(" AND "));
        }
        sql.push_str(if order == "desc" {
            " ORDER BY rowid DESC LIMIT ?"
        } else {
            " ORDER BY rowid ASC LIMIT ?"
        });
        values.push(rusqlite::types::Value::Integer(limit as i64));
        let mut stmt = conn.prepare(&sql)?;
        let events = stmt
            .query_map(params_from_iter(values.iter()), |row| {
                Self::event_dict(row, Vec::new())
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Self::attach_artifact_ids(&conn, events)
    }

    pub fn latest_event_id(&self) -> Result<Option<String>> {
        let conn = self.conn();
        let row = conn.query_row(
            "SELECT id FROM events ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        );
        match row {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub async fn wait_events(
        &self,
        timeout_ms: u64,
        filter: &EventFilter,
        limit: usize,
    ) -> Result<Value> {
        let timeout_ms = timeout_ms.min(MAX_WAIT_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let events = self.list_events(filter, limit)?;
            if !events.is_empty() {
                return Ok(json!({"timed_out": false, "events": events}));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(json!({"timed_out": true, "events": []}));
            }
            let remaining = deadline.saturating_duration_since(now);
            let sleep_for = remaining.min(Duration::from_millis(100));
            tokio::select! {
                _ = self.inner.notify.notified() => {}
                _ = tokio::time::sleep(sleep_for) => {}
            }
        }
    }

    pub fn version_vector(&self) -> Result<HashMap<String, i64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT origin_replica, max(origin_seq) AS top FROM events WHERE origin_replica IS NOT NULL GROUP BY origin_replica",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
    }

    pub fn list_ops(&self, origin: &str, after_seq: i64, limit: usize) -> Result<Vec<Value>> {
        let origin = required_routing(origin, "origin")?;
        if after_seq < 0 {
            return Err(anyhow!("after_seq must be a non-negative integer"));
        }
        if limit == 0 {
            return Err(anyhow!("limit must be a positive integer"));
        }
        let limit = limit.min(MAX_LIST_LIMIT);
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT rowid, * FROM events WHERE origin_replica = ? AND origin_seq > ? ORDER BY origin_seq ASC LIMIT ?",
        )?;
        let events = stmt
            .query_map(params![origin, after_seq, limit as i64], |row| {
                Self::event_dict(row, Vec::new())
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Self::attach_artifact_ids(&conn, events)
    }

    pub fn apply_remote_event(&self, event: &Value, expected_origin: Option<&str>) -> Result<bool> {
        if !event.is_object() {
            return Err(anyhow!("remote event must be an object"));
        }
        for key in [
            "id",
            "type",
            "stream",
            "room",
            "from_agent",
            "created_at",
            "origin_replica",
            "origin_seq",
            "hlc",
        ] {
            if event.get(key).is_none_or(Value::is_null) {
                return Err(anyhow!("remote event is missing required field {key:?}"));
            }
        }
        let str_field = |key: &str| -> Result<String> {
            event
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| anyhow!("remote event field {key:?} must be a string"))
        };
        let event_id = required_routing(&str_field("id")?, "id")?;
        let event_type = sanitize_event_type(&str_field("type")?)?;
        let stream = required_routing(&str_field("stream")?, "stream")?;
        let room = required_routing(&str_field("room")?, "room")?;
        let topic = sanitize_routing(event.get("topic").and_then(Value::as_str), "topic", false)?;
        let from_agent = required_routing(&str_field("from_agent")?, "from_agent")?;
        let to_agent = sanitize_routing(
            event.get("to_agent").and_then(Value::as_str),
            "to_agent",
            false,
        )?;
        let correlation_id = sanitize_routing(
            event.get("correlation_id").and_then(Value::as_str),
            "correlation_id",
            false,
        )?;
        let branch =
            sanitize_routing(event.get("branch").and_then(Value::as_str), "branch", false)?;
        let base_commit = sanitize_routing(
            event.get("base_commit").and_then(Value::as_str),
            "base_commit",
            false,
        )?;
        let status = sanitize_status(event.get("status").and_then(Value::as_str))?;
        let body = sanitize_body(
            event.get("body").and_then(Value::as_str),
            self.inner.max_body_bytes,
        )?;
        let created_at = required_routing(&str_field("created_at")?, "created_at")?;
        let origin_replica = required_routing(&str_field("origin_replica")?, "origin_replica")?;
        let origin_seq = sanitize_origin_seq(&event["origin_seq"])?;
        let hlc = sanitize_hlc(&str_field("hlc")?)?;
        let metadata_json = sanitize_metadata(event.get("metadata"))?;
        if let Some(expected) = expected_origin {
            if origin_replica != expected {
                return Err(anyhow!(
                    "remote event {event_id:?} is stamped origin_replica={origin_replica:?}, not the origin {expected:?} it was served for"
                ));
            }
        }
        if origin_replica == self.replica_id() {
            return Ok(false);
        }
        let empty_artifact_ids = Vec::new();
        let raw_artifact_ids = match event.get("artifact_ids") {
            None | Some(Value::Null) => &empty_artifact_ids,
            Some(Value::Array(values)) => values,
            Some(_) => {
                return Err(anyhow!(
                    "artifact_ids must be a list of artifact id strings"
                ))
            }
        };
        let mut artifact_ids = Vec::new();
        for value in raw_artifact_ids {
            let id = value
                .as_str()
                .ok_or_else(|| anyhow!("artifact_ids must be a list of artifact id strings"))?;
            let id = required_routing(id, "artifact_id")?;
            if !artifact_ids.contains(&id) {
                artifact_ids.push(id);
            }
        }

        let inserted = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let duplicate: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM events WHERE id = ? OR (origin_replica = ? AND origin_seq = ?)",
                    params![event_id, origin_replica, origin_seq],
                    |row| row.get(0),
                )
                .ok();
            if duplicate.is_some() {
                return Ok(false);
            }
            for artifact_id in &artifact_ids {
                let found: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM artifacts WHERE id = ?",
                        params![artifact_id],
                        |row| row.get(0),
                    )
                    .ok();
                if found.is_none() {
                    return Err(anyhow!(
                        "remote event {event_id:?} references artifact {artifact_id:?} not yet applied locally"
                    ));
                }
            }
            tx.execute(
                "INSERT INTO events (id, type, stream, room, topic, from_agent, to_agent, correlation_id, branch, base_commit, status, body, created_at, metadata_json, origin_replica, origin_seq, hlc) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    event_id,
                    event_type,
                    stream,
                    room,
                    topic,
                    from_agent,
                    to_agent,
                    correlation_id,
                    branch,
                    base_commit,
                    status,
                    body,
                    created_at,
                    metadata_json,
                    origin_replica,
                    origin_seq,
                    hlc,
                ],
            )?;
            for artifact_id in &artifact_ids {
                tx.execute(
                    "INSERT OR IGNORE INTO event_artifacts (event_id, artifact_id) VALUES (?, ?)",
                    params![event_id, artifact_id],
                )?;
            }
            tx.commit()?;
            true
        };
        self.inner
            .clock
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .observe(&hlc);
        self.notify_append();
        Ok(inserted)
    }

    pub fn has_artifact(&self, artifact_id: &str) -> Result<bool> {
        let artifact_id = required_routing(artifact_id, "artifact_id")?;
        let conn = self.conn();
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM artifacts WHERE id = ?",
                params![artifact_id],
                |row| row.get(0),
            )
            .ok();
        Ok(found.is_some())
    }

    pub fn apply_remote_artifact(&self, artifact: &Value) -> Result<bool> {
        if !artifact.is_object() {
            return Err(anyhow!("remote artifact must be an object"));
        }
        for key in [
            "id",
            "kind",
            "sha256",
            "content",
            "created_by",
            "created_at",
        ] {
            if artifact.get(key).is_none_or(Value::is_null) {
                return Err(anyhow!("remote artifact is missing required field {key:?}"));
            }
        }
        let str_field = |key: &str| -> Result<String> {
            artifact
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| anyhow!("remote artifact field {key:?} must be a string"))
        };
        let artifact_id = required_routing(&str_field("id")?, "id")?;
        let kind = str_field("kind")?;
        artifacts::validate_kind(&kind)?;
        let claimed = str_field("sha256")?;
        if !artifacts::valid_sha256_hex(&claimed) {
            return Err(anyhow!("sha256 must be 64 lowercase hex characters"));
        }
        let content = str_field("content")?;
        artifacts::validate_content(&content, self.inner.max_artifact_bytes)?;
        let created_by = required_routing(&str_field("created_by")?, "created_by")?;
        let created_at = required_routing(&str_field("created_at")?, "created_at")?;
        let origin_replica = sanitize_routing(
            artifact.get("origin_replica").and_then(Value::as_str),
            "origin_replica",
            false,
        )?;
        let digest = artifacts::sha256_hex(&content);
        if digest != claimed {
            return Err(anyhow!(
                "remote artifact {artifact_id:?} failed hash verification (claimed {}..., computed {}...)",
                &claimed[..16],
                &digest[..16]
            ));
        }
        let metadata_json = sanitize_metadata(artifact.get("metadata"))?;
        let conn = self.conn();
        let duplicate: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM artifacts WHERE id = ?",
                params![artifact_id],
                |row| row.get(0),
            )
            .ok();
        if duplicate.is_some() {
            return Ok(false);
        }
        conn.execute(
            "INSERT INTO artifacts (id, kind, sha256, size_bytes, content, created_by, created_at, metadata_json, origin_replica) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                artifact_id,
                kind,
                claimed,
                content.as_bytes().len() as i64,
                content,
                created_by,
                created_at,
                metadata_json,
                origin_replica,
            ],
        )?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append_input() -> EventAppend {
        EventAppend {
            event_type: "task.request".into(),
            stream: "project/test".into(),
            room: "delegation".into(),
            from_agent: "agent-a".into(),
            to_agent: Some("agent-b".into()),
            correlation_id: Some("task_x".into()),
            status: Some("open".into()),
            body: "do it".into(),
            ..Default::default()
        }
    }

    #[test]
    fn append_list_version_vector_and_ack() {
        let temp = tempfile::tempdir().unwrap();
        let ls = Logstream::for_palace_dir(temp.path()).unwrap();
        let event = ls.append_event(append_input()).unwrap();
        assert_eq!(event["origin_replica"], ls.replica_id());
        assert_eq!(event["origin_seq"], 1);
        assert!(event["hlc"].as_str().unwrap().contains(ls.replica_id()));
        let events = ls
            .list_events(
                &EventFilter {
                    correlation_id: Some("task_x".into()),
                    ..Default::default()
                },
                10,
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(ls.version_vector().unwrap()[ls.replica_id()], 1);
        let ack = ls
            .ack_event(
                event["id"].as_str().unwrap(),
                "agent-b",
                Some("claimed"),
                "claimed",
                None,
            )
            .unwrap();
        assert_eq!(ack["type"], "event.ack");
    }

    #[test]
    fn artifacts_round_trip_and_remote_event_idempotence() {
        let temp_a = tempfile::tempdir().unwrap();
        let temp_b = tempfile::tempdir().unwrap();
        let a = Logstream::for_palace_dir(temp_a.path()).unwrap();
        let b = Logstream::for_palace_dir(temp_b.path()).unwrap();
        let artifact = a
            .put_artifact("patch", "diff --git a/x b/x\n", "agent-a", None)
            .unwrap();
        let full = a
            .get_artifact(artifact["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert!(b.apply_remote_artifact(&full).unwrap());
        assert!(!b.apply_remote_artifact(&full).unwrap());
        let mut input = append_input();
        input.artifact_ids = vec![artifact["id"].as_str().unwrap().into()];
        let event = a.append_event(input).unwrap();
        assert!(b.apply_remote_event(&event, Some(a.replica_id())).unwrap());
        assert!(!b.apply_remote_event(&event, Some(a.replica_id())).unwrap());
        assert_eq!(
            b.version_vector().unwrap()[a.replica_id()],
            event["origin_seq"].as_i64().unwrap()
        );
    }

    #[tokio::test]
    async fn wait_wakes_on_append() {
        let temp = tempfile::tempdir().unwrap();
        let ls = Logstream::for_palace_dir(temp.path()).unwrap();
        let waiter = ls.clone();
        let handle = tokio::spawn(async move {
            waiter
                .wait_events(
                    2_000,
                    &EventFilter {
                        event_type: Some("task.request".into()),
                        ..Default::default()
                    },
                    1,
                )
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        ls.append_event(append_input()).unwrap();
        let started = Instant::now();
        let result = handle.await.unwrap();
        assert_eq!(result["timed_out"], false);
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}
