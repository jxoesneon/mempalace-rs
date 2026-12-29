//! Vector-index backend contract.
//!
//! This module intentionally operates on already-computed vectors. Text
//! embedding, memory metadata, temporal filtering, and document hydration stay
//! in `vector_storage`; backends only own vector insertion, cosine-neighbor
//! search, key-filtered search, and deletion.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use anyhow::{anyhow, Context, Result};
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

/// One vector-neighbor result expressed as cosine distance (lower is closer).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorHit {
    pub key: u64,
    pub distance: f32,
}

/// Shared vector storage contract implemented by every vector backend.
///
/// Semantics are deliberately small and deterministic:
///
/// * vectors are one-dimensional, finite, and exactly `dimensions()` wide;
/// * `add` inserts or replaces the vector for `key`;
/// * distances are cosine distances in the inclusive range `[0, 2]`;
/// * results are ordered nearest-first, with key order as the deterministic
///   tie-breaker where the backend exposes ties;
/// * `filtered_search` is the same nearest-neighbor search restricted to
///   `allowed_keys`;
/// * `delete` is idempotent.
pub trait VectorBackend: Send + Sync {
    fn dimensions(&self) -> usize;
    fn len(&self) -> Result<usize>;
    fn contains(&self, key: u64) -> Result<bool>;
    fn add(&self, key: u64, vector: &[f32]) -> Result<()>;
    fn search(&self, query: &[f32], limit: usize) -> Result<Vec<VectorHit>>;
    fn filtered_search(
        &self,
        query: &[f32],
        limit: usize,
        allowed_keys: &[u64],
    ) -> Result<Vec<VectorHit>>;
    fn delete(&self, key: u64) -> Result<()>;

    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// Supported backend identifiers used by configuration and factory plumbing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VectorBackendKind {
    Usearch,
    SqliteExact,
    Qdrant,
    Pgvector,
}

impl VectorBackendKind {
    pub const DEFAULT: Self = Self::Usearch;

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usearch => "usearch",
            Self::SqliteExact => "sqlite_exact",
            Self::Qdrant => "qdrant",
            Self::Pgvector => "pgvector",
        }
    }
}

impl fmt::Display for VectorBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VectorBackendKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let normalized = value.trim().to_ascii_lowercase().replace('-', "_");
        match normalized.as_str() {
            "" | "usearch" | "hnsw" => Ok(Self::Usearch),
            "sqlite" | "sqlite_exact" | "sqliteexact" => Ok(Self::SqliteExact),
            "qdrant" => Ok(Self::Qdrant),
            "pgvector" | "postgres" | "postgres_pgvector" => Ok(Self::Pgvector),
            other => Err(anyhow!(
                "unsupported vector backend '{other}' (expected usearch, sqlite_exact, qdrant, or pgvector)"
            )),
        }
    }
}

/// Validate one vector against the backend contract.
pub fn validate_vector(dimensions: usize, vector: &[f32]) -> Result<()> {
    if dimensions == 0 {
        return Err(anyhow!("vector backend dimensions must be positive"));
    }
    if vector.len() != dimensions {
        return Err(anyhow!(
            "vector dimension mismatch: backend expects {dimensions}, got {}",
            vector.len()
        ));
    }
    if vector.iter().any(|v| !v.is_finite()) {
        return Err(anyhow!("vector contains NaN or infinite values"));
    }
    Ok(())
}

/// Exact cosine distance using the same clamped zero-vector semantics as the
/// upstream sqlite_exact backend: a zero denominator is distance 1.0.
pub fn cosine_distance(query: &[f32], vector: &[f32]) -> f32 {
    debug_assert_eq!(query.len(), vector.len());
    let mut dot = 0.0f64;
    let mut query_norm = 0.0f64;
    let mut vector_norm = 0.0f64;
    for (&q, &v) in query.iter().zip(vector) {
        let q = f64::from(q);
        let v = f64::from(v);
        dot += q * v;
        query_norm += q * q;
        vector_norm += v * v;
    }
    let denominator = query_norm.sqrt() * vector_norm.sqrt();
    if denominator <= 0.0 {
        return 1.0;
    }
    let cosine = (dot / denominator).clamp(-1.0, 1.0);
    (1.0 - cosine) as f32
}

/// Deterministically order hits nearest-first and by key for exact ties.
pub fn sort_hits(hits: &mut [VectorHit]) {
    hits.sort_by(|a, b| {
        a.distance
            .total_cmp(&b.distance)
            .then_with(|| a.key.cmp(&b.key))
    });
}

/// Build an in-memory usearch index with MemPalace's cosine HNSW parameters.
pub fn build_usearch_index(dimensions: usize) -> Result<Index> {
    let options = IndexOptions {
        dimensions,
        metric: MetricKind::Cos,
        quantization: ScalarKind::F32,
        connectivity: 16,
        expansion_add: 128,
        expansion_search: 64,
        ..Default::default()
    };
    Index::new(&options).map_err(|e| anyhow!("usearch index creation failed: {e}"))
}

/// Open a persistent usearch index, loading an existing file when present.
pub fn open_usearch_index(path: impl AsRef<Path>, dimensions: usize) -> Result<Index> {
    let path = path.as_ref();
    let index = build_usearch_index(dimensions)?;
    if path.exists() {
        let utf8 = path
            .to_str()
            .ok_or_else(|| anyhow!("non-UTF8 usearch index path"))?;
        index
            .load(utf8)
            .map_err(|e| anyhow!("failed to load usearch index at {utf8}: {e}"))?;
    }
    Ok(index)
}

fn hits_from_usearch(matches: usearch::ffi::Matches) -> Vec<VectorHit> {
    let mut hits: Vec<VectorHit> = matches
        .keys
        .iter()
        .copied()
        .zip(matches.distances.iter().copied())
        .map(|(key, distance)| VectorHit { key, distance })
        .collect();
    sort_hits(&mut hits);
    hits
}

impl VectorBackend for Index {
    fn dimensions(&self) -> usize {
        Index::dimensions(self)
    }

    fn len(&self) -> Result<usize> {
        Ok(Index::size(self))
    }

    fn contains(&self, key: u64) -> Result<bool> {
        Ok(Index::contains(self, key))
    }

    fn add(&self, key: u64, vector: &[f32]) -> Result<()> {
        validate_vector(Index::dimensions(self), vector)?;
        // usearch rejects duplicate keys in a unique index. The backend
        // contract is upsert semantics, so remove an existing key first.
        if Index::contains(self, key) {
            Index::remove(self, key).map_err(|e| anyhow!("usearch replace remove failed: {e}"))?;
        }
        let needed = Index::size(self) + 1;
        if needed > Index::capacity(self) {
            Index::reserve(self, (needed * 2).max(64))
                .map_err(|e| anyhow!("usearch reserve failed: {e}"))?;
        }
        Index::add(self, key, vector).map_err(|e| anyhow!("usearch add failed: {e}"))
    }

    fn search(&self, query: &[f32], limit: usize) -> Result<Vec<VectorHit>> {
        validate_vector(Index::dimensions(self), query)?;
        if limit == 0 || Index::size(self) == 0 {
            return Ok(Vec::new());
        }
        let matches =
            Index::search(self, query, limit).map_err(|e| anyhow!("usearch search failed: {e}"))?;
        Ok(hits_from_usearch(matches))
    }

    fn filtered_search(
        &self,
        query: &[f32],
        limit: usize,
        allowed_keys: &[u64],
    ) -> Result<Vec<VectorHit>> {
        validate_vector(Index::dimensions(self), query)?;
        if limit == 0 || allowed_keys.is_empty() || Index::size(self) == 0 {
            return Ok(Vec::new());
        }
        let allowed: HashSet<u64> = allowed_keys.iter().copied().collect();
        let matches = Index::filtered_search(self, query, limit, |key| allowed.contains(&key))
            .map_err(|e| anyhow!("usearch filtered_search failed: {e}"))?;
        Ok(hits_from_usearch(matches))
    }

    fn delete(&self, key: u64) -> Result<()> {
        Index::remove(self, key).map_err(|e| anyhow!("usearch remove failed: {e}"))?;
        Ok(())
    }
}

/// Construct the backend selected by `MempalaceConfig`.
///
/// `sqlite_exact` shares the relational vectors SQLite file, matching the
/// upstream single-file exact-backend posture; usearch uses the persistent
/// HNSW index path. Service backends ignore local paths and resolve their
/// connection settings exclusively from their explicit service environment.
pub fn create_vector_backend_for_config(
    config: &crate::config::MempalaceConfig,
    dimensions: usize,
) -> Result<Box<dyn VectorBackend>> {
    let kind = config.vector_backend_kind()?;
    let path = match kind {
        VectorBackendKind::SqliteExact => config.vectors_db_path(),
        _ => config.vectors_index_path(),
    };
    create_vector_backend(kind, path, dimensions)
}

/// Construct a backend implementation for persistence/service configuration.
///
/// Local backends use `vector_path`; service backends read only their explicit
/// `MEMPALACE_*` service environment and return an error when it is absent.
pub fn create_vector_backend(
    kind: VectorBackendKind,
    vector_path: impl AsRef<Path>,
    dimensions: usize,
) -> Result<Box<dyn VectorBackend>> {
    match kind {
        VectorBackendKind::Usearch => Ok(Box::new(open_usearch_index(vector_path, dimensions)?)),
        VectorBackendKind::SqliteExact => Ok(Box::new(
            crate::backends::sqlite_exact::SqliteExactBackend::open(vector_path, dimensions)
                .context("failed to open sqlite_exact vector backend")?,
        )),
        VectorBackendKind::Qdrant => {
            #[cfg(feature = "qdrant")]
            {
                crate::backends::qdrant::QdrantBackend::from_env(dimensions)?
                    .map(|backend| Box::new(backend) as Box<dyn VectorBackend>)
                    .ok_or_else(|| {
                        anyhow!("qdrant backend selected but MEMPALACE_QDRANT_URL is not set")
                    })
            }
            #[cfg(not(feature = "qdrant"))]
            {
                let _ = vector_path;
                let _ = dimensions;
                Err(anyhow!(
                    "qdrant backend selected but the crate was built without the 'qdrant' feature"
                ))
            }
        }
        VectorBackendKind::Pgvector => {
            #[cfg(feature = "pgvector")]
            {
                crate::backends::pgvector::PgVectorBackend::from_env(dimensions)?
                    .map(|backend| Box::new(backend) as Box<dyn VectorBackend>)
                    .ok_or_else(|| {
                        anyhow!("pgvector backend selected but MEMPALACE_PGVECTOR_DSN is not set")
                    })
            }
            #[cfg(not(feature = "pgvector"))]
            {
                let _ = vector_path;
                let _ = dimensions;
                Err(anyhow!(
                    "pgvector backend selected but the crate was built without the 'pgvector' feature"
                ))
            }
        }
    }
}
