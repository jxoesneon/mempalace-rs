use crate::config::MempalaceConfig;
use crate::corpus_origin::{detect_origin_heuristic, OriginResult};
use crate::extractor::{extract_general, ExtractionMode, GeneralExtractionOptions};
use crate::normalize::normalize_transcript_detailed;
use crate::storage::Storage;
use crate::vector_storage::VectorStorage;
use crate::write_routing::{enforce_write_route, WriteRoutingDecision, WriteRoutingPolicy};
use anyhow::Result;
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const CONVO_EXTENSIONS: &[&str] = &[".txt", ".md", ".json", ".jsonl"];
pub const MIN_CHUNK_SIZE: usize = 30;
const CONVO_EXTRA_SKIP_DIRS: &[&str] = &["tool-results"];
const MAX_ORIGIN_SAMPLES: usize = 20;
const MAX_ORIGIN_SAMPLE_CHARS: usize = 4000;

pub type ConvoDocuments = (
    Vec<String>,
    Vec<String>,
    Vec<serde_json::Map<String, serde_json::Value>>,
);

/// Options controlling conversation mining, normalization, extraction, and routing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConvoMineOptions {
    pub wing_override: Option<String>,
    pub agent: Option<String>,
    pub extract_mode: ExtractionMode,
    pub max_chunks_per_file: Option<usize>,
    pub include_ignored: bool,
    pub include_subagents: bool,
    pub limit: Option<usize>,
    pub dry_run: bool,
    pub redetect_origin: bool,
    pub write_routing_policy: Option<WriteRoutingPolicy>,
    pub daemon_available: bool,
    pub daemon_can_start: bool,
}

/// Summary report returned by [`mine_convos_with_options`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConvoMineReport {
    pub wing: String,
    pub files_scanned: usize,
    pub files_processed: usize,
    pub files_skipped_mtime: usize,
    pub files_truncated_by_chunk_limit: usize,
    pub drawers_filed: usize,
    pub general_memories_extracted: usize,
    pub formats_detected: HashMap<String, usize>,
    pub detected_origin: Option<OriginResult>,
    pub routing_decision: Option<WriteRoutingDecision>,
    pub dry_run: bool,
}

pub fn chunk_exchanges(content: &str) -> Vec<String> {
    let lines: Vec<&str> = content.lines().collect();
    let quote_lines = lines.iter().filter(|l| l.trim().starts_with('>')).count();

    if quote_lines >= 3 {
        chunk_by_exchange(&lines)
    } else {
        chunk_by_paragraph(content)
    }
}

fn chunk_by_exchange(lines: &[&str]) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i].trim();
        if line.starts_with('>') {
            let user_turn = line;
            i += 1;

            let mut ai_lines = Vec::new();
            while i < lines.len() {
                let next_line = lines[i].trim();
                if next_line.starts_with('>') || next_line.starts_with("---") {
                    break;
                }
                if !next_line.is_empty() {
                    ai_lines.push(next_line);
                }
                i += 1;
            }

            let ai_response = ai_lines
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            let content = if !ai_response.is_empty() {
                format!("{}\n{}", user_turn, ai_response)
            } else {
                user_turn.to_string()
            };

            if content.trim().len() > MIN_CHUNK_SIZE {
                chunks.push(content);
            }
        } else {
            i += 1;
        }
    }

    chunks
}

fn chunk_by_paragraph(content: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let paragraphs: Vec<&str> = content
        .split("\n\n")
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();

    if paragraphs.len() <= 1 && content.chars().filter(|&c| c == '\n').count() > 20 {
        let lines: Vec<&str> = content.lines().collect();
        for chunk in lines.chunks(25) {
            let group = chunk.join("\n").trim().to_string();
            if group.len() > MIN_CHUNK_SIZE {
                chunks.push(group);
            }
        }
        return chunks;
    }

    for para in paragraphs {
        if para.len() > MIN_CHUNK_SIZE {
            chunks.push(para.to_string());
        }
    }

    chunks
}

pub fn detect_convo_room(content: &str) -> String {
    let content_lower = content
        .chars()
        .take(3000)
        .collect::<String>()
        .to_lowercase();
    let mut scores = HashMap::new();

    let topic_keywords: HashMap<&str, &[&str]> = [
        (
            "technical",
            &[
                "code", "python", "function", "bug", "error", "api", "database", "server",
                "deploy", "git", "test", "debug", "refactor",
            ][..],
        ),
        (
            "architecture",
            &[
                "architecture",
                "design",
                "pattern",
                "structure",
                "schema",
                "interface",
                "module",
                "component",
                "service",
                "layer",
            ][..],
        ),
        (
            "planning",
            &[
                "plan",
                "roadmap",
                "milestone",
                "deadline",
                "priority",
                "sprint",
                "backlog",
                "scope",
                "requirement",
                "spec",
            ][..],
        ),
        (
            "decisions",
            &[
                "decided",
                "chose",
                "picked",
                "switched",
                "migrated",
                "replaced",
                "trade-off",
                "alternative",
                "option",
                "approach",
            ][..],
        ),
        (
            "problems",
            &[
                "problem",
                "issue",
                "broken",
                "failed",
                "crash",
                "stuck",
                "workaround",
                "fix",
                "solved",
                "resolved",
            ][..],
        ),
    ]
    .iter()
    .cloned()
    .collect();

    for (room, keywords) in topic_keywords {
        let score = keywords
            .iter()
            .filter(|&&kw| content_lower.contains(kw))
            .count();
        if score > 0 {
            scores.insert(room.to_string(), score);
        }
    }

    if let Some((best, _)) = scores.into_iter().max_by_key(|&(_, count)| count) {
        return best;
    }
    "general".to_string()
}

/// Discover mineable conversation files under `convo_path` with default filtering
/// (respects `.gitignore`, skips `tool-results` and `subagents`).
pub fn get_mineable_convo_files(convo_path: &Path) -> Vec<PathBuf> {
    get_mineable_convo_files_with_options(convo_path, false, false)
}

/// Discover mineable conversation files with configurable ignore and subagent flags.
///
/// Canonical root boundary checks always apply so symlinks escaping `convo_path`
/// are never returned.
pub fn get_mineable_convo_files_with_options(
    convo_path: &Path,
    include_ignored: bool,
    include_subagents: bool,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let canonical_root = match convo_path.canonicalize() {
        Ok(p) => p,
        Err(_) => return files,
    };

    let mut builder = WalkBuilder::new(&canonical_root);
    builder.follow_links(false).require_git(false);
    if include_ignored {
        builder
            .ignore(false)
            .git_ignore(false)
            .git_exclude(false)
            .git_global(false)
            .hidden(false);
    }

    for entry in builder.build().flatten() {
        let path = entry.path();
        if path == canonical_root {
            continue;
        }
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
            if CONVO_EXTRA_SKIP_DIRS.contains(&name.as_ref()) {
                return true;
            }
            if !include_subagents && name == "subagents" {
                return true;
            }
            !include_ignored && crate::miner::SKIP_DIRS.contains(&name.as_ref())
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
            if CONVO_EXTENSIONS.contains(&ext_with_dot.as_str()) {
                files.push(path.to_path_buf());
            }
        }
    }
    files.sort();
    files
}

pub fn prepare_convo_documents(
    chunks: Vec<String>,
    wing: &str,
    room: &str,
    source_file: &str,
) -> ConvoDocuments {
    let mut ids = Vec::new();
    let mut documents = Vec::new();
    let mut metadatas = Vec::new();

    let mtime = file_mtime(source_file);
    let filed_at = chrono::Utc::now().to_rfc3339();

    for (i, chunk) in chunks.into_iter().enumerate() {
        let drawer_id = format!(
            "drawer_{}_{}_{}",
            wing,
            room,
            hash_string(&format!("{}{}", source_file, i))
        );
        ids.push(drawer_id);
        documents.push(chunk);
        metadatas.push(
            json!({
                "wing": wing,
                "room": room,
                "source_file": source_file,
                "source_mtime": mtime,
                "chunk_index": i,
                "filed_at": filed_at,
                "ingest_mode": "convos",
                "extract_mode": "exchange",
            })
            .as_object()
            .unwrap()
            .clone(),
        );
    }

    (ids, documents, metadatas)
}

/// Normalize, strip noise, chunk, and attach provenance metadata for one
/// conversation file using default exchange extraction.
pub fn process_convo_file(content: &str, wing: &str, source_file: &str) -> Option<ConvoDocuments> {
    let defaults = ConvoMineOptions::default();
    process_convo_file_with_options(content, wing, source_file, &defaults, None)
        .map(|(docs, _)| docs)
}

/// Normalize, strip noise, chunk (or run general extraction), and attach full
/// provenance metadata (`source_file`, timestamps, format, noise_stripped,
/// agent, origin) for a conversation file.
pub fn process_convo_file_with_options(
    content: &str,
    wing: &str,
    source_file: &str,
    options: &ConvoMineOptions,
    origin: Option<&OriginResult>,
) -> Option<(ConvoDocuments, crate::normalize::TranscriptFormat)> {
    let normalized = normalize_transcript_detailed(content);
    if normalized.text.trim().is_empty() {
        return None;
    }

    let format = normalized.format;
    let mtime = file_mtime(source_file);
    let filed_at = chrono::Utc::now().to_rfc3339();

    if options.extract_mode == ExtractionMode::General {
        let gen_opts = GeneralExtractionOptions {
            max_memories: options.max_chunks_per_file,
            normalize_input: true,
            strip_noise: true,
            source_file: Some(source_file.to_string()),
            agent: options.agent.clone(),
            authored_at: normalized.first_timestamp.clone(),
            origin: origin.map(|o| o.origin.to_string()),
            ..Default::default()
        };
        let extracted = extract_general(content, &gen_opts);
        if extracted.memories.is_empty() {
            return None;
        }

        let mut ids = Vec::new();
        let mut docs = Vec::new();
        let mut metas = Vec::new();
        for (i, mem) in extracted.memories.into_iter().enumerate() {
            let mut meta = mem.metadata;
            meta.insert("wing".to_string(), json!(wing));
            meta.insert("source_mtime".to_string(), json!(mtime));
            meta.insert("chunk_index".to_string(), json!(i));
            meta.insert("filed_at".to_string(), json!(filed_at));
            meta.insert("ingest_mode".to_string(), json!("convos"));
            if !normalized.warnings.is_empty() {
                meta.insert("warnings".to_string(), json!(normalized.warnings));
            }
            if let Some(orig) = origin {
                meta.insert("origin_confidence".to_string(), json!(orig.confidence));
                if let Some(plat) = &orig.primary_platform {
                    meta.insert("origin_platform".to_string(), json!(plat));
                }
            }

            ids.push(format!(
                "drawer_{}_{}_{}",
                wing,
                mem.room,
                hash_string(&format!("{}{}", source_file, i))
            ));
            docs.push(mem.content);
            metas.push(meta);
        }
        return Some(((ids, docs, metas), format));
    }

    // Exchange mode: chunk each split conversation independently so bundle
    // exports (ChatGPT conversations.json, Claude.ai privacy export) do not
    // merge neighboring conversations into one chunk.
    let mut chunks = Vec::new();
    let sources = if normalized.conversations.is_empty() {
        vec![normalized.text.as_str()]
    } else {
        normalized
            .conversations
            .iter()
            .map(String::as_str)
            .collect()
    };

    for convo_text in sources {
        chunks.extend(chunk_exchanges(convo_text));
    }

    if chunks.is_empty() {
        return None;
    }

    let truncated = if let Some(cap) = options.max_chunks_per_file {
        let was_truncated = chunks.len() > cap;
        chunks.truncate(cap);
        was_truncated
    } else {
        false
    };

    if chunks.is_empty() {
        return None;
    }

    let room = detect_convo_room(&normalized.text);
    let (ids, documents, mut metadatas) = prepare_convo_documents(chunks, wing, &room, source_file);

    for meta in &mut metadatas {
        meta.insert("transcript_format".to_string(), json!(format.as_str()));
        meta.insert(
            "noise_stripped".to_string(),
            json!(normalized.noise_stripped),
        );
        meta.insert("turn_count".to_string(), json!(normalized.turn_count));
        meta.insert("source_mtime".to_string(), json!(mtime));
        if truncated {
            meta.insert("truncated".to_string(), json!(true));
        }
        if let Some(agent) = &options.agent {
            meta.insert("agent".to_string(), json!(agent));
            meta.insert("added_by".to_string(), json!(agent));
        }
        if let Some(first_ts) = &normalized.first_timestamp {
            meta.insert("authored_at".to_string(), json!(first_ts));
            meta.insert("first_timestamp".to_string(), json!(first_ts));
        }
        if let Some(last_ts) = &normalized.last_timestamp {
            meta.insert("last_timestamp".to_string(), json!(last_ts));
        }
        if !normalized.warnings.is_empty() {
            meta.insert("warnings".to_string(), json!(normalized.warnings));
        }
        if let Some(orig) = origin {
            meta.insert("origin".to_string(), json!(orig.origin.to_string()));
            meta.insert("origin_confidence".to_string(), json!(orig.confidence));
            if let Some(plat) = &orig.primary_platform {
                meta.insert("origin_platform".to_string(), json!(plat));
            }
        }
    }

    Some(((ids, documents, metadatas), format))
}

/// Backward-compatible entry point for CLI and existing callers.
pub async fn mine_convos(
    dir: &str,
    storage: &Storage,
    config: &MempalaceConfig,
    wing_override: Option<&str>,
) -> Result<()> {
    let options = ConvoMineOptions {
        wing_override: wing_override.map(String::from),
        ..Default::default()
    };
    mine_convos_with_options(dir, storage, config, options)
        .await
        .map(|_| ())
}

/// Full-featured conversation mining pipeline with normalization, noise
/// stripping, provenance metadata, optional general extraction, corpus origin
/// detection, write-routing enforcement, ignore/subagent controls, and chunk caps.
pub async fn mine_convos_with_options(
    dir: &str,
    _storage: &Storage,
    config: &MempalaceConfig,
    options: ConvoMineOptions,
) -> Result<ConvoMineReport> {
    let convo_path_raw = Path::new(dir);
    if !convo_path_raw.exists() {
        let routing_decision = enforce_write_route(
            options.write_routing_policy,
            config.write_routing_policy,
            options.daemon_available,
            options.daemon_can_start,
        )?;
        return Ok(ConvoMineReport {
            routing_decision: Some(routing_decision),
            dry_run: options.dry_run,
            ..Default::default()
        });
    }
    let convo_path = convo_path_raw.canonicalize()?;

    let effective_policy = options
        .write_routing_policy
        .unwrap_or(config.write_routing_policy);
    let daemon_available = options.daemon_available
        || (effective_policy != WriteRoutingPolicy::Direct
            && crate::write_routing::probe_daemon_available(config).await);
    let routing_decision = enforce_write_route(
        options.write_routing_policy,
        config.write_routing_policy,
        daemon_available,
        options.daemon_can_start,
    )?;

    if routing_decision.use_daemon() {
        let payload = json!({
            "source": convo_path.to_string_lossy(),
            "mode": "convos",
            "wing": options.wing_override.clone(),
            "agent": options.agent.clone(),
            "limit": options.limit.unwrap_or(0),
            "dry_run": options.dry_run,
            "extract": options.extract_mode.as_str(),
            "include_ignored": options.include_ignored,
            "include_subagents": options.include_subagents,
            "max_chunks_per_file": options.max_chunks_per_file,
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
            anyhow::bail!("daemon mine deferred: {}", message);
        }
        if job.state != "succeeded" {
            let message = job
                .error
                .as_ref()
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("daemon mine job failed");
            anyhow::bail!("daemon mine job {}: {}", job.state, message);
        }
        let mut routed_report = job
            .result
            .as_ref()
            .and_then(|result| result.get("output"))
            .and_then(|output| serde_json::from_value::<ConvoMineReport>(output.clone()).ok())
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

    let files = get_mineable_convo_files_with_options(
        &convo_path,
        options.include_ignored,
        options.include_subagents,
    );

    let wing = options.wing_override.clone().unwrap_or_else(|| {
        convo_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("convos")
            .to_string()
    });

    let mut report = ConvoMineReport {
        wing: wing.clone(),
        files_scanned: files.len(),
        routing_decision: Some(routing_decision),
        dry_run: options.dry_run,
        ..Default::default()
    };

    if files.is_empty() {
        return Ok(report);
    }

    // Optional corpus origin detection on normalized samples.
    let origin_result = if options.redetect_origin {
        let mut samples = Vec::new();
        for path in files.iter().take(MAX_ORIGIN_SAMPLES) {
            if let Ok(raw) = fs::read_to_string(path) {
                let norm = normalize_transcript_detailed(&raw);
                let sample: String = norm.text.chars().take(MAX_ORIGIN_SAMPLE_CHARS).collect();
                if !sample.trim().is_empty() {
                    samples.push(sample);
                }
            }
        }
        Some(detect_origin_heuristic(&samples))
    } else {
        None
    };
    report.detected_origin = origin_result.clone();

    println!(
        "Mining conversations in: {:?} into wing: {} (extract: {})",
        convo_path,
        wing,
        options.extract_mode.as_str()
    );

    let mut vs = if options.dry_run {
        None
    } else {
        Some(VectorStorage::open_for_config(config)?)
    };

    for path in files {
        if let Some(limit) = options.limit {
            if report.files_processed >= limit {
                break;
            }
        }

        let source_file = path.to_string_lossy().to_string();
        let current_mtime = file_mtime(&source_file);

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

        if let Ok(content) = fs::read_to_string(&path) {
            if let Some(((_ids, documents, metadatas), format)) = process_convo_file_with_options(
                &content,
                &wing,
                &source_file,
                &options,
                origin_result.as_ref(),
            ) {
                *report
                    .formats_detected
                    .entry(format.as_str().to_string())
                    .or_insert(0) += 1;

                let count = documents.len();
                let was_truncated = metadatas
                    .first()
                    .and_then(|m| m.get("truncated"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if was_truncated {
                    report.files_truncated_by_chunk_limit += 1;
                }

                if options.extract_mode == ExtractionMode::General {
                    report.general_memories_extracted += count;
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
                    for (doc, meta) in documents.iter().zip(metadatas.iter()) {
                        let room = meta
                            .get("room")
                            .and_then(|v| v.as_str())
                            .unwrap_or("convos");
                        store.add_memory(
                            doc,
                            &wing,
                            room,
                            Some(&source_file),
                            Some(current_mtime),
                        )?;
                    }
                }
                report.drawers_filed += count;
                println!(
                    "  ✓ {} {} drawers from {} [{}]",
                    if options.dry_run {
                        "[DRY RUN] Would file"
                    } else {
                        "Filed"
                    },
                    count,
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    format.as_str()
                );
            }
        }
        report.files_processed += 1;
    }

    if let Some(store) = vs.as_ref() {
        store.save_index_for_config(config)?;
    }

    Ok(report)
}

fn file_mtime(source_file: &str) -> f64 {
    fs::metadata(source_file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn hash_string(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chunk_exchanges_by_exchange() {
        let q1 = format!("> user query 1 {}", "A".repeat(50));
        let a1 = format!("AI response 1 {}", "B".repeat(50));
        let q2 = format!("> user query 2 {}", "C".repeat(50));
        let a2 = format!("AI response 2 {}", "D".repeat(50));
        let q3 = format!("> user query 3 {}", "E".repeat(50));
        let a3 = format!("AI response 3 {}", "F".repeat(50));

        let content = format!("{}\n{}\n{}\n{}\n{}\n{}\n", q1, a1, q2, a2, q3, a3);
        let chunks = chunk_exchanges(&content);
        assert_eq!(chunks.len(), 3);
        assert!(chunks[0].contains("> user query 1"));
        assert!(chunks[1].contains("> user query 2"));
        assert!(chunks[2].contains("> user query 3"));
    }

    #[test]
    fn test_chunk_exchanges_empty_ai() {
        let q1 = format!("> user query 1 {}", "A".repeat(30));
        let q2 = format!("> user query 2 {}", "B".repeat(30));
        let q3 = format!("> user query 3 {}", "C".repeat(30));
        let content = format!("{}\n{}\n{}\n", q1, q2, q3);
        let chunks = chunk_exchanges(&content);
        assert_eq!(chunks.len(), 3);
    }

    #[test]
    fn test_chunk_exchanges_by_paragraph() {
        let content = "Para 1\n\nPara 2\n\nPara 3\n\nPara 4\n";
        let chunks = chunk_exchanges(content);
        assert_eq!(chunks.len(), 0);

        let long_para1 = "A".repeat(50);
        let long_para2 = "B".repeat(50);
        let content2 = format!("{}\n\n{}", long_para1, long_para2);
        let chunks2 = chunk_exchanges(&content2);
        assert_eq!(chunks2.len(), 2);
    }

    #[test]
    fn test_chunk_by_paragraph_single_long_text() {
        let lines: Vec<String> = (0..30).map(|i| format!("Line {}", i)).collect();
        let content = lines.join("\n");
        let chunks = chunk_by_paragraph(&content);
        assert_eq!(chunks.len(), 2);
    }

    #[test]
    fn test_chunk_by_exchange_with_separator() {
        let q1 = format!("> User input {}", "A".repeat(50));
        let q2 = format!("> User 2 {}", "B".repeat(50));
        let q3 = format!("> User 3 {}", "C".repeat(50));

        let content = format!(
            "{}\nLine 1\nLine 2\n---\nIgnored line\n{}\nAI 2\n{}\nAI 3",
            q1, q2, q3
        );
        let chunks = chunk_exchanges(&content);
        assert_eq!(chunks.len(), 3);
        assert!(!chunks[0].contains("Ignored line"));
    }

    #[test]
    fn test_detect_convo_room() {
        assert_eq!(
            detect_convo_room("python code api database deploy git test"),
            "technical"
        );
        assert_eq!(
            detect_convo_room("architecture design pattern module"),
            "architecture"
        );
        assert_eq!(
            detect_convo_room("plan roadmap milestone deadline scope"),
            "planning"
        );
        assert_eq!(
            detect_convo_room("we decided and chose to migrate"),
            "decisions"
        );
        assert_eq!(
            detect_convo_room("issue crashed broken workaround"),
            "problems"
        );
        assert_eq!(detect_convo_room("hello world how are you"), "general");
    }

    #[test]
    fn test_prepare_convo_documents() {
        let chunks = vec!["chunk1".to_string(), "chunk2".to_string()];
        let (ids, docs, metadatas) =
            prepare_convo_documents(chunks.clone(), "test_wing", "test_room", "test_file.md");

        assert_eq!(ids.len(), 2);
        assert_eq!(docs.len(), 2);
        assert_eq!(metadatas.len(), 2);

        assert!(ids[0].starts_with("drawer_test_wing_test_room_"));
        assert_eq!(docs[0], "chunk1");
        assert_eq!(metadatas[0]["wing"].as_str().unwrap(), "test_wing");
        assert_eq!(metadatas[0]["ingest_mode"].as_str().unwrap(), "convos");
        assert_eq!(metadatas[0]["chunk_index"].as_u64().unwrap(), 0);
    }

    #[test]
    fn test_process_convo_file() {
        assert!(process_convo_file("", "wing", "file.md").is_none());

        let q1 = format!("> user query 1 {}", "A".repeat(50));
        let content = format!("{}\nAI response", q1);
        let result = process_convo_file(&content, "wing", "file.md");
        assert!(result.is_some());
        let (ids, docs, metas) = result.unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(docs.len(), 1);
        assert_eq!(metas[0]["transcript_format"], "plain_text");
    }

    #[test]
    fn test_process_convo_file_normalizes_and_preserves_provenance() {
        let jsonl = r#"{"type":"session_meta","timestamp":"2026-04-01T10:00:00Z","payload":{"source":"cli"}}
{"type":"event_msg","timestamp":"2026-04-01T10:00:01Z","payload":{"type":"user_message","message":"<system-reminder>\nnoise\n</system-reminder>\nCan we refactor the database api layer?"}}
{"type":"event_msg","timestamp":"2026-04-01T10:00:05Z","payload":{"type":"agent_message","message":"Yes, let us isolate the repository module and add tests."}}"#;

        let opts = ConvoMineOptions {
            agent: Some("codex".to_string()),
            ..Default::default()
        };
        let (result, fmt) =
            process_convo_file_with_options(jsonl, "proj", "rollout.jsonl", &opts, None).unwrap();
        assert_eq!(fmt, crate::normalize::TranscriptFormat::CodexJsonl);
        let (_ids, docs, metas) = result;
        assert_eq!(docs.len(), 1);
        assert!(!docs[0].contains("system-reminder"));
        assert!(docs[0].contains("refactor the database api layer"));
        assert_eq!(metas[0]["transcript_format"], "codex_jsonl");
        assert_eq!(metas[0]["noise_stripped"], true);
        assert_eq!(metas[0]["agent"], "codex");
        assert_eq!(metas[0]["authored_at"], "2026-04-01T10:00:01Z");
        assert_eq!(metas[0]["last_timestamp"], "2026-04-01T10:00:05Z");
        assert_eq!(metas[0]["source_file"], "rollout.jsonl");
    }

    #[test]
    fn test_process_convo_file_general_extraction_mode() {
        let jsonl = r#"{"type":"user","timestamp":"2026-04-02T12:00:00Z","message":{"content":"We decided to use Rust because of safety and speed."}}
{"type":"assistant","timestamp":"2026-04-02T12:00:02Z","message":{"content":"I prefer snake_case for all module names."}}"#;

        let opts = ConvoMineOptions {
            extract_mode: ExtractionMode::General,
            agent: Some("claude-code".to_string()),
            ..Default::default()
        };
        let ((_ids, docs, metas), fmt) =
            process_convo_file_with_options(jsonl, "proj", "session.jsonl", &opts, None).unwrap();
        assert_eq!(fmt, crate::normalize::TranscriptFormat::ClaudeCodeJsonl);
        assert!(!docs.is_empty());
        assert_eq!(metas[0]["extract_mode"], "general");
        assert_eq!(metas[0]["agent"], "claude-code");
        assert_eq!(metas[0]["source_file"], "session.jsonl");
    }

    #[tokio::test]
    async fn test_mine_convos_error() {
        let storage = Storage::new("test_convo_storage.db").unwrap();
        let temp_config_dir = tempfile::tempdir().unwrap();
        let config = MempalaceConfig::new(Some(temp_config_dir.path().to_path_buf()));

        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("test.txt"), "A".repeat(100)).unwrap();
        let result = mine_convos(temp_dir.path().to_str().unwrap(), &storage, &config, None).await;
        assert!(result.is_ok());

        let _ = std::fs::remove_file("test_convo_storage.db");
    }

    #[tokio::test]
    async fn test_mine_convos_with_options_dry_run_and_write_routing() {
        let temp_config_dir = tempfile::tempdir().unwrap();
        let storage_path = temp_config_dir.path().join("palace.db");
        let storage = Storage::new(storage_path.to_str().unwrap()).unwrap();
        let config = MempalaceConfig::new(Some(temp_config_dir.path().to_path_buf()));
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            temp_dir.path().join("chat.jsonl"),
            r#"{"type":"user","timestamp":"2026-04-03T10:00:00Z","message":{"content":"We decided to use Rust because of safety."}}
{"type":"assistant","timestamp":"2026-04-03T10:00:02Z","message":{"content":"Great decision for this architecture."}}"#,
        )
        .unwrap();

        // Dry run should succeed without creating vectors.db
        let opts = ConvoMineOptions {
            dry_run: true,
            redetect_origin: true,
            ..Default::default()
        };
        let report =
            mine_convos_with_options(temp_dir.path().to_str().unwrap(), &storage, &config, opts)
                .await
                .unwrap();
        assert_eq!(report.files_scanned, 1);
        assert_eq!(report.drawers_filed, 1);
        assert!(report.detected_origin.is_some());
        assert!(!temp_config_dir.path().join("vectors.db").exists());

        // Require policy without daemon must fail closed
        let blocked = ConvoMineOptions {
            dry_run: true,
            write_routing_policy: Some(WriteRoutingPolicy::Require),
            daemon_available: false,
            daemon_can_start: false,
            ..Default::default()
        };
        let err = mine_convos_with_options(
            temp_dir.path().to_str().unwrap(),
            &storage,
            &config,
            blocked,
        )
        .await;
        assert!(err.is_err());
    }

    #[test]
    fn test_get_mineable_convo_files() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path();

        std::fs::write(path.join("test.md"), "test").unwrap();
        std::fs::write(path.join("test.jsonl"), "test").unwrap();

        let skip_dir = path.join(".git");
        std::fs::create_dir(&skip_dir).unwrap();
        std::fs::write(skip_dir.join("test.md"), "test").unwrap();

        let tool_dir = path.join("tool-results");
        std::fs::create_dir(&tool_dir).unwrap();
        std::fs::write(tool_dir.join("dump.txt"), "huge dump").unwrap();

        let sub_dir = path.join("subagents");
        std::fs::create_dir(&sub_dir).unwrap();
        std::fs::write(sub_dir.join("sub.jsonl"), "subagent").unwrap();

        std::fs::write(path.join("test.bin"), "0101").unwrap();

        let files = get_mineable_convo_files(path);
        assert_eq!(files.len(), 2);
        assert!(files
            .iter()
            .any(|f| f.to_string_lossy().ends_with("test.md")));
        assert!(files
            .iter()
            .any(|f| f.to_string_lossy().ends_with("test.jsonl")));

        // Including subagents picks up sub.jsonl but still excludes tool-results and .git
        let with_sub = get_mineable_convo_files_with_options(path, false, true);
        assert_eq!(with_sub.len(), 3);
        assert!(with_sub
            .iter()
            .any(|f| f.to_string_lossy().ends_with("sub.jsonl")));
    }

    #[test]
    #[cfg(unix)]
    fn test_get_mineable_convo_files_excludes_symlinks_outside_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();

        std::fs::write(root.path().join("notes.md"), "# Notes").unwrap();

        let outside_file = outside.path().join("secrets.md");
        std::fs::write(&outside_file, "secret notes").unwrap();

        let link_path = root.path().join("escape.md");
        std::os::unix::fs::symlink(&outside_file, &link_path).unwrap();

        let files = get_mineable_convo_files(root.path());

        assert_eq!(
            files.len(),
            1,
            "symlink pointing outside root must be excluded"
        );
        assert!(files[0].ends_with("notes.md"));
    }

    #[tokio::test]
    async fn test_mine_convos_main_logic() {
        let storage = Storage::new("test_convo_main.db").unwrap();
        let temp_config_dir = tempfile::tempdir().unwrap();
        let config = MempalaceConfig::new(Some(temp_config_dir.path().to_path_buf()));
        let result = mine_convos("/non/existent/path", &storage, &config, None).await;
        assert!(result.is_ok());
        let _ = std::fs::remove_file("test_convo_main.db");
    }

    #[test]
    fn test_process_convo_file_empty() {
        let result = process_convo_file("", "wing", "test.md");
        assert!(result.is_none());
    }

    #[test]
    fn test_detect_convo_room_tie() {
        assert_eq!(
            detect_convo_room("architecture architecture architecture architecture"),
            "architecture"
        );
    }
}
