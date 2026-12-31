// vector_storage.rs — MemPalace Pure-Rust Storage Engine (replaces ChromaDB)
//
// Zero-network, embedded storage combining:
//   • fastembed-rs  → CPU/ONNX text embeddings (AllMiniLML6V2, 384-dim)
//   • rusqlite      → relational source of truth
//   • usearch       → SIMD-accelerated HNSW ANN index

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use fastembed::TextEmbedding;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use tracing::info;
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

use crate::vector_backend::{VectorBackend, VectorBackendKind, VectorHit};

pub const VECTOR_DIMS: usize = crate::config::DEFAULT_EMBEDDING_DIMENSIONS;
pub const DEFAULT_EMBEDDER_MODEL: &str = crate::config::DEFAULT_EMBEDDING_MODEL;
const HNSW_M: usize = 16;
const HNSW_EF_CONSTRUCTION: usize = 128;
pub const MAX_TOTAL_MEMORIES: u64 = 100_000;

/// A structured record of a single atomic memory filed in the Palace.
#[derive(Debug, Clone)]
pub struct MemoryRecord {
    pub id: i64,
    pub text_content: String,
    pub wing: String,
    pub room: String,
    pub source_file: Option<String>,
    pub valid_from: i64,
    pub valid_to: Option<i64>,
    pub score: f32,
    pub importance: f32,
}

/// Represents a chronological validity window for a memory.
#[derive(Debug, Clone, Default)]
pub struct TemporalRange {
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
}

/// Deterministic read-path filters shared by vector, lexical, and union search.
///
/// Epoch bounds use upstream `[since, before)` semantics against `valid_from`
/// (the Rust engine's filed/created timestamp). `source_file` is an exact
/// stored-path match. `max_distance` is a cosine-distance cutoff; values <= 0
/// disable it, matching upstream.
#[derive(Debug, Clone, Default)]
pub struct SearchFilters {
    pub since_epoch: Option<i64>,
    pub before_epoch: Option<i64>,
    pub source_file: Option<String>,
    pub max_distance: Option<f32>,
}

impl SearchFilters {
    pub fn has_sql_filters(&self) -> bool {
        self.since_epoch.is_some() || self.before_epoch.is_some() || self.source_file.is_some()
    }

    pub fn has_distance_cutoff(&self) -> bool {
        self.max_distance.is_some_and(|distance| distance > 0.0)
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before Unix epoch")
        .as_secs() as i64
}

fn compute_decayed_importance(base_score: f32, last_accessed: i64, access_count: i64) -> f32 {
    let days_since = ((now_unix() - last_accessed) as f32 / 86400.0).max(0.0);
    let freq_boost = (1.0 + access_count as f32).ln().max(1.0);
    base_score * 0.9f32.powf(days_since) * freq_boost
}

fn build_index(dimensions: usize) -> Result<Index> {
    let opts = IndexOptions {
        dimensions,
        metric: MetricKind::Cos,
        quantization: ScalarKind::F32,
        connectivity: HNSW_M,
        expansion_add: HNSW_EF_CONSTRUCTION,
        expansion_search: 64,
        ..Default::default()
    };
    Index::new(&opts).map_err(|e| anyhow!("usearch index creation failed: {e}"))
}

/// The pure-Rust vector storage engine combining SQLite metadata and usearch HNSW index.
pub struct VectorStorage {
    pub embedder: Arc<dyn crate::embedding::Embedder>,
    pub db: Connection,
    /// Compatibility handle to the default usearch HNSW index. Alternative
    /// backends use `backend`; this empty usearch index remains public so the
    /// existing API surface keeps compiling.
    pub index: Index,
    backend: Option<Box<dyn VectorBackend>>,
    vector_backend_kind: VectorBackendKind,
    embedding_dimensions: usize,
}

fn env_vector_backend_kind() -> Result<VectorBackendKind> {
    match std::env::var("MEMPALACE_VECTOR_BACKEND")
        .ok()
        .or_else(|| std::env::var("MEMPALACE_BACKEND").ok())
    {
        Some(value) => value.parse(),
        None => Ok(VectorBackendKind::DEFAULT),
    }
}

impl VectorStorage {
    fn table_exists(db: &Connection, table: &str) -> Result<bool> {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .with_context(|| format!("failed to inspect SQLite table {table}"))
    }

    /// Opens existing vector storage for read-only explorer queries.
    ///
    /// Missing or drifted schema is left untouched and simply degrades vector
    /// results; repair remains the responsibility of mutating operational paths.
    pub fn open_readonly_for_config(
        config: &crate::config::MempalaceConfig,
    ) -> Result<Option<Self>> {
        let db_path = config.vectors_db_path();
        if !db_path.exists() {
            return Ok(None);
        }
        let db = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("Cannot open SQLite read-only at {:?}", db_path))?;
        if !Self::table_exists(&db, "memories")? {
            return Ok(None);
        }

        let (embedder, identity) = crate::embedder::embedder_for_config(config)?;
        crate::embedder::validate_palace_embedder_identity_readonly(&db, &identity)?;
        let dimensions = identity.dimensions;
        if dimensions == 0 {
            return Err(anyhow!(
                "active embedder '{}' has unknown dimensions; refusing to open vector storage",
                identity.model_name
            ));
        }

        let vector_backend_kind = config.vector_backend_kind()?;
        let index_path = config.vectors_index_path();
        let index = if vector_backend_kind == VectorBackendKind::Usearch && index_path.exists() {
            let idx = build_index(dimensions)?;
            idx.load(
                index_path
                    .to_str()
                    .ok_or_else(|| anyhow!("Non-UTF8 index path"))?,
            )
            .map_err(|e| anyhow!("Failed to load usearch index: {e}"))?;
            idx
        } else {
            build_index(dimensions)?
        };

        let backend = match vector_backend_kind {
            VectorBackendKind::Usearch => None,
            VectorBackendKind::SqliteExact => Some(Box::new(
                crate::backends::sqlite_exact::SqliteExactBackend::open_readonly(
                    &db_path, dimensions,
                )?,
            ) as Box<dyn VectorBackend>),
            VectorBackendKind::Qdrant | VectorBackendKind::Pgvector => None,
        };

        Ok(Some(Self {
            embedder,
            db,
            index,
            backend,
            vector_backend_kind,
            embedding_dimensions: dimensions,
        }))
    }

    /// Opens vector storage at the unified paths and backend resolved from `config`.
    ///
    /// This is the operational entry point used by mining, search, MCP, and
    /// services. It honors the configured provider (`minilm` local fastembed by
    /// default, or opt-in `openai-compat`) and validates the palace vector-space
    /// metadata before opening the vector index.
    pub fn open_for_config(config: &crate::config::MempalaceConfig) -> Result<Self> {
        let (embedder, identity) = crate::embedder::embedder_for_config(config)?;
        Self::new_with_provider_and_backend(
            config.vectors_db_path(),
            config.vectors_index_path(),
            embedder,
            identity,
            config.vector_backend_kind()?,
        )
    }

    pub fn new(db_path: impl AsRef<Path>, index_path: impl AsRef<Path>) -> Result<Self> {
        let config = crate::config::MempalaceConfig::default();
        let (embedder, identity) = crate::embedder::embedder_for_config(&config)?;
        Self::new_with_provider_and_backend(
            db_path,
            index_path,
            embedder,
            identity,
            env_vector_backend_kind()?,
        )
    }

    /// Applies the SQLite schema and idempotent migrations without constructing an embedder.
    ///
    /// This includes the FTS5 lexical index, its synchronization triggers, and a
    /// backfill of pre-existing memory rows. Vector search callers invoke this as
    /// part of storage initialization; lexical search can call it directly.
    pub fn ensure_schema(db: &Connection) -> Result<()> {
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS palace_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS memories (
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
                importance_score REAL DEFAULT 5.0,
                metadata_json TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_source_file ON memories (source_file);
             CREATE INDEX IF NOT EXISTS idx_wing_room ON memories (wing, room);
             CREATE INDEX IF NOT EXISTS idx_valid ON memories (valid_from, valid_to);
             CREATE TABLE IF NOT EXISTS drawers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                content TEXT NOT NULL,
                wing TEXT NOT NULL,
                room TEXT NOT NULL,
                source_file TEXT,
                filed_at TEXT NOT NULL,
                embedding_id INTEGER REFERENCES memories(id)
             );
             CREATE INDEX IF NOT EXISTS idx_drawers_wing_room ON drawers (wing, room);
             CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
                text_content,
                memory_id UNINDEXED,
                drawer_id UNINDEXED
             );
             CREATE TRIGGER IF NOT EXISTS memories_fts_after_insert
             AFTER INSERT ON memories BEGIN
                INSERT INTO memories_fts (rowid, text_content, memory_id, drawer_id)
                VALUES (
                   new.id,
                   new.text_content,
                   new.id,
                   (SELECT MAX(d.id) FROM drawers d WHERE d.embedding_id = new.id)
                );
             END;
             CREATE TRIGGER IF NOT EXISTS memories_fts_after_update
             AFTER UPDATE OF text_content ON memories BEGIN
                DELETE FROM memories_fts WHERE rowid = old.id;
                INSERT INTO memories_fts (rowid, text_content, memory_id, drawer_id)
                VALUES (
                   new.id,
                   new.text_content,
                   new.id,
                   (SELECT MAX(d.id) FROM drawers d WHERE d.embedding_id = new.id)
                );
             END;
             CREATE TRIGGER IF NOT EXISTS memories_fts_after_delete
             AFTER DELETE ON memories BEGIN
                DELETE FROM memories_fts WHERE rowid = old.id;
             END;
             CREATE TRIGGER IF NOT EXISTS drawers_fts_after_insert
             AFTER INSERT ON drawers WHEN new.embedding_id IS NOT NULL BEGIN
                UPDATE memories_fts SET drawer_id = (
                   SELECT MAX(d.id) FROM drawers d WHERE d.embedding_id = new.embedding_id
                )
                WHERE rowid = new.embedding_id;
             END;
             CREATE TRIGGER IF NOT EXISTS drawers_fts_after_update
             AFTER UPDATE OF embedding_id ON drawers BEGIN
                UPDATE memories_fts SET drawer_id = NULL
                WHERE rowid = old.embedding_id AND drawer_id = old.id;
                UPDATE memories_fts SET drawer_id = (
                   SELECT MAX(d.id) FROM drawers d WHERE d.embedding_id = new.embedding_id
                )
                WHERE rowid = new.embedding_id;
             END;
             CREATE TRIGGER IF NOT EXISTS drawers_fts_after_delete
             AFTER DELETE ON drawers WHEN old.embedding_id IS NOT NULL BEGIN
                UPDATE memories_fts SET drawer_id = NULL
                WHERE rowid = old.embedding_id AND drawer_id = old.id;
             END;
            ",
        )?;

        {
            let mut check_stmt = db.prepare("PRAGMA table_info(memories)")?;
            let mut has_accessed = false;
            let mut has_mtime = false;
            let mut has_metadata_json = false;
            let mut rows = check_stmt.query([])?;
            while let Some(row) = rows.next()? {
                let name: String = row.get(1)?;
                if name == "last_accessed" {
                    has_accessed = true;
                }
                if name == "source_mtime" {
                    has_mtime = true;
                }
                if name == "metadata_json" {
                    has_metadata_json = true;
                }
            }
            if !has_accessed {
                db.execute_batch(
                    "ALTER TABLE memories ADD COLUMN last_accessed INTEGER DEFAULT 0;
                     ALTER TABLE memories ADD COLUMN access_count INTEGER DEFAULT 0;
                     ALTER TABLE memories ADD COLUMN importance_score REAL DEFAULT 5.0;",
                )?;
                let now = now_unix();
                db.execute("UPDATE memories SET last_accessed = ?1", params![now])?;
            }
            if !has_mtime {
                db.execute_batch("ALTER TABLE memories ADD COLUMN source_mtime REAL;")?;
            }
            if !has_metadata_json {
                db.execute_batch("ALTER TABLE memories ADD COLUMN metadata_json TEXT;")?;
            }
        }

        Self::backfill_memories_fts(db)?;
        Ok(())
    }

    /// Backfills and repairs the FTS5 shadow index. Safe to run repeatedly.
    fn backfill_memories_fts(db: &Connection) -> Result<()> {
        db.execute_batch(
            "DELETE FROM memories_fts
             WHERE rowid NOT IN (SELECT id FROM memories);

             DELETE FROM memories_fts
             WHERE rowid IN (
                SELECT f.rowid
                FROM memories_fts f
                JOIN memories m ON m.id = f.rowid
                WHERE f.text_content IS NOT m.text_content
                   OR f.memory_id IS NOT m.id
                   OR f.drawer_id IS NOT (
                      SELECT MAX(d.id) FROM drawers d WHERE d.embedding_id = m.id
                   )
             );

             INSERT INTO memories_fts (rowid, text_content, memory_id, drawer_id)
             SELECT
                m.id,
                m.text_content,
                m.id,
                (SELECT MAX(d.id) FROM drawers d WHERE d.embedding_id = m.id)
             FROM memories m
             WHERE NOT EXISTS (
                SELECT 1 FROM memories_fts f WHERE f.rowid = m.id
             );",
        )?;
        Ok(())
    }

    pub fn new_with_embedder(
        db_path: impl AsRef<Path>,
        index_path: impl AsRef<Path>,
        embedder: Arc<Mutex<TextEmbedding>>,
    ) -> Result<Self> {
        Self::new_with_embedder_and_backend(
            db_path,
            index_path,
            embedder,
            VectorBackendKind::DEFAULT,
        )
    }

    pub fn new_with_embedder_and_backend(
        db_path: impl AsRef<Path>,
        index_path: impl AsRef<Path>,
        embedder: Arc<Mutex<TextEmbedding>>,
        vector_backend_kind: VectorBackendKind,
    ) -> Result<Self> {
        // Compatibility constructor for tests and legacy callers that already
        // own a fastembed session. Operational commands use open_for_config,
        // which can select either the local provider or openai-compat.
        let config = crate::config::MempalaceConfig::default();
        let local = crate::embedder::LocalFastEmbedder::from_existing(embedder, &config)?;
        let identity = crate::embedder::EmbedderIdentity::new(
            crate::embedding::Embedder::model_name(&local),
            crate::embedding::Embedder::dimensions(&local),
        );
        Self::new_with_provider_and_backend(
            db_path,
            index_path,
            Arc::new(local),
            identity,
            vector_backend_kind,
        )
    }

    fn new_with_provider_and_backend(
        db_path: impl AsRef<Path>,
        index_path: impl AsRef<Path>,
        embedder: Arc<dyn crate::embedding::Embedder>,
        identity: crate::embedder::EmbedderIdentity,
        vector_backend_kind: VectorBackendKind,
    ) -> Result<Self> {
        let db_path = db_path.as_ref();
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Cannot create parent directory for SQLite at {:?}", db_path)
                })?;
            }
        }

        // 2. SQLite
        let db = Connection::open(db_path)
            .with_context(|| format!("Cannot open SQLite at {:?}", db_path))?;
        Self::ensure_schema(&db)?;
        crate::embedder::validate_or_record_palace_embedder_identity(&db, &identity)?;
        let dimensions = identity.dimensions;
        if dimensions == 0 {
            return Err(anyhow!(
                "active embedder '{}' has unknown dimensions; refusing to open vector storage",
                identity.model_name
            ));
        }

        // 3. Vector backend. The usearch path preserves the historical index
        // file; alternative backends keep only an empty compatibility handle in
        // `index` and own vectors through the shared backend contract.
        let index_path = index_path.as_ref();
        let index = if vector_backend_kind == VectorBackendKind::Usearch && index_path.exists() {
            let idx = build_index(dimensions)?;
            idx.load(
                index_path
                    .to_str()
                    .ok_or_else(|| anyhow!("Non-UTF8 index path"))?,
            )
            .map_err(|e| anyhow!("Failed to load usearch index: {e}"))?;
            idx
        } else {
            build_index(dimensions)?
        };

        let backend = match vector_backend_kind {
            VectorBackendKind::Usearch => None,
            VectorBackendKind::SqliteExact => Some(crate::vector_backend::create_vector_backend(
                vector_backend_kind,
                db_path,
                dimensions,
            )?),
            VectorBackendKind::Qdrant | VectorBackendKind::Pgvector => {
                Some(crate::vector_backend::create_vector_backend(
                    vector_backend_kind,
                    index_path,
                    dimensions,
                )?)
            }
        };

        let mut vs = Self {
            embedder,
            db,
            index,
            backend,
            vector_backend_kind,
            embedding_dimensions: dimensions,
        };

        // Round 5 Fix: Watchdog - Auto-heal if index is empty but DB is not.
        // A legacy populated palace whose embedder identity is still unknown must
        // not be re-embedded implicitly: guessing the wrong model would corrupt
        // every vector while appearing to succeed. The operator first resolves
        // identity with `palace set-embedder`, then repair/rebuild can run.
        if vs.vector_len().unwrap_or(1) == 0 {
            if let Ok(count) = vs.memory_count() {
                if count > 0 {
                    let identity_known = crate::embedder::read_palace_embedder_identity(&vs.db)
                        .ok()
                        .flatten()
                        .is_some();
                    if identity_known {
                        info!("Watchdog: Index is empty but DB has {count} records. Triggering hot-repair...");
                        let _ = vs.auto_repair();
                    } else {
                        tracing::warn!(
                            "Watchdog: index is empty but DB has {count} records and no recorded embedder identity; skipping automatic re-embed. Run `mempalace palace set-embedder --model <name>` before rebuilding."
                        );
                    }
                }
            }
        }

        Ok(vs)
    }

    fn vector_backend(&self) -> &dyn VectorBackend {
        self.backend.as_deref().unwrap_or(&self.index)
    }

    /// Returns the selected vector backend kind.
    pub fn vector_backend_kind(&self) -> VectorBackendKind {
        self.vector_backend_kind
    }

    /// Insert or replace one raw vector through the selected backend.
    pub fn upsert_vector(&self, key: u64, vector: &[f32]) -> Result<()> {
        self.vector_backend().add(key, vector)
    }

    /// Delete one raw vector through the selected backend. Deletion is idempotent.
    pub fn delete_vector(&self, key: u64) -> Result<()> {
        self.vector_backend().delete(key)
    }

    /// Returns whether one vector key is present in the selected backend.
    pub fn vector_contains(&self, key: u64) -> Result<bool> {
        self.vector_backend().contains(key)
    }

    fn vector_len(&self) -> Result<usize> {
        self.vector_backend().len()
    }

    /// Search nearest vector keys through the selected backend.
    pub fn vector_search(&self, query: &[f32], limit: usize) -> Result<Vec<VectorHit>> {
        self.vector_backend().search(query, limit)
    }

    /// Search only the supplied vector keys through the selected backend.
    pub fn vector_filtered_search(
        &self,
        query: &[f32],
        limit: usize,
        allowed_keys: &[u64],
    ) -> Result<Vec<VectorHit>> {
        self.vector_backend()
            .filtered_search(query, limit, allowed_keys)
    }

    /// Re-embed every memory row into the selected vector backend.
    /// Usearch receives a fresh compatibility HNSW index; service and exact
    /// backends use their upsert contract.
    pub fn rebuild_vectors(&mut self) -> Result<usize> {
        let rows = {
            let mut stmt = self.db.prepare("SELECT id, text_content FROM memories")?;
            let mapped = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };

        if self.vector_backend_kind == VectorBackendKind::Usearch {
            let new_index = build_index(self.embedding_dimensions)?;
            let mut count = 0;
            for (id, text) in rows {
                let vector = self.embed_single(&text)?;
                VectorBackend::add(&new_index, id as u64, &vector)?;
                count += 1;
            }
            self.index = new_index;
            return Ok(count);
        }

        let mut count = 0;
        for (id, text) in rows {
            let vector = self.embed_single(&text)?;
            self.upsert_vector(id as u64, &vector)?;
            count += 1;
        }
        Ok(count)
    }

    pub fn add_memory(
        &mut self,
        text: &str,
        wing: &str,
        room: &str,
        source_file: Option<&str>,
        source_mtime: Option<f64>,
    ) -> Result<i64> {
        self.add_memory_with_metadata(text, wing, room, source_file, source_mtime, None)
    }

    /// Add one memory with optional upstream-style metadata serialized as JSON.
    ///
    /// The metadata column is additive and intentionally schemaless. Retention
    /// classification reads it without coupling the storage engine to any one
    /// producer's metadata shape.
    pub fn add_memory_with_metadata(
        &mut self,
        text: &str,
        wing: &str,
        room: &str,
        source_file: Option<&str>,
        source_mtime: Option<f64>,
        metadata_json: Option<&str>,
    ) -> Result<i64> {
        // Round 5 Fix: Enforce Quota in single-add path
        if self.memory_count()? >= MAX_TOTAL_MEMORIES {
            return Err(anyhow!(
                "Storage quota reached (max {} memories).",
                MAX_TOTAL_MEMORIES
            ));
        }

        let vector = self.embed_single(text)?;
        let valid_from = now_unix();

        self.db.execute(
            "INSERT INTO memories (text_content, wing, room, source_file, source_mtime, valid_from, last_accessed, access_count, importance_score, metadata_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 5.0, ?8)",
            params![
                text,
                wing,
                room,
                source_file,
                source_mtime,
                valid_from,
                valid_from,
                metadata_json
            ],
        )?;

        let row_id = self.db.last_insert_rowid();

        self.upsert_vector(row_id as u64, &vector)?;

        Ok(row_id)
    }

    /// Return the raw metadata JSON stored for a memory, if present.
    pub fn memory_metadata_json(&self, id: i64) -> Result<Option<String>> {
        let value = self
            .db
            .query_row(
                "SELECT metadata_json FROM memories WHERE id = ?1",
                params![id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(value.flatten())
    }

    /// Attach or replace metadata for an existing memory.
    pub fn set_memory_metadata(&self, id: i64, metadata_json: Option<&str>) -> Result<()> {
        self.db.execute(
            "UPDATE memories SET metadata_json = ?1 WHERE id = ?2",
            params![metadata_json, id],
        )?;
        Ok(())
    }

    /// Whether retention metadata marks this memory as user-authored/preserved.
    pub fn is_memory_preserved(&self, id: i64) -> Result<bool> {
        Ok(crate::retention::is_preserved_metadata_json(
            self.memory_metadata_json(id)?.as_deref(),
        ))
    }

    pub fn get_source_mtime(&self, source_file: &str) -> Result<Option<f64>> {
        let mut stmt = self.db.prepare(
            "SELECT source_mtime FROM memories WHERE source_file = ?1 ORDER BY id DESC LIMIT 1",
        )?;
        let mtime = stmt
            .query_row(params![source_file], |row| row.get::<_, Option<f64>>(0))
            .optional()?;
        Ok(mtime.flatten())
    }

    pub fn search_room(
        &self,
        query: &str,
        wing: &str,
        room: &str,
        limit: usize,
        at_time: Option<i64>,
    ) -> Result<Vec<MemoryRecord>> {
        // Delegate to the generalized filtered search.
        self.search_filtered(query, Some(wing), Some(room), limit, at_time)
    }

    fn apply_max_distance(records: &mut Vec<MemoryRecord>, max_distance: Option<f32>) {
        if let Some(cutoff) = max_distance.filter(|cutoff| *cutoff > 0.0) {
            records.retain(|record| 1.0 - record.score <= cutoff);
        }
    }

    fn hydrate_index_results(&self, keys: &[u64], distances: &[f32]) -> Result<Vec<MemoryRecord>> {
        if keys.is_empty() {
            return Ok(vec![]);
        }

        let id_placeholders: String = keys
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score
             FROM memories WHERE id IN ({id_placeholders})"
        );
        let mut stmt = self.db.prepare(&sql)?;
        let result_ids: Vec<i64> = keys.iter().map(|&key| key as i64).collect();
        let params_vec: Vec<&dyn rusqlite::ToSql> = result_ids
            .iter()
            .map(|id| id as &dyn rusqlite::ToSql)
            .collect();
        let mut record_map: std::collections::HashMap<i64, MemoryRecord> = stmt
            .query_map(params_vec.as_slice(), |row| {
                let last_accessed: i64 = row.get(7)?;
                let access_count: i64 = row.get(8)?;
                let base_score: f32 = row.get(9)?;
                Ok(MemoryRecord {
                    id: row.get(0)?,
                    text_content: row.get(1)?,
                    wing: row.get(2)?,
                    room: row.get(3)?,
                    source_file: row.get(4)?,
                    valid_from: row.get(5)?,
                    valid_to: row.get(6)?,
                    score: 0.0,
                    importance: compute_decayed_importance(base_score, last_accessed, access_count),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|r| (r.id, r))
            .collect();

        let mut ordered: Vec<MemoryRecord> = keys
            .iter()
            .zip(distances.iter())
            .filter_map(|(&key, &dist)| {
                let id = key as i64;
                record_map.remove(&id).map(|mut rec| {
                    rec.score = 1.0 - dist;
                    rec
                })
            })
            .collect();
        ordered.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(ordered)
    }

    /// Vector search with SQL-enforced deterministic filters.
    ///
    /// Wing, room, source-file, and `[since, before)` bounds reduce the
    /// candidate set in SQLite before the HNSW search. The cosine distance
    /// cutoff is applied to distances returned by the vector index (SQLite has
    /// no access to those distances).
    pub fn search_filtered_with_filters(
        &self,
        query: &str,
        wing: Option<&str>,
        room: Option<&str>,
        limit: usize,
        at_time: Option<i64>,
        filters: Option<&SearchFilters>,
    ) -> Result<Vec<MemoryRecord>> {
        let default_filters = SearchFilters::default();
        let filters = filters.unwrap_or(&default_filters);

        if wing.is_none() && room.is_none() && !filters.has_sql_filters() {
            let mut records = self.search(query, limit)?;
            Self::apply_max_distance(&mut records, filters.max_distance);
            return Ok(records);
        }
        if limit == 0 {
            return Ok(vec![]);
        }

        let at_time = at_time.unwrap_or_else(now_unix);
        let query_vector = self.embed_single(query)?;
        let mut clauses = vec![
            "valid_from <= ?".to_string(),
            "(valid_to IS NULL OR valid_to >= ?)".to_string(),
        ];
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(at_time), Box::new(at_time)];

        if let Some(w) = wing {
            clauses.push("wing = ?".to_string());
            values.push(Box::new(w.to_string()));
        }
        if let Some(r) = room {
            clauses.push("room = ?".to_string());
            values.push(Box::new(r.to_string()));
        }
        if let Some(source) = filters.source_file.as_deref() {
            clauses.push("source_file = ?".to_string());
            values.push(Box::new(source.to_string()));
        }
        if let Some(since) = filters.since_epoch {
            clauses.push("valid_from >= ?".to_string());
            values.push(Box::new(since));
        }
        if let Some(before) = filters.before_epoch {
            clauses.push("valid_from < ?".to_string());
            values.push(Box::new(before));
        }

        let sql = format!("SELECT id FROM memories WHERE {}", clauses.join(" AND "));
        let params_ref: Vec<&dyn rusqlite::ToSql> = values.iter().map(|p| p.as_ref()).collect();
        let mut stmt = self.db.prepare(&sql)?;
        let rows: Vec<i64> = stmt
            .query_map(params_ref.as_slice(), |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let candidate_ids: Vec<u64> = rows.into_iter().map(|id| id as u64).collect();
        if candidate_ids.is_empty() {
            return Ok(vec![]);
        }

        let hits = self.vector_filtered_search(&query_vector, limit, &candidate_ids)?;
        let keys: Vec<u64> = hits.iter().map(|hit| hit.key).collect();
        let distances: Vec<f32> = hits.iter().map(|hit| hit.distance).collect();
        let mut records = self.hydrate_index_results(&keys, &distances)?;
        Self::apply_max_distance(&mut records, filters.max_distance);
        Ok(records)
    }

    /// Computes the cosine distance from an embedded query to one indexed memory.
    /// Returns `None` when the memory is absent from the vector index.
    pub fn vector_distance_for_memory(&self, query_vector: &[f32], memory_id: i64) -> Option<f32> {
        if query_vector.len() != self.embedding_dimensions {
            return None;
        }
        if self.vector_backend_kind == VectorBackendKind::Usearch {
            if !self.index.contains(memory_id as u64) {
                return None;
            }
            let mut stored = vec![0.0_f32; self.embedding_dimensions];
            let found = self.index.get(memory_id as u64, &mut stored).ok()?;
            if found == 0 {
                return None;
            }
            let dot: f32 = query_vector
                .iter()
                .zip(stored.iter())
                .map(|(a, b)| a * b)
                .sum();
            let query_norm: f32 = query_vector.iter().map(|v| v * v).sum::<f32>().sqrt();
            let stored_norm: f32 = stored.iter().map(|v| v * v).sum::<f32>().sqrt();
            if query_norm == 0.0 || stored_norm == 0.0 {
                return None;
            }
            return Some(1.0 - dot / (query_norm * stored_norm));
        }
        self.vector_filtered_search(query_vector, 1, &[memory_id as u64])
            .ok()?
            .first()
            .map(|hit| hit.distance)
    }

    /// Generalized filtered search: pre-filters candidate memory IDs by an
    /// optional `wing` and/or `room` predicate in SQLite, then runs a
    /// usearch `filtered_search` over only those candidates.
    ///
    /// This is the correct entry point for any search that carries a wing
    /// filter, a room filter, or both. Callers passing `None` for both
    /// filters get the same behavior as [`search`].
    ///
    /// `search_room` is retained as a thin wrapper for benchmark/CLI
    /// compatibility; new code should prefer `search_filtered`.
    pub fn search_filtered(
        &self,
        query: &str,
        wing: Option<&str>,
        room: Option<&str>,
        limit: usize,
        at_time: Option<i64>,
    ) -> Result<Vec<MemoryRecord>> {
        // No filters → fall back to the unfiltered global search path.
        if wing.is_none() && room.is_none() {
            return self.search(query, limit);
        }

        if limit == 0 {
            return Ok(vec![]);
        }
        let at_time = at_time.unwrap_or_else(now_unix);
        let query_vector = self.embed_single(query)?;

        // Build a parameterized WHERE clause matching the supplied filters.
        // Both filters present  → `wing = ? AND room = ?`  (params: w, r, at_time)
        // Wing only             → `wing = ?`               (params: w, at_time)
        // Room only             → `room = ?`               (params: r, at_time)
        // Each branch uses sequential `?` placeholders so rusqlite's positional
        // binding lines up 1:1 with the params vector.
        let mut stmt = self.db.prepare_cached(match (wing, room) {
            (Some(_), Some(_)) => {
                "SELECT id FROM memories
                     WHERE wing = ? AND room = ?
                       AND valid_from <= ?
                       AND (valid_to IS NULL OR valid_to >= ?)"
            }
            (Some(_), None) => {
                "SELECT id FROM memories
                     WHERE wing = ?
                       AND valid_from <= ?
                       AND (valid_to IS NULL OR valid_to >= ?)"
            }
            (None, Some(_)) => {
                "SELECT id FROM memories
                     WHERE room = ?
                       AND valid_from <= ?
                       AND (valid_to IS NULL OR valid_to >= ?)"
            }
            // Unreachable: both-None returned above.
            (None, None) => unreachable!("search_filtered both-None handled early"),
        })?;

        // Each `?` in the SQL consumes one positional param. The temporal
        // guard references `at_time` twice (valid_from <= ? AND valid_to >= ?),
        // so we bind it twice.
        let rows: Vec<i64> = match (wing, room) {
            (Some(w), Some(r)) => stmt
                .query_map(params![w, r, at_time, at_time], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            (Some(w), None) => stmt
                .query_map(params![w, at_time, at_time], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            (None, Some(r)) => stmt
                .query_map(params![r, at_time, at_time], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            (None, None) => vec![],
        };

        let candidate_ids: Vec<u64> = rows.into_iter().map(|id| id as u64).collect();
        if candidate_ids.is_empty() {
            return Ok(vec![]);
        }

        let hits = self.vector_filtered_search(&query_vector, limit, &candidate_ids)?;
        let keys: Vec<u64> = hits.iter().map(|hit| hit.key).collect();
        let distances: Vec<f32> = hits.iter().map(|hit| hit.distance).collect();

        if keys.is_empty() {
            return Ok(vec![]);
        }

        let id_placeholders: String = keys
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");

        let sql = format!(
            "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score
             FROM memories WHERE id IN ({id_placeholders})"
        );

        let mut stmt = self.db.prepare(&sql)?;
        let result_ids: Vec<i64> = keys.iter().map(|&key| key as i64).collect();
        let params_vec: Vec<&dyn rusqlite::ToSql> = result_ids
            .iter()
            .map(|id| id as &dyn rusqlite::ToSql)
            .collect();

        let mut record_map: std::collections::HashMap<i64, MemoryRecord> = stmt
            .query_map(params_vec.as_slice(), |row| {
                let last_accessed: i64 = row.get(7)?;
                let access_count: i64 = row.get(8)?;
                let base_score: f32 = row.get(9)?;
                Ok(MemoryRecord {
                    id: row.get(0)?,
                    text_content: row.get(1)?,
                    wing: row.get(2)?,
                    room: row.get(3)?,
                    source_file: row.get(4)?,
                    valid_from: row.get(5)?,
                    valid_to: row.get(6)?,
                    score: 0.0,
                    importance: compute_decayed_importance(base_score, last_accessed, access_count),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|r| (r.id, r))
            .collect();

        let mut ordered: Vec<MemoryRecord> = keys
            .iter()
            .zip(distances.iter())
            .filter_map(|(&key, &dist)| {
                let id = key as i64;
                record_map.remove(&id).map(|mut rec| {
                    rec.score = 1.0 - dist;
                    rec
                })
            })
            .collect();

        ordered.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(ordered)
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<MemoryRecord>> {
        if limit == 0 {
            return Ok(vec![]);
        }
        let query_vector = self.embed_single(query)?;

        let hits = self.vector_search(&query_vector, limit)?;
        let keys: Vec<u64> = hits.iter().map(|hit| hit.key).collect();
        let distances: Vec<f32> = hits.iter().map(|hit| hit.distance).collect();

        if keys.is_empty() {
            return Ok(vec![]);
        }

        let id_placeholders: String = keys
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");

        let sql = format!(
            "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score
             FROM memories WHERE id IN ({id_placeholders})"
        );

        let mut stmt = self.db.prepare(&sql)?;
        let result_ids: Vec<i64> = keys.iter().map(|&key| key as i64).collect();
        let params_vec: Vec<&dyn rusqlite::ToSql> = result_ids
            .iter()
            .map(|id| id as &dyn rusqlite::ToSql)
            .collect();

        let mut record_map: std::collections::HashMap<i64, MemoryRecord> = stmt
            .query_map(params_vec.as_slice(), |row| {
                let last_accessed: i64 = row.get(7)?;
                let access_count: i64 = row.get(8)?;
                let base_score: f32 = row.get(9)?;
                Ok(MemoryRecord {
                    id: row.get(0)?,
                    text_content: row.get(1)?,
                    wing: row.get(2)?,
                    room: row.get(3)?,
                    source_file: row.get(4)?,
                    valid_from: row.get(5)?,
                    valid_to: row.get(6)?,
                    score: 0.0,
                    importance: compute_decayed_importance(base_score, last_accessed, access_count),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|r| (r.id, r))
            .collect();

        let mut ordered: Vec<MemoryRecord> = keys
            .iter()
            .zip(distances.iter())
            .filter_map(|(&key, &dist)| {
                let id = key as i64;
                record_map.remove(&id).map(|mut rec| {
                    rec.score = 1.0 - dist;
                    rec
                })
            })
            .collect();

        ordered.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(ordered)
    }

    pub fn get_memories(
        &self,
        wing: Option<&str>,
        room: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>> {
        let capped_limit = limit.min(10_000) as i64;
        let (sql, params_dyn): (String, Vec<Box<dyn rusqlite::ToSql>>) = match (wing, room) {
            (Some(w), Some(r)) => (
                "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score FROM memories WHERE wing = ?1 AND room = ?2 ORDER BY valid_from DESC LIMIT ?3".to_string(),
                vec![Box::new(w.to_string()) as Box<dyn rusqlite::ToSql>, Box::new(r.to_string()), Box::new(capped_limit)],
            ),
            (Some(w), None) => (
                "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score FROM memories WHERE wing = ?1 ORDER BY valid_from DESC LIMIT ?2".to_string(),
                vec![Box::new(w.to_string()) as Box<dyn rusqlite::ToSql>, Box::new(capped_limit)],
            ),
            (None, Some(r)) => (
                "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score FROM memories WHERE room = ?1 ORDER BY valid_from DESC LIMIT ?2".to_string(),
                vec![Box::new(r.to_string()) as Box<dyn rusqlite::ToSql>, Box::new(capped_limit)],
            ),
            (None, None) => (
                "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score FROM memories ORDER BY valid_from DESC LIMIT ?1".to_string(),
                vec![Box::new(capped_limit) as Box<dyn rusqlite::ToSql>],
            ),
        };
        let mut stmt = self.db.prepare(&sql)?;
        let params_ref: Vec<&dyn rusqlite::ToSql> = params_dyn.iter().map(|p| p.as_ref()).collect();
        let records = stmt
            .query_map(params_ref.as_slice(), |row| {
                let last_accessed: i64 = row.get(7)?;
                let access_count: i64 = row.get(8)?;
                let base_score: f32 = row.get(9)?;
                Ok(MemoryRecord {
                    id: row.get(0)?,
                    text_content: row.get(1)?,
                    wing: row.get(2)?,
                    room: row.get(3)?,
                    source_file: row.get(4)?,
                    valid_from: row.get(5)?,
                    valid_to: row.get(6)?,
                    score: 0.0,
                    importance: compute_decayed_importance(base_score, last_accessed, access_count),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(records)
    }

    /// Iterate over memories in fixed-size chunks.
    ///
    /// Returns a `Vec` of `Result<Vec<MemoryRecord>>` — each element is one
    /// chunk of at most `chunk_size` records.  The caller iterates the outer
    /// vec and processes each inner vec in turn.
    pub fn get_memories_chunked(
        &self,
        wing: Option<&str>,
        room: Option<&str>,
        chunk_size: usize,
    ) -> Vec<Result<Vec<MemoryRecord>>> {
        let chunk_size = chunk_size.max(1) as i64;
        let mut chunks = Vec::new();
        let mut offset = 0i64;
        loop {
            let (sql, params_dyn): (String, Vec<Box<dyn rusqlite::ToSql>>) = match (wing, room) {
                (Some(w), Some(r)) => (
                    "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score FROM memories WHERE wing = ?1 AND room = ?2 ORDER BY id ASC LIMIT ?3 OFFSET ?4".to_string(),
                    vec![Box::new(w.to_string()) as Box<dyn rusqlite::ToSql>, Box::new(r.to_string()), Box::new(chunk_size), Box::new(offset)],
                ),
                (Some(w), None) => (
                    "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score FROM memories WHERE wing = ?1 ORDER BY id ASC LIMIT ?2 OFFSET ?3".to_string(),
                    vec![Box::new(w.to_string()) as Box<dyn rusqlite::ToSql>, Box::new(chunk_size), Box::new(offset)],
                ),
                (None, Some(r)) => (
                    "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score FROM memories WHERE room = ?1 ORDER BY id ASC LIMIT ?2 OFFSET ?3".to_string(),
                    vec![Box::new(r.to_string()) as Box<dyn rusqlite::ToSql>, Box::new(chunk_size), Box::new(offset)],
                ),
                (None, None) => (
                    "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score FROM memories ORDER BY id ASC LIMIT ?1 OFFSET ?2".to_string(),
                    vec![Box::new(chunk_size) as Box<dyn rusqlite::ToSql>, Box::new(offset)],
                ),
            };
            let result = (|| -> Result<Vec<MemoryRecord>> {
                let mut stmt = self.db.prepare(&sql)?;
                let params_ref: Vec<&dyn rusqlite::ToSql> =
                    params_dyn.iter().map(|p| p.as_ref()).collect();
                let records = stmt
                    .query_map(params_ref.as_slice(), |row| {
                        let last_accessed: i64 = row.get(7)?;
                        let access_count: i64 = row.get(8)?;
                        let base_score: f32 = row.get(9)?;
                        Ok(MemoryRecord {
                            id: row.get(0)?,
                            text_content: row.get(1)?,
                            wing: row.get(2)?,
                            room: row.get(3)?,
                            source_file: row.get(4)?,
                            valid_from: row.get(5)?,
                            valid_to: row.get(6)?,
                            score: 0.0,
                            importance: compute_decayed_importance(
                                base_score,
                                last_accessed,
                                access_count,
                            ),
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(records)
            })();
            let is_empty = match &result {
                Ok(v) => v.is_empty(),
                Err(_) => true,
            };
            chunks.push(result);
            if is_empty {
                break;
            }
            offset += chunk_size;
        }
        chunks
    }

    pub fn get_all_ids(&self, wing: Option<&str>) -> Result<Vec<i64>> {
        if let Some(w) = wing {
            let mut stmt = self.db.prepare("SELECT id FROM memories WHERE wing = ?1")?;
            let ids = stmt
                .query_map(params![w], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            Ok(ids)
        } else {
            let mut stmt = self.db.prepare("SELECT id FROM memories")?;
            let ids = stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            Ok(ids)
        }
    }

    pub fn get_memory_by_id(&self, id: i64) -> Result<MemoryRecord> {
        self.db.query_row(
            "SELECT id, text_content, wing, room, source_file, valid_from, valid_to, last_accessed, access_count, importance_score FROM memories WHERE id = ?1",
            params![id],
            |row| {
                let last_accessed: i64 = row.get(7)?;
                let access_count: i64 = row.get(8)?;
                let base_score: f32 = row.get(9)?;
                Ok(MemoryRecord {
                    id: row.get(0)?,
                    text_content: row.get(1)?,
                    wing: row.get(2)?,
                    room: row.get(3)?,
                    source_file: row.get(4)?,
                    valid_from: row.get(5)?,
                    valid_to: row.get(6)?,
                    score: 0.0,
                    importance: compute_decayed_importance(base_score, last_accessed, access_count),
                })
            },
        ).context("Memory not found")
    }

    pub fn update_memory_summary(&self, id: i64, new_summary: &str) -> Result<()> {
        self.db.execute(
            "UPDATE memories SET text_content = ?1 WHERE id = ?2",
            params![new_summary, id],
        )?;
        Ok(())
    }

    pub fn touch_memory(&self, id: i64) -> Result<()> {
        let now = now_unix();
        self.db.execute(
            "UPDATE memories SET access_count = access_count + 1, last_accessed = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        Ok(())
    }

    pub fn delete_memory(&self, id: i64) -> Result<()> {
        self.db
            .execute("DELETE FROM memories WHERE id = ?1", params![id])?;
        self.delete_vector(id as u64)?;
        Ok(())
    }

    pub fn has_source_file(&self, source_file: &str) -> Result<bool> {
        let count: i64 = self.db.query_row(
            "SELECT COUNT(*) FROM memories WHERE source_file = ?1 LIMIT 1",
            params![source_file],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn get_wings_rooms(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .db
            .prepare("SELECT DISTINCT wing, room FROM memories ORDER BY wing, room")?;
        let pairs = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(pairs)
    }

    pub fn auto_repair(&mut self) -> Result<usize> {
        let db_ids: Vec<i64> = self
            .get_all_ids(None)
            .context("Failed to get IDs for repair")?;
        let mut repaired = 0;

        for id in db_ids {
            if !self.vector_contains(id as u64)? {
                let record = self.get_memory_by_id(id)?;
                let vector = self.embed_single(&record.text_content)?;
                self.upsert_vector(id as u64, &vector)?;
                repaired += 1;
            }
        }

        if repaired > 0 {
            info!("Auto-repair synced {repaired} memories from DB to index");
        }
        Ok(repaired)
    }

    /// Saves the usearch index to the unified path resolved from `config`.
    pub fn save_index_for_config(&self, config: &crate::config::MempalaceConfig) -> Result<()> {
        self.save_index(config.vectors_index_path())
    }

    /// Reads a key from `palace_meta`.
    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        self.db
            .query_row(
                "SELECT value FROM palace_meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .context("Failed to read palace_meta")
    }

    /// Upserts a key/value entry in `palace_meta`.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db
            .execute(
                "INSERT OR REPLACE INTO palace_meta (key, value) VALUES (?1, ?2)",
                params![key, value],
            )
            .context("Failed to write palace_meta")?;
        Ok(())
    }

    /// Returns the recorded embedder model name, if present.
    pub fn embedder_model(&self) -> Result<Option<String>> {
        self.get_meta("embedder_model")
    }

    /// Returns the recorded vector dimensions, if present and numeric.
    pub fn embedder_dimensions(&self) -> Result<Option<usize>> {
        Ok(self.get_meta("dimensions")?.and_then(|s| s.parse().ok()))
    }

    pub fn save_index(&self, index_path: impl AsRef<Path>) -> Result<()> {
        if self.vector_backend_kind != VectorBackendKind::Usearch {
            return Ok(());
        }
        let index_path = index_path.as_ref();
        if let Some(parent) = index_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "Cannot create parent directory for usearch index at {:?}",
                        index_path
                    )
                })?;
            }
        }
        let path = index_path
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 path"))?;
        self.index
            .save(path)
            .map_err(|e| anyhow!("Save failed: {e}"))?;
        Ok(())
    }

    pub fn memory_count(&self) -> Result<u64> {
        self.db
            .query_row("SELECT COUNT(*) FROM memories", [], |row| {
                row.get::<_, i64>(0)
            })
            .map(|n| n as u64)
            .context("Count failed")
    }

    pub fn index_size(&self) -> usize {
        self.vector_len().unwrap_or(0)
    }

    pub fn embed_single(&self, text: &str) -> Result<Vec<f32>> {
        let safe_text = text.chars().take(8192).collect::<String>();
        let vec = self
            .embedder
            .embed(&safe_text)
            .context("configured embedding provider failed")?;
        if vec.len() != self.embedding_dimensions {
            return Err(anyhow!(
                "Embedding dimension mismatch: palace expects {} dimensions, active embedder produced {}",
                self.embedding_dimensions,
                vec.len()
            ));
        }
        Ok(vec)
    }

    /// Embed multiple texts in a single batch for performance.
    pub fn embed_batch(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        let safe_texts: Vec<String> = texts
            .into_iter()
            .map(|t| t.chars().take(8192).collect::<String>())
            .collect();
        let embeddings = self
            .embedder
            .embed_batch(&safe_texts)
            .context("configured embedding provider batch failed")?;
        if embeddings.len() != safe_texts.len() {
            return Err(anyhow!(
                "embedding provider returned {} vectors for {} inputs",
                embeddings.len(),
                safe_texts.len()
            ));
        }
        for vector in &embeddings {
            if vector.len() != self.embedding_dimensions {
                return Err(anyhow!(
                    "Embedding dimension mismatch: palace expects {} dimensions, active embedder produced {}",
                    self.embedding_dimensions,
                    vector.len()
                ));
            }
        }
        Ok(embeddings)
    }

    /// Add multiple memories in a batch, using batch embedding and a single transaction.
    pub fn add_memories_batch(
        &mut self,
        texts: Vec<String>,
        wings: Vec<String>,
        rooms: Vec<String>,
        source_files: Vec<Option<String>>,
        source_mtimes: Vec<Option<f64>>,
    ) -> Result<Vec<i64>> {
        self.add_memories_batch_with_metadata(
            texts,
            wings,
            rooms,
            source_files,
            source_mtimes,
            None,
        )
    }

    /// Batch-add memories with optional serialized metadata for each row.
    pub fn add_memories_batch_with_metadata(
        &mut self,
        texts: Vec<String>,
        wings: Vec<String>,
        rooms: Vec<String>,
        source_files: Vec<Option<String>>,
        source_mtimes: Vec<Option<f64>>,
        metadata_jsons: Option<Vec<Option<String>>>,
    ) -> Result<Vec<i64>> {
        let metadata_jsons = metadata_jsons.unwrap_or_else(|| vec![None; texts.len()]);
        let n = texts.len();
        if n == 0 {
            return Ok(vec![]);
        }

        // Guard: Storage Quota
        if self.memory_count()? + (n as u64) > MAX_TOTAL_MEMORIES {
            return Err(anyhow!(
                "Batch addition would exceed storage quota (max {} memories).",
                MAX_TOTAL_MEMORIES
            ));
        }

        if n != wings.len()
            || n != rooms.len()
            || n != source_files.len()
            || n != source_mtimes.len()
            || n != metadata_jsons.len()
        {
            return Err(anyhow!("Batch input lengths do not match"));
        }

        // 1. Batch Embed
        let vectors = self.embed_batch(texts.clone())?;

        // 2. Database Transaction
        let valid_from = now_unix();
        let mut ids = Vec::with_capacity(n);

        let tx = self.db.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO memories (text_content, wing, room, source_file, source_mtime, valid_from, last_accessed, access_count, importance_score, metadata_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 5.0, ?8)",
            )?;

            for i in 0..n {
                stmt.execute(params![
                    texts[i],
                    wings[i],
                    rooms[i],
                    source_files[i],
                    source_mtimes[i],
                    valid_from,
                    valid_from,
                    metadata_jsons[i]
                ])?;
                ids.push(tx.last_insert_rowid());
            }
        }
        tx.commit()?;

        // 4. Index Update
        for i in 0..n {
            self.upsert_vector(ids[i] as u64, &vectors[i])?;
        }

        Ok(ids)
    }
}

impl Drop for VectorStorage {
    fn drop(&mut self) {
        let _ = self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_initialization() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("db.sqlite");
        let index_path = dir.path().join("index.usearch");
        let vs = VectorStorage::new(&db_path, &index_path).unwrap();
        assert_eq!(vs.memory_count().unwrap(), 0);
    }

    #[test]
    fn test_add_memory() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("db.sqlite");
        let index_path = dir.path().join("index.usearch");
        let mut vs = VectorStorage::new(&db_path, &index_path).unwrap();

        let id = vs
            .add_memory("test memory", "wing1", "room1", None, None)
            .unwrap();
        assert!(id > 0);
        assert_eq!(vs.memory_count().unwrap(), 1);

        let mem = vs.get_memory_by_id(id).unwrap();
        assert_eq!(mem.text_content, "test memory");
    }

    #[test]
    fn test_add_memories_batch_quota() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("db.sqlite");
        let index_path = dir.path().join("index.usearch");
        let mut vs = VectorStorage::new(&db_path, &index_path).unwrap();

        let texts = vec!["mem1".to_string(), "mem2".to_string()];
        let wings = vec!["w".to_string(), "w".to_string()];
        let rooms = vec!["r".to_string(), "r".to_string()];
        let sources = vec![None, None];
        let times = vec![None, None];

        let ids = vs
            .add_memories_batch(texts, wings, rooms, sources, times)
            .unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(vs.memory_count().unwrap(), 2);
    }

    #[test]
    fn test_delete_memory() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("db.sqlite");
        let index_path = dir.path().join("index.usearch");
        let mut vs = VectorStorage::new(&db_path, &index_path).unwrap();

        let id = vs.add_memory("delete me", "w", "r", None, None).unwrap();
        vs.delete_memory(id).unwrap();
        assert!(vs.get_memory_by_id(id).is_err());
    }

    #[test]
    fn test_search_failures() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("db.sqlite");
        let index_path = dir.path().join("index.usearch");
        let vs = VectorStorage::new(&db_path, &index_path).unwrap();

        // Search should return empty vector for unknown room/query
        let results = vs.search_room("query", "none", "none", 1, None).unwrap();
        assert!(results.is_empty());

        let results = vs.search("unknown", 1).unwrap();
        assert!(results.is_empty());
    }

    /// Regression test for the wing-filter defect: searching with a wing
    /// filter but no room filter must only return memories from that wing.
    /// Previously the `_` arm in searcher.rs/storage.rs fell through to the
    /// unfiltered global `search()`, leaking cross-wing results.
    #[test]
    fn test_search_filtered_wing_only() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("db.sqlite");
        let index_path = dir.path().join("index.usearch");
        let mut vs = VectorStorage::new(&db_path, &index_path).unwrap();

        // Seed two wings with distinct content.
        vs.add_memory("rust async tokio runtime", "rust", "async", None, None)
            .unwrap();
        vs.add_memory("python django web framework", "python", "web", None, None)
            .unwrap();
        vs.add_memory(
            "rust ownership lifetimes borrow",
            "rust",
            "ownership",
            None,
            None,
        )
        .unwrap();

        // Wing-only filter: must return ONLY rust-wing memories.
        let results = vs
            .search_filtered("programming language", Some("rust"), None, 10, None)
            .unwrap();
        assert!(
            !results.is_empty(),
            "wing filter should not drop all results"
        );
        for r in &results {
            assert_eq!(
                r.wing, "rust",
                "wing filter leaked: got wing '{}', expected 'rust'",
                r.wing
            );
        }

        // Wing-only filter for the other wing.
        let results_py = vs
            .search_filtered("programming language", Some("python"), None, 10, None)
            .unwrap();
        assert!(!results_py.is_empty());
        for r in &results_py {
            assert_eq!(r.wing, "python");
        }

        // No filter → global search returns memories from both wings.
        let results_all = vs
            .search_filtered("programming language", None, None, 10, None)
            .unwrap();
        assert!(results_all.len() >= 2);

        // Room-only filter: must return ONLY memories from that room.
        let results_room = vs
            .search_filtered("programming", None, Some("async"), 10, None)
            .unwrap();
        assert!(!results_room.is_empty());
        for r in &results_room {
            assert_eq!(r.room, "async");
        }

        // Non-existent wing → empty results (not a global leak).
        let results_empty = vs
            .search_filtered("programming", Some("nonexistent"), None, 10, None)
            .unwrap();
        assert!(results_empty.is_empty());
    }
}

#[cfg(test)]
mod extra_tests {
    include!("vector_storage_extra_tests.rs");
}
