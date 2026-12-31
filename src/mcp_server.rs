use anyhow::{anyhow, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::model::{RequestId, ServerJsonRpcMessage};
use rmcp::service::{RequestContext, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::Transport;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, Mutex, Semaphore};
use tracing::{error, span, warn, Instrument, Level};

use crate::config::MempalaceConfig;
use crate::dialect::Dialect;
use crate::diary;
use crate::events::{EventAppend, EventFilter, Logstream};
use crate::knowledge_graph::KnowledgeGraph;
use crate::mesh_sync::MeshEstate;
use crate::palace_graph::PalaceGraph;
use crate::searcher::Searcher;
use crate::searcher::{SearchOptions, SearchStrategy};
use crate::vector_storage::VectorStorage;

/// Supported MCP protocol versions, ordered newest-first for negotiation.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const MAX_BULK_DRAWER_IDS: usize = 500;
const MAX_CONTENT_LEN: usize = 1_000_000;
const CONTENT_PREVIEW_CHARS: usize = 200;

static KG_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    method: String,
    params: Option<Value>,
    id: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct JsonRpcResponse {
    jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
    id: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct JsonRpcError {
    code: i32,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

pub struct McpServer {
    config: MempalaceConfig,
    logstream: Logstream,
    mesh_estate: Arc<MeshEstate>,
    searcher: Arc<Searcher>,
    kg: Arc<Mutex<KnowledgeGraph>>,
    kg_path: PathBuf,
    pg: Arc<Mutex<PalaceGraph>>,
    dialect: Dialect,
    semaphore: Arc<Semaphore>,
}

/// Applies the diary's "(via MCP)" agent-identity tag (Round 4 anti-spoofing
/// fix), used identically by both `mempalace_diary_write` and
/// `mempalace_diary_read` so a caller who only ever uses the untagged agent
/// name still reads back what it wrote.
fn tag_via_mcp(agent: &str) -> String {
    if agent.ends_with("(via MCP)") {
        agent.to_string()
    } else {
        format!("{} (via MCP)", agent)
    }
}

fn is_protected_wing(wing: &str) -> bool {
    matches!(wing, "audit" | "diary" | "system")
}

fn extract_alias_str<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = args.get(*key).and_then(|v| v.as_str()) {
            return Some(s);
        }
    }
    None
}

fn extract_alias_u64(args: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(n) = args.get(*key).and_then(|v| v.as_u64()) {
            return Some(n);
        }
    }
    None
}

fn parse_drawer_id(value: &Value) -> Result<i64> {
    if let Some(n) = value.as_i64() {
        return Ok(n);
    }
    if let Some(s) = value.as_str() {
        let trimmed = s.trim();
        if let Ok(n) = trimmed.parse::<i64>() {
            return Ok(n);
        }
        return Err(anyhow!("Invalid drawer_id '{s}': expected integer ID"));
    }
    Err(anyhow!(
        "Invalid drawer_id: expected integer or numeric string"
    ))
}

fn extract_drawer_id_arg(args: &Value) -> Result<i64> {
    if let Some(v) = args.get("drawer_id").filter(|v| !v.is_null()) {
        return parse_drawer_id(v);
    }
    if let Some(v) = args.get("memory_id").filter(|v| !v.is_null()) {
        return parse_drawer_id(v);
    }
    Err(anyhow!(
        "Missing or invalid drawer_id (or legacy memory_id)"
    ))
}

fn content_preview(content: &str) -> String {
    let mut chars = content.chars();
    let preview: String = chars.by_ref().take(CONTENT_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

fn unix_to_rfc3339(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn parse_iso_to_unix(value: &str, field: &str) -> Result<i64> {
    let trimmed = value.trim();
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(dt) = date.and_hms_opt(0, 0, 0) {
            return Ok(dt.and_utc().timestamp());
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.with_timezone(&Utc).timestamp());
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
        return Ok(dt.and_utc().timestamp());
    }
    Err(anyhow!(
        "Invalid {field} '{value}': expected ISO date (YYYY-MM-DD) or datetime (YYYY-MM-DDTHH:MM:SSZ)"
    ))
}

fn normalize_iso_temporal(value: &str, field: &str) -> Result<String> {
    let trimmed = value.trim();
    if NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_ok() {
        return Ok(trimmed.to_string());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt
            .with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string());
    }
    Err(anyhow!(
        "Invalid {field} '{value}': expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ"
    ))
}

fn temporal_bound_key(value: &str, end: bool) -> String {
    if value.contains('T') {
        value.to_string()
    } else if end {
        format!("{value}T23:59:59Z")
    } else {
        format!("{value}T00:00:00Z")
    }
}

fn entity_id(name: &str) -> String {
    name.to_lowercase().replace(' ', "_").replace('\'', "")
}

fn normalize_predicate(predicate: &str) -> String {
    predicate.to_lowercase().replace(' ', "_")
}

fn next_triple_id(sub_id: &str, pred: &str, obj_id: &str, seed: Option<&str>) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::time::SystemTime;

    let mut hasher = DefaultHasher::new();
    seed.unwrap_or("").hash(&mut hasher);
    SystemTime::now().hash(&mut hasher);
    KG_ID_COUNTER
        .fetch_add(1, Ordering::Relaxed)
        .hash(&mut hasher);
    format!("t_{sub_id}_{pred}_{obj_id}_{:016x}", hasher.finish())
}

fn ensure_kg_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS entities (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            type TEXT DEFAULT 'unknown',
            properties TEXT DEFAULT '{}',
            created_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS triples (
            id TEXT PRIMARY KEY,
            subject TEXT NOT NULL,
            predicate TEXT NOT NULL,
            object TEXT NOT NULL,
            valid_from TEXT,
            valid_to TEXT,
            confidence REAL DEFAULT 1.0,
            source_closet TEXT,
            source_file TEXT,
            source_drawer_id TEXT,
            extracted_at TEXT DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (subject) REFERENCES entities(id),
            FOREIGN KEY (object) REFERENCES entities(id)
        );

        CREATE INDEX IF NOT EXISTS idx_triples_subject ON triples(subject);
        CREATE INDEX IF NOT EXISTS idx_triples_object ON triples(object);
        CREATE INDEX IF NOT EXISTS idx_triples_predicate ON triples(predicate);
        CREATE INDEX IF NOT EXISTS idx_triples_valid ON triples(valid_from, valid_to);",
    )?;

    let mut stmt = conn.prepare("PRAGMA table_info(triples)")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !cols.iter().any(|c| c == "source_drawer_id") {
        conn.execute("ALTER TABLE triples ADD COLUMN source_drawer_id TEXT", [])?;
    }
    Ok(())
}

fn drawer_row_to_json(
    id: i64,
    content: String,
    wing: String,
    room: String,
    source_file: Option<String>,
    valid_from: i64,
    valid_to: Option<i64>,
) -> Value {
    json!({
        "drawer_id": id.to_string(),
        "memory_id": id,
        "content": content,
        "wing": wing,
        "room": room,
        "metadata": {
            "wing": wing,
            "room": room,
            "source_file": source_file,
            "filed_at": unix_to_rfc3339(valid_from),
            "valid_from": valid_from,
            "valid_to": valid_to
        }
    })
}

fn parse_bulk_drawer_ids(args: &Value) -> Result<Vec<Value>> {
    let arr = args
        .get("drawer_ids")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            anyhow!("Missing or invalid drawer_ids array (1..={MAX_BULK_DRAWER_IDS})")
        })?;
    if arr.is_empty() {
        return Err(anyhow!("drawer_ids must not be empty"));
    }
    if arr.len() > MAX_BULK_DRAWER_IDS {
        return Err(anyhow!(
            "drawer_ids exceeds maximum batch size of {MAX_BULK_DRAWER_IDS}"
        ));
    }
    Ok(arr.clone())
}

fn json_rpc_error_response(id: Option<Value>, code: i32, message: String) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0".to_string(),
        result: None,
        error: Some(JsonRpcError {
            code,
            message,
            data: None,
        }),
        id,
    }
}

fn serialize_response(resp: &JsonRpcResponse) -> Option<String> {
    serde_json::to_string(resp).ok()
}

fn has_memories_table(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='memories' LIMIT 1",
        [],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn fact_matches_as_of(valid_from: Option<&str>, valid_to: Option<&str>, as_of: &str) -> bool {
    // Half-open boundary semantics: [valid_from, valid_to) so a fact superseded
    // at boundary T (`old.valid_to = T`, `new.valid_from = T`) returns ONLY the
    // new fact when queried with `as_of = T`.
    let as_of_key = temporal_bound_key(as_of, false);
    if let Some(vf) = valid_from {
        if temporal_bound_key(vf, false) > as_of_key {
            return false;
        }
    }
    if let Some(vt) = valid_to {
        // Date-only end dates exclude on/after the boundary date as well when
        // comparing against a date-only `as_of`.
        if !as_of.contains('T') && !vt.contains('T') {
            if vt <= as_of {
                return false;
            }
        } else if temporal_bound_key(vt, false) <= as_of_key {
            return false;
        }
    }
    true
}

impl McpServer {
    fn open_vectors_db_readonly(&self) -> Result<Option<Connection>> {
        let path = self.config.vectors_db_path();
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if !has_memories_table(&conn) {
            return Ok(None);
        }
        Ok(Some(conn))
    }

    fn open_vector_storage_guard(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, Option<VectorStorage>>> {
        let mut guard = match self.searcher.store.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                let mut g = poisoned.into_inner();
                *g = None;
                g
            }
        };
        if guard.is_none() {
            let store = VectorStorage::open_for_config(&self.config)?;
            *guard = Some(store);
        }
        Ok(guard)
    }

    fn open_kg_conn(&self) -> Result<Connection> {
        if let Some(parent) = self.kg_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(&self.kg_path)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        ensure_kg_schema(&conn)?;
        Ok(conn)
    }

    pub async fn new(config: MempalaceConfig) -> Result<Self> {
        let _ = fs::create_dir_all(&config.config_dir);
        let _ = config.ensure_palace_dirs();

        if !config.uses_openai_compat_embedder() {
            let _ = tokio::task::spawn_blocking(|| {
                crate::embedder_factory::EmbedderFactory::get_embedder()
            })
            .await
            .map_err(|e| anyhow!("EmbedderFactory init panicked: {e}"))?;
        }

        let searcher = Arc::new(Searcher::new(config.clone()));

        // Round 3 Fix: Auto-repair index on startup using unified palace paths
        let vs_res = tokio::task::spawn_blocking({
            let config = config.clone();
            move || {
                let mut vs = VectorStorage::open_for_config(&config)?;
                let repaired = vs.auto_repair()?;
                if repaired > 0 {
                    vs.save_index_for_config(&config)?;
                }
                Ok::<_, anyhow::Error>(())
            }
        })
        .await?;
        if let Err(e) = vs_res {
            warn!("Startup auto-repair failed (continuing): {}", e);
        }

        let kg_path = config.knowledge_db_path();
        let kg = KnowledgeGraph::new(kg_path.to_str().unwrap_or("knowledge.db"))?;
        if let Ok(conn) = Connection::open(&kg_path) {
            let _ = ensure_kg_schema(&conn);
        }

        let mut pg = PalaceGraph::new();

        // Round 2 Fix: Reload taxonomy from unified vectors DB on startup
        let vectors_db_path = config.vectors_db_path();
        if vectors_db_path.exists() {
            let pg_conn = Connection::open(&vectors_db_path)?;
            let _ = pg.load_from_db(&pg_conn);
        }

        let logstream = Logstream::for_palace_dir(&config.palace_dir())?;
        let mesh_estate = Arc::new(MeshEstate::default());
        let custom_emotions = config.load_emotions_map();
        let dialect = Dialect::with_custom_emotions(None, None, custom_emotions);

        // Round 3 Fix: Semaphore for backpressure (max 4 concurrent heavy tasks)
        let semaphore = Arc::new(Semaphore::new(4));

        Ok(Self {
            config,
            logstream,
            mesh_estate,
            searcher,
            kg: Arc::new(Mutex::new(kg)),
            kg_path,
            pg: Arc::new(Mutex::new(pg)),
            dialect,
            semaphore,
        })
    }

    #[doc(hidden)]
    pub fn new_test(config: MempalaceConfig) -> Self {
        let _ = fs::create_dir_all(&config.config_dir);
        let _ = config.ensure_palace_dirs();
        let searcher = Arc::new(Searcher::new(config.clone()));
        let kg_path = config.knowledge_db_path();
        let kg = KnowledgeGraph::new(kg_path.to_str().unwrap_or("knowledge.db")).unwrap();
        if let Ok(conn) = Connection::open(&kg_path) {
            let _ = ensure_kg_schema(&conn);
        }
        let logstream = Logstream::for_palace_dir(&config.palace_dir()).unwrap();
        let mesh_estate = Arc::new(MeshEstate::default());
        let pg = PalaceGraph::new();
        let dialect = Dialect::default();
        let semaphore = Arc::new(Semaphore::new(10));

        Self {
            config,
            logstream,
            mesh_estate,
            searcher,
            kg: Arc::new(Mutex::new(kg)),
            kg_path,
            pg: Arc::new(Mutex::new(pg)),
            dialect,
            semaphore,
        }
    }

    /// Configuration owned by this server.
    pub fn config(&self) -> &MempalaceConfig {
        &self.config
    }

    /// Shared durable coordination logstream for serve endpoints, MCP tools,
    /// and CLI subcommands.
    pub fn logstream(&self) -> Logstream {
        self.logstream.clone()
    }

    /// Process-local RFC 004 mesh estate updated by the serve sync loop.
    pub fn mesh_estate(&self) -> Arc<MeshEstate> {
        Arc::clone(&self.mesh_estate)
    }

    pub fn node_profile(&self) -> Value {
        let drawer_count = self
            .open_vectors_db_readonly()
            .ok()
            .flatten()
            .and_then(|conn| {
                conn.query_row("SELECT COUNT(*) FROM memories", [], |row| {
                    row.get::<_, i64>(0)
                })
                .ok()
            });
        let replica_id = self.logstream.replica_id();
        let authored = self
            .logstream
            .version_vector()
            .ok()
            .and_then(|vector| vector.get(replica_id).copied())
            .unwrap_or(0);
        let mut roles = Vec::new();
        if drawer_count.is_some() {
            roles.push("replica");
        }
        if authored > 0 {
            roles.push("agents");
        }
        roles.push("compute");
        let accelerator = if self.config.uses_openai_compat_embedder() {
            json!({
                "provider": "openai-compat",
                "embedder": "openai-compat",
            })
        } else {
            json!({
                "provider": "CPU",
                "embedder": self.config.embedding_model.trim().to_ascii_lowercase(),
            })
        };
        json!({
            "roles": roles,
            "accelerator": accelerator,
            "drawers": drawer_count,
            "hardware": format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
            "advertised_at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        })
    }

    /// Serves MCP over stdio until the client disconnects.
    ///
    /// rmcp negotiates the lifecycle per client: pre-2026-07-28 clients open
    /// with the `initialize` handshake (falling back to the newest handshake
    /// revision if they ask for one we cannot serve that way), while
    /// 2026-07-28 clients skip it and carry their version in per-request
    /// `_meta`.
    pub async fn run(self) -> Result<()> {
        let (stdin, stdout) = rmcp::transport::stdio();
        serve_until_closed(self, stdin, stdout, MAX_LINE_LENGTH).await
    }

    /// The MCP tool catalogue, built once from its JSON definitions.
    fn tools() -> &'static [Tool] {
        &TOOLS
    }

    /// Process a single raw JSON-RPC 2.0 line and return an optional serialized
    /// response string (without trailing newline). Notifications return `None`.
    pub async fn process_json_rpc_line(self: &Arc<Self>, line: &str) -> Option<String> {
        let value: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                let resp = json_rpc_error_response(None, -32700, format!("Parse error: {e}"));
                return serialize_response(&resp);
            }
        };

        let obj = match value.as_object() {
            Some(o) => o,
            None => {
                let resp = json_rpc_error_response(
                    None,
                    -32600,
                    "Invalid Request: expected JSON object".to_string(),
                );
                return serialize_response(&resp);
            }
        };

        let id = obj.get("id").cloned();
        if let Some(ref id_val) = id {
            if !(id_val.is_null() || id_val.is_string() || id_val.is_number()) {
                let resp = json_rpc_error_response(
                    None,
                    -32600,
                    "Invalid Request: id must be a string, number, or null".to_string(),
                );
                return serialize_response(&resp);
            }
        }

        if obj.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
            let resp = json_rpc_error_response(
                id,
                -32600,
                "Invalid Request: jsonrpc must be '2.0'".to_string(),
            );
            return serialize_response(&resp);
        }

        let method = match obj.get("method").and_then(|v| v.as_str()) {
            Some(m) if !m.is_empty() => m.to_string(),
            _ => {
                let resp = json_rpc_error_response(
                    id,
                    -32600,
                    "Invalid Request: method must be a non-empty string".to_string(),
                );
                return serialize_response(&resp);
            }
        };

        // Notifications (missing id or notifications/*) never receive a response.
        if id.is_none() || method.starts_with("notifications/") {
            return None;
        }

        let params = obj.get("params").cloned();
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            method,
            params,
            id,
        };

        let span = span!(Level::INFO, "mcp_request", method = %req.method);
        let _enter = span.enter();

        let resp = self.handle_request(req).await;
        serialize_response(&resp)
    }

    async fn handle_request(self: &Arc<Self>, req: JsonRpcRequest) -> JsonRpcResponse {
        let method = req.method.clone();

        if method == "tools/call" {
            match req.params.as_ref() {
                Some(p) if p.is_object() => {
                    let name_ok = p
                        .get("name")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.is_empty());
                    let args_ok = matches!(
                        p.get("arguments"),
                        None | Some(Value::Null) | Some(Value::Object(_))
                    );
                    if !name_ok || !args_ok {
                        return json_rpc_error_response(
                            req.id,
                            -32602,
                            "Invalid params: tools/call requires string 'name' and optional object 'arguments'".to_string(),
                        );
                    }
                }
                _ => {
                    return json_rpc_error_response(
                        req.id,
                        -32602,
                        "Invalid params: tools/call requires an object".to_string(),
                    );
                }
            }
        }

        let call_heavy = method == "tools/call"
            && req
                .params
                .as_ref()
                .and_then(|p| p["name"].as_str())
                .is_some_and(is_heavy);

        let result = if call_heavy {
            let self_clone = Arc::clone(self);
            let req_params = req.params.clone();
            tokio::task::spawn_blocking(move || {
                let rt = tokio::runtime::Handle::current();
                rt.block_on(self_clone.handle_tools_call(req_params))
            })
            .await
            .unwrap_or_else(|e| Err(anyhow!("Blocking task panicked: {}", e)))
        } else {
            match method.as_str() {
                "initialize" => self.handle_initialize(req.params),
                "ping" => Ok(json!({})),
                "tools/list" => self.handle_tools_list(),
                "tools/call" => self.handle_tools_call(req.params).await,
                "resources/list" => Ok(json!({ "resources": [] })),
                "prompts/list" => Ok(json!({ "prompts": [] })),
                _ => {
                    return json_rpc_error_response(
                        req.id,
                        -32601,
                        format!("Method not found: {method}"),
                    );
                }
            }
        };

        match result {
            Ok(res) => JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                result: Some(res),
                error: None,
                id: req.id,
            },
            Err(e) => {
                error!("Tool error ({}): {}", method, e);
                json_rpc_error_response(req.id, -32603, format!("Internal server error: {}", e))
            }
        }
    }

    fn handle_initialize(&self, params: Option<Value>) -> Result<Value> {
        let client_version = params
            .as_ref()
            .and_then(|p| p.get("protocolVersion"))
            .and_then(|v| v.as_str())
            .unwrap_or(*SUPPORTED_PROTOCOL_VERSIONS.last().unwrap_or(&"2024-11-05"));

        let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&client_version) {
            client_version
        } else {
            SUPPORTED_PROTOCOL_VERSIONS[0]
        };

        Ok(json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {
                    "listChanged": true
                }
            },
            "serverInfo": {
                "name": "mempalace-rs",
                "version": env!("CARGO_PKG_VERSION")
            }
        }))
    }

    fn handle_tools_list(&self) -> Result<Value> {
        Ok(json!({ "tools": Self::tools() }))
    }
}

static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    serde_json::from_value(json!([
        {
            "name": "mempalace_status",
            "description": "Get system status overview. Returns counts of all memory drawers (stored items), wings (top-level categories), rooms (sub-categories), the AAAK compression protocol version, and storage statistics.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "mempalace_list_wings",
            "description": "List all wings (top-level memory categories) with their drawer counts.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "mempalace_list_rooms",
            "description": "List all rooms (sub-categories) within a specific wing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wing": { "type": "string" }
                },
                "required": ["wing"]
            }
        },
        {
            "name": "mempalace_get_taxonomy",
            "description": "Get complete hierarchical taxonomy: wings -> rooms -> drawer counts.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "mempalace_search",
            "description": "Search memories using vector, FTS5/BM25 lexical, or hybrid union retrieval with deterministic metadata filters. Accepts 'limit' (upstream) or 'n_results' (legacy).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "wing": { "type": "string" },
                    "room": { "type": "string" },
                    "limit": { "type": "integer", "default": 5, "minimum": 1, "maximum": 100 },
                    "n_results": { "type": "integer", "default": 5, "description": "Legacy alias for 'limit'" },
                    "source_file": { "type": "string", "description": "Exact stored source-file path" },
                    "since": { "type": "string", "description": "Inclusive ISO date/datetime lower bound" },
                    "before": { "type": "string", "description": "Exclusive ISO date/datetime upper bound" },
                    "max_distance": { "type": "number", "description": "Optional cosine distance cutoff (0=identical, 2=opposite)" },
                    "candidate_strategy": { "type": "string", "enum": ["vector", "union", "lexical"], "default": "vector" },
                    "include_media": { "type": "boolean", "default": false, "description": "Opt in to shared-cosine local media asset results" },
                    "query_task": { "type": "string", "enum": ["search", "code"], "default": "search", "description": "Multimodal query task prompt shape" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "mempalace_check_duplicate",
            "description": "Check if similar content already exists before storing. Accepts 'content' (upstream) or 'text' (legacy).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "Content to check for duplicates" },
                    "text": { "type": "string", "description": "Legacy alias for 'content'" },
                    "threshold": { "type": "number", "default": 0.9 }
                }
            }
        },
        {
            "name": "mempalace_get_aaak_spec",
            "description": "Get the AAAK (Agent-to-Agent Knowledge) protocol specification.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "mempalace_traverse",
            "description": "Walk the palace graph starting from a room. Upstream canonical name (alias for mempalace_traverse_graph).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "start_room": { "type": "string" },
                    "max_hops": { "type": "integer", "default": 2 }
                },
                "required": ["start_room"]
            }
        },
        {
            "name": "mempalace_traverse_graph",
            "description": "Traverse the memory palace graph starting from a specific room. Legacy alias for mempalace_traverse.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "start_room": { "type": "string" },
                    "max_hops": { "type": "integer", "default": 2 }
                },
                "required": ["start_room"]
            }
        },
        {
            "name": "mempalace_find_tunnels",
            "description": "Find connection tunnels (bridges) between otherwise disconnected memory rooms.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "mempalace_graph_stats",
            "description": "Get statistics about the palace graph structure.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "mempalace_event_append",
            "description": "Append an immutable agent-coordination event to the logstream (RFC 003). Use for delegating work (task.request), replying (task.reply), and announcing artifacts (patch.ready). Events are append-only; corrections are new events.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "type": { "type": "string", "description": "Event type, e.g. 'task.request', 'task.reply', 'patch.ready'" },
                    "stream": { "type": "string", "description": "Logical stream, e.g. 'project/mempalace' or 'shared_agent_brain'" },
                    "room": { "type": "string", "description": "Sub-channel, e.g. 'delegation', 'patches', 'reviews', 'status'" },
                    "topic": { "type": "string", "description": "Topic to group related work/sub-team, e.g. 'auth-v2', 'ui-redesign' (optional)" },
                    "from_agent": { "type": "string", "description": "Writer agent identity" },
                    "to_agent": { "type": "string", "description": "Target agent, or '*' for broadcast (optional)" },
                    "correlation_id": { "type": "string", "description": "Task/conversation id tying request and reply events (optional)" },
                    "branch": { "type": "string", "description": "Git branch, when relevant (optional)" },
                    "base_commit": { "type": "string", "description": "Git commit the work started from (optional)" },
                    "status": { "type": "string", "description": "One of: open, claimed, ready, applied, blocked, failed, superseded (optional)" },
                    "body": { "type": "string", "description": "Verbatim human-readable content (optional, max 256 KiB)" },
                    "metadata": { "type": "object", "description": "Extra structured fields, stored verbatim (optional)" },
                    "artifact_ids": { "type": "array", "items": { "type": "string" }, "description": "Ids of already-stored artifacts to reference (optional)" }
                },
                "required": ["type", "stream", "room", "from_agent"]
            }
        },
        {
            "name": "mempalace_task_create",
            "description": "Create a complete immutable task.request for another agent and return its exact stored event plus one short ready-to-paste handoff line. Use this instead of assembling raw task fields, especially when connected to a remote shared-brain hub. The caller must preview the exact task with the user before this append.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project routing name" },
                    "from_agent": { "type": "string", "description": "Requesting agent identity" },
                    "to_agent": { "type": "string", "description": "Worker agent identity" },
                    "goal": { "type": "string", "description": "Exact verbatim task goal" },
                    "branch": { "type": "string", "description": "Git branch for the work" },
                    "base_commit": { "type": "string", "description": "Immutable hexadecimal commit id the worker must start from; branches and tags are rejected" },
                    "done": { "type": "string", "description": "Exact verbatim definition of done" }
                },
                "required": ["project", "from_agent", "to_agent", "goal", "branch", "base_commit", "done"]
            }
        },
        {
            "name": "mempalace_event_list",
            "description": "List agent-coordination events with structured filters. Defaults to order='desc' (newest events first) when since_event_id is omitted (e.g. for sweeping recent inbox or inspecting recent history); defaults to order='asc' (chronological forward order) when resuming from since_event_id. Explicit order always overrides this default. Use since_event_id as the resume cursor: it means strictly AFTER that event in append order (rowid > anchor), so it cannot skip anything. For reverse/historical paging, use before_event_id (rowid < anchor). Do NOT resume with since_created_at — a peer's event syncs in whenever it arrives, so it can already be older than a timestamp cursor and be missed permanently; since_created_at is a time window ('what happened today'), not a cursor. Pass preview=true when sweeping a busy stream. to_agent=<you> also matches '*' broadcasts. writer=<agent> filters by who wrote an event; from_agent is your identity and never filters. To wait for future events, use mempalace_event_wait.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "stream": { "type": "string", "description": "Filter by stream (optional)" },
                    "room": { "type": "string", "description": "Filter by room (optional)" },
                    "topic": { "type": "string", "description": "Filter by topic (optional)" },
                    "type": { "type": "string", "description": "Filter by event type (optional)" },
                    "to_agent": { "type": "string", "description": "Filter by target agent; also matches '*' broadcasts (optional)" },
                    "from_agent": { "type": "string", "description": "Your agent identity (optional). NOT a filter: it never narrows the result. To filter by who wrote an event use writer." },
                    "writer": { "type": "string", "description": "Filter by the agent that wrote the event (optional)" },
                    "correlation_id": { "type": "string", "description": "Filter by correlation id (optional)" },
                    "status": { "type": "string", "description": "Filter by status (optional)" },
                    "since_event_id": { "type": "string", "description": "Return only events strictly after this event id in append order (optional)" },
                    "before_event_id": { "type": "string", "description": "Return only events strictly before this event id in append order (optional)" },
                    "since_created_at": { "type": "string", "description": "Time window filter, inclusive: events created at or after this time (YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ, optional). NOT a resume cursor — use since_event_id for that; a timestamp cursor silently drops peer events that sync in late. Dedup by id when using this." },
                    "limit": { "type": "integer", "description": "Max events to return (default 50)" },
                    "order": { "type": "string", "description": "'desc' (newest first, default without cursor) or 'asc' (chronological forward, default with since_event_id, optional)" },
                    "preview": { "type": "boolean", "description": "Truncate each event body to a short excerpt (marks body_truncated + body_length) so scanning many events stays cheap. since_event_id is strictly AFTER that id, so do not pass the truncated event's own id to re-fetch it — repeat the original filters with preview=false (default false)" }
                }
            }
        },
        {
            "name": "mempalace_event_wait",
            "description": "Block until a matching coordination event exists or the timeout expires (default 60s, max 5 minutes). Returns {timed_out: true, events: []} on timeout — a normal result, not an error. This is the right tool for actively waiting on a correlation_id you delegated or claimed. It already backs off internally, so do not wrap it in a tight retry loop: on timeout just call it again with since_event_id updated to the last event you processed. For long-lived consumers (daemons, dashboards) prefer the push stream at GET /logstream/stream, which takes the live-tail filter subset and the same since_event_id resume.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "stream": { "type": "string", "description": "Filter by stream (optional)" },
                    "room": { "type": "string", "description": "Filter by room (optional)" },
                    "topic": { "type": "string", "description": "Filter by topic (optional)" },
                    "type": { "type": "string", "description": "Filter by event type (optional)" },
                    "to_agent": { "type": "string", "description": "Filter by target agent; also matches '*' broadcasts (optional)" },
                    "from_agent": { "type": "string", "description": "Your agent identity (optional). NOT a filter: it never narrows the result. To filter by who wrote an event use writer." },
                    "writer": { "type": "string", "description": "Filter by the agent that wrote the event (optional)" },
                    "correlation_id": { "type": "string", "description": "Filter by correlation id (optional)" },
                    "status": { "type": "string", "description": "Filter by status (optional)" },
                    "since_event_id": { "type": "string", "description": "Only match events strictly after this event id (optional)" },
                    "since_created_at": { "type": "string", "description": "Time window filter, inclusive (optional). NOT a resume cursor — use since_event_id, which cannot skip a late-syncing peer event." },
                    "timeout_ms": { "type": "integer", "description": "How long to wait in milliseconds (default 60000, max 300000)" },
                    "limit": { "type": "integer", "description": "Max events to return when matches exist (default 50)" }
                }
            }
        },
        {
            "name": "mempalace_event_ack",
            "description": "Acknowledge a coordination event: appends a new event.ack routed back to the original writer with the correlation id copied. Never mutates the target event.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "event_id": { "type": "string", "description": "Id of the event to acknowledge" },
                    "from_agent": { "type": "string", "description": "Acknowledging agent identity" },
                    "status": { "type": "string", "description": "One of: open, claimed, ready, applied, blocked, failed, superseded (optional)" },
                    "body": { "type": "string", "description": "Verbatim ack notes (optional)" },
                    "topic": { "type": "string", "description": "Topic override (defaults to target event's topic, optional)" }
                },
                "required": ["event_id", "from_agent"]
            }
        },
        {
            "name": "mempalace_artifact_put",
            "description": "Store exact artifact content (unified diff patch, file, log, json, note) for agent handoffs. Returns id, sha256, and size_bytes. UTF-8 text only, max 4 MiB.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "description": "One of: patch, file, log, json, note" },
                    "content": { "type": "string", "description": "Exact artifact content" },
                    "created_by": { "type": "string", "description": "Writer agent identity" },
                    "metadata": { "type": "object", "description": "Extra structured fields, e.g. branch/base_commit (optional)" }
                },
                "required": ["kind", "content", "created_by"]
            }
        },
        {
            "name": "mempalace_artifact_get",
            "description": "Fetch a coordination artifact by id — exact content plus sha256 for verification.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "artifact_id": { "type": "string", "description": "Artifact id to fetch" }
                },
                "required": ["artifact_id"]
            }
        },
        {
            "name": "mempalace_patch_submit",
            "description": "Convenience: store a patch artifact and append its patch.ready event in one call. Use when handing completed work to another agent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "Unified diff content" },
                    "from_agent": { "type": "string", "description": "Submitting agent identity" },
                    "stream": { "type": "string", "description": "Logical stream, e.g. 'project/mempalace'" },
                    "room": { "type": "string", "description": "Sub-channel (default 'patches')" },
                    "topic": { "type": "string", "description": "Topic name (optional)" },
                    "to_agent": { "type": "string", "description": "Target agent or '*' (optional)" },
                    "correlation_id": { "type": "string", "description": "Task id tying this patch to its request (optional)" },
                    "branch": { "type": "string", "description": "Git branch (optional)" },
                    "base_commit": { "type": "string", "description": "Git commit the patch applies to (optional)" },
                    "body": { "type": "string", "description": "Verbatim notes (optional)" },
                    "metadata": { "type": "object", "description": "Extra structured fields (optional)" }
                },
                "required": ["content", "from_agent", "stream"]
            }
        },
        {
            "name": "mempalace_mesh_peers",
            "description": "Mesh estate snapshot (RFC 004): this replica's identity, version vector and node profile; each configured peer's reachability, last sync outcome, remote version vector and advertised profile; origins known only transitively; origin_profiles keyed by replica_id; and estate_source saying whether the peer status was observed in this process or published by the palace's hub (with published_at and whether that hub is still alive). Exactly the GET /sync/peers payload — tokens are never included.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "mempalace_add_drawer",
            "description": "Store verbatim (exact) content in a memory drawer.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": { "type": "string" },
                    "wing": { "type": "string" },
                    "room": { "type": "string" },
                    "source_file": { "type": "string" },
                    "added_by": { "type": "string" },
                    "created_by": { "type": "string", "description": "Alias for 'added_by'" },
                    "from_agent": { "type": "string", "description": "Alias for 'added_by'" }
                },
                "required": ["content"]
            }
        },
        {
            "name": "mempalace_get_drawer",
            "description": "Fetch a single drawer by ID — returns full content and metadata.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "drawer_id": { "type": ["string", "integer"], "description": "ID of the drawer to fetch" },
                    "memory_id": { "type": "integer", "description": "Legacy alias for 'drawer_id'" }
                }
            }
        },
        {
            "name": "mempalace_get_drawers",
            "description": "Fetch many drawers by ID in one call (1 to 500 IDs). Missing IDs are returned as error entries in 'results' and counted in 'errors'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "drawer_ids": {
                        "type": "array",
                        "items": { "type": ["string", "integer"] },
                        "description": "One or more drawer IDs to fetch (max 500)"
                    }
                },
                "required": ["drawer_ids"]
            }
        },
        {
            "name": "mempalace_list_drawers",
            "description": "List drawers with pagination and optional wing/room and since/before date filters.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wing": { "type": "string" },
                    "room": { "type": "string" },
                    "since": { "type": "string", "description": "Inclusive ISO date/datetime lower bound" },
                    "before": { "type": "string", "description": "Exclusive ISO date/datetime upper bound" },
                    "limit": { "type": "integer", "default": 20, "minimum": 1, "maximum": 100 },
                    "offset": { "type": "integer", "default": 0, "minimum": 0 },
                    "sort": { "type": "string", "enum": ["storage", "recent"], "default": "storage" },
                    "include_content": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "mempalace_update_drawer",
            "description": "Update an existing drawer's content and/or metadata (wing, room). Re-indexes embeddings when content changes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "drawer_id": { "type": ["string", "integer"], "description": "ID of the drawer to update" },
                    "memory_id": { "type": "integer", "description": "Legacy alias for 'drawer_id'" },
                    "content": { "type": "string" },
                    "wing": { "type": "string" },
                    "room": { "type": "string" }
                }
            }
        },
        {
            "name": "mempalace_delete_drawer",
            "description": "Permanently delete a memory drawer by ID. Accepts 'drawer_id' (string or integer, upstream) or 'memory_id' (integer, legacy).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "drawer_id": { "type": ["string", "integer"], "description": "ID of the drawer to delete" },
                    "memory_id": { "type": "integer", "description": "Legacy alias for 'drawer_id'" }
                }
            }
        },
        {
            "name": "mempalace_delete_drawers",
            "description": "Bulk-delete 1 to 500 drawers by ID. Missing or protected IDs are reported in 'results' and counted in 'errors'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "drawer_ids": {
                        "type": "array",
                        "items": { "type": ["string", "integer"] },
                        "description": "One or more drawer IDs to delete (max 500)"
                    }
                },
                "required": ["drawer_ids"]
            }
        },
        {
            "name": "mempalace_delete_by_source",
            "description": "Bulk-delete every non-protected drawer matching an exact source_file. Returns a dry-run preview by default; pass dry_run=false to commit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_file": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": true }
                },
                "required": ["source_file"]
            }
        },
        {
            "name": "mempalace_create_tunnel",
            "description": "Create a cross-wing tunnel linking two palace locations. Use when content in one project relates to another — e.g., an API design in project_api connects to a database schema in project_database.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_wing": { "type": "string", "description": "Wing of the source" },
                    "source_room": { "type": "string", "description": "Room in the source wing" },
                    "target_wing": { "type": "string", "description": "Wing of the target" },
                    "target_room": { "type": "string", "description": "Room in the target wing" },
                    "label": { "type": "string", "description": "Description of the connection" },
                    "source_drawer_id": { "type": "string", "description": "Optional specific drawer ID" },
                    "target_drawer_id": { "type": "string", "description": "Optional specific drawer ID" }
                },
                "required": ["source_wing", "source_room", "target_wing", "target_room"]
            }
        },
        {
            "name": "mempalace_list_tunnels",
            "description": "List all explicit cross-wing tunnels. Optionally filter by wing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wing": { "type": "string", "description": "Filter tunnels by wing (shows tunnels where wing is source or target)" }
                }
            }
        },
        {
            "name": "mempalace_delete_tunnel",
            "description": "Delete an explicit tunnel by its ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tunnel_id": { "type": "string", "description": "Tunnel ID to delete" }
                },
                "required": ["tunnel_id"]
            }
        },
        {
            "name": "mempalace_follow_tunnels",
            "description": "Follow tunnels from a room to see what it connects to in other wings. Returns connected rooms with drawer previews.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wing": { "type": "string", "description": "Wing to start from" },
                    "room": { "type": "string", "description": "Room to follow tunnels from" }
                },
                "required": ["wing", "room"]
            }
        },
        {
            "name": "mempalace_list_hallways",
            "description": "List within-wing hallway records (entity-to-entity co-occurrence links built at mine time), strongest first, paged. Optionally filter by wing. Returns {hallways, total, count, offset, limit}.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wing": { "type": "string", "description": "Filter hallways by wing" },
                    "limit": { "type": "integer", "description": "Page size (default 100, max 500)", "minimum": 1, "maximum": 500 },
                    "offset": { "type": "integer", "description": "Offset for pagination (default 0)", "minimum": 0 }
                }
            }
        },
        {
            "name": "mempalace_delete_hallway",
            "description": "Delete a hallway record by its ID. Returns {deleted: bool}.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "hallway_id": { "type": "string", "description": "Hallway ID to delete" }
                },
                "required": ["hallway_id"]
            }
        },
        {
            "name": "mempalace_mine",
            "description": "Mine a directory into the palace — the MCP equivalent of `mempalace mine`. mode='convos' also accepts a single conversation file. mode='projects' (default) ingests code/docs; mode='convos' ingests chat transcripts; mode='extract' ingests office documents (PDF/DOCX/RTF, requires the mempalace[extract] extra). Runs synchronously and returns the miner's summary as `output`. The palace write lock is automatic; a concurrent mine returns a structured already-running error. Orphan cleanup is separate — use mempalace_sync.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "Directory to mine, or one conversation file with mode='convos'." },
                    "mode": { "type": "string", "enum": ["projects", "convos", "extract"], "description": "Ingest mode: projects (code/docs, default), convos (chat transcripts), extract (office docs)." },
                    "wing": { "type": "string", "description": "Target wing (default: source directory name)." },
                    "agent": { "type": "string", "description": "Recorded on every drawer (default: mempalace)." },
                    "limit": { "type": "integer", "description": "Max files to process (0 = all). Default: 0." },
                    "dry_run": { "type": "boolean", "description": "Report what would be filed without writing. Default: false." },
                    "extract": { "type": "string", "enum": ["exchange", "general"], "description": "Convos extraction strategy: exchange (default) or general. Ignored by other modes." },
                    "include_ignored": { "type": "boolean", "x-mempalace-strict": true, "description": "Scan ignored files too. Projects mode only; default: false. Rust currently supports the boolean form, not upstream's project-relative path list." },
                    "include_subagents": { "type": "boolean", "x-mempalace-strict": true, "description": "Also mine Claude Code subagent transcripts (subagents/ dirs), matching CLI --include-subagents. Convos mode only; ignored by other modes. Default: false." }
                },
                "required": ["source"]
            }
        },
        {
            "name": "mempalace_sync",
            "description": "Prune drawers whose source files are gitignored, deleted, or moved. Returns dry-run report by default; pass apply=true to commit deletions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_dir": { "type": "string", "description": "Project root to scope the sync (optional; auto-detected from drawer metadata if omitted)" },
                    "wing": { "type": "string", "description": "Limit to one wing (optional)" },
                    "apply": { "type": "boolean", "description": "Actually delete drawers; default is dry-run preview" }
                }
            }
        },
        {
            "name": "mempalace_hook_settings",
            "description": "Get or set hook behavior. silent_save: True = save directly (no MCP clutter), False = legacy blocking. desktop_toast: True = show desktop notification. Call with no args to view.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "silent_save": { "type": "boolean", "description": "True = silent direct save, False = blocking MCP calls" },
                    "desktop_toast": { "type": "boolean", "description": "True = show desktop toast via notify-send" }
                }
            }
        },
        {
            "name": "mempalace_memories_filed_away",
            "description": "Check if a recent palace checkpoint was saved. Returns message count and timestamp.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "mempalace_kg_query",
            "description": "Query the Knowledge Graph for relationships involving a specific entity, with optional point-in-time 'as_of' filter.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "entity": { "type": "string" },
                    "as_of": { "type": "string", "description": "Date/datetime filter (YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ)" },
                    "direction": { "type": "string", "enum": ["incoming", "outgoing", "both"], "default": "both" }
                },
                "required": ["entity"]
            }
        },
        {
            "name": "mempalace_kg_add",
            "description": "Assert a new fact into the Knowledge Graph with optional temporal validity and provenance fields.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "subject": { "type": "string" },
                    "predicate": { "type": "string" },
                    "object": { "type": "string" },
                    "valid_from": { "type": "string" },
                    "valid_to": { "type": "string" },
                    "confidence": { "type": "number", "default": 1.0 },
                    "source_closet": { "type": "string" },
                    "source_file": { "type": "string" },
                    "source_drawer_id": { "type": "string" }
                },
                "required": ["subject", "predicate", "object"]
            }
        },
        {
            "name": "mempalace_kg_invalidate",
            "description": "Mark an active Knowledge Graph triple as ended without deleting it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "subject": { "type": "string" },
                    "predicate": { "type": "string" },
                    "object": { "type": "string" },
                    "ended": { "type": "string", "description": "YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ (default: today UTC)" }
                },
                "required": ["subject", "predicate", "object"]
            }
        },
        {
            "name": "mempalace_kg_supersede",
            "description": "Atomically replace a fact with its successor at a shared boundary instant.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "subject": { "type": "string" },
                    "predicate": { "type": "string" },
                    "old_object": { "type": "string" },
                    "new_object": { "type": "string" },
                    "at": { "type": "string", "description": "Boundary instant (YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ, defaults to now UTC)" }
                },
                "required": ["subject", "predicate", "old_object", "new_object"]
            }
        },
        {
            "name": "mempalace_kg_timeline",
            "description": "Chronological timeline of Knowledge Graph assertions with optional entity filter and pagination.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "entity": { "type": "string" },
                    "limit": { "type": "integer", "default": 100, "minimum": 1, "maximum": 100 },
                    "offset": { "type": "integer", "default": 0, "minimum": 0 }
                }
            }
        },
        {
            "name": "mempalace_kg_stats",
            "description": "Get Knowledge Graph statistics: entities, triples, current vs expired facts.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "mempalace_diary_write",
            "description": "Write an entry to an agent's chronological journal (diary). Accepts 'agent_name'/'agent' and 'entry'/'content'/'summary'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_name": { "type": "string", "description": "Agent name (upstream canonical)" },
                    "agent": { "type": "string", "description": "Legacy alias for 'agent_name'" },
                    "entry": { "type": "string", "description": "Diary entry text (upstream canonical)" },
                    "content": { "type": "string", "description": "Alias for 'entry'" },
                    "topic": { "type": "string" },
                    "wing": { "type": "string" }
                },
                "required": ["agent_name"]
            }
        },
        {
            "name": "mempalace_diary_read",
            "description": "Read recent entries from an agent's chronological journal. Accepts 'agent_name' or legacy 'agent'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_name": { "type": "string", "description": "Agent name (upstream canonical)" },
                    "agent": { "type": "string", "description": "Legacy alias for 'agent_name'" },
                    "last_n": { "type": "integer", "default": 10 },
                    "wing": { "type": "string" }
                },
                "required": ["agent_name"]
            }
        },
        {
            "name": "mempalace_prune",
            "description": "Semantic deduplication. Finds and merges similar memories.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "threshold": { "type": "number", "default": 0.85 },
                    "dry_run": { "type": "boolean", "default": true },
                    "wing": { "type": "string" }
                }
            }
        },
        {
            "name": "mempalace_checkpoint",
            "description": "Save a whole session in one call: semantic-dedups each item, files non-duplicates as drawers, then writes one diary entry.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "wing": { "type": "string" },
                                "room": { "type": "string" },
                                "content": { "type": "string" },
                                "text": { "type": "string", "description": "Legacy alias for 'content'" }
                            },
                            "required": ["wing", "room"]
                        }
                    },
                    "diary": { "type": "object" },
                    "dedup_threshold": { "type": "number", "default": 0.9 },
                    "added_by": { "type": "string" },
                    "created_by": { "type": "string" },
                    "from_agent": { "type": "string" }
                },
                "required": ["items"]
            }
        },
        {
            "name": "mempalace_reconnect",
            "description": "Force reconnect to the palace database and HNSW index, repairing any externally inserted SQLite rows and reloading graph taxonomy.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ]))
    .expect("built-in tool definitions are valid MCP tools")
});

impl McpServer {
    pub async fn handle_tools_call(&self, params: Option<Value>) -> Result<Value> {
        let params = params.ok_or_else(|| anyhow!("Missing params"))?;
        let name = params["name"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing tool name"))?;
        let args = params.get("arguments").unwrap_or(&Value::Null);
        let tool_result = self.dispatch_tool(name, args).await?;

        // Wrap in MCP-compliant content format
        Ok(json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string(&tool_result)?
            }]
        }))
    }

    /// Runs the named tool and returns its raw (unwrapped) JSON result.
    async fn dispatch_tool(&self, name: &str, args: &Value) -> Result<Value> {
        match name {
            "mempalace_status" => self.mempalace_status().await,
            "mempalace_list_wings" => self.mempalace_list_wings().await,
            "mempalace_list_rooms" => self.mempalace_list_rooms(args).await,
            "mempalace_get_taxonomy" => self.mempalace_get_taxonomy().await,
            "mempalace_search" => self.mempalace_search(args).await,
            "mempalace_check_duplicate" => self.mempalace_check_duplicate(args).await,
            "mempalace_get_aaak_spec" => self.mempalace_get_aaak_spec().await,
            "mempalace_traverse" => self.mempalace_traverse(args).await,
            "mempalace_traverse_graph" => self.mempalace_traverse_graph(args).await,
            "mempalace_find_tunnels" => self.mempalace_find_tunnels().await,
            "mempalace_graph_stats" => self.mempalace_graph_stats().await,
            "mempalace_task_create" => self.mempalace_task_create(args).await,
            "mempalace_event_append" => self.mempalace_event_append(args).await,
            "mempalace_event_list" => self.mempalace_event_list(args).await,
            "mempalace_event_wait" => self.mempalace_event_wait(args).await,
            "mempalace_event_ack" => self.mempalace_event_ack(args).await,
            "mempalace_artifact_put" => self.mempalace_artifact_put(args).await,
            "mempalace_artifact_get" => self.mempalace_artifact_get(args).await,
            "mempalace_patch_submit" => self.mempalace_patch_submit(args).await,
            "mempalace_mesh_peers" => self.mempalace_mesh_peers().await,
            "mempalace_add_drawer" => self.mempalace_add_drawer(args).await,
            "mempalace_get_drawer" => self.mempalace_get_drawer(args).await,
            "mempalace_get_drawers" => self.mempalace_get_drawers(args).await,
            "mempalace_list_drawers" => self.mempalace_list_drawers(args).await,
            "mempalace_update_drawer" => self.mempalace_update_drawer(args).await,
            "mempalace_delete_drawer" => self.mempalace_delete_drawer(args).await,
            "mempalace_delete_drawers" => self.mempalace_delete_drawers(args).await,
            "mempalace_delete_by_source" => self.mempalace_delete_by_source(args).await,
            "mempalace_create_tunnel" => self.mempalace_create_tunnel(args).await,
            "mempalace_list_tunnels" => self.mempalace_list_tunnels(args).await,
            "mempalace_delete_tunnel" => self.mempalace_delete_tunnel(args).await,
            "mempalace_follow_tunnels" => self.mempalace_follow_tunnels(args).await,
            "mempalace_list_hallways" => self.mempalace_list_hallways(args).await,
            "mempalace_delete_hallway" => self.mempalace_delete_hallway(args).await,
            "mempalace_mine" => self.mempalace_mine(args).await,
            "mempalace_sync" => self.mempalace_sync(args).await,
            "mempalace_hook_settings" => self.mempalace_hook_settings(args).await,
            "mempalace_memories_filed_away" => self.mempalace_memories_filed_away().await,
            "mempalace_kg_query" => self.mempalace_kg_query(args).await,
            "mempalace_kg_add" => self.mempalace_kg_add(args).await,
            "mempalace_kg_invalidate" => self.mempalace_kg_invalidate(args).await,
            "mempalace_kg_supersede" => self.mempalace_kg_supersede(args).await,
            "mempalace_kg_timeline" => self.mempalace_kg_timeline(args).await,
            "mempalace_kg_stats" => self.mempalace_kg_stats().await,
            "mempalace_diary_write" => self.mempalace_diary_write(args).await,
            "mempalace_diary_read" => self.mempalace_diary_read(args).await,
            "mempalace_prune" => self.mempalace_prune(args).await,
            "mempalace_checkpoint" => self.mempalace_checkpoint(args).await,
            "mempalace_reconnect" => self.mempalace_reconnect().await,
            _ => Err(anyhow!("Unknown tool: {}", name)),
        }
    }

    pub async fn mempalace_status(&self) -> Result<Value> {
        let (total, wings_count, rooms_count) = match self.open_vectors_db_readonly()? {
            Some(conn) => {
                let total: u64 = conn
                    .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get::<_, i64>(0))
                    .unwrap_or(0) as u64;
                let wings: u64 = conn
                    .query_row("SELECT COUNT(DISTINCT wing) FROM memories", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap_or(0) as u64;
                let rooms: u64 = conn
                    .query_row("SELECT COUNT(DISTINCT room) FROM memories", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap_or(0) as u64;
                (total, wings, rooms)
            }
            None => {
                let pg = self.pg.lock().await;
                (0, pg.wings.len() as u64, pg.rooms.len() as u64)
            }
        };

        Ok(json!({
            "total_memories": total,
            "total_drawers": total,
            "wings": wings_count,
            "rooms": rooms_count,
            "protocol": "mempalace-mcp-v1",
            "aaak_spec": crate::dialect::AAAK_VERSION,
            "storage_engine": "pure-rust-usearch"
        }))
    }

    pub async fn mempalace_list_wings(&self) -> Result<Value> {
        let max_wings = 100usize;
        let mut wings: BTreeMap<String, u64> = BTreeMap::new();
        let mut total_wings = 0usize;

        if let Some(conn) = self.open_vectors_db_readonly()? {
            let mut stmt = conn
                .prepare("SELECT wing, COUNT(*) FROM memories GROUP BY wing ORDER BY wing ASC")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
            })?;
            for row in rows {
                let (wing, count) = row?;
                total_wings += 1;
                if wings.len() < max_wings {
                    wings.insert(wing, count);
                }
            }
        }

        Ok(json!({ "wings": wings, "capped": total_wings > max_wings }))
    }

    pub async fn mempalace_list_rooms(&self, args: &Value) -> Result<Value> {
        let wing = args["wing"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing wing"))?;
        let max_rooms = 500usize;

        let rooms: Vec<String> = match self.open_vectors_db_readonly()? {
            Some(conn) => {
                let mut stmt = conn.prepare(
                    "SELECT DISTINCT room FROM memories WHERE wing = ?1 ORDER BY room ASC",
                )?;
                let rows = stmt.query_map(params![wing], |row| row.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            }
            None => {
                let pg = self.pg.lock().await;
                let mut list: Vec<String> = pg
                    .wings
                    .get(wing)
                    .map(|set| set.iter().cloned().collect())
                    .unwrap_or_default();
                list.sort();
                list
            }
        };

        let capped = rooms.len() > max_rooms;
        let result_rooms: Vec<String> = rooms.into_iter().take(max_rooms).collect();

        Ok(json!({ "wing": wing, "rooms": result_rooms, "capped": capped }))
    }

    pub async fn mempalace_get_taxonomy(&self) -> Result<Value> {
        let max_wings = 100usize;
        let max_rooms_per_wing = 100usize;
        let mut taxonomy: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
        let mut wing_count = 0usize;
        let mut capped = false;

        if let Some(conn) = self.open_vectors_db_readonly()? {
            let mut stmt = conn.prepare(
                "SELECT wing, room, COUNT(*) FROM memories GROUP BY wing, room ORDER BY wing ASC, room ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? as u64,
                ))
            })?;
            for row in rows {
                let (wing, room, count) = row?;
                if !taxonomy.contains_key(&wing) {
                    wing_count += 1;
                    if wing_count > max_wings {
                        capped = true;
                        continue;
                    }
                    taxonomy.insert(wing.clone(), BTreeMap::new());
                }
                if let Some(room_map) = taxonomy.get_mut(&wing) {
                    if room_map.len() >= max_rooms_per_wing {
                        capped = true;
                    } else {
                        room_map.insert(room, count);
                    }
                }
            }
        }

        Ok(json!({ "taxonomy": taxonomy, "capped": capped }))
    }

    async fn mempalace_search_impl(&self, args: &Value, read_only: bool) -> Result<Value> {
        let query = args["query"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing query"))?;
        let wing = args["wing"].as_str().map(|s| s.to_string());
        let room = args["room"].as_str().map(|s| s.to_string());
        let limit = extract_alias_u64(args, &["limit", "n_results"])
            .unwrap_or(5)
            .clamp(1, 100) as usize;

        let strategy_raw = args
            .get("candidate_strategy")
            .and_then(|v| v.as_str())
            .or_else(|| args.get("strategy").and_then(|v| v.as_str()))
            .unwrap_or("vector");
        let strategy = strategy_raw
            .parse::<SearchStrategy>()
            .map_err(anyhow::Error::msg)?;
        let options = SearchOptions {
            strategy,
            since: args["since"].as_str().map(str::to_string),
            before: args["before"].as_str().map(str::to_string),
            source_file: args["source_file"].as_str().map(str::to_string),
            max_distance: args
                .get("max_distance")
                .and_then(|v| v.as_f64())
                .map(|v| v as f32),
            ..SearchOptions::default()
        };

        let max_distance = options.max_distance;
        let comparison_options = options.clone();
        let include_media = args
            .get("include_media")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if read_only && include_media {
            return Err(anyhow!(
                "include_media is unavailable in read-only explorer search"
            ));
        }
        let mut retrieval_options = options;
        if include_media {
            retrieval_options.strategy = SearchStrategy::Vector;
        }
        let mut results = if read_only {
            self.searcher
                .search_memories_with_options_readonly(
                    query,
                    wing.clone(),
                    room.clone(),
                    limit,
                    retrieval_options,
                )
                .await?
        } else {
            self.searcher
                .search_memories_with_options(
                    query,
                    wing.clone(),
                    room.clone(),
                    limit,
                    retrieval_options,
                )
                .await?
        };

        if let Some(cutoff) = max_distance {
            let mut filtered_count = 0usize;
            if cutoff > 0.0 && strategy == SearchStrategy::Vector {
                let mut unfiltered_options = comparison_options.clone();
                unfiltered_options.max_distance = None;
                let unfiltered = if read_only {
                    self.searcher
                        .search_memories_with_options_readonly(
                            query,
                            wing.clone(),
                            room.clone(),
                            limit,
                            unfiltered_options,
                        )
                        .await?
                } else {
                    self.searcher
                        .search_memories_with_options(
                            query,
                            wing.clone(),
                            room.clone(),
                            limit,
                            unfiltered_options,
                        )
                        .await?
                };
                let before_len = unfiltered["results"].as_array().map_or(0, Vec::len);
                let after_len = results["results"].as_array().map_or(0, Vec::len);
                filtered_count = before_len.saturating_sub(after_len);
            }
            results["filtered_by_max_distance"] = json!(filtered_count);
            results["max_distance"] = json!(cutoff);
        }

        if include_media {
            let query_task = args
                .get("query_task")
                .and_then(Value::as_str)
                .unwrap_or("search");
            let media_embedder = crate::media_ingest::production_media_embedder(&self.config)?;
            let media_index = crate::media_ingest::MediaIndex::open_for_config(&self.config).ok();
            results =
                crate::media_search::search_with_media(crate::media_search::MediaSearchRequest {
                    query,
                    text_results: results,
                    index: media_index.as_ref(),
                    embedder: media_embedder
                        .as_ref()
                        .map(|embedder| embedder as &dyn crate::media::MediaEmbedder),
                    wing: wing.as_deref(),
                    room: room.as_deref(),
                    n_results: limit,
                    include_media: true,
                    query_task,
                    options: comparison_options,
                })?;
        }

        Ok(results)
    }

    pub async fn mempalace_search(&self, args: &Value) -> Result<Value> {
        self.mempalace_search_impl(args, false).await
    }

    pub async fn mempalace_search_readonly(&self, args: &Value) -> Result<Value> {
        self.mempalace_search_impl(args, true).await
    }

    pub async fn mempalace_check_duplicate(&self, args: &Value) -> Result<Value> {
        let text = extract_alias_str(args, &["content", "text"])
            .ok_or_else(|| anyhow!("Missing content (or legacy text)"))?;
        let threshold = args["threshold"].as_f64().unwrap_or(0.9);

        let results = self.searcher.search_memories(text, None, None, 1).await?;
        let mut similarity = 0.0;
        let mut is_duplicate = false;

        if let Some(hits) = results["results"].as_array() {
            if let Some(first) = hits.first() {
                similarity = first["similarity"].as_f64().unwrap_or(0.0);
                if similarity >= threshold {
                    is_duplicate = true;
                }
            }
        }

        Ok(json!({
            "is_duplicate": is_duplicate,
            "similarity": similarity,
            "threshold": threshold
        }))
    }

    pub async fn mempalace_get_aaak_spec(&self) -> Result<Value> {
        Ok(json!({
            "spec": "AAAK Dialect V:3.2",
            "version": crate::dialect::AAAK_VERSION,
            "compression_ratio": "~30x",
            "layers": ["L0: IDENTITY", "L1: ESSENTIAL", "L2: ON-DEMAND", "L3: SEARCH"],
            "format": "V:3.2\nWING|ROOM|DATE|SOURCE\n0:ENTITIES|TOPICS|\"QUOTE\"|EMOTIONS|FLAGS\nJSON:{overlay}",
            "proposition_format": "V:3.2\nWING|ROOM|DATE|SOURCE\nP0:ENTITIES|TOPICS|EMOTIONS|FLAGS\nP1:ENTITIES|TOPICS",
            "density_range": "1 (compact) – 10 (verbose), default 5",
            "features": [
                "versioning (V:3.2)",
                "adaptive density",
                "metadata overlay (JSON:)",
                "external emotion dictionary (emotions.json)",
                "proposition atomisation (compress_propositions)",
                "faithfulness scoring",
                "delta encoding"
            ],
            "entity_codes": self.dialect.entity_codes.len(),
            "custom_emotions": self.dialect.custom_emotions.len()
        }))
    }

    pub async fn mempalace_traverse(&self, args: &Value) -> Result<Value> {
        self.mempalace_traverse_graph(args).await
    }

    pub async fn mempalace_traverse_graph(&self, args: &Value) -> Result<Value> {
        let start_room = args["start_room"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing start_room"))?;
        let max_hops = args["max_hops"].as_u64().unwrap_or(2).min(5) as usize; // Capped

        let pg = self.pg.lock().await;
        let connected = pg.find_connected_rooms(start_room, max_hops);
        Ok(json!({ "start_room": start_room, "connected": connected }))
    }

    pub async fn mempalace_find_tunnels(&self) -> Result<Value> {
        let pg = self.pg.lock().await;
        let tunnels = pg.find_tunnels();
        Ok(json!({ "tunnels": tunnels }))
    }

    fn coord_string(args: &Value, key: &str) -> Option<String> {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    fn coord_required(args: &Value, key: &str) -> Result<String> {
        Self::coord_string(args, key).ok_or_else(|| anyhow!("Missing required argument: {key}"))
    }

    fn coord_required_present(args: &Value, key: &str) -> Result<String> {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("Missing required argument: {key}"))
    }

    fn coord_nonnegative_u64(args: &Value, key: &str, default: u64) -> Result<u64> {
        let message = if key == "limit" {
            "limit must be a positive integer"
        } else {
            "timeout_ms must be a non-negative number"
        };
        match args.get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(Value::Number(number)) => number.as_u64().ok_or_else(|| anyhow!("{message}")),
            Some(_) => Err(anyhow!("{message}")),
        }
    }

    fn coord_error(err: anyhow::Error) -> Value {
        json!({"success": false, "error": err.to_string()})
    }

    fn event_filter_from_args(args: &Value, default_order: Option<&str>) -> EventFilter {
        EventFilter {
            stream: Self::coord_string(args, "stream"),
            room: Self::coord_string(args, "room"),
            topic: Self::coord_string(args, "topic"),
            event_type: Self::coord_string(args, "type")
                .or_else(|| Self::coord_string(args, "event_type")),
            to_agent: Self::coord_string(args, "to_agent"),
            from_agent: Self::coord_string(args, "writer"),
            correlation_id: Self::coord_string(args, "correlation_id"),
            status: Self::coord_string(args, "status"),
            since_event_id: Self::coord_string(args, "since_event_id"),
            before_event_id: Self::coord_string(args, "before_event_id"),
            since_created_at: Self::coord_string(args, "since_created_at"),
            order: default_order.map(str::to_string),
        }
    }

    pub async fn mempalace_task_create(&self, args: &Value) -> Result<Value> {
        let result = (|| -> Result<Value> {
            let project = Self::coord_required(args, "project")?;
            let from_agent = Self::coord_required(args, "from_agent")?;
            let to_agent = Self::coord_required(args, "to_agent")?;
            let goal = Self::coord_required(args, "goal")?;
            let branch = Self::coord_required(args, "branch")?;
            let base_commit = Self::coord_required(args, "base_commit")?;
            let done = Self::coord_required(args, "done")?;
            let mut result = self.logstream.create_task(
                &project,
                &from_agent,
                &to_agent,
                &goal,
                &branch,
                &base_commit,
                &done,
            )?;
            result["success"] = json!(true);
            Ok(result)
        })();
        match result {
            Ok(value) => Ok(value),
            Err(err) => Ok(Self::coord_error(err)),
        }
    }

    pub async fn mempalace_event_append(&self, args: &Value) -> Result<Value> {
        let input = (|| -> Result<EventAppend> {
            let artifact_ids = match args.get("artifact_ids") {
                Some(Value::Array(values)) => values
                    .iter()
                    .map(|value| {
                        value.as_str().map(str::to_string).ok_or_else(|| {
                            anyhow!("artifact_ids must be a list of artifact id strings")
                        })
                    })
                    .collect::<Result<Vec<_>>>()?,
                Some(_) => {
                    return Err(anyhow!(
                        "artifact_ids must be a list of artifact id strings"
                    ))
                }
                None => Vec::new(),
            };
            Ok(EventAppend {
                event_type: Self::coord_string(args, "type")
                    .or_else(|| Self::coord_string(args, "event_type"))
                    .ok_or_else(|| anyhow!("Missing required argument: type"))?,
                stream: Self::coord_required(args, "stream")?,
                room: Self::coord_required(args, "room")?,
                topic: Self::coord_string(args, "topic"),
                from_agent: Self::coord_required(args, "from_agent")?,
                to_agent: Self::coord_string(args, "to_agent"),
                correlation_id: Self::coord_string(args, "correlation_id"),
                branch: Self::coord_string(args, "branch"),
                base_commit: Self::coord_string(args, "base_commit"),
                status: Self::coord_string(args, "status"),
                body: Self::coord_string(args, "body").unwrap_or_default(),
                metadata: args.get("metadata").cloned(),
                artifact_ids,
            })
        })();
        match input.and_then(|input| self.logstream.append_event(input)) {
            Ok(event) => Ok(json!({"success": true, "event": event})),
            Err(err) => Ok(Self::coord_error(err)),
        }
    }

    pub async fn mempalace_event_list(&self, args: &Value) -> Result<Value> {
        let limit = match Self::coord_nonnegative_u64(args, "limit", 50) {
            Ok(value) => value as usize,
            Err(err) => return Ok(json!({"error": err.to_string()})),
        };
        let default_order = if Self::coord_string(args, "since_event_id").is_some() {
            "asc"
        } else {
            "desc"
        };
        let mut filter = Self::event_filter_from_args(args, Some(default_order));
        filter.order = Self::coord_string(args, "order").or(filter.order);
        match self.logstream.list_events(&filter, limit) {
            Ok(mut events) => {
                let count = events.len();
                if args
                    .get("preview")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    for event in &mut events {
                        if let Some(body) = event.get("body").and_then(Value::as_str) {
                            let body_length = body.chars().count();
                            if body_length > CONTENT_PREVIEW_CHARS {
                                let preview =
                                    body.chars().take(CONTENT_PREVIEW_CHARS).collect::<String>();
                                event["body"] = json!(preview);
                                event["body_truncated"] = json!(true);
                                event["body_length"] = json!(body_length);
                            }
                        }
                    }
                }
                let mut result = json!({"events": events, "count": count});
                if Self::coord_string(args, "from_agent").is_some()
                    && Self::coord_string(args, "writer").is_none()
                {
                    result["note"] = json!("from_agent is your identity and does not filter event_list/event_wait. Filter by who wrote an event with writer=<agent>; for your inbox use to_agent=<you>.");
                }
                Ok(result)
            }
            Err(err) => Ok(json!({"error": err.to_string()})),
        }
    }

    pub async fn mempalace_event_wait(&self, args: &Value) -> Result<Value> {
        let timeout_ms = match Self::coord_nonnegative_u64(args, "timeout_ms", 60_000) {
            Ok(value) => value,
            Err(err) => return Ok(json!({"error": err.to_string()})),
        };
        let limit = match Self::coord_nonnegative_u64(args, "limit", 50) {
            Ok(value) => value as usize,
            Err(err) => return Ok(json!({"error": err.to_string()})),
        };
        let filter = Self::event_filter_from_args(args, None);
        match self.logstream.wait_events(timeout_ms, &filter, limit).await {
            Ok(mut result) => {
                let count = result
                    .get("events")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                result["count"] = json!(count);
                if Self::coord_string(args, "from_agent").is_some()
                    && Self::coord_string(args, "writer").is_none()
                {
                    result["note"] = json!("from_agent is your identity and does not filter event_list/event_wait. Filter by who wrote an event with writer=<agent>; for your inbox use to_agent=<you>.");
                }
                Ok(result)
            }
            Err(err) => Ok(json!({"error": err.to_string()})),
        }
    }

    pub async fn mempalace_event_ack(&self, args: &Value) -> Result<Value> {
        let result = (|| -> Result<Value> {
            let event_id = Self::coord_required(args, "event_id")?;
            let from_agent = Self::coord_required(args, "from_agent")?;
            self.logstream.ack_event(
                &event_id,
                &from_agent,
                Self::coord_string(args, "status").as_deref(),
                &Self::coord_string(args, "body").unwrap_or_default(),
                Self::coord_string(args, "topic").as_deref(),
            )
        })();
        match result {
            Ok(event) => Ok(json!({"success": true, "event": event})),
            Err(err) => Ok(Self::coord_error(err)),
        }
    }

    pub async fn mempalace_artifact_put(&self, args: &Value) -> Result<Value> {
        let result = (|| -> Result<Value> {
            let kind = Self::coord_required(args, "kind")?;
            let content = Self::coord_required_present(args, "content")?;
            let created_by = Self::coord_required(args, "created_by")?;
            self.logstream
                .put_artifact(&kind, &content, &created_by, args.get("metadata"))
        })();
        match result {
            Ok(artifact) => Ok(json!({"success": true, "artifact": artifact})),
            Err(err) => Ok(Self::coord_error(err)),
        }
    }

    pub async fn mempalace_artifact_get(&self, args: &Value) -> Result<Value> {
        let artifact_id = match Self::coord_required(args, "artifact_id") {
            Ok(id) => id,
            Err(err) => return Ok(Self::coord_error(err)),
        };
        match self.logstream.get_artifact(&artifact_id) {
            Ok(Some(artifact)) => Ok(json!({"artifact": artifact})),
            Ok(None) => Ok(json!({"error": format!("artifact {artifact_id:?} not found")})),
            Err(err) => Ok(json!({"error": err.to_string()})),
        }
    }

    pub async fn mempalace_patch_submit(&self, args: &Value) -> Result<Value> {
        let result = (|| -> Result<Value> {
            let content = Self::coord_required_present(args, "content")?;
            let from_agent = Self::coord_required(args, "from_agent")?;
            let stream = Self::coord_required(args, "stream")?;
            self.logstream.submit_patch(
                &content,
                &from_agent,
                &stream,
                Self::coord_string(args, "room")
                    .as_deref()
                    .or(Some("patches")),
                Self::coord_string(args, "to_agent").as_deref(),
                Self::coord_string(args, "correlation_id").as_deref(),
                Self::coord_string(args, "branch").as_deref(),
                Self::coord_string(args, "base_commit").as_deref(),
                &Self::coord_string(args, "body").unwrap_or_default(),
                args.get("metadata"),
                Self::coord_string(args, "topic").as_deref(),
            )
        })();
        match result {
            Ok(result) => Ok(json!({
                "success": true,
                "artifact": result.get("artifact").cloned().unwrap_or(Value::Null),
                "event": result.get("event").cloned().unwrap_or(Value::Null),
            })),
            Err(err) => Ok(Self::coord_error(err)),
        }
    }

    pub async fn mempalace_mesh_peers(&self) -> Result<Value> {
        let palace_path = self.config.palace_dir();
        let peers = match crate::mesh_sync::load_peers(&palace_path) {
            Ok(peers) => peers,
            Err(_) => Vec::new(),
        };
        let replica_id = self.logstream.replica_id().to_string();
        let local_vector = self.logstream.version_vector().unwrap_or_default();
        let hostname = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "localhost".to_string());
        let profile = self.node_profile();
        let mut named_origins = std::collections::HashSet::from([replica_id.clone()]);
        let mut peer_values = Vec::new();
        for peer in &peers {
            let name = peer.name.clone().unwrap_or_else(|| peer.url.clone());
            let mut object = serde_json::Map::new();
            object.insert("name".into(), json!(name.clone()));
            object.insert("url".into(), json!(peer.url.clone()));
            if let Some(state) = self.mesh_estate.peer_state(&name) {
                if let Some(state_object) = state.as_object() {
                    if let Some(peer_replica) = state_object
                        .get("replica_id")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        named_origins.insert(peer_replica.to_string());
                    }
                    for (key, value) in state_object {
                        if key != "url" {
                            object.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
            peer_values.push(Value::Object(object));
        }
        let mut unnamed = local_vector
            .keys()
            .filter(|origin| !named_origins.contains(*origin))
            .cloned()
            .collect::<Vec<_>>();
        unnamed.sort();
        let sync_interval_s = std::env::var("MEMPALACE_SYNC_INTERVAL")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(15.0);
        let origin_profiles = self.mesh_estate.profiles_snapshot(&replica_id, &profile);
        Ok(json!({
            "self": {
                "replica_id": replica_id,
                "name": hostname,
                "version_vector": local_vector,
                "profile": profile,
            },
            "peers": peer_values,
            "unnamed_origins": unnamed,
            "origin_profiles": origin_profiles,
            "sync_interval_s": sync_interval_s,
            "estate_source": {
                "in_process": self.mesh_estate.in_process(),
                "published_at": Value::Null,
                "writer_alive": false,
            },
        }))
    }

    pub async fn mempalace_graph_stats(&self) -> Result<Value> {
        let pg = self.pg.lock().await;
        Ok(json!({
            "total_rooms": pg.rooms.len(),
            "total_wings": pg.wings.len(),
            "avg_rooms_per_wing": if pg.wings.is_empty() { 0.0 } else { pg.rooms.len() as f64 / pg.wings.len() as f64 }
        }))
    }

    pub async fn mempalace_add_drawer(&self, args: &Value) -> Result<Value> {
        let content = args["content"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing content"))?;
        if content.len() > MAX_CONTENT_LEN {
            return Err(anyhow!("Content exceeds maximum size of 1MB"));
        }
        let wing = args["wing"].as_str().unwrap_or("general");
        let room = match args["room"].as_str() {
            Some(r) => r.to_string(),
            None => crate::miner::detect_hall(content, &self.config),
        };
        let source_file = args.get("source_file").and_then(|v| v.as_str());
        let added_by =
            extract_alias_str(args, &["added_by", "created_by", "from_agent"]).unwrap_or("mcp");

        self.wal_log(
            "add_drawer",
            json!({
                "wing": wing,
                "room": room,
                "source_file": source_file,
                "added_by": added_by,
                "content_len": content.len(),
                "content_preview": content_preview(content)
            }),
        )
        .await;

        let memory_id = self
            .searcher
            .add_memory(content, wing, &room, source_file, None)?;
        let mut pg = self.pg.lock().await;
        pg.add_room(&room, wing);

        Ok(json!({
            "status": "success",
            "drawer_id": memory_id.to_string(),
            "memory_id": memory_id,
            "wing": wing,
            "room": room,
            "source_file": source_file,
            "added_by": added_by
        }))
    }

    pub async fn mempalace_get_drawer(&self, args: &Value) -> Result<Value> {
        let id = extract_drawer_id_arg(args)?;
        let conn = self
            .open_vectors_db_readonly()?
            .ok_or_else(|| anyhow!("Drawer {id} not found"))?;
        let row = conn
            .query_row(
                "SELECT id, text_content, wing, room, source_file, valid_from, valid_to FROM memories WHERE id = ?1",
                params![id],
                |r| {
                    Ok(drawer_row_to_json(
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| anyhow!("Drawer {id} not found"))?;
        Ok(row)
    }

    pub async fn mempalace_get_drawers(&self, args: &Value) -> Result<Value> {
        let raw_ids = parse_bulk_drawer_ids(args)?;
        let conn = self.open_vectors_db_readonly()?;

        let mut results = Vec::with_capacity(raw_ids.len());
        let mut found = 0usize;
        let mut errors = 0usize;

        for raw in raw_ids {
            let id = match parse_drawer_id(&raw) {
                Ok(i) => i,
                Err(e) => {
                    errors += 1;
                    results.push(json!({ "drawer_id": raw, "error": e.to_string() }));
                    continue;
                }
            };
            let fetched = match &conn {
                Some(c) => c
                    .query_row(
                        "SELECT id, text_content, wing, room, source_file, valid_from, valid_to FROM memories WHERE id = ?1",
                        params![id],
                        |r| {
                            Ok(drawer_row_to_json(
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                            ))
                        },
                    )
                    .optional()?,
                None => None,
            };

            match fetched {
                Some(payload) => {
                    found += 1;
                    results.push(payload);
                }
                None => {
                    errors += 1;
                    results.push(json!({
                        "drawer_id": id.to_string(),
                        "error": format!("Drawer {id} not found")
                    }));
                }
            }
        }

        Ok(json!({
            "results": results,
            "found": found,
            "errors": errors
        }))
    }

    pub async fn mempalace_list_drawers(&self, args: &Value) -> Result<Value> {
        let wing = args.get("wing").and_then(|v| v.as_str());
        let room = args.get("room").and_then(|v| v.as_str());
        let since_ts = match args.get("since").and_then(|v| v.as_str()) {
            Some(s) => Some(parse_iso_to_unix(s, "since")?),
            None => None,
        };
        let before_ts = match args.get("before").and_then(|v| v.as_str()) {
            Some(s) => Some(parse_iso_to_unix(s, "before")?),
            None => None,
        };
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(20)
            .clamp(1, 100) as i64;
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as i64;
        let sort = args
            .get("sort")
            .and_then(|v| v.as_str())
            .unwrap_or("storage");
        let order_clause = match sort {
            "storage" => "ORDER BY id ASC",
            "recent" => "ORDER BY valid_from DESC, id DESC",
            other => {
                return Err(anyhow!(
                    "Invalid sort '{other}': expected 'storage' or 'recent'"
                ))
            }
        };
        let include_content = args
            .get("include_content")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let Some(conn) = self.open_vectors_db_readonly()? else {
            return Ok(json!({
                "drawers": [],
                "total": 0,
                "count": 0,
                "offset": offset,
                "limit": limit
            }));
        };

        let mut conditions: Vec<String> = Vec::new();
        let mut filter_params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        if let Some(w) = wing {
            conditions.push("wing = ?".to_string());
            filter_params.push(Box::new(w.to_string()));
        }
        if let Some(r) = room {
            conditions.push("room = ?".to_string());
            filter_params.push(Box::new(r.to_string()));
        }
        if let Some(ts) = since_ts {
            conditions.push("valid_from >= ?".to_string());
            filter_params.push(Box::new(ts));
        }
        if let Some(ts) = before_ts {
            conditions.push("valid_from < ?".to_string());
            filter_params.push(Box::new(ts));
        }

        let where_sql = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };

        let count_sql = format!("SELECT COUNT(*) FROM memories {where_sql}");
        let count_refs: Vec<&dyn rusqlite::ToSql> =
            filter_params.iter().map(|p| p.as_ref()).collect();
        let total: i64 = conn.query_row(&count_sql, count_refs.as_slice(), |r| r.get(0))?;

        let list_sql = format!(
            "SELECT id, text_content, wing, room, source_file, valid_from, valid_to
             FROM memories {where_sql} {order_clause} LIMIT ? OFFSET ?"
        );
        let mut list_params = filter_params;
        list_params.push(Box::new(limit));
        list_params.push(Box::new(offset));
        let list_refs: Vec<&dyn rusqlite::ToSql> = list_params.iter().map(|p| p.as_ref()).collect();

        let mut stmt = conn.prepare(&list_sql)?;
        let rows = stmt.query_map(list_refs.as_slice(), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<i64>>(6)?,
            ))
        })?;

        let mut drawers = Vec::new();
        for row in rows {
            let (id, content, w, r, source_file, valid_from, valid_to) = row?;
            let mut item = json!({
                "drawer_id": id.to_string(),
                "memory_id": id,
                "wing": w,
                "room": r,
                "content_preview": content_preview(&content),
                "metadata": {
                    "wing": w,
                    "room": r,
                    "source_file": source_file,
                    "filed_at": unix_to_rfc3339(valid_from),
                    "valid_from": valid_from,
                    "valid_to": valid_to
                }
            });
            if include_content {
                item["total_chars"] = json!(content.chars().count());
                item["content"] = json!(content);
            }
            drawers.push(item);
        }

        let count = drawers.len();
        Ok(json!({
            "drawers": drawers,
            "total": total,
            "count": count,
            "offset": offset,
            "limit": limit
        }))
    }

    pub async fn mempalace_update_drawer(&self, args: &Value) -> Result<Value> {
        let id = extract_drawer_id_arg(args)?;
        let new_content = args.get("content").and_then(|v| v.as_str());
        let new_wing = args.get("wing").and_then(|v| v.as_str());
        let new_room = args.get("room").and_then(|v| v.as_str());

        if let Some(c) = new_content {
            if c.len() > MAX_CONTENT_LEN {
                return Err(anyhow!("Content exceeds maximum size of 1MB"));
            }
        }

        let (final_content, final_wing, final_room, content_changed, revision_id) = {
            let mut guard = self.open_vector_storage_guard()?;
            let store = guard
                .as_mut()
                .ok_or_else(|| anyhow!("Vector storage unavailable"))?;
            let existing = store.get_memory_by_id(id)?;

            // Upstream `tool_update_drawer` preserves the replaced text before
            // overwrite; failure to write history aborts the update.
            let revision = if new_content.is_some() {
                Some(crate::revisions::append_drawer_revision(
                    &self.config.palace_dir(),
                    id.to_string(),
                    &existing.text_content,
                    Some(json!({
                        "wing": existing.wing.clone(),
                        "room": existing.room.clone(),
                        "source_file": existing.source_file.clone(),
                        "valid_from": existing.valid_from,
                        "valid_to": existing.valid_to,
                    })),
                )?)
            } else {
                None
            };
            let revision_id = revision.map(|r| r.revision_id);

            let target_content = new_content.unwrap_or(&existing.text_content).to_string();
            let target_wing = new_wing.unwrap_or(&existing.wing).to_string();
            let target_room = new_room.unwrap_or(&existing.room).to_string();
            let changed = new_content.is_some() && target_content != existing.text_content;

            if changed {
                let vector = store.embed_single(&target_content)?;
                store.db.execute(
                    "UPDATE memories SET text_content = ?1, wing = ?2, room = ?3 WHERE id = ?4",
                    params![target_content, target_wing, target_room, id],
                )?;
                store.delete_vector(id as u64)?;
                store.upsert_vector(id as u64, &vector)?;
                store.save_index_for_config(&self.config)?;
            } else {
                store.db.execute(
                    "UPDATE memories SET wing = ?1, room = ?2 WHERE id = ?3",
                    params![target_wing, target_room, id],
                )?;
            }

            (
                target_content,
                target_wing,
                target_room,
                changed,
                revision_id,
            )
        };

        {
            let mut pg = self.pg.lock().await;
            pg.add_room(&final_room, &final_wing);
        }

        self.wal_log(
            "update_drawer",
            json!({
                "drawer_id": id.to_string(),
                "wing": final_wing,
                "room": final_room,
                "content_changed": content_changed,
                "content_len": final_content.len(),
                "revision_id": revision_id.clone()
            }),
        )
        .await;

        Ok(json!({
            "status": "success",
            "drawer_id": id.to_string(),
            "memory_id": id,
            "wing": final_wing,
            "room": final_room,
            "content_changed": content_changed,
            "revision_id": revision_id
        }))
    }

    pub async fn mempalace_delete_drawer(&self, args: &Value) -> Result<Value> {
        let memory_id = extract_drawer_id_arg(args)?;

        self.wal_log(
            "delete_drawer",
            json!({ "memory_id": memory_id, "drawer_id": memory_id.to_string() }),
        )
        .await;

        // Round 4 Fix: Protected Wings
        let record = self.searcher.get_memory_by_id(memory_id)?;
        if is_protected_wing(&record.wing) {
            return Err(anyhow!(
                "Cannot delete protected memory in wing '{}'",
                record.wing
            ));
        }

        self.searcher.delete_memory(memory_id)?;
        let revisions_purged = crate::revisions::purge_drawer_revisions(
            &self.config.palace_dir(),
            &[memory_id.to_string()],
            None,
        )?;

        Ok(json!({
            "status": "success",
            "success": true,
            "memory_id": memory_id,
            "drawer_id": memory_id.to_string(),
            "revisions_purged": revisions_purged,
            "revisions_deleted": revisions_purged
        }))
    }

    pub async fn mempalace_delete_drawers(&self, args: &Value) -> Result<Value> {
        let raw_ids = parse_bulk_drawer_ids(args)?;
        let mut results = Vec::with_capacity(raw_ids.len());
        let mut deleted = 0usize;
        let mut errors = 0usize;
        let mut deleted_ids: Vec<String> = Vec::new();

        {
            let mut guard = self.open_vector_storage_guard()?;
            let store = guard
                .as_mut()
                .ok_or_else(|| anyhow!("Vector storage unavailable"))?;

            for raw in raw_ids {
                let id = match parse_drawer_id(&raw) {
                    Ok(i) => i,
                    Err(e) => {
                        errors += 1;
                        results.push(
                            json!({ "drawer_id": raw, "deleted": false, "error": e.to_string() }),
                        );
                        continue;
                    }
                };

                let record = match store.get_memory_by_id(id) {
                    Ok(r) => r,
                    Err(_) => {
                        errors += 1;
                        results.push(json!({
                            "drawer_id": id.to_string(),
                            "deleted": false,
                            "error": format!("Drawer {id} not found")
                        }));
                        continue;
                    }
                };

                if is_protected_wing(&record.wing) {
                    errors += 1;
                    results.push(json!({
                        "drawer_id": id.to_string(),
                        "deleted": false,
                        "error": format!("Cannot delete protected memory in wing '{}'", record.wing)
                    }));
                    continue;
                }

                store.delete_memory(id)?;
                deleted += 1;
                deleted_ids.push(id.to_string());
                results.push(json!({
                    "drawer_id": id.to_string(),
                    "memory_id": id,
                    "deleted": true
                }));
            }

            if deleted > 0 {
                store.save_index_for_config(&self.config)?;
            }
        }

        self.wal_log(
            "delete_drawers",
            json!({ "deleted": deleted, "errors": errors }),
        )
        .await;

        let revisions_purged = if deleted_ids.is_empty() {
            0
        } else {
            crate::revisions::purge_drawer_revisions(&self.config.palace_dir(), &deleted_ids, None)?
        };

        let result_count = results.len();
        Ok(json!({
            "results": results,
            "count": result_count,
            "deleted": deleted,
            "errors": errors,
            "revisions_purged": revisions_purged,
            "revisions_deleted": revisions_purged
        }))
    }

    pub async fn mempalace_delete_by_source(&self, args: &Value) -> Result<Value> {
        let source_file = args
            .get("source_file")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Missing source_file"))?;
        let dry_run = args
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let mut matched_ids = Vec::new();
        let mut protected_count = 0usize;
        let mut sample = Vec::new();
        let mut deleted = 0usize;
        let mut preserve_count = 0usize;
        let mut index_current_count = 0usize;
        let mut unknown_count = 0usize;

        if dry_run {
            if let Some(conn) = self.open_vectors_db_readonly()? {
                let metadata_column = if crate::sync::memories_has_metadata_json(&conn)? {
                    "metadata_json"
                } else {
                    "NULL"
                };
                let sql = format!(
                    "SELECT id, wing, room, text_content, {metadata_column} FROM memories WHERE source_file = ?1 ORDER BY id ASC"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![source_file], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                })?;
                for row in rows {
                    let (id, wing, room, content, metadata_json) = row?;
                    let retention_class =
                        crate::retention::retention_class_metadata_json(metadata_json.as_deref());
                    match retention_class {
                        crate::retention::PRESERVE => preserve_count += 1,
                        crate::retention::INDEX_CURRENT => index_current_count += 1,
                        _ => unknown_count += 1,
                    }
                    let protected = is_protected_wing(&wing);
                    if protected {
                        protected_count += 1;
                    }
                    matched_ids.push((id, protected));
                    if sample.len() < 10 {
                        sample.push(json!({
                            "drawer_id": id.to_string(),
                            "wing": wing,
                            "room": room,
                            "protected": protected,
                            "retention_class": retention_class,
                            "content_preview": content_preview(&content)
                        }));
                    }
                }
            }
        } else {
            let mut guard = self.open_vector_storage_guard()?;
            let store = guard
                .as_mut()
                .ok_or_else(|| anyhow!("Vector storage unavailable"))?;
            let metadata_column = if crate::sync::memories_has_metadata_json(&store.db)? {
                "metadata_json"
            } else {
                "NULL"
            };
            let sql = format!(
                "SELECT id, wing, room, text_content, {metadata_column} FROM memories WHERE source_file = ?1 ORDER BY id ASC"
            );
            let mut stmt = store.db.prepare(&sql)?;
            let rows = stmt
                .query_map(params![source_file], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            for (id, wing, room, content, metadata_json) in rows {
                let retention_class =
                    crate::retention::retention_class_metadata_json(metadata_json.as_deref());
                match retention_class {
                    crate::retention::PRESERVE => preserve_count += 1,
                    crate::retention::INDEX_CURRENT => index_current_count += 1,
                    _ => unknown_count += 1,
                }
                let protected = is_protected_wing(&wing);
                if protected {
                    protected_count += 1;
                }
                matched_ids.push((id, protected));
                if sample.len() < 10 {
                    sample.push(json!({
                        "drawer_id": id.to_string(),
                        "wing": wing,
                        "room": room,
                        "protected": protected,
                        "retention_class": retention_class,
                        "content_preview": content_preview(&content)
                    }));
                }
            }

            for (id, protected) in &matched_ids {
                if !protected {
                    store.delete_memory(*id)?;
                    deleted += 1;
                }
            }
            if deleted > 0 {
                store.save_index_for_config(&self.config)?;
            }
        }

        if !dry_run {
            self.wal_log(
                "delete_by_source",
                json!({
                    "source_file": source_file,
                    "deleted": deleted,
                    "skipped_protected": protected_count
                }),
            )
            .await;
        }

        let revisions_purged = if !dry_run {
            crate::revisions::purge_drawer_revisions(
                &self.config.palace_dir(),
                &matched_ids
                    .iter()
                    .map(|(id, _)| id.to_string())
                    .collect::<Vec<_>>(),
                Some(source_file),
            )?
        } else {
            0
        };

        Ok(json!({
            "source_file": source_file,
            "dry_run": dry_run,
            "matched": matched_ids.len(),
            "deleted": deleted,
            "skipped_protected": protected_count,
            "by_class": {
                "preserve": preserve_count,
                "index_current": index_current_count,
                "unknown": unknown_count
            },
            "sample": sample,
            "revisions_purged": revisions_purged,
            "revisions_deleted": revisions_purged
        }))
    }

    pub async fn mempalace_create_tunnel(&self, args: &Value) -> Result<Value> {
        let source_wing = args["source_wing"]
            .as_str()
            .ok_or_else(|| anyhow!("source_wing is required"))?;
        let source_room = args["source_room"]
            .as_str()
            .ok_or_else(|| anyhow!("source_room is required"))?;
        let target_wing = args["target_wing"]
            .as_str()
            .ok_or_else(|| anyhow!("target_wing is required"))?;
        let target_room = args["target_room"]
            .as_str()
            .ok_or_else(|| anyhow!("target_room is required"))?;
        let label = args["label"].as_str().unwrap_or("");
        let source_drawer_id = args["source_drawer_id"].as_str();
        let target_drawer_id = args["target_drawer_id"].as_str();
        let tunnel = crate::tunnels::create_tunnel(
            &self.config,
            source_wing,
            source_room,
            target_wing,
            target_room,
            label,
            source_drawer_id,
            target_drawer_id,
            "explicit",
        )?;
        self.wal_log(
            "create_tunnel",
            json!({"tunnel_id": tunnel.id.clone(), "source_wing": source_wing, "source_room": source_room, "target_wing": target_wing, "target_room": target_room}),
        )
        .await;
        Ok(crate::tunnels::tunnel_json(&tunnel))
    }

    pub async fn mempalace_list_tunnels(&self, args: &Value) -> Result<Value> {
        let wing = args["wing"].as_str();
        let tunnels = crate::tunnels::list_tunnels(&self.config, wing)?;
        Ok(json!(tunnels))
    }

    pub async fn mempalace_delete_tunnel(&self, args: &Value) -> Result<Value> {
        let tunnel_id = args["tunnel_id"]
            .as_str()
            .ok_or_else(|| anyhow!("tunnel_id is required"))?;
        if crate::tunnels::delete_tunnel(&self.config, tunnel_id)? {
            self.wal_log("delete_tunnel", json!({"tunnel_id": tunnel_id}))
                .await;
        }
        Ok(json!({"deleted": tunnel_id}))
    }

    pub async fn mempalace_follow_tunnels(&self, args: &Value) -> Result<Value> {
        let wing = args["wing"]
            .as_str()
            .ok_or_else(|| anyhow!("wing is required"))?;
        let room = args["room"]
            .as_str()
            .ok_or_else(|| anyhow!("room is required"))?;
        let record = args["record"].as_bool().unwrap_or(true);
        Ok(json!(crate::tunnels::follow_tunnels(
            &self.config,
            wing,
            room,
            record
        )?))
    }

    pub async fn mempalace_list_hallways(&self, args: &Value) -> Result<Value> {
        let wing = args["wing"].as_str();
        let limit = args["limit"].as_u64().unwrap_or(100).clamp(1, 500) as usize;
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        let mut hallways = crate::hallways::list_hallways(&self.config, wing);
        hallways.sort_by(|a, b| {
            b.co_occurrence_count
                .cmp(&a.co_occurrence_count)
                .then_with(|| a.id.cmp(&b.id))
        });
        let total = hallways.len();
        let page: Vec<_> = hallways.into_iter().skip(offset).take(limit).collect();
        let count = page.len();
        Ok(json!({
            "hallways": page,
            "total": total,
            "count": count,
            "offset": offset,
            "limit": limit,
        }))
    }

    pub async fn mempalace_delete_hallway(&self, args: &Value) -> Result<Value> {
        let hallway_id = args["hallway_id"]
            .as_str()
            .ok_or_else(|| anyhow!("hallway_id is required"))?;
        let deleted = crate::hallways::delete_hallway(&self.config, hallway_id)?;
        Ok(json!({"deleted": deleted}))
    }

    pub async fn mempalace_mine(&self, args: &Value) -> Result<Value> {
        let source = args["source"]
            .as_str()
            .ok_or_else(|| anyhow!("source is required"))?;
        let mode = args["mode"].as_str().unwrap_or("projects");
        if !matches!(mode, "projects" | "convos" | "extract") {
            return Ok(
                json!({"success": false, "error": format!("invalid mode '{mode}'; expected one of: projects, convos, extract")}),
            );
        }
        let include_ignored_projects = match args.get("include_ignored") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(Value::Array(_)) => {
                return Ok(
                    json!({"success": false, "error": "include_ignored must be a boolean; upstream's project-relative path list is not implemented by the Rust miner", "error_class": "ValueError"}),
                );
            }
            _ => {
                return Ok(
                    json!({"success": false, "error": "include_ignored must be a boolean", "error_class": "ValueError"}),
                );
            }
        };
        if include_ignored_projects && mode != "projects" {
            return Ok(
                json!({"success": false, "error": "include_ignored is supported only in projects mode", "error_class": "ValueError"}),
            );
        }
        let source_path = PathBuf::from(crate::config::expand_tilde(source));
        if !source_path.is_dir() && !(mode == "convos" && source_path.is_file()) {
            if source_path.is_file() {
                return Ok(
                    json!({"success": false, "error": format!("{mode} mode mines directories; {source:?} is a file — pass its directory, or use mode='convos' for a single conversation file")}),
                );
            }
            return Ok(json!({"success": false, "error": format!("source not found: {source:?}")}));
        }

        let wing = args["wing"].as_str().map(str::to_string);
        let agent = args["agent"].as_str().unwrap_or("mempalace").to_string();
        let limit_raw = args["limit"].as_u64().unwrap_or(0) as usize;
        let limit = (limit_raw > 0).then_some(limit_raw);
        let dry_run = args["dry_run"].as_bool().unwrap_or(false);
        let src = source_path.to_string_lossy().to_string();
        let mode_owned = mode.to_string();
        let extract_general = args["extract"].as_str().unwrap_or("exchange") == "general";
        let include_subagents = args["include_subagents"].as_bool().unwrap_or(false);
        let config = self.config.clone();

        // The miners take `&Storage`, and `Storage` is not `Sync`, so their
        // futures are not `Send` and cannot be awaited inside the rmcp server
        // handler directly. Run the whole mine on a blocking thread with its
        // own current-thread runtime; only Send inputs/outputs cross threads.
        let mined = tokio::task::spawn_blocking(move || -> Result<Value> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| anyhow!("mine runtime build failed: {e}"))?;
            rt.block_on(async move {
                let storage = crate::storage::Storage::open_for_config(&config)?;
                match mode_owned.as_str() {
                    "convos" => {
                        let extract_mode = if extract_general {
                            crate::extractor::ExtractionMode::General
                        } else {
                            crate::extractor::ExtractionMode::Exchange
                        };
                        let options = crate::convo_miner::ConvoMineOptions {
                            wing_override: wing,
                            agent: Some(agent),
                            extract_mode,
                            include_subagents,
                            limit,
                            dry_run,
                            ..Default::default()
                        };
                        crate::convo_miner::mine_convos_with_options(
                            &src, &storage, &config, options,
                        )
                        .await
                        .map(|report| serde_json::to_value(report).unwrap_or_else(|_| json!({})))
                    }
                    "extract" => {
                        // Rust's project miner already contains the local office-format
                        // extraction path used by the CLI; there is no separate optional
                        // Python dependency stack to invoke.
                        let options = crate::miner::ProjectMineOptions {
                            wing_override: wing,
                            agent: Some(agent),
                            limit,
                            dry_run,
                            extract_office_formats: true,
                            ..Default::default()
                        };
                        crate::miner::mine_project_with_options(&src, &storage, &config, options)
                            .await
                            .map(|report| {
                                serde_json::to_value(report).unwrap_or_else(|_| json!({}))
                            })
                    }
                    _ => {
                        let options = crate::miner::ProjectMineOptions {
                            wing_override: wing,
                            agent: Some(agent),
                            limit,
                            dry_run,
                            include_ignored: include_ignored_projects,
                            ..Default::default()
                        };
                        crate::miner::mine_project_with_options(&src, &storage, &config, options)
                            .await
                            .map(|report| {
                                serde_json::to_value(report).unwrap_or_else(|_| json!({}))
                            })
                    }
                }
            })
        })
        .await
        .map_err(|e| anyhow!("mine task join failed: {e}"))?;

        match mined {
            Ok(output) => {
                self.wal_log(
                    "mine",
                    json!({"source": source, "mode": mode, "dry_run": dry_run}),
                )
                .await;
                let output_text = if let Some(text) = output.as_str() {
                    text.to_string()
                } else {
                    format!(
                        "Mine summary ({mode}): files_scanned={} files_processed={} drawers_filed={} dry_run={}",
                        output["files_scanned"].as_u64().unwrap_or(0),
                        output["files_processed"].as_u64().unwrap_or(0),
                        output["drawers_filed"].as_u64().unwrap_or(0),
                        output["dry_run"].as_bool().unwrap_or(dry_run),
                    )
                };
                let output_truncated = output_text.len() > 4000;
                let output_text = if output_truncated {
                    output_text[output_text.len() - 4000..].to_string()
                } else {
                    output_text
                };
                let mut payload = json!({"success": true, "mode": mode, "dry_run": dry_run, "output": output_text});
                if output_truncated {
                    payload["output_truncated"] = json!(true);
                }
                Ok(payload)
            }
            Err(e) => Ok(
                json!({"success": false, "error": format!("mine failed: {e}"), "error_class": "Error"}),
            ),
        }
    }

    pub async fn mempalace_sync(&self, args: &Value) -> Result<Value> {
        let apply = args["apply"].as_bool().unwrap_or(false);
        let wing = args["wing"].as_str().map(str::to_string);
        let roots = args["project_dir"]
            .as_str()
            .map(|p| vec![PathBuf::from(crate::config::expand_tilde(p))])
            .unwrap_or_default();
        let options = crate::sync::OrphanSyncOptions {
            wing,
            roots,
            dry_run: !apply,
        };
        match crate::sync::prune_orphans(
            self.config.vectors_db_path(),
            Some(&self.config.vectors_index_path()),
            &options,
        ) {
            Ok(report) => {
                if apply {
                    self.wal_log(
                        "sync",
                        json!({"deleted": report.deleted, "scanned": report.scanned}),
                    )
                    .await;
                }
                let missing = report
                    .orphans
                    .iter()
                    .filter(|entry| entry.reason == crate::sync::OrphanReason::MissingFile)
                    .count();
                let gitignored = report
                    .orphans
                    .iter()
                    .filter(|entry| entry.reason == crate::sync::OrphanReason::GitIgnored)
                    .count();
                let mut by_source = std::collections::BTreeMap::<String, usize>::new();
                for entry in &report.orphans {
                    *by_source.entry(entry.source_file.clone()).or_insert(0) += 1;
                }
                let orphan_count = report.orphans.len();
                let scanned = report.scanned;
                let deleted = report.deleted;
                let mut value = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("success".to_string(), json!(true));
                    obj.insert(
                        "kept".to_string(),
                        json!(scanned.saturating_sub(orphan_count)),
                    );
                    obj.insert("gitignored".to_string(), json!(gitignored));
                    obj.insert("missing".to_string(), json!(missing));
                    obj.insert("unresolved".to_string(), json!(0));
                    obj.insert("no_source".to_string(), json!(0));
                    obj.insert("out_of_scope".to_string(), json!(0));
                    obj.insert("preserved".to_string(), json!(0));
                    obj.insert("removed_drawers".to_string(), json!(deleted));
                    obj.insert("removed_closets".to_string(), json!(0));
                    obj.insert("by_source".to_string(), json!(by_source));
                    obj.insert("unresolved_by_source".to_string(), json!({}));
                    obj.insert("preserved_by_source".to_string(), json!({}));
                }
                Ok(value)
            }
            Err(e) => Ok(json!({"success": false, "error": format!("sync failed: {e}")})),
        }
    }

    pub async fn mempalace_hook_settings(&self, args: &Value) -> Result<Value> {
        let path = self.config.config_dir.join("hook_settings.json");
        let mut settings = if path.exists() {
            serde_json::from_str::<Value>(&fs::read_to_string(&path)?).unwrap_or_else(|_| json!({}))
        } else {
            json!({})
        };
        let current_silent = settings["silent_save"].as_bool().unwrap_or(true);
        let current_toast = settings["desktop_toast"].as_bool().unwrap_or(false);
        let mut silent = current_silent;
        let mut toast = current_toast;
        let mut updated = Vec::new();
        if let Some(value) = args.get("silent_save").and_then(Value::as_bool) {
            silent = value;
            updated.push(format!("silent_save → {value}"));
        }
        if let Some(value) = args.get("desktop_toast").and_then(Value::as_bool) {
            toast = value;
            updated.push(format!("desktop_toast → {value}"));
        }
        if !updated.is_empty() {
            fs::create_dir_all(&self.config.config_dir)?;
            settings["silent_save"] = json!(silent);
            settings["desktop_toast"] = json!(toast);
            fs::write(&path, serde_json::to_string_pretty(&settings)?)?;
        }
        let mut out = json!({
            "success": true,
            "settings": {"silent_save": silent, "desktop_toast": toast},
        });
        if !updated.is_empty() {
            out["updated"] = json!(updated);
        }
        Ok(out)
    }

    pub async fn mempalace_memories_filed_away(&self) -> Result<Value> {
        let candidates = [
            self.config
                .config_dir
                .join("state")
                .join("hook_state")
                .join("last_checkpoint"),
            self.config
                .config_dir
                .join("hook_state")
                .join("last_checkpoint"),
        ];
        let Some(path) = candidates.into_iter().find(|p| p.is_file()) else {
            return Ok(json!({
                "status": "quiet",
                "message": "No recent journal entry",
                "count": 0,
                "timestamp": null,
            }));
        };
        let text = fs::read_to_string(&path)?;
        let data: Value = match serde_json::from_str(&text) {
            Ok(data) => data,
            Err(_) => {
                let _ = fs::remove_file(&path);
                return Ok(json!({
                    "status": "error",
                    "message": "✦ Journal entry filed in the palace",
                    "count": 0,
                    "timestamp": null,
                }));
            }
        };
        let _ = fs::remove_file(&path);
        let count = data["msgs"]
            .as_u64()
            .or_else(|| data["count"].as_u64())
            .unwrap_or(0);
        let timestamp = data["ts"].clone();
        Ok(json!({
            "status": "ok",
            "message": format!("✦ {count} messages tucked into drawers"),
            "count": count,
            "timestamp": timestamp,
        }))
    }

    pub async fn mempalace_kg_query(&self, args: &Value) -> Result<Value> {
        let entity = args["entity"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing entity"))?;
        let direction = args["direction"].as_str().unwrap_or("both");
        if !matches!(direction, "incoming" | "outgoing" | "both") {
            return Err(anyhow!(
                "direction must be 'incoming', 'outgoing', or 'both'"
            ));
        }
        let as_of = match args.get("as_of").and_then(|v| v.as_str()) {
            Some(s) => Some(normalize_iso_temporal(s, "as_of")?),
            None => None,
        };

        let _guard = self.kg.lock().await;
        let conn = self.open_kg_conn()?;
        let eid = entity_id(entity);
        let mut results = Vec::new();

        if direction == "outgoing" || direction == "both" {
            let mut stmt = conn.prepare(
                "SELECT t.id, t.predicate, e.name, t.valid_from, t.valid_to, t.confidence, t.source_closet, t.source_file, t.source_drawer_id, t.extracted_at
                 FROM triples t JOIN entities e ON t.object = e.id WHERE t.subject = ?1",
            )?;
            let rows = stmt.query_map(params![eid], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, f64>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            })?;
            for row in rows {
                let (id, pred, obj, vf, vt, conf, closet, sfile, sdrawer, ext) = row?;
                if let Some(ref cutoff) = as_of {
                    if !fact_matches_as_of(vf.as_deref(), vt.as_deref(), cutoff) {
                        continue;
                    }
                }
                let current = vt.is_none();
                results.push(json!({
                    "id": id,
                    "direction": "outgoing",
                    "subject": entity,
                    "predicate": pred,
                    "object": obj,
                    "valid_from": vf,
                    "valid_to": vt,
                    "confidence": conf,
                    "source_closet": closet,
                    "source_file": sfile,
                    "source_drawer_id": sdrawer,
                    "extracted_at": ext,
                    "current": current
                }));
            }
        }

        if direction == "incoming" || direction == "both" {
            let mut stmt = conn.prepare(
                "SELECT t.id, e.name, t.predicate, t.valid_from, t.valid_to, t.confidence, t.source_closet, t.source_file, t.source_drawer_id, t.extracted_at
                 FROM triples t JOIN entities e ON t.subject = e.id WHERE t.object = ?1",
            )?;
            let rows = stmt.query_map(params![eid], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, f64>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            })?;
            for row in rows {
                let (id, sub, pred, vf, vt, conf, closet, sfile, sdrawer, ext) = row?;
                if let Some(ref cutoff) = as_of {
                    if !fact_matches_as_of(vf.as_deref(), vt.as_deref(), cutoff) {
                        continue;
                    }
                }
                let current = vt.is_none();
                results.push(json!({
                    "id": id,
                    "direction": "incoming",
                    "subject": sub,
                    "predicate": pred,
                    "object": entity,
                    "valid_from": vf,
                    "valid_to": vt,
                    "confidence": conf,
                    "source_closet": closet,
                    "source_file": sfile,
                    "source_drawer_id": sdrawer,
                    "extracted_at": ext,
                    "current": current
                }));
            }
        }

        let max_results = 200;
        let capped = results.len() > max_results;
        results.truncate(max_results);

        Ok(json!({ "entity": entity, "as_of": as_of, "results": results, "capped": capped }))
    }

    pub async fn mempalace_kg_add(&self, args: &Value) -> Result<Value> {
        let sub = args["subject"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing subject"))?;
        let pred = args["predicate"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing predicate"))?;
        let obj = args["object"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing object"))?;

        let valid_from = match args.get("valid_from").and_then(|v| v.as_str()) {
            Some(s) => Some(normalize_iso_temporal(s, "valid_from")?),
            None => None,
        };
        let valid_to = match args.get("valid_to").and_then(|v| v.as_str()) {
            Some(s) => Some(normalize_iso_temporal(s, "valid_to")?),
            None => None,
        };
        let confidence = args
            .get("confidence")
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0);
        let source_closet = args.get("source_closet").and_then(|v| v.as_str());
        let source_file = args.get("source_file").and_then(|v| v.as_str());
        let source_drawer_id = args.get("source_drawer_id").and_then(|v| v.as_str());

        self.wal_log(
            "kg_add",
            json!({
                "subject": sub,
                "predicate": pred,
                "object": obj,
                "valid_from": valid_from,
                "valid_to": valid_to,
                "source_closet": source_closet,
                "source_file": source_file,
                "source_drawer_id": source_drawer_id
            }),
        )
        .await;

        let _guard = self.kg.lock().await;
        let conn = self.open_kg_conn()?;
        let sub_id = entity_id(sub);
        let obj_id = entity_id(obj);
        let norm_pred = normalize_predicate(pred);

        conn.execute(
            "INSERT OR IGNORE INTO entities (id, name) VALUES (?1, ?2)",
            params![sub_id, sub],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO entities (id, name) VALUES (?1, ?2)",
            params![obj_id, obj],
        )?;

        if let Some(existing_id) = conn
            .query_row(
                "SELECT id FROM triples WHERE subject=?1 AND predicate=?2 AND object=?3 AND valid_to IS NULL",
                params![sub_id, norm_pred, obj_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        {
            return Ok(json!({ "status": "success", "triple_id": existing_id }));
        }

        let triple_id = next_triple_id(&sub_id, &norm_pred, &obj_id, valid_from.as_deref());
        conn.execute(
            "INSERT INTO triples (id, subject, predicate, object, valid_from, valid_to, confidence, source_closet, source_file, source_drawer_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                triple_id,
                sub_id,
                norm_pred,
                obj_id,
                valid_from,
                valid_to,
                confidence,
                source_closet,
                source_file,
                source_drawer_id
            ],
        )?;

        Ok(json!({ "status": "success", "triple_id": triple_id }))
    }

    pub async fn mempalace_kg_invalidate(&self, args: &Value) -> Result<Value> {
        let sub = args["subject"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing subject"))?;
        let pred = args["predicate"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing predicate"))?;
        let obj = args["object"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing object"))?;
        let ended = match args.get("ended").and_then(|v| v.as_str()) {
            Some(s) => normalize_iso_temporal(s, "ended")?,
            None => Utc::now().format("%Y-%m-%d").to_string(),
        };

        self.wal_log(
            "kg_invalidate",
            json!({ "subject": sub, "predicate": pred, "object": obj, "ended": ended }),
        )
        .await;

        let _guard = self.kg.lock().await;
        let conn = self.open_kg_conn()?;
        let sub_id = entity_id(sub);
        let obj_id = entity_id(obj);
        let norm_pred = normalize_predicate(pred);

        let matched = conn.execute(
            "UPDATE triples SET valid_to = ?1 WHERE subject = ?2 AND predicate = ?3 AND object = ?4 AND valid_to IS NULL",
            params![ended, sub_id, norm_pred, obj_id],
        )?;

        if matched == 0 {
            return Ok(json!({
                "success": false,
                "error": format!("no active fact matched '{sub}' -> '{pred}' -> '{obj}'; nothing was invalidated"),
                "matched": 0
            }));
        }

        Ok(json!({
            "status": "success",
            "success": true,
            "ended": ended,
            "matched": matched
        }))
    }

    pub async fn mempalace_kg_supersede(&self, args: &Value) -> Result<Value> {
        let sub = args["subject"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing subject"))?;
        let pred = args["predicate"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing predicate"))?;
        let old_obj = args["old_object"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing old_object"))?;
        let new_obj = args["new_object"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing new_object"))?;
        let at = match args.get("at").and_then(|v| v.as_str()) {
            Some(s) => normalize_iso_temporal(s, "at")?,
            None => Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        };

        self.wal_log(
            "kg_supersede",
            json!({
                "subject": sub,
                "predicate": pred,
                "old_object": old_obj,
                "new_object": new_obj,
                "at": at
            }),
        )
        .await;

        let _guard = self.kg.lock().await;
        let mut conn = self.open_kg_conn()?;
        let sub_id = entity_id(sub);
        let old_id = entity_id(old_obj);
        let new_id = entity_id(new_obj);
        let norm_pred = normalize_predicate(pred);

        let tx = conn.transaction()?;
        let closed = tx.execute(
            "UPDATE triples SET valid_to = ?1 WHERE subject = ?2 AND predicate = ?3 AND object = ?4 AND valid_to IS NULL",
            params![at, sub_id, norm_pred, old_id],
        )?;

        if closed == 0 {
            return Ok(json!({
                "success": false,
                "error": format!("no active fact matched '{sub}' -> '{pred}' -> '{old_obj}'; nothing was superseded"),
                "closed": 0
            }));
        }

        tx.execute(
            "INSERT OR IGNORE INTO entities (id, name) VALUES (?1, ?2)",
            params![sub_id, sub],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO entities (id, name) VALUES (?1, ?2)",
            params![new_id, new_obj],
        )?;

        let new_triple_id = next_triple_id(&sub_id, &norm_pred, &new_id, Some(&at));
        tx.execute(
            "INSERT INTO triples (id, subject, predicate, object, valid_from, valid_to, confidence)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, 1.0)",
            params![new_triple_id, sub_id, norm_pred, new_id, at],
        )?;
        tx.commit()?;

        Ok(json!({
            "status": "success",
            "success": true,
            "at": at,
            "closed": closed,
            "new_triple_id": new_triple_id,
            "subject": sub,
            "predicate": norm_pred,
            "old_object": old_obj,
            "new_object": new_obj
        }))
    }

    pub async fn mempalace_kg_timeline(&self, args: &Value) -> Result<Value> {
        let entity = args.get("entity").and_then(|v| v.as_str());
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(100)
            .clamp(1, 100) as usize;
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

        let _guard = self.kg.lock().await;
        let conn = self.open_kg_conn()?;

        let mut rows_out: Vec<Value> = Vec::new();
        if let Some(ent) = entity {
            let eid = entity_id(ent);
            let mut stmt = conn.prepare(
                "SELECT t.id, es.name, t.predicate, eo.name, t.valid_from, t.valid_to, t.confidence, t.source_closet, t.source_file, t.source_drawer_id, t.extracted_at
                 FROM triples t
                 JOIN entities es ON t.subject = es.id
                 JOIN entities eo ON t.object = eo.id
                 WHERE t.subject = ?1 OR t.object = ?1",
            )?;
            let rows = stmt.query_map(params![eid], |r| {
                let vt: Option<String> = r.get(5)?;
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "subject": r.get::<_, String>(1)?,
                    "predicate": r.get::<_, String>(2)?,
                    "object": r.get::<_, String>(3)?,
                    "valid_from": r.get::<_, Option<String>>(4)?,
                    "valid_to": vt,
                    "confidence": r.get::<_, f64>(6)?,
                    "source_closet": r.get::<_, Option<String>>(7)?,
                    "source_file": r.get::<_, Option<String>>(8)?,
                    "source_drawer_id": r.get::<_, Option<String>>(9)?,
                    "extracted_at": r.get::<_, Option<String>>(10)?,
                    "current": vt.is_none()
                }))
            })?;
            for row in rows {
                rows_out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT t.id, es.name, t.predicate, eo.name, t.valid_from, t.valid_to, t.confidence, t.source_closet, t.source_file, t.source_drawer_id, t.extracted_at
                 FROM triples t
                 JOIN entities es ON t.subject = es.id
                 JOIN entities eo ON t.object = eo.id",
            )?;
            let rows = stmt.query_map([], |r| {
                let vt: Option<String> = r.get(5)?;
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "subject": r.get::<_, String>(1)?,
                    "predicate": r.get::<_, String>(2)?,
                    "object": r.get::<_, String>(3)?,
                    "valid_from": r.get::<_, Option<String>>(4)?,
                    "valid_to": vt,
                    "confidence": r.get::<_, f64>(6)?,
                    "source_closet": r.get::<_, Option<String>>(7)?,
                    "source_file": r.get::<_, Option<String>>(8)?,
                    "source_drawer_id": r.get::<_, Option<String>>(9)?,
                    "extracted_at": r.get::<_, Option<String>>(10)?,
                    "current": vt.is_none()
                }))
            })?;
            for row in rows {
                rows_out.push(row?);
            }
        }

        rows_out.sort_by(|a, b| {
            let af = a["valid_from"].as_str().unwrap_or("");
            let bf = b["valid_from"].as_str().unwrap_or("");
            af.cmp(bf)
        });

        let total = rows_out.len();
        let page: Vec<Value> = rows_out.into_iter().skip(offset).take(limit).collect();
        let count = page.len();

        Ok(json!({
            "entity": entity,
            "timeline": page,
            "total": total,
            "count": count,
            "offset": offset,
            "limit": limit
        }))
    }

    pub async fn mempalace_kg_stats(&self) -> Result<Value> {
        let _guard = self.kg.lock().await;
        let conn = self.open_kg_conn()?;
        let entities: i64 = conn.query_row("SELECT COUNT(*) FROM entities", [], |r| r.get(0))?;
        let triples: i64 = conn.query_row("SELECT COUNT(*) FROM triples", [], |r| r.get(0))?;
        let current_triples: i64 = conn.query_row(
            "SELECT COUNT(*) FROM triples WHERE valid_to IS NULL",
            [],
            |r| r.get(0),
        )?;
        let expired_triples = triples - current_triples;
        Ok(json!({
            "entities": entities,
            "triples": triples,
            "current_triples": current_triples,
            "expired_triples": expired_triples,
            "status": "active"
        }))
    }

    pub async fn mempalace_diary_write(&self, args: &Value) -> Result<Value> {
        let agent_input = extract_alias_str(args, &["agent_name", "agent"])
            .ok_or_else(|| anyhow!("Missing agent_name (or legacy agent)"))?;

        // Round 4 Fix: Sanitize and Tag Agent Identity to prevent spoofing
        // We enforce a "(via MCP)" suffix for all entries written through this interface
        let agent = tag_via_mcp(agent_input);

        let content = extract_alias_str(args, &["entry", "content", "summary"])
            .ok_or_else(|| anyhow!("Missing entry (or alias content/summary)"))?;
        let topic = args["topic"].as_str().unwrap_or("general");
        let wing = args["wing"].as_str();

        let write = match diary::write_palace_diary(&self.config, &agent, content, topic, wing) {
            Ok(write) => write,
            Err(err)
                if err.chain().any(|cause| {
                    cause
                        .downcast_ref::<crate::write_routing::WriteLockHeld>()
                        .is_some()
                }) =>
            {
                return Ok(json!({
                    "status": "error",
                    "success": false,
                    "error": err.to_string(),
                    "error_class": crate::write_routing::LOCK_REFUSAL_ERROR_CLASS,
                }));
            }
            Err(err) => return Err(err),
        };
        Ok(json!({
            "status": "success",
            "success": true,
            "agent": write.agent,
            "agent_name": write.agent,
            "topic": write.topic,
            "wing": write.wing,
            "entry_id": write.entry_id,
            "chunks": write.chunks,
            "timestamp": write.timestamp,
            "memory_ids": write.memory_ids
        }))
    }

    pub async fn mempalace_diary_read(&self, args: &Value) -> Result<Value> {
        self.diary_read_impl(args, true).await
    }

    pub async fn mempalace_diary_read_without_migration(&self, args: &Value) -> Result<Value> {
        self.diary_read_impl(args, false).await
    }

    async fn diary_read_impl(&self, args: &Value, migrate_legacy: bool) -> Result<Value> {
        let agent_input = extract_alias_str(args, &["agent_name", "agent"])
            .ok_or_else(|| anyhow!("Missing agent_name (or legacy agent)"))?;
        let last_n = args["last_n"].as_u64().unwrap_or(10).min(100) as usize;
        let wing = args["wing"].as_str();

        // Reads must apply the same "(via MCP)" tagging mempalace_diary_write
        // enforces, or a caller who never learns the tagged form gets an empty
        // result for entries that do exist.
        let agent = tag_via_mcp(agent_input);
        let entries = if migrate_legacy {
            diary::read_palace_diary(&self.config, &agent, last_n, wing)?
        } else {
            diary::read_palace_diary_without_migration(&self.config, &agent, last_n, wing)?
        };
        Ok(json!({
            "agent": agent,
            "entries": entries,
            "total": entries.len(),
            "showing": entries.len()
        }))
    }

    pub async fn mempalace_prune(&self, args: &Value) -> Result<Value> {
        let threshold = args["threshold"].as_f64().unwrap_or(0.85) as f32;
        let dry_run = args["dry_run"].as_bool().unwrap_or(true);
        let wing = args["wing"].as_str().map(|s| s.to_string());

        let config = self.config.clone();

        let report = tokio::task::spawn_blocking(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;

            rt.block_on(async {
                let storage = crate::storage::Storage::open_for_config(&config)?;
                storage
                    .prune_memories(&config, threshold, dry_run, wing)
                    .await
            })
        })
        .await??;

        Ok(json!({
            "status": "success",
            "dry_run": dry_run,
            "report": report
        }))
    }

    pub async fn mempalace_checkpoint(&self, args: &Value) -> Result<Value> {
        let items = args["items"]
            .as_array()
            .ok_or_else(|| anyhow!("Missing or invalid items array"))?;
        let dedup_threshold = args["dedup_threshold"].as_f64().unwrap_or(0.9);
        let top_added_by = extract_alias_str(args, &["added_by", "created_by", "from_agent"])
            .or_else(|| {
                args.get("diary")
                    .and_then(|d| extract_alias_str(d, &["agent_name", "agent"]))
            })
            .unwrap_or("checkpoint");

        let mut filed_count = 0;
        let mut skipped_count = 0;
        let mut results = Vec::new();

        for item in items {
            let wing = item["wing"].as_str().unwrap_or("general");
            let room = item["room"].as_str().unwrap_or("general");
            let content = match extract_alias_str(item, &["content", "text"]) {
                Some(c) => c,
                None => continue,
            };

            let dup_args = json!({
                "content": content,
                "threshold": dedup_threshold
            });
            let dup_res = self.mempalace_check_duplicate(&dup_args).await?;
            let is_duplicate = dup_res["is_duplicate"].as_bool().unwrap_or(false);

            if is_duplicate {
                skipped_count += 1;
                results.push(json!({
                    "wing": wing,
                    "room": room,
                    "status": "skipped_duplicate",
                    "similarity": dup_res["similarity"]
                }));
            } else {
                let mut add_args = json!({
                    "wing": wing,
                    "room": room,
                    "content": content,
                    "added_by": top_added_by
                });
                if let Some(sf) = item.get("source_file").and_then(|v| v.as_str()) {
                    add_args["source_file"] = json!(sf);
                }
                let add_res = self.mempalace_add_drawer(&add_args).await?;
                filed_count += 1;
                results.push(json!({
                    "wing": wing,
                    "room": room,
                    "status": "filed",
                    "drawer_id": add_res["drawer_id"],
                    "memory_id": add_res["memory_id"]
                }));
            }
        }

        let mut diary_written = false;
        if let Some(diary) = args.get("diary").filter(|v| !v.is_null()) {
            let diary_res = self.mempalace_diary_write(diary).await?;
            if diary_res["status"] == "success" {
                diary_written = true;
            }
        }

        Ok(json!({
            "status": "success",
            "filed_count": filed_count,
            "skipped_count": skipped_count,
            "diary_written": diary_written,
            "added_by": top_added_by,
            "items": results
        }))
    }

    pub async fn mempalace_reconnect(&self) -> Result<Value> {
        let (total_memories, index_size, repaired) = {
            let mut guard = match self.searcher.store.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    let mut g = poisoned.into_inner();
                    *g = None;
                    g
                }
            };
            // Drop cached store so external SQLite/HNSW changes are reloaded cleanly.
            *guard = None;

            let mut fresh = VectorStorage::open_for_config(&self.config)?;
            let repaired = fresh.auto_repair()?;
            if repaired > 0 {
                fresh.save_index_for_config(&self.config)?;
            }
            let total = fresh.memory_count().unwrap_or(0);
            let idx_size = fresh.index_size();
            *guard = Some(fresh);
            (total, idx_size, repaired)
        };

        let (wings, rooms) = {
            let mut pg = self.pg.lock().await;
            let mut fresh_pg = PalaceGraph::new();
            if let Some(conn) = self.open_vectors_db_readonly()? {
                let _ = fresh_pg.load_from_db(&conn);
            }
            let w = fresh_pg.wings.len();
            let r = fresh_pg.rooms.len();
            *pg = fresh_pg;
            (w, r)
        };

        {
            let mut kg = self.kg.lock().await;
            let fresh_kg = KnowledgeGraph::new(self.kg_path.to_str().unwrap_or("knowledge.db"))?;
            if let Ok(conn) = Connection::open(&self.kg_path) {
                let _ = ensure_kg_schema(&conn);
            }
            *kg = fresh_kg;
        }

        Ok(json!({
            "status": "success",
            "reconnected": true,
            "total_memories": total_memories,
            "index_size": index_size,
            "repaired": repaired,
            "wings": wings,
            "rooms": rooms
        }))
    }

    async fn wal_log(&self, operation: &str, params: Value) {
        let wal_dir = self.config.wal_dir();
        let _ = fs::create_dir_all(&wal_dir);
        let wal_file = wal_dir.join("write_log.jsonl");

        let entry = json!({
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "operation": operation,
            "params": params
        });

        if let Ok(line) = serde_json::to_string(&entry) {
            use tokio::io::AsyncWriteExt;
            if let Ok(mut file) = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(wal_file)
                .await
            {
                let _ = file.write_all(line.as_bytes()).await;
                let _ = file.write_all(b"\n").await;
            }
        }
    }
}

pub async fn run_mcp_server() -> Result<()> {
    let config = MempalaceConfig::default();
    let server = McpServer::new(config).await?;
    server.run().await
}

/// Upper bound on a single newline-delimited message from the client.
const MAX_LINE_LENGTH: usize = 10 * 1024 * 1024; // 10MB limit

/// Tools that embed or scan the vector store ("heavy" calls).
fn is_heavy(name: &str) -> bool {
    matches!(
        name,
        "mempalace_add_drawer"
            | "mempalace_search"
            | "mempalace_check_duplicate"
            | "mempalace_prune"
            | "mempalace_checkpoint"
            | "mempalace_update_drawer"
            | "mempalace_reconnect"
    )
}

/// rmcp adapter for [`McpServer`]. Holding it in an `Arc` lets heavy tool
/// calls move onto blocking threads.
#[derive(Clone)]
struct McpHandler(Arc<McpServer>);

impl ServerHandler for McpHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("mempalace-rs", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(McpServer::tools().to_vec()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        McpServer::tools()
            .iter()
            .find(|tool| tool.name == name)
            .cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.to_string();
        if self.get_tool(&name).is_none() {
            return Err(McpError::invalid_params(
                format!("Unknown tool: {}", name),
                None,
            ));
        }
        let args = request.arguments.map(Value::Object).unwrap_or(Value::Null);
        let server = Arc::clone(&self.0);
        let span = span!(Level::INFO, "mcp_request", tool = %name);

        let result = async {
            // Round 3 Fix: backpressure on concurrent tool calls
            let _permit = server.semaphore.acquire().await.ok();
            if is_heavy(&name) {
                // Force heavy calls to blocking threads to avoid starving the main runtime
                let server = Arc::clone(&server);
                let name = name.clone();
                tokio::task::spawn_blocking(move || {
                    let rt = tokio::runtime::Handle::current();
                    rt.block_on(server.dispatch_tool(&name, &args))
                })
                .await
                .unwrap_or_else(|e| Err(anyhow!("Blocking task panicked: {}", e)))
            } else {
                server.dispatch_tool(&name, &args).await
            }
        }
        .instrument(span)
        .await;

        // Tool failures go back as `isError` results so the model can see
        // them; only protocol problems (e.g. an unknown tool) are JSON-RPC errors.
        let result = match result {
            Ok(value) => {
                let text = serde_json::to_string(&value)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                CallToolResult::success(vec![ContentBlock::text(text)])
            }
            Err(e) => {
                error!("Tool error ({}): {}", name, e);
                CallToolResult::error(vec![ContentBlock::text(e.to_string())])
            }
        };
        Ok(result.into())
    }
}

/// How much of each line is kept for recovering the `id` of an oversized request.
const ID_SALVAGE_PREFIX: usize = 64 * 1024;

/// Serves `server` over a line-delimited byte stream until the client leaves.
///
/// Input ending before any client lifecycle starts is a clean exit: rmcp
/// reports it as [`ServerInitializeError::ConnectionClosed`], which in rmcp
/// 3.10.0 arises only while waiting for the first lifecycle-selecting message
/// (an `initialize` request, or a request carrying complete inline metadata).
/// That is a host starting the server and then shutting it down unused, not a
/// failure. Every other initialisation error still propagates.
async fn serve_until_closed<R, W>(
    server: McpServer,
    read: R,
    write: W,
    max_line: usize,
) -> Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let service = match McpHandler(Arc::new(server))
        .serve(line_limited_transport(read, write, max_line))
        .await
    {
        Ok(service) => service,
        Err(rmcp::service::ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    service.waiting().await?;
    Ok(())
}

fn line_limited_transport<R, W>(read: R, write: W, max_line: usize) -> LineLimitedTransport<R, W>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let (oversized_tx, oversized) = mpsc::unbounded_channel();
    let reader = LineLimitedReader::new(read, max_line, oversized_tx);
    LineLimitedTransport {
        inner: AsyncRwTransport::new_server(reader, write),
        oversized,
        max_line,
    }
}

/// rmcp's stdio transport plus replies to the oversized lines that
/// [`LineLimitedReader`] drops, so the session survives them and the client's
/// pending request fails promptly instead of hanging.
struct LineLimitedTransport<R: AsyncRead + Unpin, W: AsyncWrite> {
    inner: AsyncRwTransport<RoleServer, LineLimitedReader<R>, W>,
    /// The salvaged `id` (if any) of each dropped line.
    oversized: mpsc::UnboundedReceiver<Option<RequestId>>,
    max_line: usize,
}

impl<R, W> Transport<RoleServer> for LineLimitedTransport<R, W>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    type Error = io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        loop {
            // `AsyncRwTransport::receive` is cancellation-safe: a partly read
            // line is kept for the next call.
            tokio::select! {
                Some(id) = self.oversized.recv() => {
                    warn!("Rejected an MCP message over {} bytes", self.max_line);
                    let error = McpError::invalid_request(
                        format!("Request too large: messages are limited to {} bytes", self.max_line),
                        None,
                    );
                    if self.inner.send(ServerJsonRpcMessage::error(error, id)).await.is_err() {
                        return None;
                    }
                }
                message = self.inner.receive() => return message,
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await
    }
}

/// Drops any line longer than `max` bytes before it reaches rmcp.
///
/// rmcp's stdio transport buffers whole lines with no size cap. Past the cap,
/// this stops passing bytes through and replaces the first excess byte with a
/// NUL, so rmcp sees a capped, unparsable line and ignores it. When the line's
/// newline arrives, the request `id` salvaged from its start is sent on
/// `oversized` for [`LineLimitedTransport`] to answer.
struct LineLimitedReader<R> {
    inner: R,
    max: usize,
    since_newline: usize,
    /// The start of the current line, for [`salvage_request_id`].
    prefix: Vec<u8>,
    discarding: bool,
    oversized: mpsc::UnboundedSender<Option<RequestId>>,
}

impl<R> LineLimitedReader<R> {
    fn new(inner: R, max: usize, oversized: mpsc::UnboundedSender<Option<RequestId>>) -> Self {
        Self {
            inner,
            max,
            since_newline: 0,
            prefix: Vec::new(),
            discarding: false,
            oversized,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for LineLimitedReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let start = buf.filled().len();
        loop {
            std::task::ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
            let end = buf.filled().len();
            if end == start {
                return Poll::Ready(Ok(())); // EOF
            }

            // Compact the bytes just read in place, dropping discarded ones.
            let filled = buf.filled_mut();
            let mut kept = start;
            for i in start..end {
                let byte = filled[i];
                if byte == b'\n' {
                    if this.discarding {
                        this.discarding = false;
                        let _ = this.oversized.send(salvage_request_id(&this.prefix));
                    }
                    this.since_newline = 0;
                    this.prefix.clear();
                    filled[kept] = byte;
                    kept += 1;
                } else if !this.discarding {
                    this.since_newline += 1;
                    if this.since_newline > this.max {
                        this.discarding = true;
                        filled[kept] = 0;
                    } else {
                        if this.prefix.len() < ID_SALVAGE_PREFIX {
                            this.prefix.push(byte);
                        }
                        filled[kept] = byte;
                    }
                    kept += 1;
                }
            }
            buf.set_filled(kept);
            // Reporting zero bytes would read as EOF, so keep going until
            // something survives.
            if kept > start {
                return Poll::Ready(Ok(()));
            }
        }
    }
}

/// Recovers the top-level `"id"` from the start of a JSON-RPC message that may
/// be cut off, so an error about it can still be matched to the request.
fn salvage_request_id(prefix: &[u8]) -> Option<RequestId> {
    fn skip_ws(rest: &[u8]) -> &[u8] {
        let n = rest
            .iter()
            .take_while(|byte| byte.is_ascii_whitespace())
            .count();
        &rest[n..]
    }
    fn next_value<T: serde::de::DeserializeOwned>(rest: &mut &[u8]) -> Option<T> {
        let input: &[u8] = rest;
        let mut values = serde_json::Deserializer::from_slice(input).into_iter::<T>();
        let value = values.next()?.ok()?;
        *rest = &input[values.byte_offset()..];
        Some(value)
    }

    let mut rest = skip_ws(prefix).strip_prefix(b"{")?;
    loop {
        let key: String = next_value(&mut rest)?;
        rest = skip_ws(rest).strip_prefix(b":")?;
        if key == "id" {
            return next_value(&mut rest);
        }
        next_value::<serde::de::IgnoredAny>(&mut rest)?;
        rest = skip_ws(rest).strip_prefix(b",")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mine_schema_advertises_only_implemented_include_ignored_form() {
        let mine = McpServer::tools()
            .iter()
            .find(|tool| tool.name == "mempalace_mine")
            .expect("mempalace_mine tool");
        let tool_json = serde_json::to_value(mine).unwrap();
        let properties = tool_json["inputSchema"]["properties"].as_object().unwrap();
        assert!(
            !properties.contains_key("keep_wing"),
            "keep_wing is not implemented by the Rust convo miner"
        );
        assert_eq!(properties["include_ignored"]["type"], "boolean");
    }

    #[tokio::test]
    async fn mine_rejects_upstream_include_ignored_list_it_does_not_implement() {
        let (config, temp_dir) = setup_test();
        let source = temp_dir.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        let server = McpServer::new_test(config);
        let result = server
            .mempalace_mine(&json!({
                "source": source.to_string_lossy(),
                "include_ignored": ["secret/"]
            }))
            .await
            .unwrap();
        assert_eq!(result["success"], false);
        assert!(result["error"]
            .as_str()
            .unwrap()
            .contains("must be a boolean"));
    }

    fn setup_test() -> (MempalaceConfig, tempfile::TempDir) {
        let temp_dir = tempfile::tempdir().unwrap();
        let config = MempalaceConfig::new(Some(temp_dir.path().to_path_buf()));
        (config, temp_dir)
    }

    /// A raw newline-delimited JSON-RPC client wired to a served [`McpHandler`].
    struct WireClient {
        reader: tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        _palace: tempfile::TempDir,
    }

    impl WireClient {
        fn start() -> Self {
            Self::start_with_line_limit(MAX_LINE_LENGTH)
        }

        fn start_with_line_limit(max_line: usize) -> Self {
            let (config, palace) = setup_test();
            let handler = McpHandler(Arc::new(McpServer::new_test(config)));
            let (server_io, client_io) = tokio::io::duplex(64 * 1024);
            let (server_read, server_write) = tokio::io::split(server_io);
            let transport = line_limited_transport(server_read, server_write, max_line);
            tokio::spawn(async move {
                if let Ok(service) = handler.serve(transport).await {
                    let _ = service.waiting().await;
                }
            });
            let (reader, writer) = tokio::io::split(client_io);
            Self {
                reader: tokio::io::BufReader::new(reader),
                writer,
                _palace: palace,
            }
        }

        async fn send(&mut self, message: Value) {
            use tokio::io::AsyncWriteExt;
            let line = serde_json::to_string(&message).unwrap() + "\n";
            self.writer.write_all(line.as_bytes()).await.unwrap();
        }

        async fn request(&mut self, message: Value) -> Value {
            use tokio::io::AsyncBufReadExt;
            self.send(message).await;
            let mut line = String::new();
            self.reader.read_line(&mut line).await.unwrap();
            serde_json::from_str(&line).unwrap()
        }

        /// Runs the pre-2026-07-28 `initialize` handshake and returns its result.
        async fn initialize(&mut self, protocol_version: &str) -> Value {
            let resp = self
                .request(json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {
                        "protocolVersion": protocol_version,
                        "capabilities": {},
                        "clientInfo": { "name": "legacy-client", "version": "0.0.1" }
                    }
                }))
                .await;
            self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
                .await;
            resp["result"].clone()
        }
    }

    /// Per-request lifecycle metadata a 2026-07-28 client sends instead of `initialize`.
    fn inline_meta() -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "inline-client", "version": "0.0.1" },
            "io.modelcontextprotocol/clientCapabilities": {}
        })
    }

    #[tokio::test]
    async fn legacy_client_handshake_echoes_its_version() {
        let mut client = WireClient::start();
        let res = client.initialize("2024-11-05").await;

        assert_eq!(res["protocolVersion"], "2024-11-05");
        assert_eq!(res["serverInfo"]["name"], "mempalace-rs");
        assert!(res["capabilities"]["tools"].is_object());

        let resp = client
            .request(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
            .await;
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert!(tools.len() >= 30);
        // `resultType` belongs to 2026-07-28 and must not leak to legacy peers.
        assert!(resp["result"].get("resultType").is_none());
    }

    #[tokio::test]
    async fn handshake_naming_2026_07_28_falls_back_to_newest_handshake_version() {
        let mut client = WireClient::start();
        let res = client.initialize("2026-07-28").await;
        assert_eq!(res["protocolVersion"], "2025-11-25");
    }

    #[tokio::test]
    async fn legacy_tools_call_wraps_result_in_text_content() {
        let mut client = WireClient::start();
        client.initialize("2025-06-18").await;

        let resp = client
            .request(json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "mempalace_status", "arguments": {} }
            }))
            .await;
        let content = resp["result"]["content"]
            .as_array()
            .expect("missing content array");
        assert_eq!(content[0]["type"], "text");
        assert_ne!(resp["result"]["isError"], true);
        let status: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert!(status["total_memories"].is_number());
        assert_eq!(status["aaak_spec"], crate::dialect::AAAK_VERSION);
    }

    #[tokio::test]
    async fn inline_client_needs_no_handshake() {
        let mut client = WireClient::start();

        let resp = client
            .request(json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                "params": { "_meta": inline_meta() }
            }))
            .await;
        assert_eq!(resp["result"]["resultType"], "complete");
        assert!(resp["result"]["tools"].as_array().unwrap().len() >= 30);

        let resp = client
            .request(json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "_meta": inline_meta(), "name": "mempalace_status", "arguments": {} }
            }))
            .await;
        assert_eq!(resp["result"]["content"][0]["type"], "text");
    }

    #[tokio::test]
    async fn discover_advertises_legacy_and_current_versions() {
        let mut client = WireClient::start();
        let resp = client
            .request(json!({
                "jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": { "_meta": inline_meta() }
            }))
            .await;
        let versions = resp["result"]["supportedVersions"].to_string();
        assert!(versions.contains("2024-11-05"), "{resp}");
        assert!(versions.contains("2026-07-28"), "{resp}");
    }

    #[tokio::test]
    async fn unknown_tool_is_a_protocol_error_and_failing_tool_is_an_error_result() {
        let mut client = WireClient::start();
        client.initialize("2025-11-25").await;

        let resp = client
            .request(json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "unknown_tool", "arguments": {} }
            }))
            .await;
        assert_eq!(resp["error"]["code"], -32602);

        let resp = client
            .request(json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "mempalace_list_rooms" }
            }))
            .await;
        assert_eq!(resp["result"]["isError"], true);
    }

    #[tokio::test]
    async fn unknown_method_returns_method_not_found_over_rmcp() {
        let mut client = WireClient::start();
        client.initialize("2025-11-25").await;

        let resp = client
            .request(json!({
                "jsonrpc": "2.0", "id": 4, "method": "does/not/exist"
            }))
            .await;
        assert_eq!(resp["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn oversized_request_gets_matching_error_and_session_survives() {
        let mut client = WireClient::start_with_line_limit(4096);
        client.initialize("2025-11-25").await;

        let resp = client
            .request(json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {
                    "name": "mempalace_add_drawer",
                    "arguments": { "content": "x".repeat(10_000) }
                }
            }))
            .await;
        assert_eq!(resp["id"], 7, "{resp}");
        assert_eq!(resp["error"]["code"], -32600);
        assert!(resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("too large"));

        let resp = client
            .request(json!({
                "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                "params": { "name": "mempalace_status", "arguments": {} }
            }))
            .await;
        assert_eq!(resp["id"], 8);
        assert_eq!(resp["result"]["content"][0]["type"], "text");
    }

    #[tokio::test]
    async fn line_limited_reader_drops_only_overlong_lines() {
        use tokio::io::AsyncReadExt;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let input = &b"abc\n{\"id\":5,\"x\":\"long\"}\ndef\n"[..];
        let mut reader = LineLimitedReader::new(input, 8, tx);
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();

        // The long line is cut at the limit and poisoned with a NUL.
        assert_eq!(out, b"abc\n{\"id\":5,\0\ndef\n");
        assert_eq!(rx.try_recv().unwrap(), Some(RequestId::Number(5)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn salvage_request_id_reads_the_top_level_id_from_a_truncated_message() {
        let salvage = |s: &str| salvage_request_id(s.as_bytes());

        assert_eq!(
            salvage(r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"argu"#),
            Some(RequestId::Number(42))
        );
        assert_eq!(
            salvage(r#" { "id" : "req-1" , "method""#),
            Some(RequestId::String("req-1".into()))
        );
        // A nested "id" is not the request's.
        assert_eq!(
            salvage(r#"{"params":{"id":1,"s":"}\"id\":9"},"id":2,"#),
            Some(RequestId::Number(2))
        );
        // Cut off before the id, or not JSON at all.
        assert_eq!(
            salvage(r#"{"jsonrpc":"2.0","method":"tools/call","params":{"#),
            None
        );
        assert_eq!(salvage("garbage"), None);
    }

    #[tokio::test]
    async fn test_mempalace_status() {
        let (config, _td) = setup_test();
        let server = McpServer::new_test(config);
        let res = server.mempalace_status().await.unwrap();
        assert!(res["total_memories"].is_number());
        assert_eq!(res["aaak_spec"], crate::dialect::AAAK_VERSION);
    }

    #[tokio::test]
    async fn test_mempalace_add_drawer() {
        let (config, _td) = setup_test();
        let server = McpServer::new_test(config);
        let args = json!({ "content": "test memory content", "wing": "tech", "room": "rust" });
        let res = server.mempalace_add_drawer(&args).await.unwrap();
        assert_eq!(res["status"], "success");
    }

    #[tokio::test]
    async fn test_mempalace_add_drawer_too_large() {
        let (config, _td) = setup_test();
        let server = McpServer::new_test(config);
        let large_content = "a".repeat(1_000_001);
        let args = json!({ "content": large_content });
        let res = server.mempalace_add_drawer(&args).await;
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("exceeds maximum size"));
    }

    #[tokio::test]
    async fn test_mempalace_delete_nonexistent() {
        let (config, _td) = setup_test();
        let server = McpServer::new_test(config);
        let args = json!({ "memory_id": 999999 });
        let res = server.mempalace_delete_drawer(&args).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_mempalace_list_rooms_invalid_wing() {
        let (config, _td) = setup_test();
        let server = McpServer::new_test(config);
        let args = json!({});
        let res = server.mempalace_list_rooms(&args).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_handle_tools_call_missing_name() {
        let (config, _td) = setup_test();
        let server = McpServer::new_test(config);
        let args = json!({ "not_name": "mempalace_status" });
        let res = server.handle_tools_call(Some(args)).await;
        assert!(res.is_err());
        assert!(res.unwrap_err().to_string().contains("Missing tool name"));
    }

    #[tokio::test]
    async fn test_handle_tools_call_unknown_tool() {
        let (config, _td) = setup_test();
        let server = McpServer::new_test(config);
        let args = json!({ "name": "unknown_tool" });
        let res = server.handle_tools_call(Some(args)).await;
        assert!(res.is_err());
        assert!(res.unwrap_err().to_string().contains("Unknown tool"));
    }

    #[test]
    fn tag_via_mcp_appends_the_suffix_once() {
        assert_eq!(
            tag_via_mcp("claude-contextos"),
            "claude-contextos (via MCP)"
        );
        assert_eq!(
            tag_via_mcp("claude-contextos (via MCP)"),
            "claude-contextos (via MCP)"
        );
    }

    #[tokio::test]
    async fn test_diary_write_and_read_round_trip_with_untagged_agent_name() {
        let (config, _td) = setup_test();
        let diary_path = config.diary_db_path();
        let server = McpServer::new_test(config);

        let write_args = json!({ "agent": "round-trip-agent", "content": "hello" });
        server.mempalace_diary_write(&write_args).await.unwrap();
        assert!(
            diary_path.exists(),
            "diary must be written under unified palace diary path {diary_path:?}"
        );

        let read_args = json!({ "agent": "round-trip-agent", "last_n": 5 });
        let result = server.mempalace_diary_read(&read_args).await.unwrap();
        let entries = result["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["content"], "hello");
    }

    /// Runs [`serve_until_closed`] over an in-memory pipe whose client side
    /// writes `input`, closes, and reads every reply until the server exits.
    async fn serve_input(input: &str) -> (Result<()>, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (config, _palace) = setup_test();
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (mut client_read, mut client_write) = tokio::io::split(client_io);
        client_write.write_all(input.as_bytes()).await.unwrap();
        client_write.shutdown().await.unwrap();
        drop(client_write);
        let server = McpServer::new_test(config);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            serve_until_closed(server, server_read, server_write, MAX_LINE_LENGTH),
        )
        .await
        .expect("server did not exit after its input ended");
        let mut output = String::new();
        client_read.read_to_string(&mut output).await.unwrap();
        (result, output)
    }

    #[tokio::test]
    async fn input_ending_before_any_message_is_a_clean_exit() {
        let (result, output) = serve_input("").await;
        assert!(
            result.is_ok(),
            "unused shutdown reported as failure: {result:?}"
        );
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn input_ending_after_a_pre_lifecycle_ping_is_a_clean_exit() {
        let (result, output) =
            serve_input("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n").await;
        assert!(
            result.is_ok(),
            "unused shutdown reported as failure: {result:?}"
        );
        let reply: Value = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(reply["id"], 1);
        assert!(reply["result"].is_object());
    }

    #[tokio::test]
    async fn other_initialisation_errors_still_fail() {
        let (result, _) =
            serve_input("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await;
        let err = result.expect_err("a notification before any request must fail");
        assert!(
            matches!(
                err.downcast_ref::<rmcp::service::ServerInitializeError>(),
                Some(rmcp::service::ServerInitializeError::ExpectedInitializeRequest(_))
            ),
            "unexpected error: {err:?}"
        );
    }
}
