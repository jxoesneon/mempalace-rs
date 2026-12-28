//! Layered wake-up context rendering.
//!
//! Wake-up is deliberately embedder-free: it reads identity text and memory
//! metadata straight from SQLite without opening the ONNX embedding model or
//! the vector index. That keeps session-start context fast and available even
//! on machines where the model cache has not been downloaded yet.

use crate::config::MempalaceConfig;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::path::Path;

const MAX_WAKEUP_MEMORIES: usize = 15;
const MAX_SNIPPET_CHARS: usize = 240;

/// Compute a placeholder layered wake-up context.
///
/// Kept for API compatibility with the initial forward-port stub.
pub fn compute_layers() -> Result<String> {
    Ok("layers: use wake_up_context for embedder-free L0+L1 rendering".to_string())
}

fn render_identity(config: &MempalaceConfig) -> String {
    let path = config.identity_path();
    let body = if path.exists() {
        fs::read_to_string(&path)
            .map(|s| s.trim().to_string())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                "No identity configured. Create ~/.mempalace/identity.txt".to_string()
            })
    } else {
        "No identity configured. Create ~/.mempalace/identity.txt".to_string()
    };
    format!("## L0 — IDENTITY\n{body}")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let normalized = text.trim().split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = normalized.chars().take(max_chars).collect();
    if normalized.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

fn source_name(source_file: Option<&str>) -> &str {
    source_file
        .and_then(|source| Path::new(source).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("")
}

fn render_l1_from_conn(conn: &Connection, wing: Option<&str>) -> Result<String> {
    let sql = if wing.is_some() {
        "SELECT text_content, wing, room, source_file FROM memories \
         WHERE wing = ?1 ORDER BY valid_from DESC LIMIT ?2"
    } else {
        "SELECT text_content, wing, room, source_file FROM memories \
         ORDER BY valid_from DESC LIMIT ?1"
    };

    let mut stmt = conn.prepare(sql)?;
    let rows = if let Some(w) = wing {
        stmt.query_map(rusqlite::params![w, MAX_WAKEUP_MEMORIES as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        stmt.query_map(rusqlite::params![MAX_WAKEUP_MEMORIES as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };

    if rows.is_empty() {
        return Ok("## L1 — No memories yet.".to_string());
    }

    let mut lines = vec![format!("## L1 — RECENT MEMORIES ({} drawers)", rows.len())];
    for (content, wing_name, room, source_file) in rows {
        let source = source_name(source_file.as_deref());
        let suffix = if source.is_empty() {
            String::new()
        } else {
            format!("  ({source})")
        };
        lines.push(format!(
            "  [{wing_name}/{room}] {}{}",
            truncate_chars(&content, MAX_SNIPPET_CHARS),
            suffix
        ));
    }
    Ok(lines.join("\n"))
}

/// Render the L0+L1 wake-up context without initializing the embedder.
///
/// Missing or unreadable memory databases are represented in the context rather
/// than failing session startup; wake-up must be safe to run before the first
/// mine and in offline CI environments.
pub fn wake_up_context(config: &MempalaceConfig, wing: Option<&str>) -> Result<String> {
    let l0 = render_identity(config);
    let db_path = config.vectors_db_path();
    let l1 = if db_path.exists() {
        match Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => render_l1_from_conn(&conn, wing)
                .unwrap_or_else(|_| "## L1 — Error fetching memories.".to_string()),
            Err(_) => "## L1 — Vector storage unavailable.".to_string(),
        }
    } else {
        "## L1 — No memories yet.".to_string()
    };
    Ok(format!("{l0}\n\n{l1}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_compute_layers_stub() {
        assert_eq!(
            compute_layers().unwrap(),
            "layers: use wake_up_context for embedder-free L0+L1 rendering"
        );
    }

    #[test]
    fn test_wakeup_missing_database_is_successful() {
        let dir = tempdir().unwrap();
        let config = MempalaceConfig::new(Some(dir.path().join("config")));
        let text = wake_up_context(&config, None).unwrap();
        assert!(text.contains("## L0 — IDENTITY"));
        assert!(text.contains("## L1 — No memories yet."));
    }

    #[test]
    fn test_wakeup_reads_sqlite_without_embedder() {
        let dir = tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let palace_dir = dir.path().join("palace");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&palace_dir).unwrap();
        fs::write(config_dir.join("identity.txt"), "Test identity").unwrap();

        let config = MempalaceConfig::new(Some(config_dir))
            .with_palace_path(palace_dir.to_string_lossy().to_string());
        let conn = Connection::open(config.vectors_db_path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                text_content TEXT NOT NULL,
                wing TEXT NOT NULL,
                room TEXT NOT NULL,
                source_file TEXT,
                source_mtime REAL,
                valid_from INTEGER NOT NULL,
                valid_to INTEGER,
                last_accessed INTEGER DEFAULT 0,
                access_count INTEGER DEFAULT 0,
                importance_score REAL DEFAULT 5.0
            );
            INSERT INTO memories (text_content, wing, room, source_file, valid_from)
            VALUES ('needle memory', 'alpha', 'backend', '/tmp/lib.rs', 123);",
        )
        .unwrap();
        drop(conn);

        let text = wake_up_context(&config, Some("alpha")).unwrap();
        assert!(text.contains("Test identity"));
        assert!(text.contains("needle memory"));
        assert!(text.contains("[alpha/backend]"));

        let filtered = wake_up_context(&config, Some("other")).unwrap();
        assert!(filtered.contains("## L1 — No memories yet."));
    }
}
