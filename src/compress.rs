//! Persistent AAAK drawer compression.
//!
//! Ports the persistent behavior behind upstream `mempalace compress`
//! (`mempalace/cli/cmd_serve.py::cmd_compress`) to the Rust SQLite/usearch
//! storage engine. Before a drawer is overwritten its verbatim prior content
//! is journaled using the upstream revision record shape from
//! `mempalace/revisions.py`.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::MempalaceConfig;
use crate::dialect::Dialect;
use crate::vector_storage::{MemoryRecord, VectorStorage};

static REVISION_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default)]
pub struct CompressOptions {
    pub wing: Option<String>,
    pub dry_run: bool,
    pub config_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CompressReport {
    pub scanned: usize,
    pub compressed: usize,
    pub skipped_already_compressed: usize,
    pub original_chars: usize,
    pub compressed_chars: usize,
    pub dry_run: bool,
}

impl CompressReport {
    pub fn ratio(&self) -> f32 {
        if self.compressed_chars == 0 {
            0.0
        } else {
            self.original_chars as f32 / self.compressed_chars as f32
        }
    }
}

#[derive(Debug, Serialize)]
struct DrawerRevision<'a> {
    revision_id: String,
    drawer_id: String,
    content: &'a str,
    metadata: serde_json::Value,
    recorded_at: String,
}

/// Return the directory that owns `drawer_revisions.jsonl`.
///
/// Upstream stores revisions in the palace directory. In the Rust CLI the
/// `--palace` value may be either that directory or a SQLite file inside it,
/// so a file-like path contributes its parent instead.
pub fn revision_root(config: &MempalaceConfig) -> PathBuf {
    let raw = Path::new(&config.palace_path);
    let looks_like_file = raw.extension().is_some_and(|ext| {
        matches!(
            ext.to_string_lossy().to_ascii_lowercase().as_str(),
            "db" | "sqlite" | "sqlite3"
        )
    });
    if looks_like_file {
        raw.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| config.config_dir.clone())
    } else {
        raw.to_path_buf()
    }
}

pub fn revisions_path(config: &MempalaceConfig) -> PathBuf {
    revision_root(config).join("drawer_revisions.jsonl")
}

fn revision_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let count = REVISION_COUNTER.fetch_add(1, Ordering::SeqCst);
    let mut hasher = sha2::Sha256::new();
    use sha2::Digest;
    hasher.update(now.to_string().as_bytes());
    hasher.update(std::process::id().to_string().as_bytes());
    hasher.update(count.to_string().as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

struct RevisionAppendLock {
    file: std::fs::File,
}

impl RevisionAppendLock {
    fn acquire(journal_path: &Path) -> Result<Self> {
        let path = journal_path.with_extension("lock");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .with_context(|| format!("failed to open revision journal lock {}", path.display()))?;
        file.lock()
            .with_context(|| format!("failed to lock revision journal lock {}", path.display()))?;
        Ok(Self { file })
    }
}

impl Drop for RevisionAppendLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn journal_ends_mid_line(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    if file.seek(SeekFrom::End(-1)).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).is_ok() && byte[0] != b'\n'
}

/// Append a batch of prior drawers in one locked write and one fsync.
///
/// This mirrors `mempalace/revisions.py::append_drawer_revisions`: a crash-torn
/// trailing line is terminated before the new batch, append failure prevents
/// all subsequent overwrites, and the verbatim rows share one `recorded_at`.
fn append_drawer_revisions(
    config: &MempalaceConfig,
    records: &[MemoryRecord],
    reason: &str,
) -> Result<Vec<String>> {
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let root = revision_root(config);
    std::fs::create_dir_all(&root)
        .with_context(|| format!("failed to create revision directory {}", root.display()))?;
    let path = root.join("drawer_revisions.jsonl");
    let recorded_at = Utc::now().to_rfc3339();
    let mut revision_ids = Vec::with_capacity(records.len());
    let mut payload = String::new();

    for record in records {
        let id = revision_id();
        revision_ids.push(id.clone());
        let valid_from = DateTime::<Utc>::from_timestamp(record.valid_from, 0)
            .map(|d| d.to_rfc3339())
            .unwrap_or_else(|| record.valid_from.to_string());
        let metadata = serde_json::json!({
            "wing": record.wing,
            "room": record.room,
            "source_file": record.source_file,
            "valid_from": valid_from,
            "revision_reason": reason,
        });
        let row = DrawerRevision {
            revision_id: id,
            drawer_id: record.id.to_string(),
            content: &record.text_content,
            metadata,
            recorded_at: recorded_at.clone(),
        };
        payload.push_str(&serde_json::to_string(&row).context("serialize drawer revision")?);
        payload.push('\n');
    }

    let _lock = RevisionAppendLock::acquire(&path)?;
    if journal_ends_mid_line(&path) {
        payload.insert(0, '\n');
    }

    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .with_context(|| format!("failed to open revision journal {}", path.display()))?;
    file.write_all(payload.as_bytes())
        .with_context(|| format!("failed to append revision journal {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to fsync revision journal {}", path.display()))?;
    Ok(revision_ids)
}

fn load_dialect(
    config: &MempalaceConfig,
    explicit: Option<&Path>,
) -> Result<(Dialect, Option<PathBuf>)> {
    let mut selected = explicit.map(Path::to_path_buf);
    if selected.is_none() {
        for candidate in [
            PathBuf::from("entities.json"),
            revision_root(config).join("entities.json"),
        ] {
            if candidate.is_file() {
                selected = Some(candidate);
                break;
            }
        }
    }

    match selected {
        Some(path) if path.is_file() => Ok((Dialect::from_config(&path)?, Some(path))),
        Some(path) => Err(anyhow!(
            "entity config is not a regular file: {}",
            path.display()
        )),
        None => Ok((Dialect::default(), None)),
    }
}

fn compression_metadata(record: &MemoryRecord) -> HashMap<String, String> {
    let mut metadata = HashMap::new();
    metadata.insert("wing".to_string(), record.wing.clone());
    metadata.insert("room".to_string(), record.room.clone());
    if let Some(source) = &record.source_file {
        metadata.insert("source_file".to_string(), source.clone());
    }
    if let Some(date) = DateTime::<Utc>::from_timestamp(record.valid_from, 0) {
        metadata.insert("date".to_string(), date.to_rfc3339());
    }
    metadata
}

fn is_already_compressed(text: &str) -> bool {
    text.starts_with(crate::dialect::AAAK_VERSION) || text.starts_with("RAW|FBF|")
}

fn replace_index_vector(vs: &VectorStorage, id: i64, compressed: &str) -> Result<()> {
    let vector = vs.embed_single(compressed)?;
    let _ = vs.index.remove(id as u64);
    if vs.index.size() + 1 > vs.index.capacity() {
        let needed = vs.index.size() + 1;
        vs.index
            .reserve((needed * 2).max(64))
            .map_err(|e| anyhow!("usearch reserve failed: {e}"))?;
    }
    vs.index
        .add(id as u64, &vector)
        .map_err(|e| anyhow!("usearch add failed while replacing compressed vector: {e}"))?;
    Ok(())
}

/// Compress memory drawers in place, preserving their prior bytes in
/// `drawer_revisions.jsonl` before overwriting them.
///
/// Upstream references: `mempalace/cli/cmd_serve.py::cmd_compress` for the
/// CLI flags and AAAK transformation, and `mempalace/revisions.py` for the
/// append-only prior-text journal shape.
pub fn compress_drawers(
    config: &MempalaceConfig,
    options: CompressOptions,
) -> Result<CompressReport> {
    let vs = VectorStorage::new(
        config.config_dir.join("vectors.db"),
        config.config_dir.join("vectors.usearch"),
    )?;
    let records = vs.get_memories(options.wing.as_deref(), None, usize::MAX)?;
    let (dialect, entity_config) = load_dialect(config, options.config_path.as_deref())?;

    if let Some(path) = entity_config {
        println!("  Loaded entity config: {}", path.display());
    }

    let mut report = CompressReport {
        scanned: records.len(),
        dry_run: options.dry_run,
        ..CompressReport::default()
    };

    println!(
        "\n  Compressing {} drawers{}...",
        records.len(),
        options
            .wing
            .as_ref()
            .map(|w| format!(" in wing '{}'", w))
            .unwrap_or_default()
    );

    let mut pending: Vec<(MemoryRecord, String)> = Vec::new();
    for record in records {
        if is_already_compressed(&record.text_content) {
            report.skipped_already_compressed += 1;
            continue;
        }

        let compressed =
            dialect.compress(&record.text_content, Some(compression_metadata(&record)));
        report.original_chars += record.text_content.len();
        report.compressed_chars += compressed.len();

        if options.dry_run {
            println!(
                "  [{}/{}] {} chars -> {} chars\n    {}",
                record.wing,
                record.room,
                record.text_content.len(),
                compressed.len(),
                compressed
            );
        } else {
            pending.push((record, compressed));
        }
    }

    if !pending.is_empty() {
        // Journal every verbatim original before the first overwrite. If the
        // locked/fsynced append fails, no drawer in this batch is mutated.
        let prior_records: Vec<MemoryRecord> =
            pending.iter().map(|(record, _)| record.clone()).collect();
        append_drawer_revisions(config, &prior_records, "compress")?;
        for (record, compressed) in pending {
            vs.update_memory_summary(record.id, &compressed)?;
            replace_index_vector(&vs, record.id, &compressed)?;
            report.compressed += 1;
        }
    }

    if !options.dry_run && report.compressed > 0 {
        vs.save_index(config.config_dir.join("vectors.usearch"))?;
    }

    println!(
        "  Total: {} chars -> {} chars ({:.1}x compression)",
        report.original_chars,
        report.compressed_chars,
        report.ratio()
    );
    if options.dry_run {
        println!("  (dry run -- nothing stored)");
    } else {
        println!(
            "  Rewrote {} drawers; prior text is journaled in {}",
            report.compressed,
            revisions_path(config).display()
        );
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(root: &Path) -> MempalaceConfig {
        let mut config = MempalaceConfig::new(Some(root.join("config")));
        config.palace_path = root.join("palace").to_string_lossy().to_string();
        config
    }

    fn record(id: i64, text: &str) -> MemoryRecord {
        MemoryRecord {
            id,
            text_content: text.to_string(),
            wing: "wing".to_string(),
            room: "room".to_string(),
            source_file: Some("source.md".to_string()),
            valid_from: 1_700_000_000,
            valid_to: None,
            score: 0.0,
            importance: 1.0,
        }
    }

    #[test]
    fn already_compressed_detection() {
        assert!(is_already_compressed("V:3.2\n0:ALI|misc"));
        assert!(is_already_compressed("RAW|FBF|plain"));
        assert!(!is_already_compressed("plain text"));
    }

    #[test]
    fn revision_batch_handles_torn_tail_and_preserves_verbatim_content() {
        let root = tempfile::tempdir().unwrap();
        let config = test_config(root.path());
        let palace = revision_root(&config);
        std::fs::create_dir_all(&palace).unwrap();
        let journal = palace.join("drawer_revisions.jsonl");
        std::fs::write(&journal, "{\"torn\":").unwrap();

        let records = vec![record(1, "first verbatim"), record(2, "second verbatim")];
        let ids = append_drawer_revisions(&config, &records, "compress").unwrap();
        assert_eq!(ids.len(), 2);

        let text = std::fs::read_to_string(&journal).unwrap();
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("{\"torn\":"));
        let rows: Vec<serde_json::Value> = lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["content"], "first verbatim");
        assert_eq!(rows[1]["content"], "second verbatim");
        assert_eq!(rows[0]["metadata"]["revision_reason"], "compress");
        assert_eq!(rows[0]["recorded_at"], rows[1]["recorded_at"]);
    }
}
