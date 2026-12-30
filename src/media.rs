//! First-party local media asset references and multimodal vector contracts.
//!
//! This mirrors upstream `mempalace/media.py`: media bytes remain in place,
//! discovery is metadata-only, and native media vectors are supplied by an
//! optional local multimodal provider. No captioning, OCR, or external API is
//! part of the upstream ingestion contract.

use std::fmt;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const SUPPORTED_EMBEDDING_DIMENSIONS: [usize; 4] = [768, 512, 256, 128];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaType {
    Image,
    Audio,
    Video,
}

impl MediaType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
        }
    }

    pub fn required_modality(self) -> &'static str {
        match self {
            Self::Image | Self::Video => "vision",
            Self::Audio => "audio",
        }
    }

    pub fn inferred_wing(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Image | Self::Video => "visual",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Image => "Image",
            Self::Audio => "Audio",
            Self::Video => "Video",
        }
    }

    pub fn parse(value: &str) -> MediaResult<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "image" => Ok(Self::Image),
            "audio" => Ok(Self::Audio),
            "video" => Ok(Self::Video),
            other => Err(MediaAssetError::validation(format!(
                "unsupported media type {other:?}"
            ))),
        }
    }
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaErrorKind {
    Validation,
    Setup,
    Storage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaAssetError {
    pub kind: MediaErrorKind,
    pub message: String,
}

impl MediaAssetError {
    pub fn validation(message: impl Into<String>) -> Self {
        Self {
            kind: MediaErrorKind::Validation,
            message: message.into(),
        }
    }

    pub fn setup(message: impl Into<String>) -> Self {
        Self {
            kind: MediaErrorKind::Setup,
            message: message.into(),
        }
    }

    pub fn storage(message: impl Into<String>) -> Self {
        Self {
            kind: MediaErrorKind::Storage,
            message: message.into(),
        }
    }

    pub fn is_setup(&self) -> bool {
        self.kind == MediaErrorKind::Setup
    }
}

impl fmt::Display for MediaAssetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MediaAssetError {}

pub type MediaResult<T> = std::result::Result<T, MediaAssetError>;

/// A local media file reference. The media bytes stay at `source_file`.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaAsset {
    pub asset_id: String,
    pub source_id: String,
    pub source_file: String,
    pub media_type: MediaType,
    pub mime_type: String,
    pub title: String,
    pub project: String,
    pub inferred_wing: String,
    pub file_size_bytes: u64,
    pub file_mtime_ns: u64,
    pub file_modified_at: String,
    pub related_drawer_id: Option<String>,
    pub segment_start: Option<f64>,
    pub segment_end: Option<f64>,
    pub duration: Option<f64>,
    pub file_exists: bool,
}

impl MediaAsset {
    /// Validate the same safety invariants as upstream's frozen dataclass.
    pub fn validate(&self) -> MediaResult<()> {
        let required = [
            ("asset_id", &self.asset_id),
            ("source_id", &self.source_id),
            ("source_file", &self.source_file),
            ("mime_type", &self.mime_type),
            ("title", &self.title),
            ("project", &self.project),
            ("inferred_wing", &self.inferred_wing),
            ("file_modified_at", &self.file_modified_at),
        ];
        for (field, value) in required {
            if value.trim().is_empty() {
                return Err(MediaAssetError::validation(format!(
                    "{field} must be a non-empty string"
                )));
            }
        }
        if !Path::new(&self.source_file).is_absolute() {
            return Err(MediaAssetError::validation(
                "source_file must be an absolute local path",
            ));
        }
        if let Some(duration) = self.duration {
            if !duration.is_finite() || duration < 0.0 {
                return Err(MediaAssetError::validation(
                    "duration must be a finite, non-negative number",
                ));
            }
        }
        if let Some(related) = self.related_drawer_id.as_deref() {
            if related.trim().is_empty() || related.len() > 256 {
                return Err(MediaAssetError::validation(
                    "related_drawer_id must be a non-empty string of at most 256 characters",
                ));
            }
        }
        for (field, value) in [
            ("segment_start", self.segment_start),
            ("segment_end", self.segment_end),
        ] {
            if let Some(value) = value {
                if !value.is_finite() || value < 0.0 {
                    return Err(MediaAssetError::validation(format!(
                        "{field} must be a finite, non-negative number"
                    )));
                }
            }
        }
        if let (Some(start), Some(end)) = (self.segment_start, self.segment_end) {
            if end <= start {
                return Err(MediaAssetError::validation(
                    "segment_end must be greater than segment_start",
                ));
            }
        }
        Ok(())
    }

    /// Searchable descriptor text without captioning or copying bytes.
    pub fn descriptor(&self) -> String {
        format!("{} asset: {}", self.media_type.title(), self.title)
    }

    /// Flat scalar metadata accepted by local storage backends.
    pub fn metadata(&self) -> Map<String, Value> {
        let wing = normalize_wing_name(&self.project);
        let wing = if wing.is_empty() {
            "media".to_string()
        } else {
            wing
        };
        let mut metadata = Map::new();
        metadata.insert("asset_id".into(), Value::from(self.asset_id.clone()));
        metadata.insert("source_id".into(), Value::from(self.source_id.clone()));
        metadata.insert("source_path".into(), Value::from(self.source_file.clone()));
        metadata.insert("source_file".into(), Value::from(self.source_file.clone()));
        metadata.insert("media_type".into(), Value::from(self.media_type.as_str()));
        metadata.insert("mime_type".into(), Value::from(self.mime_type.clone()));
        metadata.insert("title".into(), Value::from(self.title.clone()));
        metadata.insert("project".into(), Value::from(self.project.clone()));
        metadata.insert("wing".into(), Value::from(wing));
        metadata.insert("room".into(), Value::from("media"));
        metadata.insert(
            "inferred_wing".into(),
            Value::from(self.inferred_wing.clone()),
        );
        metadata.insert(
            "file_size_bytes".into(),
            Value::from(self.file_size_bytes.min(i64::MAX as u64) as i64),
        );
        metadata.insert(
            "file_mtime_ns".into(),
            Value::from(self.file_mtime_ns.min(i64::MAX as u64) as i64),
        );
        metadata.insert(
            "file_modified_at".into(),
            Value::from(self.file_modified_at.clone()),
        );
        metadata.insert("file_exists".into(), Value::from(self.file_exists));
        if let Some(related) = self.related_drawer_id.as_deref() {
            metadata.insert("related_drawer_id".into(), Value::from(related));
        }
        if let Some(value) = self.segment_start {
            metadata.insert("segment_start".into(), Value::from(value));
        }
        if let Some(value) = self.segment_end {
            metadata.insert("segment_end".into(), Value::from(value));
        }
        if let Some(value) = self.duration {
            metadata.insert("duration".into(), Value::from(value));
        }
        metadata
    }
}

/// Upstream-compatible wing slug normalization.
pub fn normalize_wing_name(name: &str) -> String {
    let mut slug = String::new();
    let mut in_invalid_run = false;
    for c in name.to_lowercase().chars() {
        let c = if c == ' ' || c == '-' { '_' } else { c };
        if c.is_alphanumeric() || matches!(c, '_' | '.' | '\'') {
            slug.push(c);
            in_invalid_run = false;
        } else if !in_invalid_run {
            slug.push('_');
            in_invalid_run = true;
        }
    }
    while slug.contains("..") {
        slug = slug.replace("..", ".");
    }
    slug.chars()
        .take(120)
        .collect::<String>()
        .trim_matches(|c| c == '_' || c == '.' || c == '\'')
        .to_string()
}

fn resolved_lenient(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

/// Build a repeatable ID from a resolved local path.
pub fn stable_asset_id(source_file: impl AsRef<Path>) -> String {
    let resolved = resolved_lenient(source_file.as_ref());
    let digest = Sha256::digest(resolved.to_string_lossy().as_bytes());
    format!("media_{}", hex::encode(digest))
}

/// Stable vector-index key derived from the same digest as `asset_id`.
pub fn stable_asset_key(asset_id: &str) -> MediaResult<u64> {
    let hex_digits = asset_id
        .strip_prefix("media_")
        .ok_or_else(|| MediaAssetError::validation("asset_id must use the media_ prefix"))?;
    if hex_digits.len() < 16 {
        return Err(MediaAssetError::validation(
            "asset_id digest is too short for a stable vector key",
        ));
    }
    u64::from_str_radix(&hex_digits[..16], 16)
        .map(|value| value & 0x7fff_ffff_ffff_ffff)
        .map_err(|_| MediaAssetError::validation("asset_id digest is not hexadecimal"))
}

pub fn mime_type_for_extension(extension: &str) -> &'static str {
    match extension.to_ascii_lowercase().as_str() {
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".webp" => "image/webp",
        ".wav" => "audio/wav",
        ".mp3" => "audio/mpeg",
        ".m4a" => "audio/mp4",
        ".flac" => "audio/flac",
        ".mp4" => "video/mp4",
        ".mov" => "video/quicktime",
        ".m4v" => "video/x-m4v",
        ".webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

fn read_exact_or_none<const N: usize>(file: &mut fs::File) -> Option<[u8; N]> {
    let mut buf = [0_u8; N];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// Read duration from a RIFF/WAVE header without decoding audio.
///
/// This is the Rust equivalent of upstream's optional `soundfile` probe. Other
/// audio containers intentionally return `None` rather than pulling in heavy
/// media dependencies.
pub fn wav_header_duration(path: &Path) -> Option<f64> {
    let mut file = fs::File::open(path).ok()?;
    let riff = read_exact_or_none::<12>(&mut file)?;
    if &riff[..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
        return None;
    }

    let mut byte_rate = None;
    loop {
        let header = read_exact_or_none::<8>(&mut file)?;
        let chunk_id = &header[..4];
        let chunk_size = u32::from_le_bytes(header[4..8].try_into().ok()?) as u64;
        let data_start = file.stream_position().ok()?;
        if chunk_id == b"fmt " {
            let mut fmt_buf = vec![0_u8; chunk_size.min(40) as usize];
            file.read_exact(&mut fmt_buf).ok()?;
            if fmt_buf.len() >= 12 {
                byte_rate = Some(u32::from_le_bytes(fmt_buf[8..12].try_into().ok()?));
            }
        } else if chunk_id == b"data" {
            let rate = byte_rate?;
            if rate == 0 {
                return None;
            }
            let duration = chunk_size as f64 / f64::from(rate);
            return duration.is_finite().then_some(duration);
        }
        let padded = chunk_size.saturating_add(chunk_size % 2);
        file.seek(SeekFrom::Start(data_start.saturating_add(padded)))
            .ok()?;
    }
}

fn audio_duration(path: &Path) -> Option<f64> {
    wav_header_duration(path).filter(|duration| duration.is_finite() && *duration >= 0.0)
}

fn file_time_parts(metadata: &fs::Metadata) -> MediaResult<(u64, String)> {
    let modified = metadata.modified().map_err(|err| {
        MediaAssetError::validation(format!("could not read media modification time: {err}"))
    })?;
    let nanos = modified
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as u64)
        .unwrap_or(0);
    let iso = DateTime::<Utc>::from(modified).to_rfc3339_opts(SecondsFormat::Micros, true);
    Ok((nanos, iso))
}

/// Construct flat asset metadata from a path already checked by the adapter.
pub fn asset_from_path(
    path: impl AsRef<Path>,
    source_root: impl AsRef<Path>,
    media_type: MediaType,
    project: impl Into<String>,
    related_drawer_id: Option<String>,
) -> MediaResult<MediaAsset> {
    let resolved = fs::canonicalize(path.as_ref()).map_err(|err| {
        MediaAssetError::validation(format!(
            "media file cannot be resolved: {}: {err}",
            path.as_ref().display()
        ))
    })?;
    let root = fs::canonicalize(source_root.as_ref()).map_err(|err| {
        MediaAssetError::validation(format!(
            "media source root cannot be resolved: {}: {err}",
            source_root.as_ref().display()
        ))
    })?;
    let project = project.into();
    if project.trim().is_empty() {
        return Err(MediaAssetError::validation(
            "media source project must be a non-empty string",
        ));
    }
    let stat = resolved.metadata().map_err(|err| {
        MediaAssetError::validation(format!(
            "could not stat media file {}: {err}",
            resolved.display()
        ))
    })?;
    let (mtime_ns, modified_at) = file_time_parts(&stat)?;
    let extension = resolved
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_default();
    let source_digest = Sha256::digest(root.to_string_lossy().as_bytes());
    let asset = MediaAsset {
        asset_id: stable_asset_id(&resolved),
        source_id: format!("source_{}", hex::encode(source_digest)),
        source_file: resolved.to_string_lossy().to_string(),
        media_type,
        mime_type: mime_type_for_extension(&extension).to_string(),
        title: resolved
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("media")
            .to_string(),
        project,
        inferred_wing: media_type.inferred_wing().to_string(),
        file_size_bytes: stat.len(),
        file_mtime_ns: mtime_ns,
        file_modified_at: modified_at,
        related_drawer_id,
        segment_start: None,
        segment_end: None,
        duration: (media_type == MediaType::Audio)
            .then(|| audio_duration(&resolved))
            .flatten(),
        file_exists: true,
    };
    asset.validate()?;
    Ok(asset)
}

/// Optional local multimodal embedding provider.
///
/// Production providers perform local ONNX/model inference only when one of
/// these methods is called. Tests can supply tiny deterministic fakes; no
/// multi-GB model download is required to validate ingestion or search logic.
pub trait MediaEmbedder: Send + Sync {
    fn dimension(&self) -> usize;
    fn modalities(&self) -> &str;
    fn identity(&self) -> String;
    fn embed_media(&self, path: &Path, media_type: MediaType) -> anyhow::Result<Vec<f32>>;
    fn embed_query(&self, query: &str) -> anyhow::Result<Vec<f32>>;
    fn embed_code_query(&self, query: &str) -> anyhow::Result<Vec<f32>>;
}

/// Validate provider modality and dimension before touching storage or doing
/// costly inference, mirroring upstream `media.py`.
pub fn validate_media_provider(
    embedder: &dyn MediaEmbedder,
    media_type: MediaType,
) -> MediaResult<()> {
    let dimension = embedder.dimension();
    if !SUPPORTED_EMBEDDING_DIMENSIONS.contains(&dimension) {
        return Err(MediaAssetError::setup(format!(
            "media assets require EmbeddingGemma 2 dimension 768, 512, 256, or 128; configured dimension is {dimension}"
        )));
    }
    let modalities: Vec<&str> = embedder.modalities().split('+').collect();
    let needed = media_type.required_modality();
    if !modalities.contains(&needed) && !modalities.contains(&"all") {
        return Err(MediaAssetError::setup(format!(
            "EmbeddingGemma 2 is configured for {:?}; enable the {needed} encoder to index {media_type} assets",
            embedder.modalities()
        )));
    }
    Ok(())
}

/// Validate finite dimensions, reject zero vectors, and L2-normalize.
pub fn validate_media_vector(vector: &[f32], dimension: usize) -> MediaResult<Vec<f32>> {
    if vector.len() != dimension {
        return Err(MediaAssetError::validation(format!(
            "media embedder returned shape ({}); expected ({dimension},)",
            vector.len()
        )));
    }
    if vector.iter().any(|value| !value.is_finite()) {
        return Err(MediaAssetError::validation(
            "media embedder returned NaN or infinite values",
        ));
    }
    let norm = vector
        .iter()
        .map(|value| f64::from(*value) * f64::from(*value))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || norm <= 0.0 {
        return Err(MediaAssetError::validation(
            "media embedder returned a zero or invalid vector",
        ));
    }
    Ok(vector
        .iter()
        .map(|value| (*value as f64 / norm) as f32)
        .collect())
}
