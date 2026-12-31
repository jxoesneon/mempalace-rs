//! Opt-in retrieval across text/code memories and local media references.
//!
//! This mirrors upstream `mempalace/searcher/media_search.py` at the response
//! contract level: media is excluded by default, `--include-media` opts in,
//! query tasks are restricted to `search`/`code`, hits carry cosine distances,
//! missing media files remain searchable with `available=false`, and results
//! are merged nearest-first. The Rust implementation keeps media vectors in a
//! dedicated local sidecar index so existing vector backends are untouched.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};

use crate::media::MediaEmbedder;
use crate::media_ingest::{MediaIndex, StoredMediaAsset};
use crate::query_sanitizer::sanitize_query;
use crate::searcher::SearchOptions;
use crate::vector_backend::{open_usearch_index, VectorBackend};

pub struct MediaSearchRequest<'a> {
    pub query: &'a str,
    pub text_results: Value,
    pub index: Option<&'a MediaIndex>,
    pub embedder: Option<&'a dyn MediaEmbedder>,
    pub wing: Option<&'a str>,
    pub room: Option<&'a str>,
    pub n_results: usize,
    pub include_media: bool,
    pub query_task: &'a str,
    pub options: SearchOptions,
}

#[derive(Debug, Clone)]
struct RankedHit {
    distance: f32,
    tie_id: String,
    value: Value,
}

fn round_f32(value: f32, places: u32) -> f32 {
    let scale = 10_f32.powi(places as i32);
    (value * scale).round() / scale
}

fn tokenize(value: &str) -> Vec<String> {
    value
        .split(|c: char| !c.is_alphanumeric())
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect()
}

/// Deterministic metadata fallback used only when the optional native media
/// provider is unavailable. Vector-backed assets never depend on this score.
fn lexical_metadata_similarity(query: &str, row: &StoredMediaAsset) -> f32 {
    let tokens = tokenize(query);
    if tokens.is_empty() {
        return 0.0;
    }
    let haystack = format!(
        "{} {} {} {} {}",
        row.document.to_ascii_lowercase(),
        row.asset.title.to_ascii_lowercase(),
        row.asset.project.to_ascii_lowercase(),
        row.asset.media_type.as_str(),
        row.asset.mime_type.to_ascii_lowercase()
    );
    let unique: std::collections::HashSet<_> = tokens.iter().collect();
    let matched = unique
        .iter()
        .filter(|token| haystack.contains(token.as_str()))
        .count();
    let mut score = matched as f32 / unique.len().max(1) as f32;
    let normalized_query = query.trim().to_ascii_lowercase();
    if !normalized_query.is_empty()
        && row
            .asset
            .title
            .to_ascii_lowercase()
            .contains(&normalized_query)
    {
        score = (score + 0.25).min(1.0);
    }
    score.clamp(0.0, 1.0)
}

fn metadata_hit(row: &StoredMediaAsset, similarity: f32, matched_via: &str) -> RankedHit {
    let distance = (1.0 - similarity).clamp(0.0, 2.0);
    let path = row.asset.source_file.clone();
    let source_name = PathBuf::from(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("?")
        .to_string();
    let mut hit = json!({
        "result_type": "asset",
        "text": row.document,
        "wing": row.wing,
        "room": row.room,
        "source_path": path,
        "source_file": source_name,
        "similarity": round_f32(similarity, 3),
        "distance": round_f32(distance, 4),
        "matched_via": matched_via,
        "created_at": row.filed_at,
        "filed_at": row.filed_at,
        "authored_at": row.filed_at,
        "authored_at_source": "filed_at",
        "content_date": Value::Null,
        "content_date_source": "unknown",
        "asset_id": row.asset.asset_id,
        "media_type": row.asset.media_type.as_str(),
        "mime_type": row.asset.mime_type,
        "path": row.asset.source_file,
        "title": row.asset.title,
        "project": row.asset.project,
        "drawer_id": row.asset.related_drawer_id,
        "available": PathBuf::from(&row.asset.source_file).is_file(),
        "embedding_identity": row.embedding_identity,
        "embedding_dimension": row.embedding_dimension,
    });
    if let Some(duration) = row.asset.duration {
        hit["duration"] = json!(duration);
    }
    if let Some(start) = row.asset.segment_start {
        hit["segment_start"] = json!(start);
    }
    if let Some(end) = row.asset.segment_end {
        hit["segment_end"] = json!(end);
    }
    if let Some(reason) = row.degraded_reason.as_deref() {
        hit["degraded"] = json!(true);
        hit["degraded_reason"] = json!(reason);
    }
    RankedHit {
        distance,
        tie_id: row.asset.asset_id.clone(),
        value: hit,
    }
}

fn row_in_window(
    row: &StoredMediaAsset,
    since_epoch: Option<i64>,
    before_epoch: Option<i64>,
) -> bool {
    if let Some(since) = since_epoch {
        if row.filed_at_epoch < since {
            return false;
        }
    }
    if let Some(before) = before_epoch {
        if row.filed_at_epoch >= before {
            return false;
        }
    }
    true
}

struct MediaCandidateInput<'a> {
    index: &'a MediaIndex,
    query: &'a str,
    embedder: Option<&'a dyn MediaEmbedder>,
    query_task: &'a str,
    wing: Option<&'a str>,
    room: Option<&'a str>,
    source_file: Option<&'a str>,
    since_epoch: Option<i64>,
    before_epoch: Option<i64>,
    max_distance: Option<f32>,
    pool_size: usize,
}

fn media_candidates(input: MediaCandidateInput<'_>) -> (Vec<RankedHit>, usize, Option<String>) {
    let MediaCandidateInput {
        index,
        query,
        embedder,
        query_task,
        wing,
        room,
        source_file,
        since_epoch,
        before_epoch,
        max_distance,
        pool_size,
    } = input;
    let rows = match index.all_assets() {
        Ok(rows) => rows,
        Err(err) => {
            return (
                Vec::new(),
                0,
                Some(format!("media index unavailable: {err}")),
            )
        }
    };
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|row| wing.is_none_or(|expected| row.wing == expected))
        .filter(|row| room.is_none_or(|expected| row.room == expected))
        .filter(|row| source_file.is_none_or(|expected| row.asset.source_file == expected))
        .filter(|row| row_in_window(row, since_epoch, before_epoch))
        .collect();
    if rows.is_empty() {
        return (Vec::new(), 0, None);
    }

    let cutoff = max_distance.filter(|distance| *distance > 0.0);
    let mut candidates = Vec::new();
    let mut vector_keys = std::collections::HashSet::new();
    let mut degradation = None;

    if let Some(embedder) = embedder {
        let dimension = embedder.dimension();
        let query_vector = if query_task == "code" {
            embedder.embed_code_query(query)
        } else {
            embedder.embed_query(query)
        };
        match query_vector {
            Ok(query_vector) if query_vector.len() == dimension => {
                if !index.vector_path.is_file() {
                    degradation = Some(
                        "media vector index unavailable, using metadata fallback: index file is missing"
                            .to_string(),
                    );
                } else {
                    match open_usearch_index(&index.vector_path, dimension) {
                        Ok(vector_index) => {
                            let by_key: HashMap<u64, &StoredMediaAsset> = rows
                                .iter()
                                .filter(|row| row.is_vector_indexed())
                                .map(|row| (row.vector_key, row))
                                .collect();
                            let allowed_keys: Vec<u64> = by_key.keys().copied().collect();
                            let vector_hits = if allowed_keys.is_empty() {
                                Ok(Vec::new())
                            } else {
                                VectorBackend::filtered_search(
                                    &vector_index,
                                    &query_vector,
                                    pool_size,
                                    &allowed_keys,
                                )
                            };
                            match vector_hits {
                                Ok(vector_hits) => {
                                    for hit in vector_hits {
                                        let Some(row) = by_key.get(&hit.key) else {
                                            continue;
                                        };
                                        if cutoff.is_some_and(|cutoff| hit.distance > cutoff) {
                                            continue;
                                        }
                                        vector_keys.insert(hit.key);
                                        let similarity = (1.0 - hit.distance).clamp(-1.0, 1.0);
                                        candidates.push(metadata_hit(
                                            row,
                                            similarity,
                                            "shared_vector",
                                        ));
                                    }
                                }
                                Err(err) => {
                                    degradation = Some(format!(
                                        "media vector search unavailable, using metadata fallback: {err}"
                                    ));
                                }
                            }
                        }
                        Err(err) => {
                            degradation = Some(format!(
                                "media vector index unavailable, using metadata fallback: {err}"
                            ));
                        }
                    }
                }
            }
            Ok(_) => {
                degradation = Some(
                    "media query embedder dimension mismatch, using metadata fallback".to_string(),
                );
            }
            Err(err) => {
                degradation = Some(format!(
                    "media query embedding unavailable, using metadata fallback: {err}"
                ));
            }
        }
    } else {
        degradation = Some(
            "native multimodal media embedder unavailable, using metadata fallback".to_string(),
        );
    }

    for row in &rows {
        if vector_keys.contains(&row.vector_key) {
            continue;
        }
        if row.is_vector_indexed() && degradation.is_none() {
            // A vector-backed row outside the approximate nearest pool should
            // not displace nearer vector hits through the metadata fallback.
            continue;
        }
        let similarity = lexical_metadata_similarity(query, row);
        let distance = (1.0 - similarity).clamp(0.0, 2.0);
        if cutoff.is_some_and(|cutoff| distance > cutoff) {
            continue;
        }
        candidates.push(metadata_hit(row, similarity, "metadata_lexical_degraded"));
    }

    (candidates, rows.len(), degradation)
}

fn numeric_distance(hit: &Value) -> f32 {
    if let Some(distance) = hit.get("distance").and_then(Value::as_f64) {
        return distance as f32;
    }
    if let Some(similarity) = hit.get("similarity").and_then(Value::as_f64) {
        return (1.0 - similarity as f32).clamp(0.0, 2.0);
    }
    if let Some(fused) = hit.get("fused_score").and_then(Value::as_f64) {
        return (1.0 - fused as f32).clamp(0.0, 2.0);
    }
    1.0
}

fn text_hit(hit: &Value) -> RankedHit {
    let distance = numeric_distance(hit);
    let similarity = hit
        .get("similarity")
        .and_then(Value::as_f64)
        .map(|value| value as f32)
        .unwrap_or((1.0 - distance).clamp(-1.0, 1.0));
    let mut cloned = hit.clone();
    let Some(object) = cloned.as_object_mut() else {
        return RankedHit {
            distance,
            tie_id: String::new(),
            value: cloned,
        };
    };
    object.insert("result_type".into(), Value::from("text"));
    object.insert("similarity".into(), json!(round_f32(similarity, 3)));
    object.insert("distance".into(), json!(round_f32(distance, 4)));
    object.insert("matched_via".into(), Value::from("shared_vector"));
    if !object.contains_key("source_path") {
        let source = object
            .get("source_file")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        object.insert("source_path".into(), Value::from(source));
    }
    if !object.contains_key("drawer_id") {
        if let Some(id) = object.get("id").cloned() {
            object.insert("drawer_id".into(), id);
        }
    }
    let tie_id = object
        .get("drawer_id")
        .or_else(|| object.get("id"))
        .map(|value| value.to_string())
        .unwrap_or_default();
    RankedHit {
        distance,
        tie_id,
        value: cloned,
    }
}

/// Merge already-retrieved text hits with opted-in media hits using upstream's
/// shared-cosine response shape. Default search callers never enter this path,
/// preserving the legacy text-only schema.
pub fn search_with_media(request: MediaSearchRequest<'_>) -> Result<Value> {
    if request.query_task != "search" && request.query_task != "code" {
        return Err(anyhow!("query_task must be 'search' or 'code'"));
    }
    if !(1..=100).contains(&request.n_results) {
        return Err(anyhow!("n_results must be an integer between 1 and 100"));
    }
    let sanitized_fallback;
    let media_query = if let Some(query) = request.text_results.get("query").and_then(Value::as_str)
    {
        query
    } else {
        sanitized_fallback = sanitize_query(request.query).clean_query;
        sanitized_fallback.as_str()
    };
    let filters = request.options.parsed_filters()?;
    let source_file = filters.source_file.as_deref();
    let date_active = filters.since_epoch.is_some() || filters.before_epoch.is_some();
    let pool_size = if date_active {
        (request.n_results.saturating_mul(100)).min(5000)
    } else {
        (request.n_results.saturating_mul(4)).min(500)
    };

    let text_candidates: Vec<RankedHit> = request
        .text_results
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(text_hit)
        .collect();
    let mut candidates_fetched = text_candidates.len();
    let cutoff = filters.max_distance.filter(|distance| *distance > 0.0);
    let mut candidates: Vec<RankedHit> = text_candidates
        .into_iter()
        .filter(|hit| cutoff.is_none_or(|cutoff| hit.distance <= cutoff))
        .collect();
    let mut degradation = None;
    let mut media_rows = 0usize;

    if request.include_media {
        if let Some(index) = request.index {
            let (media, row_count, media_degradation) = media_candidates(MediaCandidateInput {
                index,
                query: media_query,
                embedder: request.embedder,
                query_task: request.query_task,
                wing: request.wing,
                room: request.room,
                source_file,
                since_epoch: filters.since_epoch,
                before_epoch: filters.before_epoch,
                max_distance: filters.max_distance,
                pool_size,
            });
            media_rows = row_count;
            degradation = media_degradation;
            candidates.extend(media);
        } else {
            degradation = Some("media index unavailable, using text results only".to_string());
        }
    }

    candidates_fetched += media_rows;
    candidates.sort_by(|left, right| {
        left.distance
            .total_cmp(&right.distance)
            .then_with(|| left.tie_id.cmp(&right.tie_id))
    });
    let hits: Vec<Value> = candidates
        .into_iter()
        .take(request.n_results)
        .map(|hit| hit.value)
        .collect();

    let mut envelope = Map::new();
    envelope.insert("query".into(), Value::from(request.query));
    envelope.insert(
        "filters".into(),
        json!({
            "wing": request.wing,
            "room": request.room,
            "source_file": source_file,
            "since": request.options.since,
            "before": request.options.before,
        }),
    );
    envelope.insert("total_before_filter".into(), json!(candidates_fetched));
    envelope.insert("results".into(), Value::Array(hits));
    envelope.insert("distance_metric".into(), Value::from("cosine"));
    envelope.insert("ranking".into(), Value::from("shared_cosine"));
    envelope.insert("query_task".into(), Value::from(request.query_task));
    if date_active && candidates_fetched >= pool_size {
        envelope.insert("date_filter_pool_truncated".into(), json!(true));
    }
    if let Some(cutoff) = filters.max_distance {
        envelope.insert("max_distance".into(), json!(cutoff));
    }
    if let Some(reason) = degradation {
        envelope.insert("media_degraded".into(), json!(true));
        envelope.insert("media_degraded_reason".into(), json!(reason));
    }
    Ok(Value::Object(envelope))
}

/// Human-readable CLI rendering for the experimental shared media search.
pub fn format_media_search_results(result: &Value) -> String {
    let query = result.get("query").and_then(Value::as_str).unwrap_or("?");
    let results = result
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if results.is_empty() {
        return format!("\n  No results found for: \"{query}\"");
    }

    let mut output = String::new();
    output.push_str(&format!(
        "\n  Shared media/search results for: \"{query}\" (task: {}, ranking: shared_cosine)\n",
        result
            .get("query_task")
            .and_then(Value::as_str)
            .unwrap_or("search")
    ));
    if result.get("media_degraded").and_then(Value::as_bool) == Some(true) {
        output.push_str(&format!(
            "  Media degradation: {}\n",
            result
                .get("media_degraded_reason")
                .and_then(Value::as_str)
                .unwrap_or("native provider unavailable")
        ));
    }
    for (index, hit) in results.iter().enumerate() {
        let kind = hit
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("text/code");
        let source = hit
            .get("source_file")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let similarity = hit.get("similarity").and_then(Value::as_f64).unwrap_or(0.0);
        output.push_str(&format!(
            "{}. [{}] {}  similarity={similarity:.3}\n",
            index + 1,
            kind,
            source
        ));
        if let Some(path) = hit.get("source_path").and_then(Value::as_str) {
            output.push_str(&format!("   {path}\n"));
        }
        if hit.get("result_type").and_then(Value::as_str) == Some("asset") {
            output.push_str(&format!(
                "   available={} title={}\n",
                hit.get("available")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                hit.get("title").and_then(Value::as_str).unwrap_or("?")
            ));
        }
        if let Some(text) = hit.get("text").and_then(Value::as_str) {
            let first_line = text.lines().next().unwrap_or_default();
            output.push_str(&format!("   {first_line}\n"));
        }
    }
    output.trim_end().to_string()
}
