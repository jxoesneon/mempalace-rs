//! Pure-SQLite exact-cosine vector backend.
//!
//! This backend is intentionally local-first and offline. It stores float32
//! vectors as little-endian blobs in SQLite and scans them for every query;
//! that makes it a correctness backend rather than an ANN throughput backend.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use crate::vector_backend::{
    cosine_distance, sort_hits, validate_vector, VectorBackend, VectorHit,
};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS vector_backend_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS vector_backend_rows (
    key INTEGER PRIMARY KEY,
    embedding BLOB NOT NULL
);
";

fn encode_vector(vector: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vector.len() * 4);
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn decode_vector(blob: &[u8]) -> Result<Vec<f32>> {
    if blob.is_empty() || !blob.len().is_multiple_of(4) {
        return Err(anyhow!(
            "sqlite_exact vector blob has invalid byte length {}",
            blob.len()
        ));
    }
    Ok(blob
        .chunks_exact(4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect())
}

fn key_to_i64(key: u64) -> Result<i64> {
    i64::try_from(key).map_err(|_| anyhow!("sqlite_exact keys must fit in signed SQLite INTEGER"))
}

/// Exact vector backend backed only by SQLite.
#[derive(Debug)]
pub struct SqliteExactBackend {
    db: Mutex<Connection>,
    dimensions: usize,
}

impl SqliteExactBackend {
    /// Open or create a SQLite vector store at `path`.
    pub fn open(path: impl AsRef<Path>, dimensions: usize) -> Result<Self> {
        if dimensions == 0 {
            return Err(anyhow!("sqlite_exact dimensions must be positive"));
        }
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("cannot create sqlite_exact parent directory {parent:?}")
                })?;
            }
        }
        let db = Connection::open(path)
            .with_context(|| format!("cannot open sqlite_exact vectors at {path:?}"))?;
        Self::initialize(db, dimensions)
    }

    /// Open an existing SQLite vector store without creating or repairing schema.
    pub fn open_readonly(path: impl AsRef<Path>, dimensions: usize) -> Result<Self> {
        if dimensions == 0 {
            return Err(anyhow!("sqlite_exact dimensions must be positive"));
        }
        let path = path.as_ref();
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("cannot open sqlite_exact vectors read-only at {path:?}"))?;
        if Self::table_exists(&db, "vector_backend_meta")? {
            let stored: Option<String> = db
                .query_row(
                    "SELECT value FROM vector_backend_meta WHERE key = 'dimensions'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(stored) = stored {
                let stored_dimensions = stored
                    .parse::<usize>()
                    .context("sqlite_exact dimensions metadata is not numeric")?;
                if stored_dimensions != dimensions {
                    return Err(anyhow!(
                        "sqlite_exact dimension mismatch: store has {stored_dimensions}, requested {dimensions}"
                    ));
                }
            }
        }
        Ok(Self {
            db: Mutex::new(db),
            dimensions,
        })
    }

    /// Create an in-memory backend. This is useful for deterministic tests.
    pub fn in_memory(dimensions: usize) -> Result<Self> {
        if dimensions == 0 {
            return Err(anyhow!("sqlite_exact dimensions must be positive"));
        }
        Self::initialize(Connection::open_in_memory()?, dimensions)
    }

    fn table_exists(db: &Connection, table: &str) -> Result<bool> {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .with_context(|| format!("failed to inspect sqlite_exact table {table}"))
    }

    fn initialize(db: Connection, dimensions: usize) -> Result<Self> {
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;",
        )?;
        db.execute_batch(SCHEMA)?;
        db.execute(
            "INSERT OR IGNORE INTO vector_backend_meta (key, value) VALUES ('dimensions', ?1)",
            params![dimensions.to_string()],
        )?;
        let stored: String = db.query_row(
            "SELECT value FROM vector_backend_meta WHERE key = 'dimensions'",
            [],
            |row| row.get(0),
        )?;
        let stored_dimensions = stored
            .parse::<usize>()
            .context("sqlite_exact dimensions metadata is not numeric")?;
        if stored_dimensions != dimensions {
            return Err(anyhow!(
                "sqlite_exact dimension mismatch: store has {stored_dimensions}, requested {dimensions}"
            ));
        }
        Ok(Self {
            db: Mutex::new(db),
            dimensions,
        })
    }

    fn rows(&self) -> Result<Vec<(u64, Vec<f32>)>> {
        let db = self.db.lock().expect("sqlite_exact mutex poisoned");
        if !Self::table_exists(&db, "vector_backend_rows")? {
            return Ok(Vec::new());
        }
        let mut stmt = db.prepare("SELECT key, embedding FROM vector_backend_rows")?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(key, blob)| {
                let key = u64::try_from(key)
                    .map_err(|_| anyhow!("sqlite_exact row key must be non-negative"))?;
                let vector = decode_vector(&blob)?;
                if vector.len() != self.dimensions {
                    return Err(anyhow!(
                        "sqlite_exact row {key} dimension mismatch: expected {}, got {}",
                        self.dimensions,
                        vector.len()
                    ));
                }
                Ok((key, vector))
            })
            .collect()
    }

    fn search_rows(
        &self,
        query: &[f32],
        limit: usize,
        allowed_keys: Option<&[u64]>,
    ) -> Result<Vec<VectorHit>> {
        validate_vector(self.dimensions, query)?;
        if limit == 0 || allowed_keys.is_some_and(|keys| keys.is_empty()) {
            return Ok(Vec::new());
        }
        let allowed = allowed_keys.map(|keys| {
            keys.iter()
                .copied()
                .collect::<std::collections::HashSet<u64>>()
        });
        let mut hits = Vec::new();
        for (key, vector) in self.rows()? {
            if allowed.as_ref().is_some_and(|set| !set.contains(&key)) {
                continue;
            }
            hits.push(VectorHit {
                key,
                distance: cosine_distance(query, &vector),
            });
        }
        sort_hits(&mut hits);
        hits.truncate(limit);
        Ok(hits)
    }
}

impl VectorBackend for SqliteExactBackend {
    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn len(&self) -> Result<usize> {
        let db = self.db.lock().expect("sqlite_exact mutex poisoned");
        if !Self::table_exists(&db, "vector_backend_rows")? {
            return Ok(0);
        }
        let count = db.query_row("SELECT COUNT(*) FROM vector_backend_rows", [], |row| {
            row.get::<_, i64>(0)
        })?;
        usize::try_from(count).context("sqlite_exact row count overflow")
    }

    fn contains(&self, key: u64) -> Result<bool> {
        let key = key_to_i64(key)?;
        let db = self.db.lock().expect("sqlite_exact mutex poisoned");
        if !Self::table_exists(&db, "vector_backend_rows")? {
            return Ok(false);
        }
        let present: Option<i64> = db
            .query_row(
                "SELECT 1 FROM vector_backend_rows WHERE key = ?1 LIMIT 1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(present.is_some())
    }

    fn add(&self, key: u64, vector: &[f32]) -> Result<()> {
        validate_vector(self.dimensions, vector)?;
        let key = key_to_i64(key)?;
        let db = self.db.lock().expect("sqlite_exact mutex poisoned");
        db.execute(
            "INSERT OR REPLACE INTO vector_backend_rows (key, embedding) VALUES (?1, ?2)",
            params![key, encode_vector(vector)],
        )?;
        Ok(())
    }

    fn search(&self, query: &[f32], limit: usize) -> Result<Vec<VectorHit>> {
        self.search_rows(query, limit, None)
    }

    fn filtered_search(
        &self,
        query: &[f32],
        limit: usize,
        allowed_keys: &[u64],
    ) -> Result<Vec<VectorHit>> {
        self.search_rows(query, limit, Some(allowed_keys))
    }

    fn delete(&self, key: u64) -> Result<()> {
        let key = key_to_i64(key)?;
        let db = self.db.lock().expect("sqlite_exact mutex poisoned");
        db.execute(
            "DELETE FROM vector_backend_rows WHERE key = ?1",
            params![key],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_exact_rejects_dimension_mismatch_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors.sqlite3");
        let backend = SqliteExactBackend::open(&path, 3).unwrap();
        backend.add(1, &[1.0, 0.0, 0.0]).unwrap();
        drop(backend);
        let err = SqliteExactBackend::open(&path, 4).unwrap_err();
        assert!(err.to_string().contains("dimension mismatch"));
    }
}
