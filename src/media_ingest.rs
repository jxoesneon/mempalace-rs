//! Local image, audio, and video reference ingestion.
//!
//! Discovery mirrors upstream `mempalace/sources/media.py`: it is model-free,
//! metadata-only, does not follow symbolic links, and never copies media bytes.
//! Storage mirrors upstream `mempalace/media.py`: native vectors are optional
//! and provider validation happens before inference. When the heavy/local
//! multimodal provider is unavailable, the ingestion wrapper can explicitly
//! degrade to searchable metadata references instead of failing the whole mine.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context};
use chrono::{SecondsFormat, Utc};
use fastembed::{ImageEmbedding, ImageEmbeddingModel, ImageInitOptions};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

use crate::embedding::Embedder;
use crate::media::{
    asset_from_path, stable_asset_key, validate_media_provider, validate_media_vector, MediaAsset,
    MediaAssetError, MediaEmbedder, MediaResult, MediaType,
};
use crate::vector_backend::{open_usearch_index, VectorBackend};

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".cache",
    ".mempalace",
    ".venv",
    "venv",
    "env",
    "node_modules",
    "__pycache__",
    "build",
    "dist",
    "target",
    ".next",
    ".turbo",
    "coverage",
    ".pytest_cache",
    ".ruff_cache",
    ".mypy_cache",
    ".tox",
    ".nox",
    ".idea",
    ".vscode",
    ".ipynb_checkpoints",
    "htmlcov",
];

fn media_type_for_extension(extension: &str) -> Option<MediaType> {
    match extension.to_ascii_lowercase().as_str() {
        ".png" | ".jpg" | ".jpeg" | ".webp" => Some(MediaType::Image),
        ".wav" | ".mp3" | ".m4a" | ".flac" => Some(MediaType::Audio),
        ".mp4" | ".mov" | ".m4v" | ".webm" => Some(MediaType::Video),
        _ => None,
    }
}

fn media_type_for_path(path: &Path) -> Option<MediaType> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .and_then(|extension| media_type_for_extension(&extension))
}

fn path_is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn path_has_symlink_component(path: &Path) -> bool {
    path.ancestors().any(path_is_symlink)
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn default_project_name(root: &Path) -> String {
    root.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("media")
        .to_string()
}

fn collect_media_paths(root: &Path) -> Vec<PathBuf> {
    if root.is_file() {
        let hidden = root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with('.'));
        return if !hidden && media_type_for_path(root).is_some() {
            vec![root.to_path_buf()]
        } else {
            Vec::new()
        };
    }

    fn visit(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(read_dir) = fs::read_dir(dir) else {
            return;
        };
        let mut entries = read_dir.flatten().collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if file_type.is_dir() {
                if !SKIP_DIRS.contains(&name.to_ascii_lowercase().as_str()) {
                    visit(&path, out);
                }
            } else if file_type.is_file() && media_type_for_path(&path).is_some() {
                out.push(path);
            }
        }
    }

    let mut paths = Vec::new();
    visit(root, &mut paths);
    paths
}

/// Enumerate local media references without decoding their contents.
pub fn discover_media_assets(
    source_path: impl AsRef<Path>,
    project: Option<&str>,
    related_drawer_id: Option<&str>,
) -> MediaResult<Vec<MediaAsset>> {
    let supplied_root = absolute_path(source_path.as_ref());
    if path_has_symlink_component(&supplied_root) {
        return Err(MediaAssetError::validation(format!(
            "media source path traverses a symbolic link: {}",
            supplied_root.display()
        )));
    }
    let root = fs::canonicalize(&supplied_root).map_err(|err| {
        MediaAssetError::validation(format!(
            "media source does not exist: {}: {err}",
            supplied_root.display()
        ))
    })?;
    if !root.is_dir() && !root.is_file() {
        return Err(MediaAssetError::validation(format!(
            "media source is not a regular file or directory: {}",
            root.display()
        )));
    }

    let project = project
        .map(str::trim)
        .map(str::to_string)
        .unwrap_or_else(|| default_project_name(&root));
    if project.trim().is_empty() {
        return Err(MediaAssetError::validation(
            "media source project must be a non-empty string",
        ));
    }
    if let Some(related) = related_drawer_id {
        if related.trim().is_empty() || related.len() > 256 {
            return Err(MediaAssetError::validation(
                "related_drawer_id must be a non-empty string of at most 256 characters",
            ));
        }
    }

    let source_root = if root.is_dir() {
        root.clone()
    } else {
        root.parent().unwrap_or(root.as_path()).to_path_buf()
    };
    let mut assets = Vec::new();
    for path in collect_media_paths(&root) {
        let Ok(resolved) = fs::canonicalize(&path) else {
            continue;
        };
        if !resolved.is_file() || path_is_symlink(&resolved) {
            continue;
        }
        let Some(media_type) = media_type_for_path(&resolved) else {
            continue;
        };
        if let Ok(asset) = asset_from_path(
            &resolved,
            &source_root,
            media_type,
            project.trim(),
            related_drawer_id.map(str::to_string),
        ) {
            assets.push(asset);
        }
    }
    assets.sort_by(|left, right| left.source_file.cmp(&right.source_file));
    Ok(assets)
}

fn sibling_media_name(config: &crate::config::MempalaceConfig, name: &str) -> String {
    if !config.is_db_file_palace() {
        return name.to_string();
    }
    let path = config.resolved_palace_path();
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("palace");
    if stem.eq_ignore_ascii_case("palace") {
        name.to_string()
    } else {
        format!("{stem}.{name}")
    }
}

pub fn media_db_path(config: &crate::config::MempalaceConfig) -> PathBuf {
    config
        .palace_dir()
        .join(sibling_media_name(config, "media_assets.db"))
}

pub fn media_vector_path(config: &crate::config::MempalaceConfig) -> PathBuf {
    config
        .palace_dir()
        .join(sibling_media_name(config, "media_assets.usearch"))
}

#[derive(Debug, Clone)]
pub struct StoredMediaAsset {
    pub asset: MediaAsset,
    pub wing: String,
    pub room: String,
    pub document: String,
    pub embedding_model: String,
    pub embedding_identity: String,
    pub embedding_dimension: usize,
    pub embedding_modalities: String,
    pub indexed_at: String,
    pub filed_at: String,
    pub last_modified: String,
    pub filed_at_epoch: i64,
    pub degraded_reason: Option<String>,
    pub vector_key: u64,
}

impl StoredMediaAsset {
    pub fn is_vector_indexed(&self) -> bool {
        self.embedding_dimension > 0 && self.degraded_reason.is_none()
    }
}

/// SQLite metadata plus a dedicated local usearch index for media assets.
pub struct MediaIndex {
    pub db_path: PathBuf,
    pub vector_path: PathBuf,
    conn: Connection,
    drawer_db_path: Option<PathBuf>,
}

impl MediaIndex {
    pub fn open(db_path: impl AsRef<Path>, vector_path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        let vector_path = vector_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Some(parent) = vector_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS media_assets (
                asset_id TEXT PRIMARY KEY,
                vector_key INTEGER NOT NULL UNIQUE,
                source_id TEXT NOT NULL,
                source_file TEXT NOT NULL,
                media_type TEXT NOT NULL,
                mime_type TEXT NOT NULL,
                title TEXT NOT NULL,
                project TEXT NOT NULL,
                wing TEXT NOT NULL,
                room TEXT NOT NULL,
                inferred_wing TEXT NOT NULL,
                file_size_bytes INTEGER NOT NULL,
                file_mtime_ns INTEGER NOT NULL,
                file_modified_at TEXT NOT NULL,
                file_exists INTEGER NOT NULL,
                related_drawer_id TEXT,
                segment_start REAL,
                segment_end REAL,
                duration REAL,
                document TEXT NOT NULL,
                embedding_model TEXT NOT NULL,
                embedding_identity TEXT NOT NULL,
                embedding_dimension INTEGER NOT NULL,
                embedding_modalities TEXT NOT NULL,
                indexed_at TEXT NOT NULL,
                filed_at TEXT NOT NULL,
                last_modified TEXT NOT NULL,
                filed_at_epoch INTEGER NOT NULL,
                degraded_reason TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_media_assets_wing_room ON media_assets (wing, room);
             CREATE INDEX IF NOT EXISTS idx_media_assets_source ON media_assets (source_file);
             CREATE INDEX IF NOT EXISTS idx_media_assets_type ON media_assets (media_type);",
        )?;
        Ok(Self {
            db_path,
            vector_path,
            conn,
            drawer_db_path: None,
        })
    }

    pub fn open_for_config(config: &crate::config::MempalaceConfig) -> anyhow::Result<Self> {
        config.ensure_palace_dirs()?;
        Ok(
            Self::open(media_db_path(config), media_vector_path(config))?
                .with_drawer_db_path(config.vectors_db_path()),
        )
    }

    /// Attach the palace drawer database used to verify upstream-style
    /// related-drawer references before any costly media inference.
    pub fn with_drawer_db_path(mut self, path: impl AsRef<Path>) -> Self {
        self.drawer_db_path = Some(path.as_ref().to_path_buf());
        self
    }

    fn validate_related_drawer(&self, asset: &MediaAsset) -> MediaResult<()> {
        let Some(related) = asset.related_drawer_id.as_deref() else {
            return Ok(());
        };
        let drawer_db_path = self.drawer_db_path.as_ref().ok_or_else(|| {
            MediaAssetError::validation(format!(
                "could not verify related drawer {related:?}: palace drawer storage is unavailable"
            ))
        })?;
        validate_related_drawer(drawer_db_path, related)
    }

    pub fn count(&self) -> anyhow::Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM media_assets", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    fn prior_filing(&self, asset_id: &str) -> anyhow::Result<Option<(String, i64)>> {
        self.conn
            .query_row(
                "SELECT filed_at, filed_at_epoch FROM media_assets WHERE asset_id = ?1",
                params![asset_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    fn indexed_dimensions(&self) -> anyhow::Result<Vec<usize>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT embedding_dimension FROM media_assets WHERE embedding_dimension > 0",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
        rows.map(|row| row.map(|value| value as usize).map_err(Into::into))
            .collect()
    }

    fn ensure_compatible_dimension(&self, dimension: usize) -> MediaResult<()> {
        let dimensions = self.indexed_dimensions().map_err(|err| {
            MediaAssetError::storage(format!("could not inspect media index: {err}"))
        })?;
        if dimensions.iter().any(|existing| *existing != dimension) {
            return Err(MediaAssetError::setup(format!(
                "media index contains vectors at dimension(s) {dimensions:?}; configured dimension is {dimension}. Rebuild the media index before mixing vector spaces"
            )));
        }
        Ok(())
    }

    fn open_vector_index(&self, dimension: usize) -> MediaResult<usearch::Index> {
        self.ensure_compatible_dimension(dimension)?;
        open_usearch_index(&self.vector_path, dimension).map_err(|err| {
            MediaAssetError::storage(format!("could not open media vector index: {err}"))
        })
    }

    fn save_vector_index(&self, index: &usearch::Index) -> MediaResult<()> {
        let path = self
            .vector_path
            .to_str()
            .ok_or_else(|| MediaAssetError::storage("non-UTF8 media vector index path"))?;
        index.save(path).map_err(|err| {
            MediaAssetError::storage(format!("could not save media vector index: {err}"))
        })
    }

    fn upsert_record(
        &self,
        asset: &MediaAsset,
        embedding_model: &str,
        embedding_identity: &str,
        embedding_dimension: usize,
        embedding_modalities: &str,
        degraded_reason: Option<&str>,
    ) -> MediaResult<()> {
        let now_epoch = Utc::now().timestamp();
        let indexed_at = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
        let (filed_at, filed_at_epoch) = self
            .prior_filing(&asset.asset_id)
            .map_err(|err| {
                MediaAssetError::storage(format!("could not inspect existing media asset: {err}"))
            })?
            .unwrap_or_else(|| (indexed_at.clone(), now_epoch));
        let vector_key = stable_asset_key(&asset.asset_id)?;
        let metadata = asset.metadata();
        let wing = metadata
            .get("wing")
            .and_then(Value::as_str)
            .unwrap_or("media")
            .to_string();
        self.conn
            .execute(
                "INSERT OR REPLACE INTO media_assets (
                asset_id, vector_key, source_id, source_file, media_type, mime_type, title,
                project, wing, room, inferred_wing, file_size_bytes, file_mtime_ns,
                file_modified_at, file_exists, related_drawer_id, segment_start, segment_end,
                duration, document, embedding_model, embedding_identity, embedding_dimension,
                embedding_modalities, indexed_at, filed_at, last_modified, filed_at_epoch,
                degraded_reason
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29
             )",
                params![
                    asset.asset_id,
                    vector_key as i64,
                    asset.source_id,
                    asset.source_file,
                    asset.media_type.as_str(),
                    asset.mime_type,
                    asset.title,
                    asset.project,
                    wing,
                    "media",
                    asset.inferred_wing,
                    asset.file_size_bytes.min(i64::MAX as u64) as i64,
                    asset.file_mtime_ns.min(i64::MAX as u64) as i64,
                    asset.file_modified_at,
                    asset.file_exists as i64,
                    asset.related_drawer_id,
                    asset.segment_start,
                    asset.segment_end,
                    asset.duration,
                    asset.descriptor(),
                    embedding_model,
                    embedding_identity,
                    embedding_dimension as i64,
                    embedding_modalities,
                    indexed_at,
                    filed_at,
                    indexed_at,
                    filed_at_epoch,
                    degraded_reason,
                ],
            )
            .map_err(|err| {
                MediaAssetError::storage(format!("could not upsert media asset metadata: {err}"))
            })?;
        Ok(())
    }

    /// Store a metadata-only degraded reference. It remains searchable through
    /// the explicit fallback path but is not represented in the vector index.
    pub fn upsert_degraded(&self, asset: &MediaAsset, reason: &str) -> MediaResult<()> {
        self.upsert_record(
            asset,
            "metadata-only-degraded",
            "metadata-only-degraded",
            0,
            "none",
            Some(reason),
        )
    }

    fn upsert_native(&self, asset: &MediaAsset, embedder: &dyn MediaEmbedder) -> MediaResult<()> {
        self.upsert_record(
            asset,
            &embedder.identity(),
            &embedder.identity(),
            embedder.dimension(),
            embedder.modalities(),
            None,
        )
    }

    pub fn get(&self, asset_id: &str) -> anyhow::Result<Option<StoredMediaAsset>> {
        Ok(self
            .all_assets()?
            .into_iter()
            .find(|asset| asset.asset.asset_id == asset_id))
    }

    pub fn all_assets(&self) -> anyhow::Result<Vec<StoredMediaAsset>> {
        let mut stmt = self.conn.prepare(
            "SELECT asset_id, vector_key, source_id, source_file, media_type, mime_type, title,
                    project, wing, room, inferred_wing, file_size_bytes, file_mtime_ns,
                    file_modified_at, file_exists, related_drawer_id, segment_start, segment_end,
                    duration, document, embedding_model, embedding_identity, embedding_dimension,
                    embedding_modalities, indexed_at, filed_at, last_modified, filed_at_epoch,
                    degraded_reason
             FROM media_assets ORDER BY source_file",
        )?;
        let rows = stmt.query_map([], |row| {
            let media_type_raw: String = row.get(4)?;
            let media_type = MediaType::parse(&media_type_raw).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    4,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })?;
            let asset = MediaAsset {
                asset_id: row.get(0)?,
                source_id: row.get(2)?,
                source_file: row.get(3)?,
                media_type,
                mime_type: row.get(5)?,
                title: row.get(6)?,
                project: row.get(7)?,
                inferred_wing: row.get(10)?,
                file_size_bytes: row.get::<_, i64>(11)?.max(0) as u64,
                file_mtime_ns: row.get::<_, i64>(12)?.max(0) as u64,
                file_modified_at: row.get(13)?,
                related_drawer_id: row.get(15)?,
                segment_start: row.get(16)?,
                segment_end: row.get(17)?,
                duration: row.get(18)?,
                file_exists: row.get::<_, i64>(14)? != 0,
            };
            Ok(StoredMediaAsset {
                asset,
                wing: row.get(8)?,
                room: row.get(9)?,
                document: row.get(19)?,
                embedding_model: row.get(20)?,
                embedding_identity: row.get(21)?,
                embedding_dimension: row.get::<_, i64>(22)?.max(0) as usize,
                embedding_modalities: row.get(23)?,
                indexed_at: row.get(24)?,
                filed_at: row.get(25)?,
                last_modified: row.get(26)?,
                filed_at_epoch: row.get(27)?,
                degraded_reason: row.get(28)?,
                vector_key: row.get::<_, i64>(1)? as u64,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
}

/// Verify an upstream-style link from a media asset to an existing text drawer.
///
/// mempalace-rs drawer ids are integer SQLite row ids, so non-numeric or absent
/// references are validation failures rather than media-provider failures.
pub fn validate_related_drawer(
    drawer_db_path: impl AsRef<Path>,
    related_drawer_id: &str,
) -> MediaResult<()> {
    let related_drawer_id = related_drawer_id.trim();
    if related_drawer_id.is_empty() || related_drawer_id.len() > 256 {
        return Err(MediaAssetError::validation(
            "related_drawer_id must be a non-empty string of at most 256 characters",
        ));
    }
    let drawer_id = related_drawer_id.parse::<i64>().map_err(|_| {
        MediaAssetError::validation(format!(
            "related drawer {related_drawer_id:?} does not exist in this palace; index the drawer first or omit --related-drawer-id"
        ))
    })?;
    let conn =
        Connection::open_with_flags(drawer_db_path.as_ref(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|err| {
                MediaAssetError::validation(format!(
                    "could not verify related drawer {related_drawer_id:?}: {err}"
                ))
            })?;
    let exists = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE id = ?1)",
            params![drawer_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|err| {
            MediaAssetError::validation(format!(
                "could not verify related drawer {related_drawer_id:?}: {err}"
            ))
        })?;
    if exists == 0 {
        return Err(MediaAssetError::validation(format!(
            "related drawer {related_drawer_id:?} does not exist in this palace; index the drawer first or omit --related-drawer-id"
        )));
    }
    Ok(())
}

/// Embed and idempotently upsert one media reference into the fixed local
/// media index. Provider and dimension validation happen before inference.
pub fn store_media_asset(
    asset: &MediaAsset,
    index: &MediaIndex,
    embedder: &dyn MediaEmbedder,
) -> MediaResult<usize> {
    asset.validate()?;
    let path = Path::new(&asset.source_file);
    if !path.is_file() {
        return Err(MediaAssetError::validation(format!(
            "media file is no longer available: {}",
            asset.source_file
        )));
    }
    validate_media_provider(embedder, asset.media_type)?;
    index.validate_related_drawer(asset)?;
    index.ensure_compatible_dimension(embedder.dimension())?;
    let vector_index = index.open_vector_index(embedder.dimension())?;

    let vector = embedder
        .embed_media(path, asset.media_type)
        .map_err(|err| {
            MediaAssetError::validation(format!(
                "failed to embed {} asset {}: {err}",
                asset.media_type,
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("media")
            ))
        })?;
    let vector = validate_media_vector(&vector, embedder.dimension())?;
    let key = stable_asset_key(&asset.asset_id)?;
    VectorBackend::add(&vector_index, key, &vector).map_err(|err| {
        MediaAssetError::storage(format!("could not add media vector to local index: {err}"))
    })?;
    index.save_vector_index(&vector_index)?;
    index.upsert_native(asset, embedder)?;
    Ok(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaIngestionMode {
    /// Upstream behavior: a provider/setup problem is fatal to indexing.
    Strict,
    /// Graceful local-first behavior: retain metadata references when the
    /// optional multimodal provider or one of its heavy dependencies is absent.
    MetadataOnlyDegraded,
}

fn is_vector_space_conflict(err: &MediaAssetError) -> bool {
    err.message.contains("Rebuild the media index")
}

#[derive(Debug, Clone, Default)]
pub struct MediaIngestReport {
    pub seen: usize,
    pub stored: usize,
    pub degraded: usize,
    pub failures: Vec<String>,
}

pub fn ingest_media_source(
    source_path: impl AsRef<Path>,
    index: &MediaIndex,
    embedder: Option<&dyn MediaEmbedder>,
    project: Option<&str>,
    related_drawer_id: Option<&str>,
    mode: MediaIngestionMode,
) -> MediaResult<MediaIngestReport> {
    let assets = discover_media_assets(source_path, project, related_drawer_id)?;
    let mut report = MediaIngestReport {
        seen: assets.len(),
        ..MediaIngestReport::default()
    };
    for asset in assets {
        asset.validate()?;
        index.validate_related_drawer(&asset)?;
        match embedder {
            Some(embedder) => match store_media_asset(&asset, index, embedder) {
                Ok(count) => report.stored += count,
                Err(err)
                    if mode == MediaIngestionMode::MetadataOnlyDegraded
                        && err.is_setup()
                        && !is_vector_space_conflict(&err) =>
                {
                    index.upsert_degraded(&asset, &err.message)?;
                    report.degraded += 1;
                }
                Err(err) if mode == MediaIngestionMode::MetadataOnlyDegraded && !err.is_setup() => {
                    index.upsert_degraded(&asset, &err.message)?;
                    report.degraded += 1;
                    report.failures.push(err.message);
                }
                Err(err) => return Err(err),
            },
            None if mode == MediaIngestionMode::MetadataOnlyDegraded => {
                index.upsert_degraded(
                    &asset,
                    "native multimodal media embedder is unavailable or incompatible",
                )?;
                report.degraded += 1;
            }
            None => {
                return Err(MediaAssetError::setup(
                    "native media indexing requires a compatible multimodal media embedder",
                ));
            }
        }
    }
    Ok(report)
}

/// CLIP text+vision adapter over fastembed's local ONNX models.
///
/// This is the practical Rust-native multimodal provider: fastembed does not
/// expose upstream's PyTorch EmbeddingGemma 2 checkpoint. It is compatible
/// only when the palace text embedder is also `ClipVitB32` at 512 dimensions,
/// preserving the shared-vector invariant instead of mixing vector spaces.
pub struct ClipMediaEmbedder {
    text_embedder: Arc<dyn Embedder>,
    image: Mutex<Option<ImageEmbedding>>,
    identity: String,
}

impl ClipMediaEmbedder {
    pub fn new(text_embedder: Arc<dyn Embedder>) -> Self {
        Self {
            text_embedder,
            image: Mutex::new(None),
            identity: "fastembed-clip-vit-b-32:shared-text-vision:512:retrieval-v1".to_string(),
        }
    }

    fn image_embedder(&self) -> anyhow::Result<std::sync::MutexGuard<'_, Option<ImageEmbedding>>> {
        let mut guard = self
            .image
            .lock()
            .expect("media image embedder mutex poisoned");
        if guard.is_none() {
            let mut options = ImageInitOptions::new(ImageEmbeddingModel::ClipVitB32)
                .with_show_download_progress(false);
            if let Some(cache) = media_model_cache_dir() {
                options = options.with_cache_dir(cache);
            }
            *guard = Some(
                ImageEmbedding::try_new(options)
                    .context("failed to initialize local CLIP vision encoder")?,
            );
        }
        Ok(guard)
    }
}

fn media_model_cache_dir() -> Option<PathBuf> {
    std::env::var("MEMPALACE_MODELS_DIR")
        .ok()
        .map(PathBuf::from)
        .filter(|path| path.exists())
        .or_else(|| {
            let shared = PathBuf::from(crate::config::home_dir()).join(".fastembed_cache");
            Some(shared).filter(|path| path.exists())
        })
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|path| path.join("models")))
                .filter(|path| path.exists())
        })
}

impl MediaEmbedder for ClipMediaEmbedder {
    fn dimension(&self) -> usize {
        512
    }

    fn modalities(&self) -> &str {
        "text+vision"
    }

    fn identity(&self) -> String {
        self.identity.clone()
    }

    fn embed_media(&self, path: &Path, media_type: MediaType) -> anyhow::Result<Vec<f32>> {
        if media_type != MediaType::Image {
            return Err(anyhow!(
                "fastembed CLIP provides vision encoding for images only; {media_type} requires an audio/video-capable EmbeddingGemma 2 provider"
            ));
        }
        let mut guard = self.image_embedder()?;
        let image = guard
            .as_mut()
            .ok_or_else(|| anyhow!("CLIP vision encoder is unavailable"))?;
        let mut vectors = image
            .embed(vec![path.to_path_buf()], Some(1))
            .context("CLIP image embedding failed")?;
        vectors
            .pop()
            .ok_or_else(|| anyhow!("CLIP image embedding returned no vector"))
    }

    fn embed_query(&self, query: &str) -> anyhow::Result<Vec<f32>> {
        self.text_embedder.embed(query)
    }

    fn embed_code_query(&self, query: &str) -> anyhow::Result<Vec<f32>> {
        self.text_embedder.embed(query)
    }
}

/// Construct the production media embedder only when the configured palace
/// text vector space is the matching CLIP text space. A wrong provider returns
/// `None` without initializing/downloading any media model.
pub fn production_media_embedder(
    config: &crate::config::MempalaceConfig,
) -> anyhow::Result<Option<ClipMediaEmbedder>> {
    let fastembed_name = config.fastembed_model_name();
    let Ok((model, _)) = crate::embedder_factory::parse_fastembed_model(&fastembed_name) else {
        return Ok(None);
    };
    if model != fastembed::EmbeddingModel::ClipVitB32 || config.embedding_dimensions != 512 {
        return Ok(None);
    }
    let Ok((text_embedder, identity)) = crate::embedder::embedder_for_config(config) else {
        return Ok(None);
    };
    if identity.dimensions != 512 {
        return Ok(None);
    }
    Ok(Some(ClipMediaEmbedder::new(text_embedder)))
}
