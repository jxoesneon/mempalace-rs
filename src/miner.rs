use crate::config::MempalaceConfig;
use crate::models::Wing;
use crate::storage::Storage;
use crate::vector_storage::VectorStorage;
use anyhow::{anyhow, Result};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

pub const READABLE_EXTENSIONS: &[&str] = &[
    ".txt", ".md", ".py", ".js", ".ts", ".jsx", ".tsx", ".json", ".yaml", ".yml", ".html", ".css",
    ".java", ".go", ".rs", ".rb", ".sh", ".csv", ".sql", ".toml",
];

pub const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "env",
    "dist",
    "build",
    ".next",
    "coverage",
    ".mempalace",
    "target",
];

pub const CHUNK_SIZE: usize = 800;
pub const CHUNK_OVERLAP: usize = 100;
pub const MIN_CHUNK_SIZE: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChunkMetadata {
    pub content: String,
    pub chunk_index: usize,
    pub line_start: usize,
    pub line_end: usize,
}

pub fn chunk_text_with_config(
    content: &str,
    chunk_size: usize,
    chunk_overlap: usize,
    min_chunk_size: usize,
) -> Result<Vec<ChunkMetadata>> {
    if chunk_size == 0 {
        anyhow::bail!("chunk_size must be a positive integer");
    }
    if chunk_overlap > chunk_size / 2 {
        anyhow::bail!(
            "chunk_overlap ({}) must be at most chunk_size / 2 ({}); a larger overlap can loop forever (#2056)",
            chunk_overlap,
            chunk_size / 2
        );
    }
    let content_trimmed = content.trim();
    if content_trimmed.is_empty() {
        return Ok(vec![]);
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    let mut chunk_index = 0;

    let mut nl_before_start = 0usize;
    let mut start_anchor = 0usize;
    let mut nl_before_end = 0usize;
    let mut end_anchor = 0usize;

    while start < content.len() {
        while start < content.len() && !content.is_char_boundary(start) {
            start += 1;
        }
        if start >= content.len() {
            break;
        }

        let mut end = std::cmp::min(start + chunk_size, content.len());

        while end > start && !content.is_char_boundary(end) {
            end -= 1;
        }

        if end < content.len() {
            let slice = &content[start..end];
            if let Some(newline_pos) = slice.rfind("\n\n") {
                if newline_pos > chunk_size / 2 {
                    end = start + newline_pos;
                }
            } else if let Some(newline_pos) = slice.rfind('\n') {
                if newline_pos > chunk_size / 2 {
                    end = start + newline_pos;
                }
            }
        }

        while end > start && !content.is_char_boundary(end) {
            end -= 1;
        }

        let chunk = content[start..end].trim();
        if chunk.len() >= min_chunk_size {
            // O(N) incremental line counting (#2054)
            let line_start = if start >= start_anchor {
                nl_before_start += content[start_anchor..start].matches('\n').count();
                start_anchor = start;
                nl_before_start + 1
            } else {
                content[..start].matches('\n').count() + 1
            };

            let line_end = if end >= end_anchor {
                nl_before_end += content[end_anchor..end].matches('\n').count();
                end_anchor = end;
                nl_before_end + 1
            } else {
                content[..end].matches('\n').count() + 1
            };

            chunks.push(ChunkMetadata {
                content: chunk.to_string(),
                chunk_index,
                line_start,
                line_end,
            });
            chunk_index += 1;
        }

        if end >= content.len() {
            break;
        }

        let next_start = if end > chunk_overlap {
            let mut s = end - chunk_overlap;
            while s < end && !content.is_char_boundary(s) {
                s += 1;
            }
            if s >= end {
                end
            } else {
                s
            }
        } else {
            0
        };

        if next_start <= start {
            start = end;
        } else {
            start = next_start;
        }
    }

    Ok(chunks)
}

pub fn chunk_text(content: &str) -> Vec<String> {
    chunk_text_with_config(content, CHUNK_SIZE, CHUNK_OVERLAP, MIN_CHUNK_SIZE)
        .map(|chunks| chunks.into_iter().map(|c| c.content).collect())
        .unwrap_or_default()
}

pub fn detect_room(
    filepath: &Path,
    content: &str,
    config: &MempalaceConfig,
    project_path: &Path,
) -> String {
    let relative = filepath
        .strip_prefix(project_path)
        .unwrap_or(filepath)
        .to_string_lossy()
        .to_lowercase();
    let filename = filepath
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    // Priority 1: folder path contains room name
    let path_parts: Vec<&str> = relative.split(['/', '\\']).collect();
    if path_parts.len() > 1 {
        for part in &path_parts[..path_parts.len() - 1] {
            for wing in &config.topic_wings {
                if !part.is_empty()
                    && (part.contains(&wing.to_lowercase()) || wing.to_lowercase().contains(part))
                {
                    return wing.clone();
                }
            }
        }
    }

    // Priority 2: filename matches room name
    for wing in &config.topic_wings {
        if !filename.is_empty()
            && (filename.contains(&wing.to_lowercase()) || wing.to_lowercase().contains(&filename))
        {
            return wing.clone();
        }
    }

    // Priority 3: keyword scoring (Halls)
    detect_hall(content, config)
}

pub fn detect_hall(content: &str, config: &MempalaceConfig) -> String {
    let content_lower = content
        .chars()
        .take(5000) // Scan deeper for halls
        .collect::<String>()
        .to_lowercase();

    let mut scores = HashMap::new();
    for (hall, keywords) in &config.hall_keywords {
        let mut score = 0;
        for kw in keywords {
            score += content_lower.matches(&kw.to_lowercase()).count();
        }
        if score > 0 {
            scores.insert(hall.clone(), score);
        }
    }

    if let Some((best, _)) = scores.into_iter().max_by_key(|&(_, count)| count) {
        return best;
    }

    "general".to_string()
}

fn room_tokens(value: &str) -> HashSet<String> {
    value
        .to_lowercase()
        .split(['-', '_', '.', '/'])
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
}

fn room_name_matches(a: &str, b: &str) -> bool {
    let a = a.to_lowercase();
    let b = b.to_lowercase();
    a == b || room_tokens(&a).contains(&b) || room_tokens(&b).contains(&a)
}

/// Route a file through the rooms declared by miner-owned project YAML.
///
/// This mirrors upstream's priority order: folder path match, filename match,
/// content keyword scoring, then the `general` fallback.
pub fn detect_room_with_rooms(
    filepath: &Path,
    content: &str,
    rooms: &[crate::project_config::ProjectRoomConfig],
    project_path: &Path,
) -> String {
    let relative = filepath
        .strip_prefix(project_path)
        .unwrap_or(filepath)
        .to_string_lossy()
        .replace('\\', "/")
        .to_lowercase();
    let filename = filepath
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    let path_parts: Vec<&str> = relative.split('/').collect();
    if path_parts.len() > 1 {
        for part in &path_parts[..path_parts.len() - 1] {
            for room in rooms {
                let mut candidates =
                    vec![room.match_name.clone().unwrap_or_else(|| room.name.clone())];
                candidates.extend(room.keywords.iter().cloned());
                if candidates
                    .iter()
                    .any(|candidate| room_name_matches(part, candidate))
                {
                    return room.name.clone();
                }
            }
        }
    }

    for room in rooms {
        let match_name = room.match_name.as_deref().unwrap_or(&room.name);
        if room_name_matches(&filename, match_name) {
            return room.name.clone();
        }
    }

    let content_lower = content
        .chars()
        .take(2000)
        .collect::<String>()
        .to_lowercase();
    let mut best_room: Option<(&str, usize)> = None;
    for room in rooms {
        let match_name = room.match_name.as_deref().unwrap_or(&room.name);
        let mut score = content_lower.matches(&match_name.to_lowercase()).count();
        for keyword in &room.keywords {
            score += content_lower.matches(&keyword.to_lowercase()).count();
        }
        if score > 0
            && best_room
                .map(|(_, best_score)| score > best_score)
                .unwrap_or(true)
        {
            best_room = Some((room.name.as_str(), score));
        }
    }
    if let Some((room, _)) = best_room {
        return room.to_string();
    }

    "general".to_string()
}

pub fn get_mineable_files(project_path: &Path, no_gitignore: bool) -> Vec<std::path::PathBuf> {
    get_mineable_files_with_options(project_path, no_gitignore, false, false)
}

fn build_project_exclude_matcher(
    project_path: &Path,
    exclude_patterns: &[String],
) -> Option<ignore::gitignore::Gitignore> {
    if exclude_patterns.is_empty() {
        return None;
    }

    let mut builder = ignore::gitignore::GitignoreBuilder::new(project_path);
    let mut has_valid_pattern = false;
    for pattern in exclude_patterns {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            continue;
        }
        if builder.add_line(None, pattern).is_ok() {
            has_valid_pattern = true;
        }
    }
    if !has_valid_pattern {
        return None;
    }
    builder.build().ok()
}

/// Discover mineable project files with explicit controls for `.gitignore`,
/// ignored/hidden directories, and office document formats via `format_miner`.
///
/// Canonical root boundary enforcement always applies so symlinks escaping
/// `project_path` are never returned.
pub fn get_mineable_files_with_options(
    project_path: &Path,
    no_gitignore: bool,
    include_ignored: bool,
    include_office_formats: bool,
) -> Vec<std::path::PathBuf> {
    get_mineable_files_scan(
        project_path,
        no_gitignore,
        include_ignored,
        include_office_formats,
        &[],
    )
}

fn get_mineable_files_scan(
    project_path: &Path,
    no_gitignore: bool,
    include_ignored: bool,
    include_office_formats: bool,
    exclude_patterns: &[String],
) -> Vec<std::path::PathBuf> {
    use ignore::WalkBuilder;
    let mut files = Vec::new();

    let canonical_root = match project_path.canonicalize() {
        Ok(p) => p,
        Err(_) => return files,
    };

    let office_exts: Vec<&'static str> = if include_office_formats {
        crate::format_miner::supported_formats()
    } else {
        Vec::new()
    };

    let mut builder = WalkBuilder::new(&canonical_root);
    builder.follow_links(false).require_git(false);
    if no_gitignore || include_ignored {
        builder
            .ignore(false)
            .git_ignore(false)
            .git_exclude(false)
            .git_global(false);
    }
    if include_ignored {
        builder.hidden(false);
    }
    if let Some(matcher) = build_project_exclude_matcher(&canonical_root, exclude_patterns) {
        builder.filter_entry(move |entry| {
            let is_dir = entry
                .file_type()
                .map(|file_type| file_type.is_dir())
                .unwrap_or_else(|| entry.path().is_dir());
            !matcher
                .matched_path_or_any_parents(entry.path(), is_dir)
                .is_ignore()
        });
    }

    for entry in builder.build().flatten() {
        let path = entry.path();
        if path == canonical_root {
            continue;
        }
        // Boundary check: only process entries whose canonical path can be
        // resolved and proven to stay under the canonical project root.
        let canonical = match path.canonicalize() {
            Ok(c) => c,
            Err(_) => continue,
        };
        if !canonical.starts_with(&canonical_root) {
            continue;
        }

        let rel = canonical
            .strip_prefix(&canonical_root)
            .unwrap_or(&canonical);
        let skip_component = rel.components().any(|comp| {
            let name = comp.as_os_str().to_string_lossy();
            if name == ".git" || name == ".mempalace" {
                return true;
            }
            !include_ignored && SKIP_DIRS.contains(&name.as_ref())
        });
        if skip_component {
            continue;
        }

        if path.is_file() {
            let extension = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            let ext_with_dot = format!(".{}", extension);
            let is_readable = READABLE_EXTENSIONS.contains(&ext_with_dot.as_str());
            let is_office = include_office_formats && office_exts.contains(&ext_with_dot.as_str());
            if is_readable || is_office {
                let filename = path.file_name().unwrap_or_default().to_string_lossy();
                let is_mempalace_project_file = crate::project_config::MEMPALACE_PROJECT_FILES
                    .iter()
                    .any(|name| filename == *name);
                if !is_mempalace_project_file
                    && filename != "mempalace.json"
                    && filename != "package-lock.json"
                {
                    files.push(path.to_path_buf());
                }
            }
        }
    }
    files.sort();
    files
}

use sha2::{Digest, Sha256};

pub fn prepare_documents(
    chunks: Vec<String>,
    wing_name: &str,
    room: &str,
    source_file: &str,
) -> (
    Vec<String>,
    Vec<String>,
    Vec<serde_json::Map<String, serde_json::Value>>,
) {
    let mut ids = Vec::new();
    let mut documents = Vec::new();
    let mut metadatas = Vec::new();

    let mtime = fs::metadata(source_file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    for (i, chunk) in chunks.into_iter().enumerate() {
        let drawer_id = format!(
            "drawer_{}_{}_{}",
            wing_name,
            room,
            hash_string(&format!("{}{}", source_file, i))
        );
        ids.push(drawer_id);
        documents.push(chunk);
        metadatas.push(
            json!({
                "wing": wing_name,
                "room": room,
                "source_file": source_file,
                "source_mtime": mtime,
                "chunk_index": i,
                "filed_at": chrono::Utc::now().to_rfc3339(),
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
        );
    }
    (ids, documents, metadatas)
}

pub type ProjectFileResult = (
    String,
    Vec<String>,
    Vec<String>,
    Vec<serde_json::Map<String, serde_json::Value>>,
);

pub fn process_project_file(
    content: &str,
    wing_name: &str,
    source_file: &str,
    path: &Path,
    config: &MempalaceConfig,
    project_path: &Path,
) -> Option<ProjectFileResult> {
    let opts = ProjectMineOptions::default();
    process_project_file_with_options(
        content,
        wing_name,
        source_file,
        path,
        config,
        project_path,
        &opts,
    )
}

/// Chunk, detect room, apply chunk limits, and attach provenance metadata for
/// one project file using [`ProjectMineOptions`].
pub fn process_project_file_with_options(
    content: &str,
    wing_name: &str,
    source_file: &str,
    path: &Path,
    config: &MempalaceConfig,
    project_path: &Path,
    options: &ProjectMineOptions,
) -> Option<ProjectFileResult> {
    process_project_file_inner(
        content,
        wing_name,
        source_file,
        path,
        config,
        project_path,
        options,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn process_project_file_inner(
    content: &str,
    wing_name: &str,
    source_file: &str,
    path: &Path,
    config: &MempalaceConfig,
    project_path: &Path,
    options: &ProjectMineOptions,
    project_rooms: Option<&[crate::project_config::ProjectRoomConfig]>,
) -> Option<ProjectFileResult> {
    let (default_size, default_overlap) = config.validate_chunk_config();
    let chunk_size = options.chunk_size.unwrap_or(default_size);
    let chunk_overlap = options.chunk_overlap.unwrap_or(default_overlap);
    let min_chunk_size = options.min_chunk_size.unwrap_or(MIN_CHUNK_SIZE);

    let mut chunk_metas =
        chunk_text_with_config(content, chunk_size, chunk_overlap, min_chunk_size).ok()?;
    if chunk_metas.is_empty() {
        return None;
    }

    let truncated = if let Some(cap) = options.max_chunks_per_file {
        let was_truncated = chunk_metas.len() > cap;
        chunk_metas.truncate(cap);
        was_truncated
    } else {
        false
    };
    if chunk_metas.is_empty() {
        return None;
    }

    let chunks: Vec<String> = chunk_metas.iter().map(|c| c.content.clone()).collect();
    let room = project_rooms
        .map(|rooms| detect_room_with_rooms(path, content, rooms, project_path))
        .unwrap_or_else(|| detect_room(path, content, config, project_path));
    let (ids, documents, mut metadatas) = prepare_documents(chunks, wing_name, &room, source_file);

    for (meta, cm) in metadatas.iter_mut().zip(chunk_metas.iter()) {
        meta.insert("line_start".to_string(), json!(cm.line_start));
        meta.insert("line_end".to_string(), json!(cm.line_end));
        meta.insert("ingest_mode".to_string(), json!("projects"));
        if truncated {
            meta.insert("truncated".to_string(), json!(true));
        }
        if let Some(agent_name) = &options.agent {
            meta.insert("author".to_string(), json!(agent_name));
            meta.insert("added_by".to_string(), json!(agent_name));
        }
    }

    Some((room, ids, documents, metadatas))
}

#[derive(Debug, Clone, Default)]
pub struct MineOptions {
    pub wing_override: Option<String>,
    pub no_gitignore: bool,
    pub agent: Option<String>,
    pub limit: Option<usize>,
    pub dry_run: bool,
}

/// Extended project mining options covering ignore overrides, write-routing,
/// corpus origin redetection, project scanning, chunk caps, and office formats.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProjectMineOptions {
    pub wing_override: Option<String>,
    pub no_gitignore: bool,
    pub include_ignored: bool,
    pub agent: Option<String>,
    pub limit: Option<usize>,
    pub dry_run: bool,
    pub max_chunks_per_file: Option<usize>,
    pub chunk_size: Option<usize>,
    pub chunk_overlap: Option<usize>,
    pub min_chunk_size: Option<usize>,
    pub redetect_origin: bool,
    pub use_project_scanner: bool,
    pub write_routing_policy: Option<crate::write_routing::WriteRoutingPolicy>,
    pub daemon_available: bool,
    pub daemon_can_start: bool,
    pub extract_office_formats: bool,
}

impl Default for ProjectMineOptions {
    fn default() -> Self {
        Self {
            wing_override: None,
            no_gitignore: false,
            include_ignored: false,
            agent: None,
            limit: None,
            dry_run: false,
            max_chunks_per_file: None,
            chunk_size: None,
            chunk_overlap: None,
            min_chunk_size: None,
            redetect_origin: false,
            use_project_scanner: true,
            write_routing_policy: None,
            daemon_available: false,
            daemon_can_start: false,
            extract_office_formats: false,
        }
    }
}

impl From<MineOptions> for ProjectMineOptions {
    fn from(opts: MineOptions) -> Self {
        Self {
            wing_override: opts.wing_override,
            no_gitignore: opts.no_gitignore,
            agent: opts.agent,
            limit: opts.limit,
            dry_run: opts.dry_run,
            ..Self::default()
        }
    }
}

/// Summary report returned by [`mine_project_with_options`].
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ProjectMineReport {
    pub wing: String,
    pub files_scanned: usize,
    pub files_processed: usize,
    pub files_skipped_mtime: usize,
    pub files_truncated_by_chunk_limit: usize,
    pub drawers_filed: usize,
    pub project_info: Option<crate::project_scanner::ProjectInfo>,
    pub detected_origin: Option<crate::corpus_origin::OriginResult>,
    pub routing_decision: Option<crate::write_routing::WriteRoutingDecision>,
    pub dry_run: bool,
}

pub async fn mine_project(
    dir: &str,
    storage: &Storage,
    config: &MempalaceConfig,
    options: MineOptions,
) -> Result<()> {
    mine_project_with_options(dir, storage, config, options.into())
        .await
        .map(|_| ())
}

/// Full-featured project mining pipeline wiring `write_routing`,
/// `project_scanner`, `corpus_origin`, `include_ignored`, chunk caps, and
/// optional read-only `format_miner` office-document extraction.
pub async fn mine_project_with_options(
    dir: &str,
    storage: &Storage,
    config: &MempalaceConfig,
    options: ProjectMineOptions,
) -> Result<ProjectMineReport> {
    let project_path_raw = Path::new(dir);
    if !project_path_raw.exists() || !project_path_raw.is_dir() {
        return Err(anyhow!(
            "Directory does not exist or is not a directory: {}",
            dir
        ));
    }
    let project_path = project_path_raw.canonicalize()?;

    // Resolve the daemon route before touching the palace. `daemon_available`
    // remains an explicit test/embedding hook, but production callers are not
    // required to perform the localhost probe themselves.
    let effective_policy = options
        .write_routing_policy
        .unwrap_or(config.write_routing_policy);
    let daemon_available = options.daemon_available
        || (effective_policy != crate::write_routing::WriteRoutingPolicy::Direct
            && crate::write_routing::probe_daemon_available(config).await);
    let routing_decision = crate::write_routing::enforce_write_route(
        options.write_routing_policy,
        config.write_routing_policy,
        daemon_available,
        options.daemon_can_start,
    )?;

    if routing_decision.use_daemon() {
        let payload = json!({
            "source": project_path.to_string_lossy(),
            "mode": if options.extract_office_formats { "extract" } else { "projects" },
            "wing": options.wing_override.clone(),
            "agent": options.agent.clone(),
            "limit": options.limit.unwrap_or(0),
            "dry_run": options.dry_run,
            "no_gitignore": options.no_gitignore,
            "include_ignored": if options.include_ignored { vec!["*"] } else { Vec::<&str>::new() },
            "max_chunks_per_file": options.max_chunks_per_file,
            "chunk_size": options.chunk_size,
            "chunk_overlap": options.chunk_overlap,
            "min_chunk_size": options.min_chunk_size,
            "redetect_origin": options.redetect_origin,
        });
        let job = crate::write_routing::submit_daemon_job(
            config,
            "mine",
            payload,
            None,
            true,
            std::time::Duration::from_secs(60),
        )
        .await?;
        if crate::write_routing::job_deferred_by_lock(&job) {
            let message = job
                .error
                .as_ref()
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("palace write lock is held by another process");
            return Err(anyhow!("daemon mine deferred: {}", message));
        }
        if job.state != "succeeded" {
            let message = job
                .error
                .as_ref()
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("daemon mine job failed");
            return Err(anyhow!("daemon mine job {}: {}", job.state, message));
        }
        let mut routed_report = job
            .result
            .as_ref()
            .and_then(|result| result.get("output"))
            .and_then(|output| serde_json::from_value::<ProjectMineReport>(output.clone()).ok())
            .unwrap_or_default();
        routed_report.routing_decision = Some(routing_decision);
        routed_report.dry_run = options.dry_run;
        return Ok(routed_report);
    }

    let _write_lock = if options.dry_run {
        None
    } else {
        Some(crate::write_routing::try_acquire_write_lock(config)?)
    };

    let project_info = if options.use_project_scanner {
        crate::project_scanner::scan_project(&project_path)
            .ok()
            .and_then(|res| res.projects.into_iter().next())
    } else {
        None
    };

    let project_resolution = crate::project_config::resolve_project_config(&project_path)?;
    let project_rooms = project_resolution.rooms_or_default();
    let files = get_mineable_files_scan(
        &project_path,
        options.no_gitignore,
        options.include_ignored,
        options.extract_office_formats,
        &project_resolution.project.exclude_patterns,
    );

    let wing_name = options
        .wing_override
        .clone()
        .unwrap_or_else(|| project_resolution.effective_wing());

    let mut report = ProjectMineReport {
        wing: wing_name.clone(),
        files_scanned: files.len(),
        project_info,
        routing_decision: Some(routing_decision),
        dry_run: options.dry_run,
        ..Default::default()
    };

    if files.is_empty() {
        return Ok(report);
    }

    tracing::info!(
        "Mining project files in: {:?} into wing: {}",
        project_path,
        wing_name
    );

    let wing = Wing {
        name: wing_name.clone(),
        r#type: "project".to_string(),
        keywords: vec![],
    };

    if !options.dry_run {
        match storage.add_wing(&wing) {
            Ok(_) => {}
            Err(e) => {
                if !e.to_string().contains("UNIQUE") {
                    return Err(e.into());
                }
            }
        }
    }

    let mut vs = if options.dry_run {
        None
    } else {
        Some(VectorStorage::open_for_config(config)?)
    };

    const BATCH_SIZE: usize = 32;
    const MAX_ORIGIN_SAMPLES: usize = 20;
    const MAX_ORIGIN_SAMPLE_CHARS: usize = 4000;

    let mut batch_texts = Vec::new();
    let mut batch_wings = Vec::new();
    let mut batch_rooms = Vec::new();
    let mut batch_sources = Vec::new();
    let mut batch_mtimes = Vec::new();
    let mut batch_flushes = 0usize;
    let mut origin_samples = Vec::new();

    let office_exts: Vec<&'static str> = if options.extract_office_formats {
        crate::format_miner::supported_formats()
    } else {
        Vec::new()
    };
    let format_miner = if options.extract_office_formats {
        Some(crate::format_miner::FormatMiner::new())
    } else {
        None
    };

    for path in files {
        if let Some(l) = options.limit {
            if report.files_processed >= l {
                break;
            }
        }
        let source_file = path.to_string_lossy().to_string();

        let current_mtime = fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);

        if let Some(store) = vs.as_ref() {
            if let Some(stored_mtime) = store.get_source_mtime(&source_file)? {
                if (stored_mtime - current_mtime).abs() < 0.001 {
                    report.files_skipped_mtime += 1;
                    report.files_processed += 1;
                    continue;
                }
                if !options.dry_run {
                    crate::revisions::record_source_file_revisions(
                        &store.db,
                        &config.palace_dir(),
                        &source_file,
                        "remine_overwrite",
                    )?;
                }
            }
        }

        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        let ext_with_dot = format!(".{}", ext);

        let content_opt = if options.extract_office_formats
            && office_exts.contains(&ext_with_dot.as_str())
            && !READABLE_EXTENSIONS.contains(&ext_with_dot.as_str())
        {
            format_miner
                .as_ref()
                .and_then(|fm| fm.extract_text(&path).0)
        } else {
            fs::read_to_string(&path).ok()
        };

        if let Some(content) = content_opt {
            if options.redetect_origin && origin_samples.len() < MAX_ORIGIN_SAMPLES {
                let sample: String = content.chars().take(MAX_ORIGIN_SAMPLE_CHARS).collect();
                if !sample.trim().is_empty() {
                    origin_samples.push(sample);
                }
            }

            if let Some((room, _ids, documents, metadatas)) = process_project_file_inner(
                &content,
                &wing_name,
                &source_file,
                &path,
                config,
                &project_path,
                &options,
                Some(&project_rooms),
            ) {
                let was_truncated = metadatas
                    .first()
                    .and_then(|m| m.get("truncated"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if was_truncated {
                    report.files_truncated_by_chunk_limit += 1;
                }

                if let Some(store) = vs.as_mut() {
                    let old_ids: Vec<i64> = {
                        let mut stmt = store.db.prepare(
                            "SELECT id FROM memories WHERE source_file = ?1 ORDER BY id",
                        )?;
                        {
                            let rows = stmt.query_map(rusqlite::params![source_file], |row| {
                                row.get::<_, i64>(0)
                            })?;
                            rows.collect::<rusqlite::Result<Vec<_>>>()?
                        }
                    };
                    for old_id in old_ids {
                        store.delete_memory(old_id)?;
                    }
                }

                let mut count = 0usize;
                for doc in documents {
                    if let Some(store) = vs.as_mut() {
                        batch_texts.push(doc);
                        batch_wings.push(wing_name.clone());
                        batch_rooms.push(room.clone());
                        batch_sources.push(Some(source_file.clone()));
                        batch_mtimes.push(Some(current_mtime));

                        if batch_texts.len() >= BATCH_SIZE {
                            store.add_memories_batch(
                                std::mem::take(&mut batch_texts),
                                std::mem::take(&mut batch_wings),
                                std::mem::take(&mut batch_rooms),
                                std::mem::take(&mut batch_sources),
                                std::mem::take(&mut batch_mtimes),
                            )?;
                            batch_flushes += 1;
                            if batch_flushes.is_multiple_of(10) {
                                store.save_index_for_config(config)?;
                            }
                        }
                    }
                    count += 1;
                }
                report.drawers_filed += count;
                let filename = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                println!(
                    "  ✓ {} {} drawers from {}",
                    if options.dry_run {
                        "[DRY RUN] Would file"
                    } else {
                        "Filed"
                    },
                    count,
                    filename
                );
            }
        }
        report.files_processed += 1;
    }

    if options.redetect_origin {
        report.detected_origin = Some(crate::corpus_origin::detect_origin_heuristic(
            &origin_samples,
        ));
    }

    if let Some(store) = vs.as_mut() {
        if !batch_texts.is_empty() {
            store.add_memories_batch(
                batch_texts,
                batch_wings,
                batch_rooms,
                batch_sources,
                batch_mtimes,
            )?;
        }
        store.save_index_for_config(config)?;
    }

    Ok(report)
}

fn hash_string(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;
    use std::fs;

    #[test]
    fn test_chunk_text() {
        let content = "A".repeat(1000);
        let chunks = chunk_text(&content);
        assert!(chunks.len() > 1);
    }

    #[test]
    fn test_chunk_text_empty() {
        assert!(chunk_text("").is_empty());
        assert!(chunk_text("   ").is_empty());
    }

    #[test]
    fn test_chunk_text_short() {
        let chunks = chunk_text("Hello world");
        assert!(chunks.is_empty()); // MIN_CHUNK_SIZE is 50
    }

    #[test]
    fn test_chunk_text_exact_min() {
        let content = "A".repeat(50);
        let chunks = chunk_text(&content);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], content);
    }

    #[test]
    fn test_chunk_text_newline_break() {
        let part1 = "A".repeat(600);
        let part2 = "B".repeat(600);
        let content = format!("{}\n\n{}", part1, part2);
        let chunks = chunk_text(&content);
        // It should break at the double newline
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].contains('A'));
        assert!(!chunks[0].contains('B'));
    }

    #[test]
    fn test_chunk_text_long_with_breaks() {
        // Test paragraph break: \n\n after CHUNK_SIZE / 2 (which is 400)
        let part1 = "A".repeat(450);
        let part2 = "B".repeat(450);
        let content = format!("{}\n\n{}", part1, part2);
        let chunks = chunk_text(&content);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].len(), 450);

        // Test line break: \n after CHUNK_SIZE / 2
        let content_single = format!("{}\n{}", part1, part2);
        let chunks2 = chunk_text(&content_single);
        assert!(chunks2.len() >= 2);
        assert_eq!(chunks2[0].len(), 450);
    }

    #[test]
    fn test_detect_room() {
        let mut hall_keywords = std::collections::HashMap::new();
        hall_keywords.insert(
            "frontend".to_string(),
            vec!["react".to_string(), "css".to_string()],
        );
        hall_keywords.insert("room2".to_string(), vec!["banana".to_string()]);
        let config = MempalaceConfig {
            topic_wings: vec![
                "infra".to_string(),
                "backend".to_string(),
                "arch".to_string(),
            ],
            hall_keywords,
            ..Default::default()
        };

        let project_path = std::path::Path::new("/project");

        // Priority 1: Path contains room
        let path = std::path::Path::new("/project/infra/module.rs");
        assert_eq!(
            detect_room(path, "some code", &config, project_path),
            "infra"
        );

        let path_sub = std::path::Path::new("/project/infrastructure/module.rs");
        assert_eq!(detect_room(path_sub, "", &config, project_path), "infra");

        let path_super = std::path::Path::new("/project/inf/module.rs");
        assert_eq!(detect_room(path_super, "", &config, project_path), "infra");

        let path_exact = std::path::Path::new("/project/backend/module.rs");
        assert_eq!(
            detect_room(path_exact, "", &config, project_path),
            "backend"
        );

        let path2 = std::path::Path::new("/project/my_arch_folder/file.rs");
        assert_eq!(detect_room(path2, "", &config, project_path), "arch");

        // Priority 2: Filename contains room
        let path3 = std::path::Path::new("/project/src/infra.rs");
        assert_eq!(detect_room(path3, "", &config, project_path), "infra");

        let path4 = std::path::Path::new("/project/src/backend_utils.rs");
        assert_eq!(
            detect_room(path4, "some code", &config, project_path),
            "backend"
        );

        // Priority 3: Keywords
        let path5 = std::path::Path::new("/project/src/ui.rs");
        assert_eq!(
            detect_room(path5, "import react; write css;", &config, project_path),
            "frontend"
        );

        // Root path
        assert_eq!(
            detect_room(std::path::Path::new("/"), "", &config, project_path),
            "general"
        );
    }

    #[test]
    fn test_detect_room_keyword_scoring() {
        let mut hall_keywords = std::collections::HashMap::new();
        hall_keywords.insert("roomA".to_string(), vec!["apple".to_string()]);
        hall_keywords.insert("roomB".to_string(), vec!["banana".to_string()]);
        let config = MempalaceConfig {
            topic_wings: vec![],
            hall_keywords,
            ..Default::default()
        };

        let path = std::path::Path::new("/project/file.txt");
        let project_path = std::path::Path::new("/project");

        // Single match
        assert_eq!(
            detect_room(path, "apple apple", &config, project_path),
            "roomA"
        );

        // Multi match, roomB wins
        assert_eq!(
            detect_room(path, "apple banana banana", &config, project_path),
            "roomB"
        );
    }

    #[test]
    fn test_hash_string() {
        assert_eq!(hash_string("test"), hash_string("test"));
        assert_ne!(hash_string("test1"), hash_string("test2"));
        assert_ne!(hash_string("🦀"), hash_string("🦀🦀"));
        assert_ne!(
            hash_string(&"A".repeat(1000)),
            hash_string(&"A".repeat(1001))
        );
    }

    #[test]
    fn test_prepare_documents() {
        let chunks = vec!["chunk1".to_string(), "chunk2".to_string()];
        let (ids, docs, metadatas) =
            prepare_documents(chunks.clone(), "test_wing", "test_room", "test_file.rs");

        assert_eq!(ids.len(), 2);
        assert_eq!(docs.len(), 2);
        assert_eq!(metadatas.len(), 2);

        assert!(ids[0].starts_with("drawer_test_wing_test_room_"));
        assert_eq!(docs[0], "chunk1");
        assert_eq!(metadatas[0]["wing"].as_str().unwrap(), "test_wing");
        assert_eq!(metadatas[0]["chunk_index"].as_u64().unwrap(), 0);
    }

    #[test]
    fn test_get_mineable_files() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path();

        // Create valid file
        fs::write(path.join("test.rs"), "fn main() {}").unwrap();
        // Create skip dir
        let git_dir = path.join(".git");
        fs::create_dir(&git_dir).unwrap();
        fs::write(git_dir.join("test2.rs"), "fn main() {}").unwrap();
        // Create unreadable file
        fs::write(path.join("test.bin"), "0101").unwrap();
        // Create ignored file
        fs::write(path.join("mempalace.yaml"), "").unwrap();

        // Create file with no extension
        fs::write(path.join("no_extension"), "test").unwrap();

        // Create valid file but with an extension that's not in the list
        fs::write(path.join("test.xyz"), "test").unwrap();

        let files = get_mineable_files(path, false);

        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().ends_with("test.rs"));
    }

    #[test]
    fn test_process_project_file() {
        let content = "A".repeat(50);
        let temp_config_dir = tempfile::tempdir().unwrap();
        let config = MempalaceConfig::new(Some(temp_config_dir.path().to_path_buf()));
        let path = std::path::Path::new("/project/src/main.rs");
        let project_path = std::path::Path::new("/project");

        let result = process_project_file(
            &content,
            "test_wing",
            "test_file.rs",
            path,
            &config,
            project_path,
        );

        assert!(result.is_some());
        let (room, ids, docs, metadatas) = result.unwrap();
        assert_eq!(room, "general");
        assert_eq!(ids.len(), 1);
        assert_eq!(docs.len(), 1);
        assert_eq!(metadatas.len(), 1);

        let result_empty =
            process_project_file("", "test_wing", "test_file.rs", path, &config, project_path);
        assert!(result_empty.is_none());
    }

    #[tokio::test]
    async fn test_mine_project_invalid_dir() {
        let storage = Storage::new("test_mine.db").unwrap();
        let temp_config_dir = tempfile::tempdir().unwrap();
        let config = MempalaceConfig::new(Some(temp_config_dir.path().to_path_buf()));
        let result = mine_project(
            "/nonexistent/dir",
            &storage,
            &config,
            MineOptions::default(),
        )
        .await;
        assert!(result.is_err());
        let _ = fs::remove_file("test_mine.db");
    }

    #[tokio::test]
    async fn test_mine_project_storage_error() {
        let storage = Storage::new("test_mine_storage.db").unwrap();
        let temp_config_dir = tempfile::tempdir().unwrap();
        let config = MempalaceConfig::new(Some(temp_config_dir.path().to_path_buf()));
        let temp_dir = tempfile::tempdir().unwrap();
        // Add a file to trigger the DB connection step
        fs::write(temp_dir.path().join("test.rs"), "A".repeat(100)).unwrap();
        let result = mine_project(
            temp_dir.path().to_str().unwrap(),
            &storage,
            &config,
            MineOptions::default(),
        )
        .await;
        assert!(result.is_ok());
        let _ = fs::remove_file("test_mine_storage.db");
    }

    #[tokio::test]
    async fn test_mine_project_with_file() {
        let storage = Storage::new("test_mine_file.db").unwrap();
        let temp_config_dir = tempfile::tempdir().unwrap();
        let config = MempalaceConfig::new(Some(temp_config_dir.path().to_path_buf()));
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("main.rs");
        fs::write(&file_path, "A".repeat(100)).unwrap();

        let result = mine_project(
            temp_dir.path().to_str().unwrap(),
            &storage,
            &config,
            MineOptions::default(),
        )
        .await;
        assert!(result.is_ok());
        let _ = fs::remove_file("test_mine_file.db");
    }

    #[test]
    fn test_get_mineable_files_with_skips() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path();

        // Valid file
        fs::write(path.join("main.rs"), "fn main() {}").unwrap();
        // Hidden folder
        fs::create_dir(path.join(".git")).unwrap();
        fs::write(path.join(".git").join("config"), "").unwrap();
        // Skip folder
        fs::create_dir(path.join("target")).unwrap();
        fs::write(path.join("target").join("debug"), "").unwrap();

        let files = get_mineable_files(path, false);
        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().ends_with("main.rs"));
    }

    #[test]
    fn test_get_mineable_files_nested() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path();
        fs::create_dir_all(path.join("a/b/c")).unwrap();
        fs::write(path.join("a/b/c/file.rs"), "").unwrap();
        let files = get_mineable_files(path, false);
        assert_eq!(files.len(), 1);

        // No extension
        fs::write(path.join("LICENSE"), "").unwrap();
        let files2 = get_mineable_files(path, false);
        assert_eq!(files2.len(), 1); // LICENSE should be skipped by extension check
    }

    #[test]
    #[cfg(unix)]
    fn test_get_mineable_files_excludes_symlinks_outside_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();

        // Create a legitimate file inside root
        fs::write(root.path().join("real.rs"), "fn main() {}").unwrap();

        // Create a file outside root that we will try to reach via symlink
        let outside_file = outside.path().join("secret.rs");
        fs::write(&outside_file, "secret content").unwrap();

        // Create a symlink inside root that points outside
        let link_path = root.path().join("escape.rs");
        std::os::unix::fs::symlink(&outside_file, &link_path).unwrap();

        let files = get_mineable_files(root.path(), false);

        // Only the real file inside root should be returned; the escaping symlink must be excluded.
        assert_eq!(
            files.len(),
            1,
            "symlink pointing outside root must be excluded"
        );
        assert!(files[0].ends_with("real.rs"));
    }

    #[test]
    fn test_process_project_file_empty() {
        let config = MempalaceConfig::default();
        let project_path = std::path::Path::new("/project");
        let result = process_project_file(
            "",
            "wing",
            "file.rs",
            &project_path.join("file.rs"),
            &config,
            project_path,
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_chunk_text_with_config_validation() {
        let content = "line 1\nline 2\nline 3\nline 4\nline 5";
        // Valid half overlap
        let res = chunk_text_with_config(content, 100, 50, 5);
        assert!(res.is_ok());

        // Invalid overlap > chunk_size / 2 (#2056)
        let err = chunk_text_with_config(content, 100, 51, 5);
        assert!(err.is_err());
        assert!(err.unwrap_err().to_string().contains("#2056"));

        // Invalid zero chunk_size
        assert!(chunk_text_with_config(content, 0, 0, 5).is_err());
    }

    #[test]
    fn test_chunk_text_line_locators() {
        let content = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8";
        let chunks = chunk_text_with_config(content, 30, 10, 5).unwrap();
        assert!(!chunks.is_empty());
        for c in &chunks {
            assert!(c.line_start <= c.line_end);
            assert!(c.line_start >= 1);
        }
    }
}
