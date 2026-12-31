//! Configured embedding providers and palace embedder-identity metadata.
//!
//! The local-first default remains MiniLM through fastembed. OpenAI-compatible
//! HTTP embedding is strictly opt-in through configuration; resolving settings
//! never performs network I/O. GPU execution providers are optional upstream
//! acceleration hooks: fastembed/ort expose CUDA, CoreML, and DirectML provider
//! types, but those require platform-specific ONNX Runtime deployments that are
//! not verified by this crate's CI. The operational runtime therefore keeps the
//! deterministic CPU/default ONNX path; `embedding_device` remains parsed
//! configuration for a future validated opt-in, while `embedding_threads` is
//! wired locally. Accelerator requests never change the vector identity.

use anyhow::{anyhow, Context, Result};
use fastembed::{EmbeddingModel, TextEmbedding};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

use crate::embedder_factory::{parse_fastembed_model, EmbedderFactory};
use crate::embedding::Embedder;

/// The embedder identity persisted in `palace_meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedderIdentity {
    pub model_name: String,
    pub dimensions: usize,
}

impl EmbedderIdentity {
    pub fn new(model_name: impl Into<String>, dimensions: usize) -> Self {
        Self {
            model_name: model_name.into(),
            dimensions,
        }
    }
}

/// Canonical operational model name stored in palace metadata.
///
/// Upstream records user-facing aliases (`minilm`, `embeddinggemma`,
/// `openai-compat`) rather than implementation-specific class or variant
/// names. Concrete fastembed variants remain supported for advanced users and
/// are normalized when they are exact spellings of those aliases.
pub fn canonical_embedding_model_name(name: &str) -> String {
    let normalized = name.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "minilm" | "allminilml6v2" | "all-minilm-l6-v2" => "minilm".into(),
        "embeddinggemma"
        | "embeddinggemma300m"
        | "embeddinggemma300mq4"
        | "embeddinggemma300mq" => "embeddinggemma".into(),
        "openai" | "openai-compat" | "openai_compat" => "openai-compat".into(),
        other => other.into(),
    }
}

/// Output width for a local fastembed model after model-specific adaptation.
///
/// fastembed reports EmbeddingGemma300M's native 768-wide sentence embedding.
/// Upstream deliberately uses its Matryoshka representation truncated to the
/// palace width (384 by default) and then L2-normalizes the truncated vector.
/// That resolves the apparent metadata conflict: 768 is the native model width,
/// not the palace vector width.
pub fn fastembed_output_dimensions(
    model: &EmbeddingModel,
    native_dimensions: usize,
    configured_dimensions: usize,
) -> Result<usize> {
    if configured_dimensions == 0 {
        return Err(anyhow!("embedding dimensions must be positive"));
    }
    if is_embeddinggemma_model(model) {
        if configured_dimensions == crate::config::DEFAULT_EMBEDDING_DIMENSIONS {
            return Ok(configured_dimensions);
        }
        return Err(anyhow!(
            "Embedding dimension mismatch: embeddinggemma is upstream-compatible only at its {}-dimensional Matryoshka width (native width {native_dimensions}), but configuration requests {configured_dimensions}",
            crate::config::DEFAULT_EMBEDDING_DIMENSIONS
        ));
    }
    if configured_dimensions != native_dimensions {
        return Err(anyhow!(
            "Embedding dimension mismatch: local fastembed model produces {native_dimensions} dimensions, but configuration requests {configured_dimensions}"
        ));
    }
    Ok(native_dimensions)
}

fn is_embeddinggemma_model(model: &EmbeddingModel) -> bool {
    matches!(
        model,
        EmbeddingModel::EmbeddingGemma300M
            | EmbeddingModel::EmbeddingGemma300MQ4
            | EmbeddingModel::EmbeddingGemma300MQ
    )
}

/// Local fastembed adapter exposing the object-safe embedding contract used by
/// vector storage. It owns the model-specific output adaptation described above.
pub struct LocalFastEmbedder {
    inner: Arc<Mutex<TextEmbedding>>,
    model_name: String,
    native_dimensions: usize,
    dimensions: usize,
}

impl LocalFastEmbedder {
    pub fn from_config(config: &crate::config::MempalaceConfig) -> Result<Self> {
        let fastembed_name = config.fastembed_model_name();
        let inner = EmbedderFactory::get_embedder_for_model(&fastembed_name)?;
        Self::from_existing(inner, config)
    }

    pub fn from_existing(
        inner: Arc<Mutex<TextEmbedding>>,
        config: &crate::config::MempalaceConfig,
    ) -> Result<Self> {
        let fastembed_name = config.fastembed_model_name();
        let (model, native_dimensions) = parse_fastembed_model(&fastembed_name)?;
        let dimensions =
            fastembed_output_dimensions(&model, native_dimensions, config.embedding_dimensions)?;
        Ok(Self {
            inner,
            model_name: canonical_embedding_model_name(&config.embedding_model),
            native_dimensions,
            dimensions,
        })
    }

    fn adapt_vector(&self, mut vector: Vec<f32>) -> Result<Vec<f32>> {
        if vector.len() == self.native_dimensions && self.dimensions < self.native_dimensions {
            vector.truncate(self.dimensions);
            crate::embedding::normalize_vector(&mut vector);
        }
        if vector.len() != self.dimensions {
            return Err(anyhow!(
                "Embedding dimension mismatch: active embedder '{}' produced {} dimensions, palace expects {}. Rebuild the palace index or choose a compatible model.",
                self.model_name,
                vector.len(),
                self.dimensions
            ));
        }
        if vector.iter().any(|v| !v.is_finite()) {
            return Err(anyhow!(
                "active embedder '{}' produced NaN or infinite vector values",
                self.model_name
            ));
        }
        Ok(vector)
    }
}

impl Embedder for LocalFastEmbedder {
    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let mut vectors = self.embed_batch(&[text.to_string()])?;
        vectors
            .pop()
            .ok_or_else(|| anyhow!("local embedder returned no vector"))
    }

    fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut embedder = self.inner.lock().expect("embedder mutex poisoned");
        let vectors = embedder
            .embed(texts, None)
            .context("fastembed batch embedding failed")?;
        if vectors.len() != texts.len() {
            return Err(anyhow!(
                "local embedder returned {} vectors for {} inputs",
                vectors.len(),
                texts.len()
            ));
        }
        vectors
            .into_iter()
            .map(|vector| self.adapt_vector(vector))
            .collect()
    }

    fn model_name(&self) -> String {
        self.model_name.clone()
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }
}

/// Resolve the configured embedding provider without changing process state.
/// Constructing the OpenAI-compatible provider validates settings only; no
/// request is made until text is embedded.
pub fn embedder_for_config(
    config: &crate::config::MempalaceConfig,
) -> Result<(Arc<dyn Embedder>, EmbedderIdentity)> {
    let model_name = canonical_embedding_model_name(&config.embedding_model);
    if config.uses_openai_compat_embedder() {
        let settings = config.openai_compat_settings().ok_or_else(|| {
            anyhow!("openai-compat embedding is selected but settings are unavailable")
        })?;
        let dimensions = settings.dimensions;
        let provider = crate::embedder_openai::OpenAiCompatEmbedder::new(settings)?;
        return Ok((
            Arc::new(provider),
            EmbedderIdentity::new(model_name, dimensions),
        ));
    }

    // Validate the local model and width before initializing or opening the
    // vector index. This keeps configuration mistakes independent of palace state.
    let fastembed_name = config.fastembed_model_name();
    let (model, native_dimensions) = parse_fastembed_model(&fastembed_name)?;
    let dimensions =
        fastembed_output_dimensions(&model, native_dimensions, config.embedding_dimensions)?;
    let local = LocalFastEmbedder::from_config(config)?;
    Ok((
        Arc::new(local),
        EmbedderIdentity::new(model_name, dimensions),
    ))
}

/// Identity for the configured model using metadata already present in config
/// and fastembed's model table. This deliberately does not load a local model
/// or probe a remote endpoint; `palace set-embedder` must remain deterministic
/// and safe to run against a palace while a service is offline.
pub fn configured_embedder_identity(
    config: &crate::config::MempalaceConfig,
) -> Result<EmbedderIdentity> {
    let model_name = canonical_embedding_model_name(&config.embedding_model);
    if config.uses_openai_compat_embedder() {
        if config.embedding_dimensions == 0 {
            return Err(anyhow!(
                "openai-compat embedding dimensions must be positive"
            ));
        }
        return Ok(EmbedderIdentity::new(
            model_name,
            config.embedding_dimensions,
        ));
    }
    let (model, native_dimensions) = parse_fastembed_model(&config.fastembed_model_name())?;
    let dimensions =
        fastembed_output_dimensions(&model, native_dimensions, config.embedding_dimensions)?;
    Ok(EmbedderIdentity::new(model_name, dimensions))
}

/// Validate a model name accepted by `palace set-embedder` and return its
/// canonical metadata name.
pub fn validate_embedder_model_name(model: &str) -> Result<String> {
    let canonical = canonical_embedding_model_name(model);
    if canonical.is_empty() {
        return Err(anyhow!(
            "no embedder model to record: pass --model NAME or configure MEMPALACE_EMBEDDER_MODEL"
        ));
    }
    match canonical.as_str() {
        "minilm" | "embeddinggemma" | "openai-compat" => Ok(canonical),
        _ => parse_fastembed_model(model).map(|_| canonical),
    }
}

fn memory_row_count(conn: &Connection) -> Result<u64> {
    let has_memories_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'memories')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .context("failed to inspect memories table while checking embedder identity")?;
    if !has_memories_table {
        return Ok(0);
    }
    conn.query_row("SELECT COUNT(*) FROM memories", [], |row| {
        row.get::<_, i64>(0)
    })
    .map(|count| count.max(0) as u64)
    .context("failed to count memories while checking embedder identity")
}

fn ensure_palace_meta_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS palace_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )
    .context("failed to create palace metadata table")
}

/// Read both embedder identity fields from `palace_meta`.
pub fn read_palace_embedder_identity(conn: &Connection) -> Result<Option<EmbedderIdentity>> {
    let model: Option<String> = conn
        .query_row(
            "SELECT value FROM palace_meta WHERE key = 'embedder_model'",
            [],
            |row| row.get(0),
        )
        .optional()
        .context("failed to read palace embedder model metadata")?;
    let dimensions_value: Option<String> = conn
        .query_row(
            "SELECT value FROM palace_meta WHERE key = 'dimensions'",
            [],
            |row| row.get(0),
        )
        .optional()
        .context("failed to read palace embedding dimensions metadata")?;

    match (model, dimensions_value) {
        (None, None) => Ok(None),
        (Some(model), Some(dimensions_value)) => {
            let dimensions = dimensions_value.parse::<usize>().map_err(|_| {
                anyhow!("Palace metadata has invalid embedding dimensions '{dimensions_value}'")
            })?;
            Ok(Some(EmbedderIdentity::new(
                canonical_embedding_model_name(&model),
                dimensions,
            )))
        }
        (model, dimensions) => Err(anyhow!(
            "Palace embedder metadata is incomplete (embedder_model present: {}, dimensions present: {}); refusing to guess the vector space",
            model.is_some(),
            dimensions.is_some()
        )),
    }
}

/// Persist both halves of an embedder identity atomically enough for SQLite
/// metadata (one transaction) so readers never observe a half-updated pair.
pub fn write_palace_embedder_identity(
    conn: &Connection,
    identity: &EmbedderIdentity,
) -> Result<()> {
    ensure_palace_meta_table(conn)?;
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO palace_meta (key, value) VALUES ('embedder_model', ?1)",
        params![identity.model_name],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO palace_meta (key, value) VALUES ('dimensions', ?1)",
        params![identity.dimensions.to_string()],
    )?;
    tx.commit()?;
    Ok(())
}

fn canonical_active_embedder_identity(current: &EmbedderIdentity) -> Result<EmbedderIdentity> {
    if current.model_name.trim().is_empty() || current.dimensions == 0 {
        return Err(anyhow!(
            "active embedder identity is incomplete; refusing to open vector storage"
        ));
    }
    Ok(EmbedderIdentity::new(
        canonical_embedding_model_name(&current.model_name),
        current.dimensions,
    ))
}

fn validate_stored_embedder_identity(
    stored: &EmbedderIdentity,
    current: &EmbedderIdentity,
) -> Result<()> {
    if stored.dimensions != 0 && stored.dimensions != current.dimensions {
        return Err(anyhow!(
            "Embedding dimension mismatch: palace recorded {} dimensions, active embedder '{}' produces {}. Set the embedder back to the palace configuration or re-embed with `mempalace repair rebuild-index`.",
            stored.dimensions,
            current.model_name,
            current.dimensions
        ));
    }
    if stored.model_name != current.model_name {
        return Err(anyhow!(
            "Embedding model mismatch: palace recorded embedder '{}', active embedder is '{}'. Set MEMPALACE_EMBEDDER_MODEL back to the palace model or re-embed with `mempalace repair rebuild-index`.",
            stored.model_name,
            current.model_name
        ));
    }
    Ok(())
}

fn warn_unrecorded_embedder_identity(current: &EmbedderIdentity) {
    tracing::warn!(
        "palace has vectors but no recorded embedder identity; assuming current model '{}'. Run `mempalace palace set-embedder --model <name>` to record it.",
        current.model_name
    );
}

fn has_palace_meta_table(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'palace_meta')",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .context("failed to inspect palace_meta table")
}

/// Validate the active provider against `palace_meta`, recording it for a new
/// empty palace. A populated legacy palace with no identity is opened in the
/// upstream `unknown` state with a warning instead of being silently relabeled.
pub fn validate_or_record_palace_embedder_identity(
    conn: &Connection,
    current: &EmbedderIdentity,
) -> Result<()> {
    let current = canonical_active_embedder_identity(current)?;
    ensure_palace_meta_table(conn)?;

    let Some(stored) = read_palace_embedder_identity(conn)? else {
        if memory_row_count(conn)? == 0 {
            write_palace_embedder_identity(conn, &current)?;
        } else {
            warn_unrecorded_embedder_identity(&current);
        }
        return Ok(());
    };

    validate_stored_embedder_identity(&stored, &current)?;
    if stored.dimensions == 0 {
        write_palace_embedder_identity(conn, &current)?;
        tracing::info!(
            "recorded '{}' embedder dimensions ({}) in palace metadata",
            current.model_name,
            current.dimensions
        );
    }
    Ok(())
}

/// Validate embedder compatibility without creating or updating palace metadata.
pub fn validate_palace_embedder_identity_readonly(
    conn: &Connection,
    current: &EmbedderIdentity,
) -> Result<()> {
    let current = canonical_active_embedder_identity(current)?;
    if !has_palace_meta_table(conn)? {
        if memory_row_count(conn)? != 0 {
            warn_unrecorded_embedder_identity(&current);
        }
        return Ok(());
    }

    let Some(stored) = read_palace_embedder_identity(conn)? else {
        if memory_row_count(conn)? != 0 {
            warn_unrecorded_embedder_identity(&current);
        }
        return Ok(());
    };
    validate_stored_embedder_identity(&stored, &current)
}

/// Record or force-override a palace's embedder identity, mirroring upstream
/// `mempalace palace set-embedder` semantics.
///
/// The command writes palace metadata only; it does not rewrite vectors and
/// does not mutate `config.json`. A different existing model requires
/// `force = true`. Local model dimensions are resolved from fastembed's static
/// model table without downloading the model. A non-configured remote
/// `openai-compat` model records dimension `0` (unknown) rather than probing
/// the service merely to relabel metadata.
pub fn set_palace_embedder_identity(
    config: &crate::config::MempalaceConfig,
    model: Option<&str>,
    force: bool,
) -> Result<(Option<EmbedderIdentity>, EmbedderIdentity)> {
    let configured = canonical_embedding_model_name(&config.embedding_model);
    let target = match model.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => validate_embedder_model_name(value)?,
        None => validate_embedder_model_name(&configured)?,
    };

    let new_identity = if target == configured {
        configured_embedder_identity(config)?
    } else if target == "openai-compat" {
        // A remote model's width cannot be known without probing the service.
        EmbedderIdentity::new(target, 0)
    } else {
        // Local fastembed widths are static model metadata. Evaluate the target
        // name with the same palace width configuration, without downloading or
        // initializing the ONNX model.
        let mut target_config = config.clone();
        target_config.embedding_model = target.clone();
        configured_embedder_identity(&target_config)?
    };

    let db_path = config.vectors_db_path();
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create palace metadata directory {parent:?}"))?;
        }
    }
    let conn = Connection::open(&db_path)
        .with_context(|| format!("cannot open palace vectors database at {db_path:?}"))?;
    crate::vector_storage::VectorStorage::ensure_schema(&conn)?;

    let old_identity = read_palace_embedder_identity(&conn)?;
    if let Some(old) = &old_identity {
        if old.model_name != new_identity.model_name && !force {
            return Err(anyhow!(
                "palace already records embedder '{}' (dim={}); pass --force to overwrite it with '{}' only if the stored vectors are compatible, otherwise re-embed with `mempalace repair rebuild-index`",
                old.model_name,
                old.dimensions,
                new_identity.model_name
            ));
        }
    }

    write_palace_embedder_identity(&conn, &new_identity)?;
    Ok((old_identity, new_identity))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_names_match_upstream_aliases() {
        assert_eq!(canonical_embedding_model_name("MiniLM"), "minilm");
        assert_eq!(canonical_embedding_model_name("AllMiniLML6V2"), "minilm");
        assert_eq!(
            canonical_embedding_model_name("EmbeddingGemma300M"),
            "embeddinggemma"
        );
        assert_eq!(canonical_embedding_model_name("openai"), "openai-compat");
    }

    #[test]
    fn embeddinggemma_mrl_width_is_adapted_not_rejected() {
        for model in [
            EmbeddingModel::EmbeddingGemma300M,
            EmbeddingModel::EmbeddingGemma300MQ4,
            EmbeddingModel::EmbeddingGemma300MQ,
        ] {
            let dims = fastembed_output_dimensions(&model, 768, 384).unwrap();
            assert_eq!(dims, 384);
            assert!(fastembed_output_dimensions(&model, 768, 1024).is_err());
        }
    }

    #[test]
    fn metadata_roundtrip_and_mismatch_errors() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE palace_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE memories (id INTEGER PRIMARY KEY, text_content TEXT);",
        )
        .unwrap();
        let identity = EmbedderIdentity::new("minilm", 384);
        validate_or_record_palace_embedder_identity(&conn, &identity).unwrap();
        assert_eq!(
            read_palace_embedder_identity(&conn).unwrap(),
            Some(identity)
        );

        let err = validate_or_record_palace_embedder_identity(
            &conn,
            &EmbedderIdentity::new("minilm", 768),
        )
        .unwrap_err();
        assert!(err.to_string().contains("dimension mismatch"));

        let err = validate_or_record_palace_embedder_identity(
            &conn,
            &EmbedderIdentity::new("embeddinggemma", 384),
        )
        .unwrap_err();
        assert!(err.to_string().contains("model mismatch"));
    }

    #[test]
    fn zero_recorded_dimension_is_filled_only_for_the_same_model() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE palace_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE memories (id INTEGER PRIMARY KEY, text_content TEXT);",
        )
        .unwrap();
        write_palace_embedder_identity(&conn, &EmbedderIdentity::new("openai-compat", 0)).unwrap();
        validate_or_record_palace_embedder_identity(
            &conn,
            &EmbedderIdentity::new("openai-compat", 4),
        )
        .unwrap();
        assert_eq!(
            read_palace_embedder_identity(&conn).unwrap(),
            Some(EmbedderIdentity::new("openai-compat", 4))
        );
    }
}
