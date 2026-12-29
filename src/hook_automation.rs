//! Stop-hook automation ported from upstream `mempalace/hooks_cli.py`.
//!
//! The foreground hook path is deliberately limited to validation, transcript
//! counting, payload creation, atomic PID-slot claims, and detaching a worker.
//! Embedding and mining happen only in that worker, preserving upstream's
//! sub-500ms hook budget. Heavy writes serialize behind a small palace lock
//! file; contending workers wait with the same bounded backoff shape as the
//! Python implementation instead of failing the user's hook.

use crate::config::MempalaceConfig;
use crate::hooks_cli::HooksCli;
use crate::write_routing::{choose_write_route, WriteRoutingPolicy, WriteRoutingTarget};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SAVE_INTERVAL: usize = 15;
pub const RECENT_MESSAGE_COUNT: usize = 30;
pub const MINE_SLOT_TIMEOUT_SECS: u64 = 2 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiaryCheckpointPayload {
    pub agent_name: String,
    pub entry: String,
    pub topic: String,
    pub wing: String,
    pub messages_folded: usize,
    pub session_id: String,
    pub exchange_count: usize,
    pub ack_ts: String,
    pub ingest_transcript: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_job_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointQueueStatus {
    Queued { payload_path: PathBuf },
    InFlight,
}

pub fn hook_state_dir(config: &MempalaceConfig) -> PathBuf {
    config.config_dir.join("hook_state")
}

fn sanitize_session_id(session_id: &str) -> String {
    let out: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

fn validate_transcript_path(transcript_path: &str) -> Option<PathBuf> {
    if transcript_path.is_empty() {
        return None;
    }
    let input = Path::new(transcript_path);
    if input
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let path = input.canonicalize().ok()?;
    match path.extension().and_then(|s| s.to_str()) {
        Some("jsonl") | Some("json") => Some(path),
        _ => None,
    }
}

fn parse_user_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn is_harness_boilerplate(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "<command-message>",
        "<command-name>",
        "<command-args>",
        "<system-reminder>",
        "<local-command-caveat>",
        "<local-command-stdout>",
        "<task-notification>",
        "[SYSTEM NOTIFICATION",
        "[Request interrupted by user",
        "[Image:",
        "Base directory for this skill:",
        "Another Claude session sent a message:",
        "The app was quit while you were working.",
    ];
    let trimmed = text.trim_start();
    MARKERS.iter().any(|marker| trimmed.starts_with(marker))
}

enum UserRecordKind {
    Claude(String),
    CodexEvent(String),
    CodexFallback(String),
}

fn acceptable_user_text(text: String) -> Option<String> {
    if !text.contains("<command-message>")
        && !is_harness_boilerplate(&text)
        && !text.trim().is_empty()
    {
        Some(text)
    } else {
        None
    }
}

fn codex_response_user_text(payload: &Value) -> Option<String> {
    if payload.get("type").and_then(Value::as_str) != Some("message")
        || payload.get("role").and_then(Value::as_str) != Some("user")
    {
        return None;
    }
    let blocks = payload.get("content")?.as_array()?;
    let kinds = payload
        .get("internal_chat_message_metadata_passthrough")
        .and_then(|meta| meta.get("content_item_kinds"))
        .and_then(Value::as_array)
        .filter(|kinds| kinds.len() == blocks.len());
    let mut parts = Vec::new();
    for (idx, block) in blocks.iter().enumerate() {
        if block.get("type").and_then(Value::as_str) != Some("input_text") {
            continue;
        }
        let Some(text) = block.get("text").and_then(Value::as_str) else {
            continue;
        };
        if let Some(kinds) = kinds {
            let is_user_text = kinds[idx].as_str() == Some("user.text");
            let trimmed = text.trim();
            let image_tag = (trimmed.starts_with("<image") || trimmed.starts_with("</image"))
                && trimmed.ends_with('>');
            if !is_user_text || image_tag {
                continue;
            }
        }
        parts.push(text);
    }
    let text = parts.join("\n").trim().to_string();
    if text.is_empty() {
        return None;
    }
    if kinds.is_none()
        && [
            "<environment_context>",
            "<user_instructions>",
            "<user_shell_command>",
            "<turn_aborted>",
            "# AGENTS.md instructions for ",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
    {
        return None;
    }
    Some(text)
}

fn classify_user_record(record: &Value) -> Option<UserRecordKind> {
    if let Some(message) = record.get("message").and_then(Value::as_object) {
        if message.get("role").and_then(Value::as_str) == Some("user") {
            let text = parse_user_content(message.get("content").unwrap_or(&Value::Null));
            if let Some(text) = acceptable_user_text(text) {
                return Some(UserRecordKind::Claude(text));
            }
        }
    }

    if record.get("type").and_then(Value::as_str) == Some("event_msg") {
        let payload = record.get("payload")?;
        if payload.get("type").and_then(Value::as_str) == Some("user_message") {
            let text = payload.get("message").and_then(Value::as_str)?.to_string();
            if let Some(text) = acceptable_user_text(text) {
                return Some(UserRecordKind::CodexEvent(text));
            }
        }
    }

    if record.get("type").and_then(Value::as_str) == Some("response_item") {
        let payload = record.get("payload")?;
        if payload.get("type").and_then(Value::as_str) == Some("message")
            && payload.get("role").and_then(Value::as_str) == Some("user")
        {
            if let Some(text) = codex_response_user_text(payload).and_then(acceptable_user_text) {
                return Some(UserRecordKind::CodexFallback(text));
            }
        }
    }

    None
}

fn transcript_messages(path: &Path) -> Vec<String> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    let mut codex_items = Vec::new();
    let mut has_codex_events = false;
    let mut is_subagent = false;
    for record in content
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        if record.get("type").and_then(Value::as_str) == Some("session_meta")
            && record
                .get("payload")
                .and_then(|payload| payload.get("source"))
                .and_then(Value::as_object)
                .is_some_and(|source| source.contains_key("subagent"))
        {
            is_subagent = true;
        }
        if record.get("type").and_then(Value::as_str) == Some("event_msg")
            && matches!(
                record
                    .get("payload")
                    .and_then(|payload| payload.get("type"))
                    .and_then(Value::as_str),
                Some("user_message" | "agent_message")
            )
        {
            has_codex_events = true;
        }
        match classify_user_record(&record) {
            Some(UserRecordKind::Claude(text) | UserRecordKind::CodexEvent(text)) => {
                messages.push(text)
            }
            Some(UserRecordKind::CodexFallback(text)) => codex_items.push(text),
            None => {}
        }
    }
    if !has_codex_events && !is_subagent {
        messages.extend(codex_items);
    }
    messages
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct TranscriptCountCursor {
    offset: u64,
    anchor_sha256: String,
    anchor_len: u64,
    claude_count: usize,
    codex_events: usize,
    codex_items: usize,
}

fn transcript_cursor_path(state_dir: &Path, transcript: &Path) -> PathBuf {
    state_dir.join("transcript_cursors").join(format!(
        "{}.json",
        digest_key(&transcript.to_string_lossy())
    ))
}

fn read_anchor(file: &mut fs::File, offset: u64, len: u64) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    let start = offset.checked_sub(len)?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = vec![0_u8; len as usize];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn save_count_cursor(path: &Path, cursor: &TranscriptCountCursor) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(cursor)?)?;
    #[cfg(windows)]
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(tmp, path)?;
    Ok(())
}

fn feed_count_lines(state: &mut TranscriptCountCursor, bytes: &[u8]) {
    for line in bytes.split(|b| *b == b'\n') {
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        if let Ok(record) = serde_json::from_slice::<Value>(line) {
            match classify_user_record(&record) {
                Some(UserRecordKind::Claude(_)) => state.claude_count += 1,
                Some(UserRecordKind::CodexEvent(_)) => state.codex_events += 1,
                Some(UserRecordKind::CodexFallback(_)) => state.codex_items += 1,
                None => {}
            }
        }
    }
}

fn count_total(state: &TranscriptCountCursor) -> usize {
    state.claude_count
        + if state.codex_events > 0 {
            state.codex_events
        } else {
            state.codex_items
        }
}

fn uncached_human_message_count(path: &Path) -> usize {
    transcript_messages(path).len()
}

/// Count user messages using a verified append cursor, mirroring upstream's
/// `transcript_cursor` fast path. Only bytes appended since the previous Stop
/// are parsed; tail bytes without a newline count provisionally but are not
/// committed to the cursor. Anchor verification detects truncate/rewrite.
pub fn count_human_messages_with_config(transcript_path: &str, config: &MempalaceConfig) -> usize {
    let Some(path) = validate_transcript_path(transcript_path) else {
        return 0;
    };
    let result = (|| -> Result<usize> {
        let mut file = fs::File::open(&path)?;
        let size = file.metadata()?.len();
        let cursor_path = transcript_cursor_path(&hook_state_dir(config), &path);
        let mut cursor = fs::read_to_string(&cursor_path)
            .ok()
            .and_then(|text| serde_json::from_str::<TranscriptCountCursor>(&text).ok())
            .unwrap_or_default();

        let mut resumed = false;
        if cursor.offset <= size && cursor.anchor_len <= cursor.offset {
            if let Some(anchor) = read_anchor(&mut file, cursor.offset, cursor.anchor_len) {
                resumed = sha256_hex(&anchor) == cursor.anchor_sha256;
            }
        }
        if !resumed {
            cursor = TranscriptCountCursor::default();
        }

        file.seek(SeekFrom::Start(cursor.offset))?;
        let mut appended = Vec::new();
        file.read_to_end(&mut appended)?;
        let complete_len = appended
            .iter()
            .rposition(|b| *b == b'\n')
            .map(|idx| idx + 1)
            .unwrap_or(0);
        if complete_len > 0 {
            feed_count_lines(&mut cursor, &appended[..complete_len]);
        }
        cursor.offset += complete_len as u64;

        let anchor_len = cursor.offset.min(4096);
        let anchor = read_anchor(&mut file, cursor.offset, anchor_len)
            .ok_or_else(|| anyhow!("could not read transcript cursor anchor"))?;
        cursor.anchor_len = anchor_len;
        cursor.anchor_sha256 = sha256_hex(&anchor);
        let _ = save_count_cursor(&cursor_path, &cursor);

        // An unterminated final record is folded provisionally, exactly like
        // upstream, but is not committed because the writer may still append.
        if complete_len < appended.len() {
            feed_count_lines(&mut cursor, &appended[complete_len..]);
        }
        Ok(count_total(&cursor))
    })();
    result.unwrap_or_else(|_| uncached_human_message_count(&path))
}

pub fn count_human_messages(transcript_path: &str) -> usize {
    let config = MempalaceConfig::default();
    count_human_messages_with_config(transcript_path, &config)
}

fn clear_transcript_cursor(transcript_path: &str, config: &MempalaceConfig) {
    if let Some(path) = validate_transcript_path(transcript_path) {
        let _ = fs::remove_file(transcript_cursor_path(&hook_state_dir(config), &path));
    }
}

fn extract_recent_messages(transcript_path: &str, count: usize) -> Vec<String> {
    let Some(path) = validate_transcript_path(transcript_path) else {
        return Vec::new();
    };
    let messages = transcript_messages(&path);
    messages
        .into_iter()
        .rev()
        .take(count)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn normalize_wing_slug(value: &str) -> String {
    let mut slug = String::new();
    for c in value.trim().to_lowercase().chars().take(120) {
        if c == ' ' || c == '-' {
            slug.push('_');
        } else if c.is_alphanumeric() || c == '_' || c == '.' || c == '\'' {
            slug.push(c);
        } else {
            slug.push('_');
        }
    }
    while slug.contains("..") {
        slug = slug.replace("..", ".");
    }
    slug.trim_matches(|c| c == '_' || c == '.' || c == '\'')
        .to_string()
}

fn cwd_from_jsonl(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    for line in BufReader::new(file).lines().take(200) {
        let Ok(line) = line else { continue };
        if !line.contains("\"cwd\"") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let cwd = record
            .get("cwd")
            .and_then(Value::as_str)
            .or_else(|| {
                record
                    .get("payload")
                    .and_then(|payload| payload.get("cwd"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .replace('\\', "/");
        let cwd = cwd.trim_end_matches('/').to_string();
        if !cwd.is_empty() {
            return Some(cwd);
        }
    }
    None
}

fn workstation_wing() -> &'static str {
    if cfg!(target_os = "macos") {
        "mac_workstation"
    } else if cfg!(windows) {
        "windows_workstation"
    } else {
        "linux_workstation"
    }
}

fn collapse_worktree_cwd(cwd: &str) -> &str {
    for marker in ["/.claude/worktrees/", "/.worktrees/"] {
        if let Some((project, _)) = cwd.split_once(marker) {
            return project;
        }
    }
    cwd
}

fn encoded_project_wing(normalized_path: &str) -> Option<String> {
    let marker = "/.claude/projects/-";
    let start = normalized_path.find(marker)? + marker.len();
    let rest = &normalized_path[start..];
    let mut encoded = rest.split('/').next().unwrap_or("").to_string();
    for marker in ["-claude-worktrees-", "--worktrees-"] {
        if let Some((project, _)) = encoded.split_once(marker) {
            encoded = project.to_string();
            break;
        }
    }
    for home_prefix in ["Users-", "home-"] {
        if let Some(rest) = encoded.strip_prefix(home_prefix) {
            if let Some((_, project)) = rest.split_once('-') {
                encoded = project.to_string();
            }
            break;
        }
    }
    for prefix in [
        "git-",
        "dev-",
        "projects-",
        "Projects-",
        "src-",
        "code-",
        "work-",
        "Documents-",
    ] {
        if let Some(rest) = encoded.strip_prefix(prefix) {
            encoded = rest.to_string();
            break;
        }
    }
    let slug = normalize_wing_slug(&encoded);
    if slug.is_empty() {
        None
    } else {
        Some(slug)
    }
}

fn legacy_projects_wing(normalized_path: &str) -> Option<String> {
    let marker = "-Projects-";
    let start = normalized_path.find(marker)? + marker.len();
    let rest = &normalized_path[start..];
    let name = rest.split('/').next().unwrap_or("");
    let slug = normalize_wing_slug(name);
    if slug.is_empty() {
        None
    } else {
        Some(slug)
    }
}

/// Wing selected by upstream `hooks_cli.py:_project_wing`: cwd leaf first,
/// encoded Claude project path second, explicit `-Projects-` third, then
/// `sessions`. Home-directory sessions use the machine workstation wing.
pub fn project_wing(transcript_path: &str) -> String {
    if let Some(path) = validate_transcript_path(transcript_path) {
        if let Some(cwd) = cwd_from_jsonl(&path) {
            let home = crate::config::home_dir().replace('\\', "/");
            let home = home.trim_end_matches('/');
            if cwd.eq_ignore_ascii_case(home) {
                return workstation_wing().to_string();
            }
            let project_cwd = collapse_worktree_cwd(&cwd);
            if let Some(name) = Path::new(project_cwd).file_name().and_then(|s| s.to_str()) {
                let slug = normalize_wing_slug(name);
                if !slug.is_empty() {
                    return slug;
                }
            }
        }
    }

    let normalized = transcript_path.replace('\\', "/");
    if let Some(slug) = encoded_project_wing(&normalized) {
        return slug;
    }
    if let Some(slug) = legacy_projects_wing(&normalized) {
        return slug;
    }
    "sessions".to_string()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn digest_key(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    hex::encode(hasher.finalize())[..16].to_string()
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    use std::ffi::c_void;
    type Handle = *mut c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> Handle;
        fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut exit_code = 0_u32;
        let queried = GetExitCodeProcess(handle, &mut exit_code) != 0;
        CloseHandle(handle);
        queried && exit_code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
fn pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    if Path::new("/proc").join(pid.to_string()).exists() {
        return true;
    }
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn mine_slot_timeout_secs() -> u64 {
    match std::env::var("MEMPALACE_MINE_TIMEOUT_HOURS") {
        Ok(value) => value
            .parse::<f64>()
            .ok()
            .map(|hours| (hours.max(0.0) * 3600.0) as u64)
            .unwrap_or(0),
        Err(_) => MINE_SLOT_TIMEOUT_SECS,
    }
}

fn pid_slot_timed_out(started: u64) -> bool {
    let timeout = mine_slot_timeout_secs();
    timeout > 0 && started > 0 && now_unix().saturating_sub(started) > timeout
}

fn pid_slot_path(state_dir: &Path, key: &str) -> PathBuf {
    state_dir
        .join("mine_pids")
        .join(format!("mine_{}.pid", digest_key(key)))
}

fn write_pid_slot(path: &Path) -> std::io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    write!(file, "{} {}", std::process::id(), now_unix())
}

/// Atomically claim a per-target PID slot. This mirrors upstream's
/// `O_CREAT|O_EXCL` claim in hooks_cli.py:_claim_mine_slot.
pub fn claim_pid_slot(state_dir: &Path, key: &str) -> Result<Option<PathBuf>> {
    let path = pid_slot_path(state_dir, key);
    fs::create_dir_all(path.parent().unwrap())?;
    match write_pid_slot(&path) {
        Ok(()) => return Ok(Some(path)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }

    let stale = match fs::read_to_string(&path) {
        Ok(record) => {
            let mut parts = record.split_whitespace();
            let pid = parts
                .next()
                .and_then(|p| p.parse::<u32>().ok())
                .unwrap_or(0);
            let started = parts
                .next()
                .and_then(|p| p.parse::<u64>().ok())
                .unwrap_or(0);
            pid == 0 || !pid_alive(pid) || pid_slot_timed_out(started)
        }
        Err(_) => true,
    };
    if stale {
        let _ = fs::remove_file(&path);
        match write_pid_slot(&path) {
            Ok(()) => return Ok(Some(path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

pub fn release_pid_slot(path: &Path) {
    let _ = fs::remove_file(path);
}

struct PalaceLockGuard {
    path: PathBuf,
}

impl Drop for PalaceLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn palace_lock_stale(path: &Path) -> bool {
    let Ok(record) = fs::read_to_string(path) else {
        return true;
    };
    let mut parts = record.split_whitespace();
    let pid = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    let started = parts
        .next()
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(0);
    pid == 0 || !pid_alive(pid) || pid_slot_timed_out(started)
}

fn acquire_palace_lock(config: &MempalaceConfig) -> Result<PalaceLockGuard> {
    let state_dir = hook_state_dir(config);
    fs::create_dir_all(&state_dir)?;
    let path = state_dir.join("palace.write.lock");
    for delay in [1_u64, 2, 4, 8, 16] {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let _ = writeln!(file, "{} {}", std::process::id(), now_unix());
                return Ok(PalaceLockGuard { path });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if palace_lock_stale(&path) {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                std::thread::sleep(Duration::from_secs(delay));
            }
            Err(e) => return Err(e.into()),
        }
    }
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            let _ = writeln!(file, "{} {}", std::process::id(), now_unix());
            Ok(PalaceLockGuard { path })
        }
        Err(e) => Err(anyhow!("palace write lock remained held: {e}")),
    }
}

fn checkpoint_payload_path(config: &MempalaceConfig, session_id: &str) -> PathBuf {
    hook_state_dir(config).join(format!(
        "diary_checkpoint_{}.json",
        sanitize_session_id(session_id)
    ))
}

fn spawn_checkpoint_worker(
    config: &MempalaceConfig,
    payload_path: &Path,
    slot_path: &Path,
) -> Result<()> {
    if std::env::var("MEMPALACE_HOOK_NO_SPAWN").is_ok() {
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let log_path = hook_state_dir(config).join("hook.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let err_log = log.try_clone()?;
    let mut command = Command::new(exe);
    command
        .args(["hook", "checkpoint-worker"])
        .arg(payload_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err_log));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                unsafe { setsid() };
                Ok(())
            });
        }
    }
    let child = command.spawn()?;
    if let Ok(mut file) = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(slot_path)
    {
        let _ = write!(file, "{} {}", child.id(), now_unix());
    }
    Ok(())
}

#[cfg(not(windows))]
extern "C" {
    fn setsid() -> i32;
}

/// Queue a compressed checkpoint for detached filing. A fixed per-session
/// payload plus a PID slot reproduces upstream's diary-checkpoint dedupe.
pub fn queue_diary_checkpoint(
    payload: &DiaryCheckpointPayload,
    config: &MempalaceConfig,
    spawn_worker: bool,
) -> Result<CheckpointQueueStatus> {
    let state_dir = hook_state_dir(config);
    fs::create_dir_all(&state_dir)?;
    let slot_key = format!(
        "diary-checkpoint:{}",
        sanitize_session_id(&payload.session_id)
    );
    let Some(slot_path) = claim_pid_slot(&state_dir, &slot_key)? else {
        return Ok(CheckpointQueueStatus::InFlight);
    };

    let payload_path = checkpoint_payload_path(config, &payload.session_id);
    if payload_path.exists() {
        let _ = fs::remove_file(&payload_path);
    }
    let write_result = (|| -> Result<()> {
        let tmp_path = payload_path.with_extension("json.tmp");
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp_path)?;
            serde_json::to_writer_pretty(&mut file, payload)?;
            file.write_all(b"\n")?;
        }
        fs::rename(&tmp_path, &payload_path)?;
        Ok(())
    })();
    if let Err(err) = write_result {
        release_pid_slot(&slot_path);
        return Err(err);
    }

    if spawn_worker {
        if let Err(err) = spawn_checkpoint_worker(config, &payload_path, &slot_path) {
            let _ = fs::remove_file(&payload_path);
            release_pid_slot(&slot_path);
            return Err(err).context("failed to detach diary checkpoint worker");
        }
    }
    Ok(CheckpointQueueStatus::Queued { payload_path })
}

fn spawn_detached_mine(config: &MempalaceConfig, key: &str, args: &[String]) -> Result<bool> {
    if std::env::var("MEMPALACE_HOOK_NO_SPAWN").is_ok() {
        return Ok(false);
    }
    let state_dir = hook_state_dir(config);
    let Some(slot_path) = claim_pid_slot(&state_dir, key)? else {
        return Ok(false);
    };
    let exe = std::env::current_exe()?;
    let log_path = state_dir.join("hook.log");
    fs::create_dir_all(&state_dir)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let err_log = log.try_clone()?;
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err_log));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                unsafe { setsid() };
                Ok(())
            });
        }
    }
    match command.spawn() {
        Ok(child) => {
            if let Ok(mut file) = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&slot_path)
            {
                let _ = write!(file, "{} {}", child.id(), now_unix());
            }
            Ok(true)
        }
        Err(err) => {
            release_pid_slot(&slot_path);
            Err(err.into())
        }
    }
}

fn daemon_mine_submitted(
    source: &str,
    mode: &str,
    wing: Option<&str>,
    config: &MempalaceConfig,
) -> bool {
    if !policy_prefers_daemon(config) {
        return false;
    }
    let source_key = Path::new(source)
        .canonicalize()
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|_| source.to_string());
    let dedupe_key = if let Some(wing) = wing.filter(|value| !value.trim().is_empty()) {
        let key_parts = serde_json::to_string(&json!([source_key, mode, wing]))
            .unwrap_or_else(|_| "[]".to_string());
        format!("hook:mine:v2:{key_parts}")
    } else {
        format!("hook:mine:{mode}:{source_key}")
    };
    let mut payload = json!({
        "source": source_key,
        "mode": mode,
        "agent": "mempalace",
    });
    if let Some(wing) = wing.filter(|value| !value.trim().is_empty()) {
        payload["wing"] = json!(wing);
        if mode == "convos" {
            payload["keep_wing"] = json!(true);
        }
    }

    let Some((endpoint, token)) = live_daemon(config) else {
        return false;
    };
    match submit_daemon_job(&endpoint, &token, "mine", payload, Some(dedupe_key), 0) {
        Ok(job_id) => {
            tracing::info!("{mode} mine submitted to daemon: job {job_id}");
        }
        Err(err) => {
            // Daemon-accepted context is ambiguous after a transport failure;
            // never fall back to a direct mine or verbatim content can double.
            tracing::warn!("daemon {mode} mine submission failed: {err}");
        }
    }
    true
}

fn spawn_transcript_mine(
    transcript_path: &str,
    wing: &str,
    config: &MempalaceConfig,
) -> Result<bool> {
    let Some(path) = validate_transcript_path(transcript_path) else {
        return Ok(false);
    };
    if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) < 100 {
        return Ok(false);
    }
    let source = path.to_string_lossy().to_string();
    if daemon_mine_submitted(&source, "convos", Some(wing), config) {
        return Ok(true);
    }
    let key = format!("mine:{}:convos:{}", path.display(), wing);
    let args = vec![
        "mine".to_string(),
        source,
        "--mode".to_string(),
        "convos".to_string(),
        "--wing".to_string(),
        wing.to_string(),
    ];
    spawn_detached_mine(config, &key, &args)
}

fn spawn_project_mine(config: &MempalaceConfig) -> Result<bool> {
    let Ok(dir) = std::env::var("MEMPAL_DIR") else {
        return Ok(false);
    };
    if dir.trim().is_empty() || !Path::new(&dir).is_dir() {
        return Ok(false);
    }
    if daemon_mine_submitted(&dir, "projects", None, config) {
        return Ok(true);
    }
    let key = format!("mine:{}:projects", dir);
    let args = vec![
        "mine".to_string(),
        dir,
        "--mode".to_string(),
        "projects".to_string(),
    ];
    spawn_detached_mine(config, &key, &args)
}

fn run_project_mine_sync(config: &MempalaceConfig) -> Result<bool> {
    if std::env::var("MEMPALACE_HOOK_NO_SPAWN").is_ok() {
        return Ok(false);
    }
    let Ok(dir) = std::env::var("MEMPAL_DIR") else {
        return Ok(false);
    };
    if dir.trim().is_empty() || !Path::new(&dir).is_dir() {
        return Ok(false);
    }
    if daemon_mine_submitted(&dir, "projects", None, config) {
        return Ok(true);
    }
    let key = format!("mine:{}:projects", dir);
    let state_dir = hook_state_dir(config);
    let Some(slot) = claim_pid_slot(&state_dir, &key)? else {
        return Ok(false);
    };
    let config_clone = config.clone();
    let joined = std::thread::spawn(move || -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(mine_project_target(&dir, &config_clone))
    })
    .join();
    release_pid_slot(&slot);
    joined.map_err(|_| anyhow!("synchronous project mine thread panicked"))??;
    Ok(true)
}

fn compressed_entry(messages: &[String], session_id: &str) -> String {
    let topics = messages
        .iter()
        .rev()
        .take(10)
        .map(|m| m.chars().take(80).collect::<String>())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "CHECKPOINT:{}|session:{}|msgs:{}|recent:{}",
        chrono::Utc::now().format("%Y-%m-%d"),
        session_id,
        messages.len(),
        topics
    )
}

fn last_save_path(config: &MempalaceConfig, session_id: &str) -> PathBuf {
    hook_state_dir(config).join(format!("{}_last_save", sanitize_session_id(session_id)))
}

fn read_last_save(config: &MempalaceConfig, session_id: &str) -> usize {
    fs::read_to_string(last_save_path(config, session_id))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn checkpoint_slot_in_use(config: &MempalaceConfig, session_id: &str) -> bool {
    let key = format!("diary-checkpoint:{}", sanitize_session_id(session_id));
    let path = pid_slot_path(&hook_state_dir(config), &key);
    let Ok(record) = fs::read_to_string(path) else {
        return false;
    };
    let mut parts = record.split_whitespace();
    let pid = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    let started = parts
        .next()
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(0);
    pid != 0 && pid_alive(pid) && !pid_slot_timed_out(started)
}

fn daemon_state_dir(config: &MempalaceConfig) -> PathBuf {
    let raw_palace_path = config.resolved_palace_path();
    let palace_path = std::path::absolute(&raw_palace_path).unwrap_or(raw_palace_path);
    crate::daemon::Daemon::new(crate::daemon::DaemonConfig::new(
        &palace_path,
        &config.config_dir,
    ))
    .state_dir()
    .to_path_buf()
}

fn daemon_endpoint_and_token(
    config: &MempalaceConfig,
) -> Option<(crate::daemon::DaemonEndpoint, String)> {
    let state_dir = daemon_state_dir(config);
    let endpoint = crate::daemon::read_daemon_endpoint(&state_dir).ok()?;
    let token = crate::daemon::read_daemon_token(&state_dir).ok()?;
    Some((endpoint, token))
}

fn local_http_request(
    endpoint: &crate::daemon::DaemonEndpoint,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<(u16, String)> {
    let addr: SocketAddr = format!("{}:{}", endpoint.host, endpoint.port)
        .parse()
        .context("invalid daemon endpoint address")?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let body_text = body
        .map(serde_json::to_string)
        .transpose()?
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.0\r\nHost: {}:{}\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        endpoint.host,
        endpoint.port,
        body_text.len(),
        body_text
    );
    stream.write_all(request.as_bytes())?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    let response = String::from_utf8_lossy(&response);
    let mut head_lines = response.lines();
    let status = head_lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

fn live_daemon(config: &MempalaceConfig) -> Option<(crate::daemon::DaemonEndpoint, String)> {
    let (endpoint, token) = daemon_endpoint_and_token(config)?;
    let (status, _) = local_http_request(
        &endpoint,
        "GET",
        "/health",
        &token,
        None,
        Duration::from_millis(120),
    )
    .ok()?;
    (status == 200).then_some((endpoint, token))
}

fn daemon_available(config: &MempalaceConfig) -> bool {
    // Probe the authenticated localhost HTTP queue. This deliberately never
    // starts the daemon, matching upstream's hook-time routing rule.
    live_daemon(config).is_some()
}

fn submit_daemon_job(
    endpoint: &crate::daemon::DaemonEndpoint,
    token: &str,
    kind: &str,
    payload: Value,
    dedupe_key: Option<String>,
    priority: i64,
) -> Result<String> {
    let request = json!({
        "kind": kind,
        "payload": payload,
        "dedupe_key": dedupe_key,
        "priority": priority,
    });
    let (status, body) = local_http_request(
        endpoint,
        "POST",
        "/jobs",
        token,
        Some(&request),
        Duration::from_millis(180),
    )?;
    let parsed: Value = serde_json::from_str(&body)
        .with_context(|| format!("daemon returned HTTP {status} with a non-JSON job response"))?;
    if !(200..300).contains(&status) {
        let message = parsed["error"].as_str().unwrap_or("job rejected");
        return Err(anyhow!("daemon returned HTTP {status}: {message}"));
    }
    parsed["job"]["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("daemon job response omitted job.id"))
}

fn submit_daemon_checkpoint(
    payload: &DiaryCheckpointPayload,
    config: &MempalaceConfig,
) -> Result<String> {
    let Some((endpoint, token)) = live_daemon(config) else {
        return Err(anyhow!("daemon unavailable"));
    };
    let dedupe_key = format!(
        "hook:diary:v1:{}",
        digest_key(&format!("{}:{}", payload.session_id, payload.entry))
    );
    submit_daemon_job(
        &endpoint,
        &token,
        "diary_write",
        json!({
            "agent_name": payload.agent_name,
            "entry": payload.entry,
            "topic": payload.topic,
            "wing": payload.wing,
        }),
        Some(dedupe_key),
        10,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckpointDispatch {
    Queued,
    InFlight,
    SubmitFailed,
}

fn dispatch_checkpoint_payload(
    mut payload: DiaryCheckpointPayload,
    config: &MempalaceConfig,
) -> Result<CheckpointDispatch> {
    if policy_prefers_daemon(config) {
        if checkpoint_slot_in_use(config, &payload.session_id) {
            return Ok(CheckpointDispatch::InFlight);
        }
        match submit_daemon_checkpoint(&payload, config) {
            Ok(job_id) => {
                payload.daemon_job_id = Some(job_id);
            }
            Err(err) => {
                // After a live-daemon routing decision an ambiguous submit failure
                // must not fall back to a direct write: the daemon may already
                // have accepted the job, and retrying inline would duplicate it.
                tracing::warn!("daemon diary checkpoint submission failed: {err}");
                return Ok(CheckpointDispatch::SubmitFailed);
            }
        }
    }

    match queue_diary_checkpoint(&payload, config, true)? {
        CheckpointQueueStatus::Queued { .. } => Ok(CheckpointDispatch::Queued),
        CheckpointQueueStatus::InFlight => Ok(CheckpointDispatch::InFlight),
    }
}

fn routing_blocked_output(config: &MempalaceConfig) -> Option<Value> {
    let daemon_available = if config.write_routing_policy == WriteRoutingPolicy::Direct {
        false
    } else {
        daemon_available(config)
    };
    let decision = choose_write_route(config.write_routing_policy, daemon_available, false);
    if decision.target != WriteRoutingTarget::Blocked {
        return None;
    }
    Some(json!({
        "systemMessage": format!(
            "MemPalace write routing blocked this hook write: {}. Start the mempalace daemon or choose a direct/prefer write-routing policy.",
            decision.reason
        )
    }))
}

fn policy_prefers_daemon(config: &MempalaceConfig) -> bool {
    if config.write_routing_policy == WriteRoutingPolicy::Direct {
        return false;
    }
    daemon_available(config)
}

fn auto_save_enabled(config: &MempalaceConfig) -> bool {
    config.hooks_auto_save
}

fn palace_or_config_exists(config: &MempalaceConfig) -> bool {
    config.palace_dir().is_dir() || config.config_dir.is_dir()
}

fn diary_agent_for_harness(harness: &str) -> String {
    match harness {
        "claude-code" => "claude".to_string(),
        other => other.to_string(),
    }
}

fn hook_settings(config: &MempalaceConfig) -> (bool, bool) {
    HooksCli::new(config.config_dir.clone())
        .load_settings()
        .map(|s| (s.silent_save, s.desktop_toast))
        .unwrap_or((true, false))
}

/// Handle one hook payload and return the harness JSON response. This is the
/// fast path; embedding/mining is never performed inline in silent mode.
pub fn handle_hook_input(
    hook_name: &str,
    harness: &str,
    data: &Value,
    config: &MempalaceConfig,
) -> Result<Value> {
    if !palace_or_config_exists(config) {
        return Ok(json!({}));
    }
    let harness = crate::hooks_cli::normalize_harness(harness)?;
    match hook_name {
        "stop" => handle_stop(harness, data, config),
        "precompact" => handle_precompact(harness, data, config),
        "session-end" => handle_session_end(harness, data, config),
        "session-start" => Ok(json!({})),
        _ => Err(anyhow!("unknown hook: {hook_name}")),
    }
}

fn parsed_ids(data: &Value, harness: &str) -> Result<(String, bool, String)> {
    let input = crate::hooks_cli::parse_harness_input(data, harness)?;
    Ok((
        input.session_id,
        input.stop_hook_active,
        input.transcript_path,
    ))
}

fn handle_stop(harness: &str, data: &Value, config: &MempalaceConfig) -> Result<Value> {
    if !auto_save_enabled(config) {
        return Ok(json!({}));
    }
    if let Some(blocked) = routing_blocked_output(config) {
        return Ok(blocked);
    }
    let (session_id, stop_active, transcript_path) = parsed_ids(data, harness)?;
    let (silent, _toast) = hook_settings(config);
    if stop_active && !silent {
        return Ok(json!({}));
    }

    let exchange_count = count_human_messages_with_config(&transcript_path, config);
    let last_save = read_last_save(config, &session_id);
    if exchange_count == 0 || exchange_count.saturating_sub(last_save) < SAVE_INTERVAL {
        return Ok(json!({}));
    }

    let wing = project_wing(&transcript_path);
    if !silent {
        fs::create_dir_all(hook_state_dir(config))?;
        let _ = fs::write(
            last_save_path(config, &session_id),
            exchange_count.to_string(),
        );
        if !transcript_path.is_empty() {
            let _ = spawn_transcript_mine(&transcript_path, &wing, config);
        }
        let _ = spawn_project_mine(config);
        return Ok(json!({
            "decision": "block",
            "reason": format!("MemPalace auto-save checkpoint. Use mempalace_diary_write (session summary) and mempalace_add_drawer (quotes, decisions, code) to save session content. Do NOT use native auto-memory files. Write diary entry to wing={wing}.")
        }));
    }

    let messages = extract_recent_messages(&transcript_path, RECENT_MESSAGE_COUNT);
    if messages.is_empty() {
        return Ok(json!({}));
    }
    let payload = DiaryCheckpointPayload {
        agent_name: diary_agent_for_harness(harness),
        entry: compressed_entry(&messages, &session_id),
        topic: "checkpoint".to_string(),
        wing,
        messages_folded: messages.len(),
        session_id,
        exchange_count,
        ack_ts: chrono::Utc::now().to_rfc3339(),
        ingest_transcript: transcript_path,
        daemon_job_id: None,
    };

    let messages_folded = payload.messages_folded;
    match dispatch_checkpoint_payload(payload, config)? {
        CheckpointDispatch::Queued => Ok(json!({
            "systemMessage": format!("✦ checkpoint queued — {} messages being woven into the palace", messages_folded)
        })),
        CheckpointDispatch::InFlight | CheckpointDispatch::SubmitFailed => Ok(json!({})),
    }
}

fn handle_precompact(harness: &str, data: &Value, config: &MempalaceConfig) -> Result<Value> {
    if !auto_save_enabled(config) {
        return Ok(json!({}));
    }
    if let Some(blocked) = routing_blocked_output(config) {
        return Ok(blocked);
    }
    let (_session_id, _active, transcript_path) = parsed_ids(data, harness)?;
    if !transcript_path.is_empty() {
        let wing = project_wing(&transcript_path);
        let _ = spawn_transcript_mine(&transcript_path, &wing, config);
    }
    let _ = run_project_mine_sync(config);
    Ok(json!({}))
}

fn handle_session_end(harness: &str, data: &Value, config: &MempalaceConfig) -> Result<Value> {
    if !auto_save_enabled(config) {
        return Ok(json!({}));
    }
    if let Some(blocked) = routing_blocked_output(config) {
        return Ok(blocked);
    }
    let (session_id, _active, transcript_path) = parsed_ids(data, harness)?;
    let messages = extract_recent_messages(&transcript_path, RECENT_MESSAGE_COUNT);
    if !messages.is_empty() {
        let payload = DiaryCheckpointPayload {
            agent_name: diary_agent_for_harness(harness),
            entry: compressed_entry(&messages, &session_id),
            topic: "checkpoint".to_string(),
            wing: project_wing(&transcript_path),
            messages_folded: messages.len(),
            session_id: session_id.clone(),
            exchange_count: count_human_messages_with_config(&transcript_path, config),
            ack_ts: chrono::Utc::now().to_rfc3339(),
            ingest_transcript: transcript_path.clone(),
            daemon_job_id: None,
        };
        let _ = dispatch_checkpoint_payload(payload, config)?;
    } else {
        if !transcript_path.is_empty() {
            let wing = project_wing(&transcript_path);
            let _ = spawn_transcript_mine(&transcript_path, &wing, config);
        }
        let _ = spawn_project_mine(config);
    }
    let _ = fs::remove_file(last_save_path(config, &session_id));
    clear_transcript_cursor(&transcript_path, config);
    Ok(json!({}))
}

fn storage_for_mining(config: &MempalaceConfig) -> Result<crate::storage::Storage> {
    let storage_path = config.palace_db_path();
    if let Some(parent) = storage_path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(crate::storage::Storage::new(
        storage_path.to_str().unwrap_or("palace.db"),
    )?)
}

async fn ingest_transcript(
    transcript_path: &str,
    wing: &str,
    config: &MempalaceConfig,
) -> Result<()> {
    let Some(path) = validate_transcript_path(transcript_path) else {
        return Ok(());
    };
    if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) < 100 {
        return Ok(());
    }
    let source = path.to_string_lossy().to_string();
    if daemon_mine_submitted(&source, "convos", Some(wing), config) {
        return Ok(());
    }
    let key = format!("mine:{}:convos:{}", path.display(), wing);
    let state_dir = hook_state_dir(config);
    let Some(slot) = claim_pid_slot(&state_dir, &key)? else {
        return Ok(());
    };
    let result = async {
        let _lock = acquire_palace_lock(config)?;
        let storage = storage_for_mining(config)?;
        crate::convo_miner::mine_convos(
            path.to_str()
                .ok_or_else(|| anyhow!("non-UTF8 transcript path"))?,
            &storage,
            config,
            Some(wing),
        )
        .await
    }
    .await;
    release_pid_slot(&slot);
    result
}

async fn auto_ingest_project(config: &MempalaceConfig) -> Result<()> {
    let Ok(dir) = std::env::var("MEMPAL_DIR") else {
        return Ok(());
    };
    if dir.trim().is_empty() || !Path::new(&dir).is_dir() {
        return Ok(());
    }
    if daemon_mine_submitted(&dir, "projects", None, config) {
        return Ok(());
    }
    let key = format!("mine:{}:projects", dir);
    let state_dir = hook_state_dir(config);
    let Some(slot) = claim_pid_slot(&state_dir, &key)? else {
        return Ok(());
    };
    let result = mine_project_target(&dir, config).await;
    release_pid_slot(&slot);
    result
}

async fn mine_project_target(dir: &str, config: &MempalaceConfig) -> Result<()> {
    let _lock = acquire_palace_lock(config)?;
    let storage = storage_for_mining(config)?;
    crate::miner::mine_project(dir, &storage, config, crate::miner::MineOptions::default()).await
}

async fn daemon_checkpoint_succeeded(job_id: &str, config: &MempalaceConfig) -> Result<bool> {
    let Some((endpoint, token)) = daemon_endpoint_and_token(config) else {
        return Err(anyhow!(
            "daemon endpoint unavailable while waiting for checkpoint"
        ));
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    let url = format!("http://{}:{}/jobs/{}", endpoint.host, endpoint.port, job_id);
    for _ in 0..240 {
        let response = client.get(&url).bearer_auth(&token).send().await;
        let Ok(response) = response else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !response.status().is_success() {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }
        let body: Value = response.json().await.unwrap_or_else(|_| json!({}));
        let job = &body["job"];
        match job["state"].as_str().unwrap_or_default() {
            "succeeded" => {
                return Ok(job["result"]["success"].as_bool().unwrap_or(false));
            }
            "failed" | "cancelled" => return Ok(false),
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(false)
}

/// Detached worker entry. It files the compressed checkpoint first, updates
/// upstream's acknowledgement/marker files, and only then starts the deferred
/// transcript and project mines.
pub async fn process_diary_checkpoint_file(
    payload_path: &Path,
    config: &MempalaceConfig,
) -> Result<bool> {
    let payload_text = fs::read_to_string(payload_path).context("checkpoint payload unreadable")?;
    let payload: DiaryCheckpointPayload = serde_json::from_str(&payload_text)?;
    let slot_key = format!(
        "diary-checkpoint:{}",
        sanitize_session_id(&payload.session_id)
    );
    let slot_path = pid_slot_path(&hook_state_dir(config), &slot_key);

    let mut filed = false;
    if let Some(job_id) = payload.daemon_job_id.as_deref() {
        filed = daemon_checkpoint_succeeded(job_id, config)
            .await
            .unwrap_or(false);
        if filed {
            tracing::info!("daemon diary checkpoint saved: job {job_id}");
        }
    } else {
        let write_result = async {
            let _lock = acquire_palace_lock(config)?;
            crate::diary::write_palace_diary(
                config,
                &payload.agent_name,
                &payload.entry,
                &payload.topic,
                Some(&payload.wing),
            )
        }
        .await;
        if let Ok(write) = write_result {
            filed = true;
            tracing::info!("diary checkpoint saved: {}", write.entry_id);
        }
    }

    if filed {
        let state_dir = hook_state_dir(config);
        let _ = fs::create_dir_all(&state_dir);
        let _ = fs::write(
            state_dir.join("last_checkpoint"),
            serde_json::to_string(&json!({"msgs": payload.messages_folded, "ts": payload.ack_ts}))?,
        );
        let _ = fs::write(
            last_save_path(config, &payload.session_id),
            payload.exchange_count.to_string(),
        );
    }

    let _ = fs::remove_file(payload_path);
    release_pid_slot(&slot_path);

    if filed {
        if !payload.ingest_transcript.is_empty() {
            if let Err(e) =
                ingest_transcript(&payload.ingest_transcript, &payload.wing, config).await
            {
                tracing::warn!("transcript ingest failed: {e}");
            }
        }
        if let Err(e) = auto_ingest_project(config).await {
            tracing::warn!("project auto-ingest failed: {e}");
        }
    }
    Ok(filed)
}

/// Synchronous entry used by the CLI `hook run` subcommand.
pub fn run_hook_from_stdin(
    hook_name: &str,
    harness: &str,
    config: &MempalaceConfig,
) -> Result<Value> {
    let mut input = String::new();
    use std::io::Read;
    std::io::stdin().read_to_string(&mut input)?;
    let data = serde_json::from_str::<Value>(&input).unwrap_or_else(|_| json!({}));
    handle_hook_input(hook_name, harness, &data, config)
}

/// Test/acceptance helper: run the fast path and report its wall-clock cost.
pub fn timed_handle_hook_input(
    hook_name: &str,
    harness: &str,
    data: &Value,
    config: &MempalaceConfig,
) -> Result<(Value, Duration)> {
    let start = Instant::now();
    let output = handle_hook_input(hook_name, harness, data, config)?;
    Ok((output, start.elapsed()))
}
