//! PostgreSQL/pgvector vector backend (feature-gated, opt-in).
//!
//! Vector literals use pgvector's text representation and explicit `$n::vector`
//! casts, mirroring upstream's small-client posture: the Rust client needs a
//! Postgres driver, while the server supplies the `vector` extension and the
//! cosine `<=>` operator.

use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use postgres::{Client, NoTls};

use crate::vector_backend::{sort_hits, validate_vector, VectorBackend, VectorHit};

const DEFAULT_TABLE: &str = "mempalace_vectors";

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn validate_table_name(value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 48 {
        return Err(anyhow!("pgvector table name must be 1-48 characters"));
    }
    if !trimmed
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
    {
        return Err(anyhow!(
            "pgvector table name may only contain lowercase ASCII letters, digits, and '_'"
        ));
    }
    if !trimmed
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_lowercase() || ch == '_')
    {
        return Err(anyhow!(
            "pgvector table name must start with a letter or '_'"
        ));
    }
    Ok(trimmed.to_string())
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn vector_literal(vector: &[f32]) -> String {
    let values = vector
        .iter()
        .map(|value| format!("{value:.9}"))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{values}]")
}

fn key_to_i64(key: u64) -> Result<i64> {
    i64::try_from(key).map_err(|_| anyhow!("pgvector keys must fit in signed BIGINT"))
}

/// Opt-in PostgreSQL + pgvector backend.
pub struct PgVectorBackend {
    client: Mutex<Client>,
    table: String,
    dimensions: usize,
}

impl PgVectorBackend {
    /// Connect and initialize the vector table.
    pub fn new(dsn: &str, table: &str, dimensions: usize) -> Result<Self> {
        if dimensions == 0 {
            return Err(anyhow!("pgvector dimensions must be positive"));
        }
        if dsn.trim().is_empty() {
            return Err(anyhow!("pgvector DSN must not be empty"));
        }
        let table = validate_table_name(table)?;
        let client = Client::connect(dsn, NoTls).context("pgvector connection failed")?;
        let backend = Self {
            client: Mutex::new(client),
            table,
            dimensions,
        };
        backend.initialize()?;
        Ok(backend)
    }

    /// Resolve from upstream-compatible service environment.
    ///
    /// `MEMPALACE_PGVECTOR_DSN` is the configuration variable;
    /// `MEMPALACE_PGVECTOR_LIVE_URL` is accepted as a test/live-service alias.
    /// Absence returns `Ok(None)` and performs no network I/O.
    pub fn from_env(dimensions: usize) -> Result<Option<Self>> {
        let Some(dsn) = env_non_empty("MEMPALACE_PGVECTOR_DSN")
            .or_else(|| env_non_empty("MEMPALACE_PGVECTOR_LIVE_URL"))
        else {
            return Ok(None);
        };
        let table =
            env_non_empty("MEMPALACE_PGVECTOR_TABLE").unwrap_or_else(|| DEFAULT_TABLE.into());
        Self::new(&dsn, &table, dimensions).map(Some)
    }

    fn quoted_table(&self) -> String {
        quote_identifier(&self.table)
    }

    fn initialize(&self) -> Result<()> {
        let mut client = self.client.lock().expect("pgvector mutex poisoned");
        client
            .batch_execute("CREATE EXTENSION IF NOT EXISTS vector")
            .context("failed to enable pgvector extension")?;
        client
            .batch_execute(&format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    key BIGINT PRIMARY KEY,
                    embedding vector({}) NOT NULL
                )",
                self.quoted_table(),
                self.dimensions
            ))
            .context("failed to create pgvector vector table")?;
        Ok(())
    }

    fn search_sql(&self, filtered: bool) -> String {
        let predicate = if filtered {
            "WHERE key = ANY($2::bigint[])"
        } else {
            ""
        };
        format!(
            "SELECT key, embedding <=> $1::vector AS distance
             FROM {}
             {predicate}
             ORDER BY embedding <=> $1::vector ASC, key ASC",
            self.quoted_table()
        )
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
        let query_literal = vector_literal(query);
        let limit = i64::try_from(limit).context("pgvector limit overflow")?;
        let mut client = self.client.lock().expect("pgvector mutex poisoned");
        let rows = if let Some(keys) = allowed_keys {
            let keys = keys
                .iter()
                .map(|key| key_to_i64(*key))
                .collect::<Result<Vec<_>>>()?;
            client
                .query(
                    &format!("{} LIMIT $3", self.search_sql(true)),
                    &[&query_literal, &keys, &limit],
                )
                .context("pgvector filtered search failed")?
        } else {
            client
                .query(
                    &format!("{} LIMIT $2", self.search_sql(false)),
                    &[&query_literal, &limit],
                )
                .context("pgvector search failed")?
        };
        let mut hits = rows
            .into_iter()
            .map(|row| {
                let key: i64 = row.get(0);
                let distance: f64 = row.get(1);
                VectorHit {
                    key: key as u64,
                    distance: distance as f32,
                }
            })
            .collect::<Vec<_>>();
        sort_hits(&mut hits);
        Ok(hits)
    }
}

impl VectorBackend for PgVectorBackend {
    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn len(&self) -> Result<usize> {
        let mut client = self.client.lock().expect("pgvector mutex poisoned");
        let row = client
            .query_one(
                &format!("SELECT COUNT(*) FROM {}", self.quoted_table()),
                &[],
            )
            .context("pgvector count failed")?;
        let count: i64 = row.get(0);
        usize::try_from(count).context("pgvector row count overflow")
    }

    fn contains(&self, key: u64) -> Result<bool> {
        let key = key_to_i64(key)?;
        let mut client = self.client.lock().expect("pgvector mutex poisoned");
        let row = client
            .query_one(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {} WHERE key = $1)",
                    self.quoted_table()
                ),
                &[&key],
            )
            .context("pgvector contains failed")?;
        Ok(row.get(0))
    }

    fn add(&self, key: u64, vector: &[f32]) -> Result<()> {
        validate_vector(self.dimensions, vector)?;
        let key = key_to_i64(key)?;
        let vector = vector_literal(vector);
        let mut client = self.client.lock().expect("pgvector mutex poisoned");
        client
            .execute(
                &format!(
                    "INSERT INTO {} (key, embedding) VALUES ($1, $2::vector)
                     ON CONFLICT (key) DO UPDATE SET embedding = EXCLUDED.embedding",
                    self.quoted_table()
                ),
                &[&key, &vector],
            )
            .context("pgvector upsert failed")?;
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
        let mut client = self.client.lock().expect("pgvector mutex poisoned");
        client
            .execute(
                &format!("DELETE FROM {} WHERE key = $1", self.quoted_table()),
                &[&key],
            )
            .context("pgvector delete failed")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_literal_is_pgvector_text() {
        assert_eq!(
            vector_literal(&[1.0, -0.5, 0.25]),
            "[1.000000000,-0.500000000,0.250000000]"
        );
    }

    #[test]
    fn table_names_are_validated() {
        assert!(validate_table_name("mempalace_vectors").is_ok());
        assert!(validate_table_name("bad;drop").is_err());
        assert!(validate_table_name("1bad").is_err());
    }

    #[test]
    fn absent_environment_skips_without_network() {
        let backend = PgVectorBackend::from_env(8).unwrap();
        if std::env::var("MEMPALACE_PGVECTOR_DSN").is_err()
            && std::env::var("MEMPALACE_PGVECTOR_LIVE_URL").is_err()
        {
            assert!(backend.is_none());
        }
    }
}
