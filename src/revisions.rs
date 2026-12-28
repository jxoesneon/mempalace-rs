//! Drawer revision history persisted as JSON Lines beside the palace database.
//!
//! Forward port of upstream `mempalace.revisions`: append the previous drawer
//! content before overwrite, then purge history when the owning drawer is
//! deleted. Rust drawers are numeric ids, while upstream rows commonly use
//! string ids; both are preserved verbatim in `drawer_id`.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Digest;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DrawerRevision {
    pub revision_id: String,
    pub drawer_id: String,
    pub content: String,
    #[serde(default)]
    pub metadata: Value,
    pub recorded_at: String,
}

pub fn revisions_path(palace_dir: &Path) -> PathBuf {
    palace_dir.join("drawer_revisions.jsonl")
}

fn utc_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn new_revision_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!(
        "{:x}",
        sha2::Sha256::digest(format!("{}:{}:{}", utc_now(), std::process::id(), nanos).as_bytes())
    )[..16]
        .to_string()
}

fn normalize_metadata(metadata: Option<Value>) -> Value {
    match metadata {
        Some(Value::Object(obj)) => Value::Object(obj),
        Some(other) => json!({ "upstream_metadata": other }),
        None => json!({}),
    }
}

/// Append one revision row. Returning an error here must abort the overwrite;
/// update/re-mine callers intentionally do not treat history as best-effort.
pub fn append_drawer_revision(
    palace_dir: &Path,
    drawer_id: impl ToString,
    content: &str,
    metadata: Option<Value>,
) -> Result<DrawerRevision> {
    fs::create_dir_all(palace_dir)
        .with_context(|| format!("creating palace directory {}", palace_dir.display()))?;
    let revision = DrawerRevision {
        revision_id: new_revision_id(),
        drawer_id: drawer_id.to_string(),
        content: content.to_string(),
        metadata: normalize_metadata(metadata),
        recorded_at: utc_now(),
    };
    let path = revisions_path(palace_dir);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    writeln!(file, "{}", serde_json::to_string(&revision)?)
        .with_context(|| format!("appending revision to {}", path.display()))?;
    Ok(revision)
}

fn read_revisions(path: &Path) -> Result<Vec<DrawerRevision>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
    };
    let mut rows = Vec::new();
    for (line_no, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        rows.push(serde_json::from_str(&line).map_err(|e| {
            anyhow!(
                "invalid drawer revision JSON at {}:{}: {e}",
                path.display(),
                line_no + 1
            )
        })?);
    }
    Ok(rows)
}

pub fn is_remine_revision(row: &DrawerRevision) -> bool {
    row.metadata
        .get("revision_reason")
        .and_then(Value::as_str)
        .map(|reason| matches!(reason, "remine_overwrite" | "remine_prune"))
        .unwrap_or(false)
}

fn write_revisions(path: &Path, rows: &[DrawerRevision]) -> Result<()> {
    if rows.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for row in rows {
        text.push_str(&serde_json::to_string(row)?);
        text.push('\n');
    }
    fs::write(path, text)?;
    Ok(())
}

/// Remove rows for deleted drawers. Re-mine-owned revisions are purged by
/// their source file instead of by the replacement drawer id, matching
/// upstream `purge_drawer_revisions` ownership semantics.
pub fn purge_drawer_revisions(
    palace_dir: &Path,
    drawer_ids: &[String],
    source_file: Option<&str>,
) -> Result<usize> {
    let path = revisions_path(palace_dir);
    let rows = read_revisions(&path)?;
    if rows.is_empty() {
        return Ok(0);
    }
    let ids: std::collections::HashSet<&str> = drawer_ids.iter().map(String::as_str).collect();
    let kept: Vec<_> = rows
        .iter()
        .filter(|row| {
            let by_id = ids.contains(row.drawer_id.as_str()) && !is_remine_revision(row);
            let by_source = source_file.is_some()
                && row.metadata.get("source_file").and_then(Value::as_str) == source_file;
            !by_id && !by_source
        })
        .cloned()
        .collect();
    let removed = rows.len().saturating_sub(kept.len());
    if removed > 0 {
        write_revisions(&path, &kept)?;
    }
    Ok(removed)
}

pub fn list_drawer_revisions(palace_dir: &Path, drawer_id: &str) -> Result<Vec<DrawerRevision>> {
    Ok(read_revisions(&revisions_path(palace_dir))?
        .into_iter()
        .filter(|row| row.drawer_id == drawer_id)
        .collect())
}

/// Snapshot every current drawer row for a source file before a producer
/// re-mines that source. Returns the number of rows preserved.
pub fn record_source_file_revisions(
    conn: &rusqlite::Connection,
    palace_dir: &Path,
    source_file: &str,
    reason: &str,
) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT id, text_content, wing, room, valid_from, valid_to FROM memories WHERE source_file = ?1 ORDER BY id",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![source_file], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut count = 0usize;
    for (id, content, wing, room, valid_from, valid_to) in rows {
        append_drawer_revision(
            palace_dir,
            id.to_string(),
            &content,
            Some(json!({
                "wing": wing,
                "room": room,
                "source_file": source_file,
                "valid_from": valid_from,
                "valid_to": valid_to,
                "revision_reason": reason,
            })),
        )?;
        count += 1;
    }
    Ok(count)
}
