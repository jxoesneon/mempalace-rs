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

const MAX_WAKEUP_MEMORIES: usize = 100;

/// Compute a placeholder layered wake-up context.
///
/// Kept for API compatibility with the initial forward-port stub.
pub fn compute_layers() -> Result<String> {
    Ok("layers: use wake_up_context for embedder-free L0+L1 rendering".to_string())
}

fn render_identity(config: &MempalaceConfig) -> String {
    let path = config.identity_path();
    if path.exists() {
        if let Ok(content) = fs::read_to_string(&path) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "## L0 — IDENTITY
No identity configured. Create ~/.mempalace/identity.txt"
        .to_string()
}

fn render_l1_from_conn(conn: &Connection, wing: Option<&str>) -> Result<String> {
    let sql = if wing.is_some() {
        "SELECT text_content, room, source_file, importance_score FROM memories WHERE wing = ?1 ORDER BY valid_from DESC LIMIT ?2"
    } else {
        "SELECT text_content, room, source_file, importance_score FROM memories ORDER BY valid_from DESC LIMIT ?1"
    };

    let mut stmt = conn.prepare(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, f32>(3)?,
        ))
    };
    let rows = if let Some(w) = wing {
        stmt.query_map(rusqlite::params![w, MAX_WAKEUP_MEMORIES as i64], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        stmt.query_map(rusqlite::params![MAX_WAKEUP_MEMORIES as i64], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    if rows.is_empty() {
        return Ok("## L1 — No memories yet.".to_string());
    }

    let docs: Vec<String> = rows.iter().map(|(text, _, _, _)| text.clone()).collect();
    let metas: Vec<Option<serde_json::Map<String, serde_json::Value>>> = rows
        .iter()
        .map(|(_, room, source_file, importance)| {
            let mut meta = serde_json::Map::new();
            meta.insert(
                "importance".to_string(),
                serde_json::Value::Number(
                    serde_json::Number::from_f64(*importance as f64)
                        .unwrap_or_else(|| serde_json::Number::from(0)),
                ),
            );
            meta.insert("room".to_string(), serde_json::Value::String(room.clone()));
            if let Some(source) = source_file {
                meta.insert(
                    "source_file".to_string(),
                    serde_json::Value::String(source.clone()),
                );
            }
            Some(meta)
        })
        .collect();

    Ok(crate::dialect::Dialect::default().generate_layer1(&docs, &metas))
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
        assert!(text.contains("### BACKEND"));

        let filtered = wake_up_context(&config, Some("other")).unwrap();
        assert!(filtered.contains("## L1 — No memories yet."));
    }
}
