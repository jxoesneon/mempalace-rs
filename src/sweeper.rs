//! Message-granular transcript sweeper.
//!
//! Port of upstream `mempalace/sweeper.py`. The sweeper is deliberately
//! cursor-plus-deterministic-id based: a crash or partial transcript rewrite
//! can be retried without duplicating drawers, and messages sharing the cursor
//! timestamp are not lost.

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::MempalaceConfig;
use crate::vector_storage::VectorStorage;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepMessage {
    pub session_id: String,
    pub uuid: String,
    pub timestamp: String,
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SweepReport {
    pub drawers_added: usize,
    pub drawers_already_present: usize,
    pub drawers_upserted: usize,
    pub drawers_skipped: usize,
    pub cursor_by_session: HashMap<String, Option<String>>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SweepDirectoryReport {
    pub files_attempted: usize,
    pub files_succeeded: usize,
    pub drawers_added: usize,
    pub drawers_already_present: usize,
    pub drawers_upserted: usize,
    pub drawers_skipped: usize,
    pub per_file: Vec<serde_json::Value>,
    pub failures: Vec<serde_json::Value>,
}

pub fn flatten_content(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    if let Some(blocks) = content.as_array() {
        let mut parts = Vec::new();
        for block in blocks {
            let Some(obj) = block.as_object() else {
                continue;
            };
            let block_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            match block_type {
                "text" => {
                    if let Some(text) = obj.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
                "tool_use" => {
                    let name = obj.get("name").and_then(Value::as_str).unwrap_or("?");
                    let input = obj
                        .get("input")
                        .map(|v| serde_json::to_string(v).unwrap_or_default())
                        .unwrap_or_else(|| "{}".to_string());
                    parts.push(format!("[tool_use: {name} input={input}]"));
                }
                "tool_result" => {
                    let content = obj
                        .get("content")
                        .map(|v| serde_json::to_string(v).unwrap_or_default())
                        .unwrap_or_default();
                    parts.push(format!("[tool_result: {content}]"));
                }
                other => {
                    let encoded = serde_json::to_string(block).unwrap_or_default();
                    parts.push(format!("[{other}: {encoded}]"));
                }
            }
        }
        return parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    }
    content.to_string()
}

/// Parse user/assistant records from a Claude Code JSONL transcript.
/// Malformed and non-message rows are ignored, as upstream does.
pub fn parse_claude_jsonl(path: &Path) -> Result<Vec<SweepMessage>> {
    let meta = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        return Err(anyhow!("Refusing non-regular file: {}", path.display()));
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let record_type = record.get("type").and_then(Value::as_str).unwrap_or("");
        if record_type != "user" && record_type != "assistant" {
            continue;
        }
        let Some(message) = record.get("message").and_then(Value::as_object) else {
            continue;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let timestamp = record
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let uuid = record
            .get("uuid")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let session_id = record
            .get("sessionId")
            .or_else(|| record.get("session_id"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let content_value = message.get("content").cloned().unwrap_or(Value::Null);
        let content = flatten_content(&content_value);
        if timestamp.is_empty()
            || uuid.is_empty()
            || session_id.is_empty()
            || content.trim().is_empty()
        {
            continue;
        }
        out.push(SweepMessage {
            session_id: session_id.to_string(),
            uuid: uuid.to_string(),
            timestamp: timestamp.to_string(),
            role: role.to_string(),
            content,
        });
    }
    Ok(out)
}

pub fn drawer_key_for_message(session_id: &str, message_uuid: &str) -> String {
    format!("sweep_{session_id}_{message_uuid}")
}

pub fn ensure_sweeper_schema(storage: &VectorStorage) -> Result<()> {
    storage.db.execute_batch(
        "CREATE TABLE IF NOT EXISTS sweeper_messages (
            drawer_key TEXT PRIMARY KEY,
            memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
            session_id TEXT NOT NULL,
            message_uuid TEXT NOT NULL,
            timestamp TEXT NOT NULL,
            source_file TEXT,
            ingest_mode TEXT NOT NULL DEFAULT 'sweep'
        );
        CREATE INDEX IF NOT EXISTS idx_sweeper_session ON sweeper_messages(session_id, timestamp);",
    )?;
    Ok(())
}

fn cursor_for_session(storage: &VectorStorage, session_id: &str) -> Result<Option<String>> {
    Ok(storage
        .db
        .query_row(
            "SELECT MAX(timestamp) FROM sweeper_messages WHERE session_id = ?1",
            params![session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

fn existing_sweeper_key(storage: &VectorStorage, drawer_key: &str) -> Result<Option<i64>> {
    Ok(storage
        .db
        .query_row(
            "SELECT memory_id FROM sweeper_messages WHERE drawer_key = ?1",
            params![drawer_key],
            |row| row.get(0),
        )
        .optional()?)
}

/// Sweep one transcript file. `source_label` is the stable project/source name
/// stored on every drawer; when omitted the transcript path is used.
pub fn sweep_file(
    jsonl_path: &Path,
    config: &MempalaceConfig,
    source_label: Option<&str>,
) -> Result<SweepReport> {
    let mut storage = VectorStorage::open_for_config(config)?;
    ensure_sweeper_schema(&storage)?;
    let source = source_label
        .map(str::to_string)
        .unwrap_or_else(|| jsonl_path.to_string_lossy().to_string());
    let parsed_records = parse_claude_jsonl(jsonl_path)?;
    // Rewritten transcripts can contain one message UUID more than once. Keep
    // the final occurrence, matching upstream batch dedup semantics.
    let mut last_position: HashMap<(String, String), usize> = HashMap::new();
    for (idx, record) in parsed_records.iter().enumerate() {
        last_position.insert((record.session_id.clone(), record.uuid.clone()), idx);
    }
    let mut positions = last_position.into_values().collect::<Vec<_>>();
    positions.sort_unstable();
    let records = positions
        .into_iter()
        .map(|idx| parsed_records[idx].clone())
        .collect::<Vec<_>>();
    let mut cursors: HashMap<String, Option<String>> = HashMap::new();
    let mut report = SweepReport::default();

    for record in records {
        let sid = record.session_id.clone();
        if !cursors.contains_key(&sid) {
            cursors.insert(sid.clone(), cursor_for_session(&storage, &sid)?);
        }
        let cursor = cursors.get(&sid).cloned().flatten();
        if cursor
            .as_ref()
            .map(|cursor| record.timestamp.as_str() < cursor.as_str())
            .unwrap_or(false)
        {
            report.drawers_skipped += 1;
            continue;
        }

        let drawer_key = drawer_key_for_message(&sid, &record.uuid);
        let document = format!("{}: {}", record.role.to_uppercase(), record.content);
        let room = format!("session:{sid}");
        let already = existing_sweeper_key(&storage, &drawer_key)?.is_some();
        if already {
            report.drawers_already_present += 1;
        } else {
            let id = storage.add_memory(&document, "sweep", &room, Some(&source), None)?;
            storage.db.execute(
                "INSERT OR REPLACE INTO sweeper_messages (drawer_key, memory_id, session_id, message_uuid, timestamp, source_file, ingest_mode)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'sweep')",
                params![drawer_key, id, sid, record.uuid, record.timestamp, source],
            )?;
            report.drawers_added += 1;
        }
    }

    report.drawers_upserted = report.drawers_added + report.drawers_already_present;
    report.cursor_by_session = cursors;
    storage.save_index_for_config(config)?;
    Ok(report)
}

fn jsonl_files_recursive(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if !root.exists() {
        return Err(anyhow!("directory does not exist: {}", root.display()));
    }
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_file()
            && entry
                .path()
                .extension()
                .and_then(|s| s.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false)
        {
            files.push(entry.path().to_path_buf());
        }
    }
    files.sort();
    Ok(files)
}

pub fn sweep_directory(dir_path: &Path, config: &MempalaceConfig) -> Result<SweepDirectoryReport> {
    let files = jsonl_files_recursive(dir_path)?;
    let mut report = SweepDirectoryReport {
        files_attempted: files.len(),
        ..SweepDirectoryReport::default()
    };
    for file in files {
        match sweep_file(&file, config, None) {
            Ok(one) => {
                report.files_succeeded += 1;
                report.drawers_added += one.drawers_added;
                report.drawers_already_present += one.drawers_already_present;
                report.drawers_upserted += one.drawers_upserted;
                report.drawers_skipped += one.drawers_skipped;
                report.per_file.push(serde_json::json!({
                    "file": file.to_string_lossy(),
                    "added": one.drawers_added,
                    "already_present": one.drawers_already_present,
                    "skipped": one.drawers_skipped,
                }));
            }
            Err(e) => {
                eprintln!("sweep: {}: {e}", file.display());
                report.failures.push(serde_json::json!({
                    "file": file.to_string_lossy(),
                    "error": e.to_string(),
                }));
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_claude_jsonl_and_flattens_blocks() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","uuid":"u1","sessionId":"s1","timestamp":"2025-01-01T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n",
                r#"{"type":"assistant","uuid":"u2","sessionId":"s1","timestamp":"2025-01-01T00:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"answer"},{"type":"tool_use","name":"Bash","input":{"cmd":"ls"}}]}}"#,
                "\nnot json\n"
            ),
        )
        .unwrap();
        let rows = parse_claude_jsonl(&path).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].content, "hello");
        assert!(rows[1].content.contains("answer"));
        assert!(rows[1].content.contains("[tool_use: Bash"));
        assert_eq!(drawer_key_for_message("s1", "u1"), "sweep_s1_u1");
        let flat = flatten_content(&json!("plain"));
        assert_eq!(flat, "plain");
    }
}
