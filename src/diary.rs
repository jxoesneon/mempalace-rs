use anyhow::Result;
use chrono::Utc;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Result as SqlResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DiaryEntry {
    pub id: i64,
    pub agent: String,
    pub content: String,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wing: Option<String>,
}

pub struct Diary {
    conn: Connection,
}

impl Diary {
    pub fn new<P: AsRef<Path>>(db_path: P) -> Result<Self> {
        let path = db_path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        let diary = Diary { conn };
        diary.init_db()?;
        Ok(diary)
    }

    pub fn new_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let diary = Diary { conn };
        diary.init_db()?;
        Ok(diary)
    }

    fn init_db(&self) -> SqlResult<()> {
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS diary_entries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                agent TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )",
            [],
        )?;

        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_diary_agent ON diary_entries(agent)",
            [],
        )?;

        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_diary_timestamp ON diary_entries(timestamp DESC)",
            [],
        )?;

        Ok(())
    }

    pub fn write_entry(&self, agent: &str, content: &str) -> Result<i64> {
        let timestamp = Utc::now().to_rfc3339();

        self.conn.execute(
            "INSERT INTO diary_entries (agent, content, timestamp) VALUES (?1, ?2, ?3)",
            params![agent, content, timestamp],
        )?;

        let id = self.conn.last_insert_rowid();
        Ok(id)
    }

    pub fn read_entries(&self, agent: &str, last_n: usize) -> Result<Vec<DiaryEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, agent, content, timestamp FROM diary_entries 
             WHERE agent = ?1 
             ORDER BY timestamp DESC 
             LIMIT ?2",
        )?;

        let rows = stmt.query_map(params![agent, last_n as i64], |row| {
            Ok(DiaryEntry {
                id: row.get(0)?,
                agent: row.get(1)?,
                content: row.get(2)?,
                timestamp: row.get(3)?,
                topic: None,
                wing: None,
            })
        })?;

        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }

        entries.reverse();
        Ok(entries)
    }

    pub fn read_all_entries(&self, agent: &str) -> Result<Vec<DiaryEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, agent, content, timestamp FROM diary_entries 
             WHERE agent = ?1 
             ORDER BY timestamp DESC",
        )?;

        let rows = stmt.query_map(params![agent], |row| {
            Ok(DiaryEntry {
                id: row.get(0)?,
                agent: row.get(1)?,
                content: row.get(2)?,
                timestamp: row.get(3)?,
                topic: None,
                wing: None,
            })
        })?;

        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }

        entries.reverse();
        Ok(entries)
    }

    pub fn delete_entry(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM diary_entries WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn get_stats(&self) -> Result<(i64, i64)> {
        let total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM diary_entries", [], |row| row.get(0))?;

        let agents: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT agent) FROM diary_entries",
            [],
            |row| row.get(0),
        )?;

        Ok((total, agents))
    }
}

/// Resolves the compatibility diary SQLite path from `config` and ensures its parent exists.
pub fn get_diary_path_for_config(config: &crate::config::MempalaceConfig) -> PathBuf {
    let path = config.diary_db_path();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    path
}

fn ensure_legacy_schema(config: &crate::config::MempalaceConfig) -> Result<()> {
    let path = get_diary_path_for_config(config);
    let _ = Diary::new(path)?;
    Ok(())
}

/// Writes through the compatibility API. The searchable palace is primary; an
/// empty legacy SQLite schema is retained at the documented path so older
/// operators and path tests can still find their backup container.
pub fn write_diary_for_config(
    config: &crate::config::MempalaceConfig,
    agent: &str,
    content: &str,
) -> Result<()> {
    ensure_legacy_schema(config)?;
    let write = write_palace_diary(config, agent, content, "general", None)?;
    tracing::info!(
        "✓ Diary entry {} written for agent {} in wing {}",
        write.entry_id,
        write.agent,
        write.wing
    );
    Ok(())
}

/// Reads through the compatibility API from searchable palace drawers.
pub fn read_diary_for_config(
    config: &crate::config::MempalaceConfig,
    agent: &str,
    last_n: usize,
) -> Result<Vec<DiaryEntry>> {
    read_palace_diary(config, agent, last_n, None)
}

/// Resolves the diary database path using `MempalaceConfig::default()`.
pub fn get_diary_path() -> String {
    let config = crate::config::MempalaceConfig::default();
    get_diary_path_for_config(&config)
        .to_string_lossy()
        .to_string()
}

pub fn write_diary(agent: &str, content: &str) -> Result<()> {
    let config = crate::config::MempalaceConfig::default();
    write_diary_for_config(&config, agent, content)
}

pub fn read_diary(agent: &str, last_n: usize) -> Result<Vec<DiaryEntry>> {
    let config = crate::config::MempalaceConfig::default();
    read_diary_for_config(&config, agent, last_n)
}

/// Result returned for a diary entry filed into the searchable palace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PalaceDiaryWrite {
    pub entry_id: String,
    pub agent: String,
    pub topic: String,
    pub wing: String,
    pub chunks: usize,
    pub memory_ids: Vec<i64>,
    pub timestamp: String,
}

fn norm_agent(value: &str) -> String {
    let v = value.trim().to_lowercase();
    if v.is_empty() {
        "agent".into()
    } else {
        v
    }
}

fn agent_key(value: &str) -> String {
    let normalized = norm_agent(value);
    normalized
        .strip_suffix(" (via mcp)")
        .unwrap_or(&normalized)
        .to_string()
}

fn norm_topic(value: &str) -> String {
    let v = value.trim().to_lowercase();
    if v.is_empty() {
        "general".into()
    } else {
        v
    }
}

fn norm_wing(value: &str) -> String {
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
    let slug = slug
        .trim_matches(|c| c == '_' || c == '.' || c == '\'')
        .to_string();
    if slug.is_empty() {
        "general".into()
    } else {
        slug
    }
}

fn enc(value: &str) -> String {
    let mut out = String::new();
    for b in value.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02x}"));
        }
    }
    out
}

fn dec(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(n) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(n);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn exact_chunks(content: &str, chunk_size: usize) -> Vec<String> {
    let size = chunk_size.max(1);
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < content.len() {
        let mut end = (start + size).min(content.len());
        while end < content.len() && !content.is_char_boundary(end) {
            end += 1;
        }
        chunks.push(content[start..end].to_string());
        start = end;
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

fn diary_source(
    agent: &str,
    topic: &str,
    entry_id: &str,
    chunk_index: usize,
    timestamp: &str,
) -> String {
    format!(
        "diary://{}/{}/{}/{}?ts={}",
        enc(agent),
        enc(topic),
        enc(entry_id),
        chunk_index,
        enc(timestamp)
    )
}

fn parse_diary_source(source: &str) -> Option<(String, String, String, usize, String)> {
    let rest = source.strip_prefix("diary://")?;
    let (identity, ts) = rest.split_once("?ts=").unwrap_or((rest, ""));
    let parts: Vec<&str> = identity.split('/').collect();
    if parts.len() != 4 {
        return None;
    }
    Some((
        dec(parts[0]),
        dec(parts[1]),
        dec(parts[2]),
        parts[3].parse().ok()?,
        dec(ts),
    ))
}

fn wing_for(agent: &str, wing: Option<&str>) -> String {
    wing.filter(|value| !value.trim().is_empty())
        .map(norm_wing)
        .unwrap_or_else(|| format!("wing_{}", norm_wing(agent).replace('-', "_")))
}

fn open_vectors(
    config: &crate::config::MempalaceConfig,
) -> Result<crate::vector_storage::VectorStorage> {
    std::fs::create_dir_all(&config.config_dir)?;
    crate::vector_storage::VectorStorage::open_for_config(config)
}

#[allow(clippy::too_many_arguments)]
fn write_chunks(
    vs: &mut crate::vector_storage::VectorStorage,
    config: &crate::config::MempalaceConfig,
    agent: &str,
    content: &str,
    topic: &str,
    wing: Option<&str>,
    entry_id: Option<String>,
    timestamp: Option<String>,
) -> Result<PalaceDiaryWrite> {
    let agent = norm_agent(agent);
    let topic = norm_topic(topic);
    let wing = wing_for(&agent, wing);
    let timestamp = timestamp.unwrap_or_else(|| Utc::now().to_rfc3339());
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let hash = hex::encode(hasher.finalize());
    let entry_id = entry_id.unwrap_or_else(|| {
        format!(
            "diary_{}_{}_{}",
            wing,
            Utc::now().format("%Y%m%d_%H%M%S%.6f"),
            &hash[..12]
        )
    });
    let (chunk_size, _) = config.validate_chunk_config();
    let chunks = exact_chunks(content, chunk_size);
    let sources = chunks
        .iter()
        .enumerate()
        .map(|(idx, _)| Some(diary_source(&agent, &topic, &entry_id, idx, &timestamp)))
        .collect::<Vec<_>>();
    let count = chunks.len();
    let date = timestamp.get(..10).unwrap_or_default().to_string();
    let metadata_jsons = (0..count)
        .map(|chunk_index| {
            let mut metadata = serde_json::json!({
                "wing": wing.clone(),
                "room": "diary",
                "hall": "hall_diary",
                "topic": topic.clone(),
                "type": "diary_entry",
                "agent": agent.clone(),
                "filed_at": timestamp.clone(),
                "date": date.clone(),
                "chunk_index": chunk_index,
            });
            if count > 1 {
                metadata["parent_entry_id"] = serde_json::Value::String(entry_id.clone());
                metadata["parent_drawer_id"] = serde_json::Value::String(entry_id.clone());
            }
            Some(metadata.to_string())
        })
        .collect::<Vec<_>>();
    let memory_ids = vs.add_memories_batch_with_metadata(
        chunks.clone(),
        vec![wing.clone(); count],
        vec!["diary".to_string(); count],
        sources,
        vec![None; count],
        Some(metadata_jsons),
    )?;
    vs.save_index(config.vectors_index_path())?;
    Ok(PalaceDiaryWrite {
        entry_id,
        agent,
        topic,
        wing,
        chunks: chunks.len(),
        memory_ids,
        timestamp,
    })
}

/// Write a diary entry as searchable palace drawer chunks. This ports the
/// semantics of upstream `mempalace/mcp_server/tools_diary.py`: room is
/// `diary`, writes are wing/topic scoped, and large entries are chunked.
pub fn write_palace_diary(
    config: &crate::config::MempalaceConfig,
    agent: &str,
    content: &str,
    topic: &str,
    wing: Option<&str>,
) -> Result<PalaceDiaryWrite> {
    let _write_lock = crate::write_routing::try_acquire_write_lock(config)?;
    let _ = migrate_legacy_diary_locked(config)?;
    // Keep the legacy SQLite container present as a compatibility/backup path,
    // while the searchable palace rows written below remain the primary store.
    ensure_legacy_schema(config)?;
    let mut vs = open_vectors(config)?;
    write_chunks(&mut vs, config, agent, content, topic, wing, None, None)
}

fn source_exists(db_path: &Path, source: &str) -> bool {
    let Ok(conn) = Connection::open(db_path) else {
        return false;
    };
    conn.query_row(
        "SELECT 1 FROM memories WHERE source_file = ?1 LIMIT 1",
        params![source],
        |_| Ok(()),
    )
    .optional()
    .unwrap_or(None)
    .is_some()
}

type PendingLegacyDiaryEntry = (String, String, String, String);

fn pending_legacy_entries(
    config: &crate::config::MempalaceConfig,
) -> Result<Vec<PendingLegacyDiaryEntry>> {
    // Current main stores the compatibility container beside the palace, while
    // pre-parity Rust builds always used `<config_dir>/diary.db`. Scan both so
    // explicit custom palace paths do not strand their old diary. The primary
    // path keeps the documented stable `legacy_sqlite_<id>` identity; the
    // secondary legacy-location path receives a distinct prefix to avoid
    // collisions when both databases exist.
    let primary = config.diary_db_path();
    let legacy_config_path = config.config_dir.join("diary.db");
    let mut candidates = vec![(primary.clone(), "legacy_sqlite".to_string())];
    if legacy_config_path != primary {
        candidates.push((legacy_config_path, "legacy_sqlite_config".to_string()));
    }

    let vectors_db = config.vectors_db_path();
    let mut pending = Vec::new();
    for (db_path, prefix) in candidates {
        if !db_path.exists() {
            continue;
        }
        let conn = Connection::open(&db_path)?;
        let mut stmt = conn
            .prepare("SELECT id, agent, content, timestamp FROM diary_entries ORDER BY id ASC")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        drop(stmt);
        drop(conn);

        pending.extend(
            entries
                .into_iter()
                .filter_map(|(id, agent, content, timestamp)| {
                    let normalized_agent = norm_agent(&agent);
                    let entry_id = format!("{prefix}_{id}");
                    if source_exists(
                        &vectors_db,
                        &diary_source(&normalized_agent, "general", &entry_id, 0, &timestamp),
                    ) {
                        None
                    } else {
                        Some((normalized_agent, content, timestamp, entry_id))
                    }
                }),
        );
    }

    Ok(pending)
}

fn migrate_legacy_diary_locked(config: &crate::config::MempalaceConfig) -> Result<usize> {
    let pending = pending_legacy_entries(config)?;
    if pending.is_empty() {
        return Ok(0);
    }

    let mut vs = open_vectors(config)?;
    let mut imported = 0;
    for (agent, content, timestamp, entry_id) in pending {
        write_chunks(
            &mut vs,
            config,
            &agent,
            &content,
            "general",
            None,
            Some(entry_id),
            Some(timestamp),
        )?;
        imported += 1;
    }
    std::fs::write(
        config.config_dir.join("diary_palace_migration.json"),
        format!(
            "{{\"imported\":{},\"migrated_at\":\"{}\"}}\n",
            imported,
            Utc::now().to_rfc3339()
        ),
    )?;
    Ok(imported)
}

/// Import legacy `diary.db` rows on first palace use. The SQLite file remains
/// intact for backup compatibility. Stable `legacy_sqlite_<id>` source URIs
/// make migration idempotent; `diary_palace_migration.json` is an operator
/// diagnostic rather than the correctness mechanism.
pub fn migrate_legacy_diary(config: &crate::config::MempalaceConfig) -> Result<usize> {
    if pending_legacy_entries(config)?.is_empty() {
        return Ok(0);
    }
    let _write_lock = crate::write_routing::try_acquire_write_lock(config)?;
    migrate_legacy_diary_locked(config)
}

/// Read diary entries from palace drawers, reconstructing chunked entries.
/// `wing=None` spans all wings, matching upstream diary-read ergonomics.
pub fn read_palace_diary(
    config: &crate::config::MempalaceConfig,
    agent: &str,
    last_n: usize,
    wing: Option<&str>,
) -> Result<Vec<DiaryEntry>> {
    let _ = migrate_legacy_diary(config)?;
    read_palace_diary_without_migration(config, agent, last_n, wing)
}

pub fn read_palace_diary_without_migration(
    config: &crate::config::MempalaceConfig,
    agent: &str,
    last_n: usize,
    wing: Option<&str>,
) -> Result<Vec<DiaryEntry>> {
    let db_path = config.vectors_db_path();
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let wanted_agent = agent_key(agent);
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = conn.prepare(
        "SELECT id, text_content, wing, source_file FROM memories
         WHERE room = 'diary' ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        ))
    })?;

    #[derive(Default)]
    struct Group {
        first_id: i64,
        timestamp: String,
        topic: String,
        wing: String,
        chunks: Vec<(usize, String)>,
    }
    let mut order = Vec::<String>::new();
    let mut groups = std::collections::HashMap::<String, Group>::new();
    for row in rows {
        let (id, text, row_wing, source) = row?;
        if wing
            .filter(|value| !value.trim().is_empty())
            .map(|w| row_wing != norm_wing(w))
            .unwrap_or(false)
        {
            continue;
        }
        let Some((source_agent, topic, entry_id, chunk_idx, timestamp)) =
            parse_diary_source(&source)
        else {
            continue;
        };
        if agent_key(&source_agent) != wanted_agent {
            continue;
        }
        if !groups.contains_key(&entry_id) {
            order.push(entry_id.clone());
        }
        let group = groups.entry(entry_id).or_default();
        if group.first_id == 0 {
            group.first_id = id;
        }
        if group.timestamp.is_empty() {
            group.timestamp = timestamp;
        }
        if group.topic.is_empty() {
            group.topic = topic;
        }
        if group.wing.is_empty() {
            group.wing = row_wing;
        }
        group.chunks.push((chunk_idx, text));
    }

    let mut ordered: Vec<Group> = order
        .into_iter()
        .filter_map(|entry_id| groups.remove(&entry_id))
        .collect();
    ordered.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| b.first_id.cmp(&a.first_id))
    });
    ordered.truncate(last_n.max(1));
    ordered.reverse();

    let mut entries = Vec::new();
    for mut group in ordered {
        group.chunks.sort_by_key(|(idx, _)| *idx);
        entries.push(DiaryEntry {
            id: group.first_id,
            agent: wanted_agent.clone(),
            content: group.chunks.into_iter().map(|(_, text)| text).collect(),
            timestamp: group.timestamp,
            topic: Some(group.topic),
            wing: Some(group.wing),
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_diary_create_and_read() {
        let diary = Diary::new_in_memory().unwrap();

        let id1 = diary.write_entry("test-agent", "First entry").unwrap();
        let id2 = diary.write_entry("test-agent", "Second entry").unwrap();
        let id3 = diary
            .write_entry("other-agent", "Different agent entry")
            .unwrap();

        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(id3, 3);

        let entries = diary.read_entries("test-agent", 10).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].agent, "test-agent");
        assert_eq!(entries[0].content, "First entry");
        assert_eq!(entries[1].content, "Second entry");

        let other_entries = diary.read_entries("other-agent", 10).unwrap();
        assert_eq!(other_entries.len(), 1);
        assert_eq!(other_entries[0].content, "Different agent entry");
    }

    #[test]
    fn test_diary_last_n_limit() {
        let diary = Diary::new_in_memory().unwrap();

        for i in 1..=5 {
            diary
                .write_entry("limited-agent", &format!("Entry {}", i))
                .unwrap();
        }

        let entries = diary.read_entries("limited-agent", 3).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].content, "Entry 3");
        assert_eq!(entries[1].content, "Entry 4");
        assert_eq!(entries[2].content, "Entry 5");
    }

    #[test]
    fn test_diary_delete() {
        let diary = Diary::new_in_memory().unwrap();

        let id = diary.write_entry("delete-agent", "To be deleted").unwrap();
        let entries_before = diary.read_entries("delete-agent", 10).unwrap();
        assert_eq!(entries_before.len(), 1);

        diary.delete_entry(id).unwrap();

        let entries_after = diary.read_entries("delete-agent", 10).unwrap();
        assert!(entries_after.is_empty());
    }

    #[test]
    fn test_diary_stats() {
        let diary = Diary::new_in_memory().unwrap();

        let (total, agents) = diary.get_stats().unwrap();
        assert_eq!(total, 0);
        assert_eq!(agents, 0);

        diary.write_entry("agent-a", "Entry 1").unwrap();
        diary.write_entry("agent-a", "Entry 2").unwrap();
        diary.write_entry("agent-b", "Entry 3").unwrap();

        let (total, agents) = diary.get_stats().unwrap();
        assert_eq!(total, 3);
        assert_eq!(agents, 2);
    }

    #[test]
    fn test_diary_timestamp() {
        let diary = Diary::new_in_memory().unwrap();

        let before = Utc::now();
        diary.write_entry("time-agent", "Timed entry").unwrap();
        let after = Utc::now();

        let entries = diary.read_entries("time-agent", 1).unwrap();
        assert_eq!(entries.len(), 1);

        let entry_time = chrono::DateTime::parse_from_rfc3339(&entries[0].timestamp)
            .unwrap()
            .with_timezone(&chrono::Utc);

        assert!(entry_time >= before);
        assert!(entry_time <= after);
    }

    #[test]
    fn test_diary_public_functions() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", temp_dir.path());

        write_diary("public-agent", "Public entry").unwrap();

        let entries = read_diary("public-agent", 5).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Public entry");
    }
}
