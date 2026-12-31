use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Result};
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};

use crate::serve::{
    authorized, constant_time_token_eq, forbidden, request_rejected, unauthorized, ServeState,
};

const INDEX_HTML: &str = include_str!("../assets/webui/index.html");
const APP_JS: &str = include_str!("../assets/webui/app.js");
const STYLES_CSS: &str = include_str!("../assets/webui/styles.css");
const LOGO_SVG: &str = include_str!("../assets/webui/logo.svg");
const UI_COOKIE: &str = "mempalace_ui_token";
const UI_LOGIN_MAX_BODY_BYTES: usize = 4 * 1024;
const UI_API_MAX_BODY_BYTES: usize = 256 * 1024;
const UI_MAX_EXPLORER_OFFSET: u64 = 1_000_000_000;

const LOGIN_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>MemPalace Explorer Login</title>
<style>body{margin:0;min-height:100vh;display:grid;place-items:center;background:#0b1020;color:#e5e7eb;font-family:system-ui,sans-serif}form{width:min(420px,90vw);padding:28px;border:1px solid #334155;border-radius:12px;background:#111827}input,button{box-sizing:border-box;width:100%;padding:10px;margin:8px 0;border-radius:6px;border:1px solid #475569}input{background:#020617;color:#e5e7eb}button{background:#4f46e5;color:white;border:0;cursor:pointer}.err{color:#fb7185;min-height:1.3em}p{color:#94a3b8;line-height:1.45}</style></head>
<body><form id="login"><h1>MemPalace Explorer</h1><p>Enter the server bearer token. It is stored only as a same-site HttpOnly session cookie in this browser.</p><input id="token" type="password" autocomplete="current-password" placeholder="Bearer token" required autofocus><button type="submit">Open explorer</button><div class="err" id="err"></div></form>
<script>document.getElementById('login').addEventListener('submit',async ev=>{ev.preventDefault();const token=document.getElementById('token').value;const res=await fetch('/ui/session',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({token})});if(res.ok){location.href='/ui/'}else{document.getElementById('err').textContent='Token refused'}})</script></body></html>"#;

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';').map(str::trim).find_map(|part| {
        part.strip_prefix(UI_COOKIE)
            .and_then(|rest| rest.strip_prefix('='))
            .filter(|value| !value.is_empty())
            .and_then(|encoded| hex::decode(encoded).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
    })
}

fn ui_authorized(headers: &HeaderMap, token: &str) -> bool {
    authorized(headers, token)
        || cookie_token(headers).is_some_and(|presented| constant_time_token_eq(&presented, token))
}

fn ui_guard(state: &ServeState, headers: &HeaderMap) -> Option<Response> {
    if request_rejected(state, headers) {
        return Some(forbidden());
    }
    if !ui_authorized(headers, state.token.as_str()) {
        return Some(unauthorized());
    }
    None
}

fn static_response(body: &'static str, content_type: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

async fn ui_shell(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    if let Some(response) = ui_guard(&state, &headers) {
        return response;
    }
    static_response(INDEX_HTML, "text/html; charset=utf-8")
}

fn protected_static(
    state: &ServeState,
    headers: &HeaderMap,
    asset: &'static str,
    content_type: &'static str,
) -> Response {
    if let Some(response) = ui_guard(state, headers) {
        return response;
    }
    static_response(asset, content_type)
}

async fn app_js(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    protected_static(
        &state,
        &headers,
        APP_JS,
        "application/javascript; charset=utf-8",
    )
}

async fn styles_css(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    protected_static(&state, &headers, STYLES_CSS, "text/css; charset=utf-8")
}

async fn logo_svg(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    protected_static(&state, &headers, LOGO_SVG, "image/svg+xml; charset=utf-8")
}

async fn preload_js(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    protected_static(
        &state,
        &headers,
        "// Browser build: host preload integration intentionally absent.\n",
        "application/javascript; charset=utf-8",
    )
}

async fn login_page(State(state): State<Arc<ServeState>>, headers: HeaderMap) -> Response {
    if request_rejected(&state, &headers) {
        return forbidden();
    }
    static_response(LOGIN_HTML, "text/html; charset=utf-8")
}

struct StrictJsonParser<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> StrictJsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input: input.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn consume_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, expected: u8) -> Result<()> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(anyhow!("invalid json near byte {}", self.pos + 1))
        }
    }

    fn parse_hex4(&mut self) -> Result<u32> {
        if self.pos + 4 > self.input.len() {
            return Err(anyhow!("truncated unicode escape"));
        }
        let mut value = 0u32;
        for index in self.pos..self.pos + 4 {
            let digit = match self.input[index] {
                b'0'..=b'9' => u32::from(self.input[index] - b'0'),
                b'a'..=b'f' => u32::from(self.input[index] - b'a' + 10),
                b'A'..=b'F' => u32::from(self.input[index] - b'A' + 10),
                _ => return Err(anyhow!("invalid unicode escape")),
            };
            value = value * 16 + digit;
        }
        self.pos += 4;
        Ok(value)
    }

    fn parse_unicode_escape(&mut self) -> Result<char> {
        let first = self.parse_hex4()?;
        if (0xD800..=0xDBFF).contains(&first) {
            if self.peek() != Some(b'\\') {
                return Err(anyhow!("unpaired unicode surrogate"));
            }
            self.pos += 1;
            self.expect(b'u')?;
            let second = self.parse_hex4()?;
            if !(0xDC00..=0xDFFF).contains(&second) {
                return Err(anyhow!("unpaired unicode surrogate"));
            }
            let scalar = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
            char::from_u32(scalar).ok_or_else(|| anyhow!("invalid unicode scalar"))
        } else if (0xDC00..=0xDFFF).contains(&first) {
            Err(anyhow!("unpaired unicode surrogate"))
        } else {
            char::from_u32(first).ok_or_else(|| anyhow!("invalid unicode scalar"))
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        self.expect(b'"')?;
        let mut output = String::new();
        let mut chunk_start = self.pos;
        while self.pos < self.input.len() {
            match self.input[self.pos] {
                b'"' => {
                    let chunk = std::str::from_utf8(&self.input[chunk_start..self.pos])
                        .map_err(|_| anyhow!("invalid utf-8 string"))?;
                    output.push_str(chunk);
                    self.pos += 1;
                    return Ok(output);
                }
                b'\\' => {
                    let chunk = std::str::from_utf8(&self.input[chunk_start..self.pos])
                        .map_err(|_| anyhow!("invalid utf-8 string"))?;
                    output.push_str(chunk);
                    self.pos += 1;
                    let escaped = self
                        .peek()
                        .ok_or_else(|| anyhow!("truncated string escape"))?;
                    self.pos += 1;
                    match escaped {
                        b'"' => output.push('"'),
                        b'\\' => output.push('\\'),
                        b'/' => output.push('/'),
                        b'b' => output.push('\u{0008}'),
                        b'f' => output.push('\u{000c}'),
                        b'n' => output.push('\n'),
                        b'r' => output.push('\r'),
                        b't' => output.push('\t'),
                        b'u' => output.push(self.parse_unicode_escape()?),
                        _ => return Err(anyhow!("invalid string escape")),
                    }
                    chunk_start = self.pos;
                }
                0x00..=0x1f => return Err(anyhow!("unescaped control character in string")),
                _ => self.pos += 1,
            }
        }
        Err(anyhow!("unterminated string"))
    }

    fn parse_number(&mut self) -> Result<Value> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(anyhow!("invalid number")),
        }
        let mut floating = false;
        if self.peek() == Some(b'.') {
            floating = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(anyhow!("invalid number fraction"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            floating = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(anyhow!("invalid number exponent"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let raw = std::str::from_utf8(&self.input[start..self.pos])
            .map_err(|_| anyhow!("invalid number"))?;
        if !floating {
            if raw.starts_with('-') {
                if let Ok(number) = raw.parse::<i64>() {
                    return Ok(Value::Number(number.into()));
                }
            } else if let Ok(number) = raw.parse::<u64>() {
                return Ok(Value::Number(number.into()));
            }
        }
        let number = raw
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .ok_or_else(|| anyhow!("json number out of range"))?;
        Ok(Value::Number(number))
    }

    fn parse_literal(&mut self, literal: &'static str, value: Value) -> Result<Value> {
        if self.input[self.pos..].starts_with(literal.as_bytes()) {
            self.pos += literal.len();
            Ok(value)
        } else {
            Err(anyhow!("invalid json literal"))
        }
    }

    fn parse_scalar(&mut self) -> Result<Value> {
        self.consume_ws();
        match self.peek() {
            Some(b'"') => Ok(Value::String(self.parse_string()?)),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(b't') => self.parse_literal("true", Value::Bool(true)),
            Some(b'f') => self.parse_literal("false", Value::Bool(false)),
            Some(b'n') => self.parse_literal("null", Value::Null),
            Some(b'{' | b'[') => Err(anyhow!(
                "nested json objects and arrays are not accepted in explorer filters"
            )),
            _ => Err(anyhow!("invalid json value")),
        }
    }

    fn parse_object(&mut self) -> Result<Value> {
        self.expect(b'{')?;
        let mut object = serde_json::Map::new();
        self.consume_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(object));
        }
        loop {
            self.consume_ws();
            if self.peek() != Some(b'"') {
                return Err(anyhow!("json object keys must be strings"));
            }
            let key = self.parse_string()?;
            if object.contains_key(&key) {
                return Err(anyhow!("duplicate json object key"));
            }
            self.consume_ws();
            self.expect(b':')?;
            let value = self.parse_scalar()?;
            object.insert(key, value);
            self.consume_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(object));
                }
                _ => return Err(anyhow!("expected comma or object end")),
            }
        }
    }

    fn parse_root(&mut self) -> Result<Value> {
        self.consume_ws();
        let value = if self.peek() == Some(b'{') {
            self.parse_object()?
        } else {
            self.parse_scalar()?
        };
        self.consume_ws();
        if self.pos != self.input.len() {
            return Err(anyhow!("trailing data after json value"));
        }
        if !value.is_object() {
            return Err(anyhow!("json root must be an object"));
        }
        Ok(value)
    }
}

fn bounded_json_value(body: &str, max_bytes: usize) -> Result<Value> {
    if body.len() > max_bytes {
        return Err(anyhow!("json body exceeds {max_bytes} bytes"));
    }
    StrictJsonParser::new(body).parse_root()
}

fn json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|mime| {
            mime.eq_ignore_ascii_case("application/json")
                || (mime.to_ascii_lowercase().starts_with("application/")
                    && mime.to_ascii_lowercase().ends_with("+json"))
        })
}

fn unsupported_media_type() -> Response {
    (
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        Json(json!({"ok": false, "error": "expected application/json request body"})),
    )
        .into_response()
}

async fn read_limited_body(body: Body, max_bytes: usize) -> Result<String> {
    let bytes = axum::body::to_bytes(body, max_bytes).await.map_err(|err| {
        anyhow!("json body exceeds {max_bytes} bytes or could not be read: {err}")
    })?;
    String::from_utf8(bytes.to_vec()).map_err(|_| anyhow!("json body must be utf-8"))
}

async fn create_session(
    State(state): State<Arc<ServeState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if request_rejected(&state, &headers) {
        return forbidden();
    }
    if !json_content_type(&headers) {
        return unsupported_media_type();
    }
    let Ok(body) = read_limited_body(body, UI_LOGIN_MAX_BODY_BYTES).await else {
        return unauthorized();
    };
    let Ok(payload) = bounded_json_value(&body, UI_LOGIN_MAX_BODY_BYTES) else {
        return unauthorized();
    };
    let presented = payload.get("token").and_then(Value::as_str).unwrap_or("");
    if !constant_time_token_eq(presented, state.token.as_str()) {
        return unauthorized();
    }
    let secure = if state.tls { "; Secure" } else { "" };
    let encoded_token = hex::encode(presented.as_bytes());
    let cookie = format!(
        "{UI_COOKIE}={encoded_token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=43200{secure}"
    );
    let mut response = Json(json!({"ok": true})).into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
        response
    } else {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": "could not encode session cookie"})),
        )
            .into_response()
    }
}

fn envelope(start: Instant, result: Result<Value>) -> Response {
    let elapsed_ms = ((start.elapsed().as_secs_f64() * 1000.0) * 10.0).round() / 10.0;
    match result {
        Ok(mut data) => {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("_bridge_ms".to_string(), json!(elapsed_ms));
            }
            Json(json!({
                "ok": true,
                "data": data,
                "elapsed_ms": elapsed_ms,
            }))
            .into_response()
        }
        Err(err) => Json(json!({
            "ok": false,
            "error": err.to_string(),
            "elapsed_ms": elapsed_ms,
        }))
        .into_response(),
    }
}

fn query_value(params: HashMap<String, String>) -> Value {
    let mut obj = serde_json::Map::new();
    for (key, value) in params {
        let parsed = if value == "true" {
            Value::Bool(true)
        } else if value == "false" {
            Value::Bool(false)
        } else if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
            value
                .parse::<u64>()
                .map(|n| json!(n))
                .unwrap_or_else(|_| Value::String(value.clone()))
        } else {
            Value::String(value)
        };
        obj.insert(key, parsed);
    }
    Value::Object(obj)
}

fn input_object(payload: Value) -> Value {
    if payload.is_object() {
        payload
    } else {
        json!({})
    }
}

fn text_arg(payload: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        payload.get(*key).and_then(|value| {
            let raw = match value {
                Value::String(text) => text.trim().to_string(),
                Value::Number(number) => number.to_string(),
                Value::Bool(boolean) => boolean.to_string(),
                _ => return None,
            };
            if raw.is_empty() {
                None
            } else {
                Some(raw)
            }
        })
    })
}

fn bool_arg(payload: &Value, key: &str, default: bool) -> bool {
    match payload.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => default,
    }
}

fn usize_arg(payload: &Value, key: &str, default: usize, min: usize, max: usize) -> usize {
    let value = payload
        .get(key)
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|raw| raw.parse::<u64>().ok()))
        })
        .unwrap_or(default as u64) as usize;
    value.clamp(min, max)
}

fn explorer_offset_arg(payload: &Value) -> Result<usize> {
    let raw = payload
        .get("offset")
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|raw| raw.parse::<u64>().ok()))
        })
        .unwrap_or(0);
    if raw > UI_MAX_EXPLORER_OFFSET {
        return Err(anyhow!(
            "offset exceeds maximum supported value of {UI_MAX_EXPLORER_OFFSET}"
        ));
    }
    usize::try_from(raw).map_err(|_| anyhow!("offset is too large for this platform"))
}

fn value_as_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn infer_workspace_wing(workspace_path: &str, tax_map: &serde_json::Map<String, Value>) -> String {
    if workspace_path.is_empty() {
        return String::new();
    }
    let norm = workspace_path.replace('\\', "/");
    let base = norm
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if base.is_empty() {
        return String::new();
    }
    tax_map
        .keys()
        .find(|wing| wing.to_ascii_lowercase() == base)
        .cloned()
        .unwrap_or_default()
}

fn derive_graph_stats(taxonomy: &Value, explicit_count: usize) -> Value {
    let empty = serde_json::Map::new();
    let tax_map = taxonomy
        .get("taxonomy")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut room_wings: BTreeMap<String, HashSet<String>> = BTreeMap::new();
    let mut room_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut rooms_per_wing: BTreeMap<String, u64> = BTreeMap::new();
    let mut total_instances = 0u64;

    for (wing, rooms) in tax_map {
        let Some(room_map) = rooms.as_object() else {
            continue;
        };
        let mut wing_rooms = 0u64;
        for (room, count) in room_map {
            let count = count.as_u64().unwrap_or(0);
            if count == 0 {
                continue;
            }
            total_instances += 1;
            wing_rooms += 1;
            room_wings
                .entry(room.clone())
                .or_default()
                .insert(wing.clone());
            *room_counts.entry(room.clone()).or_insert(0) += count;
        }
        if wing_rooms > 0 {
            rooms_per_wing.insert(wing.clone(), wing_rooms);
        }
    }

    let mut tunnel_rooms = 0u64;
    let mut total_edges = 0u64;
    let mut multi_wing_rooms = Vec::new();
    for (room, wings) in &room_wings {
        let wing_count = wings.len() as u64;
        if wing_count >= 2 {
            tunnel_rooms += 1;
            total_edges += wing_count * (wing_count - 1) / 2;
            let mut sorted_wings = wings.iter().collect::<Vec<_>>();
            sorted_wings.sort();
            multi_wing_rooms.push(json!({
                "room": room,
                "wings": sorted_wings,
                "count": room_counts.get(room).copied().unwrap_or(0),
            }));
        }
    }
    multi_wing_rooms.sort_by(|a, b| {
        let aw = a["wings"].as_array().map_or(0, Vec::len);
        let bw = b["wings"].as_array().map_or(0, Vec::len);
        let ac = a["count"].as_u64().unwrap_or(0);
        let bc = b["count"].as_u64().unwrap_or(0);
        bw.cmp(&aw).then(bc.cmp(&ac)).then(
            a["room"]
                .as_str()
                .unwrap_or("")
                .cmp(b["room"].as_str().unwrap_or("")),
        )
    });
    multi_wing_rooms.truncate(12);

    json!({
        "total_rooms": room_wings.len(),
        "total_room_instances": total_instances,
        "tunnel_rooms": tunnel_rooms,
        "passive_tunnel_rooms": tunnel_rooms,
        "explicit_tunnels": explicit_count,
        "total_edges": total_edges,
        "total_connections": total_edges + explicit_count as u64,
        "rooms_per_wing": rooms_per_wing,
        "top_tunnels": multi_wing_rooms,
    })
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        params![table],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn open_vectors_readonly(state: &ServeState) -> Result<Option<Connection>> {
    let path = state.full_mcp.config().vectors_db_path();
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?))
}

fn normalized_wing_lookup(value: &str) -> String {
    let normalized = crate::tunnels::normalize_wing_name(value);
    if normalized.is_empty() {
        value.trim().to_string()
    } else {
        normalized
    }
}

fn explicit_tunnels_readonly(state: &ServeState, wing: Option<&str>) -> Result<Vec<Value>> {
    let Some(conn) = open_vectors_readonly(state)? else {
        return Ok(Vec::new());
    };
    if !table_exists(&conn, "tunnels") {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id, source_wing, source_room, source_drawer_id, target_wing, target_room, target_drawer_id, label, kind, created_at, updated_at, strength, stability, last_activated, access_count FROM tunnels ORDER BY created_at ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, String>(9)?,
            row.get::<_, Option<String>>(10)?,
            row.get::<_, f64>(11)?,
            row.get::<_, f64>(12)?,
            row.get::<_, Option<String>>(13)?,
            row.get::<_, i64>(14)?,
        ))
    })?;
    let wanted = wing.map(normalized_wing_lookup);
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            source_wing,
            source_room,
            source_drawer_id,
            target_wing,
            target_room,
            target_drawer_id,
            label,
            kind,
            created_at,
            updated_at,
            strength,
            stability,
            last_activated,
            access_count,
        ) = row?;
        if let Some(ref wanted) = wanted {
            let source_matches = normalized_wing_lookup(&source_wing) == wanted.as_str();
            let target_matches = normalized_wing_lookup(&target_wing) == wanted.as_str();
            if !source_matches && !target_matches {
                continue;
            }
        }
        let mut source = json!({"wing": source_wing, "room": source_room});
        if let Some(drawer_id) = source_drawer_id {
            source["drawer_id"] = json!(drawer_id);
        }
        let mut target = json!({"wing": target_wing, "room": target_room});
        if let Some(drawer_id) = target_drawer_id {
            target["drawer_id"] = json!(drawer_id);
        }
        let last_activated = last_activated.unwrap_or_else(|| created_at.clone());
        let mut item = json!({
            "id": id,
            "source": source,
            "target": target,
            "label": label,
            "kind": kind,
            "created_at": created_at,
            "strength": strength,
            "stability": stability,
            "last_activated": last_activated,
            "access_count": access_count,
        });
        if let Some(updated_at) = updated_at {
            item["updated_at"] = json!(updated_at);
        }
        out.push(item);
    }
    Ok(out)
}

#[derive(Default)]
struct PassiveRoomAggregate {
    wings: BTreeSet<String>,
    halls: BTreeSet<String>,
    dates: BTreeSet<String>,
    count: u64,
}

fn palace_room_aggregates_readonly(
    state: &ServeState,
) -> Result<BTreeMap<String, PassiveRoomAggregate>> {
    let mut rooms = BTreeMap::<String, PassiveRoomAggregate>::new();
    let Some(conn) = open_vectors_readonly(state)? else {
        return Ok(rooms);
    };
    if !table_exists(&conn, "memories") {
        return Ok(rooms);
    }
    let metadata_column = if crate::sync::memories_has_metadata_json(&conn)? {
        "metadata_json"
    } else {
        "NULL"
    };
    let sql = format!("SELECT wing, room, {metadata_column}, valid_from FROM memories");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    for row in rows {
        let (wing, room, metadata_json, valid_from) = row?;
        if wing.is_empty() || room.is_empty() {
            continue;
        }
        let aggregate = rooms.entry(room).or_default();
        aggregate.wings.insert(wing);
        aggregate.count += 1;
        let mut date = None;
        if let Some(metadata_json) = metadata_json {
            if let Ok(metadata) = serde_json::from_str::<Value>(&metadata_json) {
                if let Some(hall) = metadata.get("hall").and_then(Value::as_str) {
                    if !hall.is_empty() {
                        aggregate.halls.insert(hall.to_string());
                    }
                }
                date = metadata
                    .get("date")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        metadata
                            .get("filed_at")
                            .and_then(Value::as_str)
                            .and_then(|value| value.get(..10).map(str::to_string))
                    });
            }
        }
        let date = date.filter(|value| !value.is_empty()).or_else(|| {
            chrono::DateTime::<chrono::Utc>::from_timestamp(valid_from, 0)
                .map(|timestamp| timestamp.format("%Y-%m-%d").to_string())
        });
        if let Some(date) = date {
            aggregate.dates.insert(date);
        }
    }
    Ok(rooms)
}

fn passive_tunnels_readonly(state: &ServeState, wing_a: &str, wing_b: &str) -> Result<Vec<Value>> {
    let rooms = palace_room_aggregates_readonly(state)?;
    let wanted_a = normalized_wing_lookup(wing_a);
    let wanted_b = normalized_wing_lookup(wing_b);
    let mut tunnels = Vec::new();
    for (room, aggregate) in rooms {
        if aggregate.wings.len() < 2 {
            continue;
        }
        let normalized_wings = aggregate
            .wings
            .iter()
            .map(|wing| normalized_wing_lookup(wing))
            .collect::<BTreeSet<_>>();
        if !normalized_wings.contains(&wanted_a) || !normalized_wings.contains(&wanted_b) {
            continue;
        }
        tunnels.push(json!({
            "room": room,
            "wings": aggregate.wings.into_iter().collect::<Vec<_>>(),
            "halls": aggregate.halls.into_iter().collect::<Vec<_>>(),
            "count": aggregate.count,
            "recent": aggregate.dates.iter().next_back().cloned().unwrap_or_default(),
        }));
    }
    tunnels.sort_by(|a, b| {
        b["count"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["count"].as_u64().unwrap_or(0))
            .then(
                a["room"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["room"].as_str().unwrap_or("")),
            )
    });
    tunnels.truncate(50);
    Ok(tunnels)
}

fn fuzzy_room_matches(query: &str, nodes: &BTreeMap<String, PassiveRoomAggregate>) -> Vec<String> {
    let query_lower = query.to_lowercase();
    let mut scored = Vec::new();
    for room in nodes.keys() {
        if query_lower.is_empty() {
            break;
        }
        if room.contains(&query_lower) || query_lower.contains(room) {
            scored.push((2u8, room.clone()));
        } else if query_lower
            .split('-')
            .filter(|word| !word.is_empty())
            .any(|word| room.contains(word))
        {
            scored.push((1u8, room.clone()));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().take(5).map(|(_, room)| room).collect()
}

fn traverse_palace_readonly(
    state: &ServeState,
    start_room: &str,
    max_hops: usize,
) -> Result<Value> {
    let nodes = palace_room_aggregates_readonly(state)?;
    let Some(start) = nodes.get(start_room) else {
        return Ok(json!({
            "error": format!("Room '{start_room}' not found"),
            "suggestions": fuzzy_room_matches(&start_room.to_lowercase(), &nodes),
        }));
    };

    let room_result = |room: &str,
                       data: &PassiveRoomAggregate,
                       hop: usize,
                       connected_via: Option<Vec<String>>| {
        let mut item = json!({
            "room": room,
            "wings": data.wings.iter().cloned().collect::<Vec<_>>(),
            "halls": data.halls.iter().cloned().collect::<Vec<_>>(),
            "count": data.count,
            "hop": hop,
        });
        if let Some(connected_via) = connected_via {
            item["connected_via"] = json!(connected_via);
        }
        item
    };

    let mut visited = HashSet::from([start_room.to_string()]);
    let mut frontier = std::collections::VecDeque::from([(start_room.to_string(), 0usize)]);
    let mut results = vec![room_result(start_room, start, 0, None)];

    while let Some((current_room, depth)) = frontier.pop_front() {
        if depth >= max_hops {
            continue;
        }
        let Some(current) = nodes.get(&current_room) else {
            continue;
        };
        for (room, data) in &nodes {
            if visited.contains(room) {
                continue;
            }
            let shared_wings = current
                .wings
                .intersection(&data.wings)
                .cloned()
                .collect::<Vec<_>>();
            if shared_wings.is_empty() {
                continue;
            }
            visited.insert(room.clone());
            let hop = depth + 1;
            results.push(room_result(room, data, hop, Some(shared_wings)));
            if hop < max_hops {
                frontier.push_back((room.clone(), hop));
            }
        }
    }

    results.sort_by(|a, b| {
        let ah = a["hop"].as_u64().unwrap_or(0);
        let bh = b["hop"].as_u64().unwrap_or(0);
        let ac = a["count"].as_u64().unwrap_or(0);
        let bc = b["count"].as_u64().unwrap_or(0);
        ah.cmp(&bh).then(bc.cmp(&ac)).then(
            a["room"]
                .as_str()
                .unwrap_or("")
                .cmp(b["room"].as_str().unwrap_or("")),
        )
    });
    results.truncate(50);
    Ok(Value::Array(results))
}

async fn overview_data(state: &ServeState, input: &Value) -> Result<Value> {
    let workspace_path = text_arg(input, &["workspace_path", "workspacePath"]).unwrap_or_default();
    let mut status = state.full_mcp.mempalace_status().await?;
    let taxonomy = state.full_mcp.mempalace_get_taxonomy().await?;
    let kg_stats = normalize_kg_stats(state.full_mcp.mempalace_kg_stats().await?);
    let events_res = state
        .full_mcp
        .mempalace_event_list(&json!({"limit": 15, "preview": true}))
        .await?;
    let explicit_count = explicit_tunnels_readonly(state, None)
        .map(|tunnels| tunnels.len())
        .unwrap_or(0);
    let graph_stats = derive_graph_stats(&taxonomy, explicit_count);
    let empty = serde_json::Map::new();
    let tax_map = taxonomy
        .get("taxonomy")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let workspace_wing = infer_workspace_wing(&workspace_path, tax_map);
    let backend = status
        .get("backend")
        .or_else(|| status.get("storage_engine"))
        .and_then(Value::as_str)
        .unwrap_or("pure-rust-usearch")
        .to_string();
    if let Some(obj) = status.as_object_mut() {
        obj.insert("backend".to_string(), json!(backend.clone()));
    }
    let events = events_res
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let events_tip = events.first().cloned().unwrap_or(Value::Null);

    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "backend": backend,
        "hub_connected": true,
        "vector_warm": true,
        "vector_warming": false,
        "warmup_ms": Value::Null,
        "workspace_wing": workspace_wing,
        "palace_path": state.full_mcp.config().resolved_palace_path().to_string_lossy(),
        "config_dir": state.full_mcp.config().config_dir().to_string_lossy(),
        "status": status,
        "taxonomy": taxonomy,
        "graph_stats": graph_stats,
        "kg_stats": kg_stats,
        "recent_events": events,
        "events_tip": events_tip,
        "read_only": state.read_only,
    }))
}

async fn search_data(state: &ServeState, input: &Value) -> Result<Value> {
    let query = text_arg(input, &["query"]).unwrap_or_default();
    if query.is_empty() {
        return Ok(json!({"error": "Query is required", "results": []}));
    }
    let limit = usize_arg(input, "limit", 25, 1, 50);
    let mut strategy =
        text_arg(input, &["candidate_strategy", "strategy"]).unwrap_or_else(|| "union".to_string());
    if !matches!(strategy.as_str(), "lexical" | "vector" | "union") {
        strategy = "union".to_string();
    }
    let mut args = json!({
        "query": query,
        "limit": limit,
        "candidate_strategy": strategy,
    });
    if let Some(wing) = text_arg(input, &["wing"]) {
        args["wing"] = json!(wing);
    }
    if let Some(room) = text_arg(input, &["room"]) {
        args["room"] = json!(room);
    }
    let mut result = state.full_mcp.mempalace_search_readonly(&args).await?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("hub_connected".to_string(), json!(true));
        obj.insert("vector_warm".to_string(), json!(true));
    }
    Ok(result)
}

fn stored_drawer_metadata(state: &ServeState, drawer_ids: &[String]) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    if drawer_ids.is_empty() {
        return out;
    }
    let path = state.full_mcp.config().vectors_db_path();
    if !path.exists() {
        return out;
    }
    let Ok(conn) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return out;
    };
    let mut numeric_ids = Vec::new();
    for id in drawer_ids {
        if let Ok(id) = id.parse::<i64>() {
            numeric_ids.push(id);
        }
    }
    if numeric_ids.is_empty() {
        return out;
    }
    let placeholders = std::iter::repeat_n("?", numeric_ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("SELECT id, metadata_json FROM memories WHERE id IN ({placeholders})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return out;
    };
    let rows = stmt.query_map(params_from_iter(numeric_ids.iter()), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
    });
    let Ok(rows) = rows else {
        return out;
    };
    for row in rows.flatten() {
        let (id, metadata_json) = row;
        if let Some(metadata_json) = metadata_json {
            if let Ok(metadata) = serde_json::from_str::<Value>(&metadata_json) {
                out.insert(id.to_string(), metadata);
            }
        }
    }
    out
}

fn merge_stored_metadata(item: &mut Value, stored: &HashMap<String, Value>) {
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    let drawer_id = value_as_string(obj.get("id").or_else(|| obj.get("drawer_id")));
    let Some(metadata) = stored.get(&drawer_id).and_then(Value::as_object) else {
        return;
    };
    let target = obj
        .entry("metadata".to_string())
        .or_insert_with(|| json!({}));
    if !target.is_object() {
        *target = json!({});
    }
    if let Some(target) = target.as_object_mut() {
        for (key, value) in metadata {
            target.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

fn normalize_drawer(item: &Value) -> Value {
    let empty = serde_json::Map::new();
    let meta = item
        .get("metadata")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let content = item
        .get("content")
        .or_else(|| item.get("text"))
        .or_else(|| item.get("content_preview"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let drawer_id = value_as_string(item.get("id").or_else(|| item.get("drawer_id")));
    let chunk_count = item
        .get("chunk_count")
        .or_else(|| item.get("chunks"))
        .or_else(|| meta.get("chunks"))
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let total_chars = item
        .get("total_chars")
        .and_then(Value::as_u64)
        .unwrap_or(content.chars().count() as u64);
    let is_truncated = item
        .get("is_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(chunk_count > 1 || content.chars().count() >= 790);
    let wing = item
        .get("wing")
        .and_then(Value::as_str)
        .or_else(|| meta.get("wing").and_then(Value::as_str))
        .unwrap_or("unknown");
    let room = item
        .get("room")
        .and_then(Value::as_str)
        .or_else(|| meta.get("room").and_then(Value::as_str))
        .unwrap_or("general");
    let hall = item
        .get("hall")
        .and_then(Value::as_str)
        .or_else(|| meta.get("hall").and_then(Value::as_str))
        .unwrap_or("");
    let source_file = item
        .get("source_file")
        .and_then(Value::as_str)
        .or_else(|| meta.get("source_file").and_then(Value::as_str))
        .unwrap_or("");
    let filed_at = item
        .get("filed_at")
        .and_then(Value::as_str)
        .or_else(|| meta.get("filed_at").and_then(Value::as_str))
        .unwrap_or("");

    json!({
        "id": drawer_id,
        "drawer_id": drawer_id,
        "wing": wing,
        "room": room,
        "hall": hall,
        "topic": meta.get("topic").and_then(Value::as_str).unwrap_or(""),
        "source_file": source_file,
        "filed_at": filed_at,
        "chunk_count": chunk_count,
        "total_chars": total_chars,
        "is_truncated": is_truncated,
        "content": content,
    })
}

async fn drawers_data(state: &ServeState, input: &Value) -> Result<Value> {
    let limit = usize_arg(input, "limit", 30, 1, 100);
    let offset = explorer_offset_arg(input)?;
    let sort = text_arg(input, &["sort"]).unwrap_or_else(|| "recent".to_string());
    let sort = if sort.eq_ignore_ascii_case("storage") {
        "storage"
    } else {
        "recent"
    };
    let mut args = json!({
        "limit": limit,
        "offset": offset,
        "sort": sort,
        "include_content": true,
    });
    for key in ["wing", "room", "since", "before"] {
        if let Some(value) = text_arg(input, &[key]) {
            args[key] = json!(value);
        }
    }
    let raw = state.full_mcp.mempalace_list_drawers(&args).await?;
    let raw_items = raw
        .get("drawers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let drawer_ids = raw_items
        .iter()
        .map(|item| value_as_string(item.get("id").or_else(|| item.get("drawer_id"))))
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    let stored_metadata = stored_drawer_metadata(state, &drawer_ids);
    let drawers = raw_items
        .iter()
        .map(|item| {
            let mut item = item.clone();
            merge_stored_metadata(&mut item, &stored_metadata);
            normalize_drawer(&item)
        })
        .collect::<Vec<_>>();
    let total = raw
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or(drawers.len() as u64);
    let count = drawers.len();
    Ok(json!({
        "drawers": drawers,
        "total": total,
        "count": count,
        "offset": offset,
        "limit": limit,
        "has_more": (offset as u64)
            .checked_add(count as u64)
            .is_some_and(|next| next < total),
        "hub_connected": true,
        "fast_path": true,
    }))
}

async fn drawer_data(state: &ServeState, input: &Value) -> Result<Value> {
    let drawer_id = text_arg(input, &["drawer_id", "id"]).unwrap_or_default();
    if drawer_id.is_empty() {
        return Ok(json!({"error": "drawer_id is required"}));
    }
    state
        .full_mcp
        .mempalace_get_drawer(&json!({"drawer_id": drawer_id}))
        .await
}

async fn tunnels_data(state: &ServeState, input: &Value) -> Result<Value> {
    if let Some(start_room) = text_arg(input, &["start_room"]) {
        let max_hops = usize_arg(input, "max_hops", 2, 1, 5);
        return traverse_palace_readonly(state, &start_room, max_hops);
    }
    let limit = usize_arg(input, "limit", 60, 1, 200);
    let mut tunnels = if let (Some(wing_a), Some(wing_b)) =
        (text_arg(input, &["wing_a"]), text_arg(input, &["wing_b"]))
    {
        passive_tunnels_readonly(state, &wing_a, &wing_b)?
    } else {
        explicit_tunnels_readonly(state, text_arg(input, &["wing"]).as_deref())?
    };
    let total = tunnels.len();
    tunnels.truncate(limit);
    let count = tunnels.len();
    Ok(json!({
        "tunnels": tunnels,
        "total": total,
        "count": count,
        "hub_connected": true,
    }))
}

fn normalize_kg_stats(mut stats: Value) -> Value {
    if let Some(obj) = stats.as_object_mut() {
        if let Some(total) = obj.get("triples").cloned() {
            obj.entry("total_triples".to_string()).or_insert(total);
        }
        if let Some(current) = obj.get("current_triples").cloned() {
            obj.entry("current_facts".to_string()).or_insert(current);
        }
        if let Some(expired) = obj.get("expired_triples").cloned() {
            obj.entry("expired_facts".to_string()).or_insert(expired);
        }
    }
    stats
}

fn normalize_kg_query(mut query_result: Value) -> Value {
    if let Some(obj) = query_result.as_object_mut() {
        if let Some(results) = obj.get("results").cloned() {
            obj.entry("facts".to_string()).or_insert(results.clone());
            if !obj.contains_key("count") {
                let count = results.as_array().map_or(0, Vec::len);
                obj.insert("count".to_string(), json!(count));
            }
        }
    }
    query_result
}

fn kg_entities_sample(timeline: &Value) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in timeline
        .get("timeline")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for key in ["subject", "object"] {
            let value = item.get(key).and_then(Value::as_str).unwrap_or("").trim();
            if !value.is_empty() && seen.insert(value.to_string()) {
                out.push(value.to_string());
                if out.len() >= 24 {
                    return out;
                }
            }
        }
    }
    out
}

async fn kg_data(state: &ServeState, input: &Value) -> Result<Value> {
    let entity = text_arg(input, &["entity"]);
    let limit = usize_arg(input, "limit", 80, 1, 200);
    let offset = explorer_offset_arg(input)?;
    let mut timeline_args = json!({"limit": limit, "offset": offset});
    if let Some(entity) = entity.as_deref() {
        timeline_args["entity"] = json!(entity);
    }
    let stats = normalize_kg_stats(state.full_mcp.mempalace_kg_stats().await?);
    let timeline = state.full_mcp.mempalace_kg_timeline(&timeline_args).await?;
    let query_result = if let Some(entity) = entity {
        let mut direction = text_arg(input, &["direction"]).unwrap_or_else(|| "both".to_string());
        if !matches!(direction.as_str(), "outgoing" | "incoming" | "both") {
            direction = "both".to_string();
        }
        let mut query_args = json!({"entity": entity, "direction": direction});
        if let Some(as_of) = text_arg(input, &["as_of"]) {
            query_args["as_of"] = json!(as_of);
        }
        Some(normalize_kg_query(
            state.full_mcp.mempalace_kg_query(&query_args).await?,
        ))
    } else {
        None
    };
    let entities_sample = kg_entities_sample(&timeline);
    Ok(json!({
        "stats": stats,
        "timeline": timeline,
        "query_result": query_result,
        "entities_sample": entities_sample,
        "hub_connected": true,
    }))
}

async fn events_data(state: &ServeState, input: &Value) -> Result<Value> {
    let limit = usize_arg(input, "limit", 50, 1, 200);
    let mut args = json!({
        "limit": limit,
        "preview": bool_arg(input, "preview", false),
    });
    for key in [
        "stream",
        "room",
        "topic",
        "type",
        "to_agent",
        "writer",
        "correlation_id",
        "status",
        "since_event_id",
    ] {
        if let Some(value) = text_arg(input, &[key]) {
            args[key] = json!(value);
        }
    }
    let mut result = state.full_mcp.mempalace_event_list(&args).await?;
    if let Some(obj) = result.as_object_mut() {
        if let Some(events) = obj.get_mut("events").and_then(Value::as_array_mut) {
            for event in events.iter_mut().filter_map(Value::as_object_mut) {
                if let Some(id) = event.get("id").cloned() {
                    event.entry("event_id".to_string()).or_insert(id);
                }
            }
        }
        if let Some(first) = obj
            .get("events")
            .and_then(Value::as_array)
            .and_then(|events| events.first())
            .cloned()
        {
            let tip_event_id = first
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            obj.insert("tip".to_string(), first);
            obj.insert("tip_event_id".to_string(), json!(tip_event_id));
        }
    }
    Ok(result)
}

async fn artifact_data(state: &ServeState, input: &Value) -> Result<Value> {
    let artifact_id = text_arg(input, &["artifact_id", "sha256"]).unwrap_or_default();
    if artifact_id.is_empty() {
        return Ok(json!({"error": "sha256 is required"}));
    }
    let mut result = state
        .full_mcp
        .mempalace_artifact_get(&json!({"artifact_id": artifact_id}))
        .await?;
    if let Some(obj) = result.as_object_mut() {
        if let Some(artifact) = obj.get("artifact").and_then(Value::as_object).cloned() {
            for (key, value) in artifact {
                obj.entry(key).or_insert(value);
            }
        }
    }
    Ok(result)
}

async fn diary_data(state: &ServeState, input: &Value) -> Result<Value> {
    let agent_name = text_arg(input, &["agent_name", "agent"]).unwrap_or_default();
    let wing = text_arg(input, &["wing"]);
    let last_n = usize_arg(input, "last_n", 25, 1, 100);
    let mut drawers_input = json!({
        "room": "diary",
        "limit": last_n,
        "offset": 0,
        "sort": "recent",
    });
    if let Some(wing) = wing.as_deref() {
        drawers_input["wing"] = json!(wing);
    }
    let diary_drawers = drawers_data(state, &drawers_input)
        .await
        .unwrap_or_else(|err| json!({"error": err.to_string(), "drawers": []}));
    let drawers_list = diary_drawers
        .get("drawers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if !agent_name.is_empty() {
        let mut read_args = json!({"agent_name": agent_name, "last_n": last_n});
        if let Some(wing) = wing {
            read_args["wing"] = json!(wing);
        }
        let read_res = state
            .full_mcp
            .mempalace_diary_read_without_migration(&read_args)
            .await?;
        return Ok(json!({
            "mode": "agent",
            "agent": agent_name,
            "result": read_res,
            "recent_diary_drawers": drawers_list,
        }));
    }

    let entries = drawers_list
        .iter()
        .map(|drawer| {
            let filed_at = drawer.get("filed_at").and_then(Value::as_str).unwrap_or("");
            json!({
                "drawer_id": drawer.get("id").and_then(Value::as_str).unwrap_or(""),
                "wing": drawer.get("wing").and_then(Value::as_str).unwrap_or(""),
                "date": filed_at.get(..10).unwrap_or(filed_at),
                "timestamp": filed_at,
                "topic": drawer.get("hall").and_then(Value::as_str).filter(|v| !v.is_empty()).unwrap_or("diary"),
                "content": drawer.get("content").and_then(Value::as_str).unwrap_or(""),
            })
        })
        .collect::<Vec<_>>();
    let showing = entries.len();
    let total = diary_drawers
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or(showing as u64);
    Ok(json!({
        "mode": "all",
        "agent": "*",
        "result": {
            "agent": "*",
            "entries": entries,
            "total": total,
            "showing": showing,
        },
    }))
}

macro_rules! api_pair {
    ($get_name:ident, $post_name:ident, $data_fn:ident) => {
        async fn $get_name(
            State(state): State<Arc<ServeState>>,
            headers: HeaderMap,
            Query(query): Query<HashMap<String, String>>,
        ) -> Response {
            if let Some(response) = ui_guard(&state, &headers) {
                return response;
            }
            let start = Instant::now();
            envelope(start, $data_fn(&state, &query_value(query)).await)
        }

        async fn $post_name(
            State(state): State<Arc<ServeState>>,
            headers: HeaderMap,
            body: Body,
        ) -> Response {
            if let Some(response) = ui_guard(&state, &headers) {
                return response;
            }
            if !json_content_type(&headers) {
                return unsupported_media_type();
            }
            let start = Instant::now();
            let payload = match read_limited_body(body, UI_API_MAX_BODY_BYTES).await {
                Ok(body) => match bounded_json_value(&body, UI_API_MAX_BODY_BYTES) {
                    Ok(payload) => payload,
                    Err(err) => return envelope(start, Err(err)),
                },
                Err(err) => return envelope(start, Err(err)),
            };
            envelope(start, $data_fn(&state, &input_object(payload)).await)
        }
    };
}

api_pair!(overview_get, overview_post, overview_data);
api_pair!(search_get, search_post, search_data);
api_pair!(drawers_get, drawers_post, drawers_data);
api_pair!(drawer_get, drawer_post, drawer_data);
api_pair!(tunnels_get, tunnels_post, tunnels_data);
api_pair!(kg_get, kg_post, kg_data);
api_pair!(events_get, events_post, events_data);
api_pair!(artifact_get, artifact_post, artifact_data);
api_pair!(diary_get, diary_post, diary_data);

pub(crate) fn add_routes(router: Router<Arc<ServeState>>) -> Router<Arc<ServeState>> {
    router
        .route("/", get(ui_shell))
        .route("/ui", get(ui_shell))
        .route("/ui/", get(ui_shell))
        .route("/ui/login", get(login_page))
        .route("/ui/session", post(create_session))
        .route("/app.js", get(app_js))
        .route("/ui/app.js", get(app_js))
        .route("/styles.css", get(styles_css))
        .route("/ui/styles.css", get(styles_css))
        .route("/logo.svg", get(logo_svg))
        .route("/ui/logo.svg", get(logo_svg))
        .route("/preload.js", get(preload_js))
        .route("/ui/preload.js", get(preload_js))
        .route("/api/overview", get(overview_get).post(overview_post))
        .route("/api/search", get(search_get).post(search_post))
        .route("/api/drawers", get(drawers_get).post(drawers_post))
        .route("/api/drawer", get(drawer_get).post(drawer_post))
        .route("/api/tunnels", get(tunnels_get).post(tunnels_post))
        .route("/api/kg", get(kg_get).post(kg_post))
        .route("/api/events", get(events_get).post(events_post))
        .route("/api/artifact", get(artifact_get).post(artifact_post))
        .route("/api/diary", get(diary_get).post(diary_post))
}
