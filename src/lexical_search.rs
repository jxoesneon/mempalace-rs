//! FTS5/BM25 lexical retrieval and hybrid candidate fusion.
//!
//! This module is included by `searcher.rs` so the crate root does not need to
//! expose another implementation module. It deliberately performs no embedder
//! initialization: `lexical` search is SQLite-only.

use crate::vector_storage::{MemoryRecord, SearchFilters};
use anyhow::{anyhow, Result};
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

const RRF_K: f32 = 60.0;
const VECTOR_WEIGHT: f32 = 0.6;
const BM25_WEIGHT: f32 = 0.4;

/// Candidate retrieval strategy. Names match upstream `candidate_strategy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchStrategy {
    #[default]
    Vector,
    Lexical,
    Union,
}

impl FromStr for SearchStrategy {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "vector" => Ok(Self::Vector),
            "lexical" => Ok(Self::Lexical),
            "union" => Ok(Self::Union),
            other => Err(format!(
                "candidate_strategy must be one of ('vector', 'union', 'lexical'), got '{other}'"
            )),
        }
    }
}

/// Hybrid fusion algorithm used after union candidate gathering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HybridFusion {
    WeightedLinear,
    Rrf,
}

impl Default for HybridFusion {
    fn default() -> Self {
        std::env::var("MEMPALACE_HYBRID_FUSION")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(Self::WeightedLinear)
    }
}

impl FromStr for HybridFusion {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "weighted_linear" | "weighted-linear" | "linear" => Ok(Self::WeightedLinear),
            "rrf" => Ok(Self::Rrf),
            other => Err(format!(
                "fusion must be one of: weighted_linear, rrf; got '{other}'"
            )),
        }
    }
}

/// Optional search controls accepted by CLI and MCP surfaces.
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub strategy: SearchStrategy,
    pub fusion: HybridFusion,
    pub since: Option<String>,
    pub before: Option<String>,
    pub source_file: Option<String>,
    pub max_distance: Option<f32>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            strategy: SearchStrategy::Vector,
            fusion: HybridFusion::default(),
            since: None,
            before: None,
            source_file: None,
            max_distance: None,
        }
    }
}

impl SearchOptions {
    /// Parses ISO date/datetime bounds into deterministic epoch filters.
    pub fn parsed_filters(&self) -> Result<SearchFilters> {
        let since_epoch = parse_date_bound(self.since.as_deref(), "since")?;
        let before_epoch = parse_date_bound(self.before.as_deref(), "before")?;
        if let (Some(since), Some(before)) = (since_epoch, before_epoch) {
            if since >= before {
                return Err(anyhow!(
                    "since ({:?}) must be earlier than before ({:?})",
                    self.since,
                    self.before
                ));
            }
        }
        Ok(SearchFilters {
            since_epoch,
            before_epoch,
            source_file: self
                .source_file
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            max_distance: self.max_distance,
        })
    }
}

fn local_timestamp(datetime: NaiveDateTime, field_name: &str, original: &str) -> Result<i64> {
    match Local.from_local_datetime(&datetime) {
        chrono::LocalResult::Single(value) => Ok(value.timestamp()),
        chrono::LocalResult::Ambiguous(earliest, _) => Ok(earliest.timestamp()),
        chrono::LocalResult::None => Err(anyhow!(
            "{field_name} must be an ISO date string, got {original:?}"
        )),
    }
}

/// Parses one upstream-style ISO date/datetime bound.
///
/// Date-only and naive datetimes are local time; `Z` and explicit offsets are
/// compared as instants. Blank means no bound.
pub fn parse_date_bound(value: Option<&str>, field_name: &str) -> Result<Option<i64>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if trimmed.len() == 10 {
        if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
            let midnight = date
                .and_hms_opt(0, 0, 0)
                .ok_or_else(|| anyhow!("invalid date bound {trimmed:?}"))?;
            return local_timestamp(midnight, field_name, raw).map(Some);
        }
    }

    if let Ok(offset_dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(Some(offset_dt.timestamp()));
    }

    for format in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, format) {
            return local_timestamp(naive, field_name, raw).map(Some);
        }
    }

    Err(anyhow!(
        "{field_name} must be an ISO date string (e.g. '2026-04-01' or '2026-04-01T09:30:00'), got {raw:?}"
    ))
}

fn cjk_tokens(run: &str) -> Vec<String> {
    let chars: Vec<char> = run.chars().collect();
    if chars.len() == 1 {
        return vec![run.to_string()];
    }
    let mut tokens: Vec<String> = chars
        .windows(2)
        .map(|pair| pair.iter().collect::<String>())
        .collect();
    if chars.len() > 2 {
        tokens.push(run.to_string());
    }
    tokens
}

/// Lowercased upstream-style lexical tokens. CJK runs are additionally split
/// into overlapping character bigrams so unsegmented text can match.
pub fn tokenize(text: &str) -> Vec<String> {
    if text.is_empty() {
        return vec![];
    }
    let lowered = text.to_lowercase();
    let token_re = regex::Regex::new(r"\w{2,}").unwrap();
    let cjk_re = regex::Regex::new(
        r"[\u{3040}-\u{30ff}\u{3400}-\u{4dbf}\u{4e00}-\u{9fff}\u{f900}-\u{faff}]+",
    )
    .unwrap();
    let mut tokens = Vec::new();
    for token_match in token_re.find_iter(&lowered) {
        let run = token_match.as_str();
        let mut position = 0usize;
        for cjk_match in cjk_re.find_iter(run) {
            if cjk_match.start() > position {
                tokens.push(run[position..cjk_match.start()].to_string());
            }
            tokens.extend(cjk_tokens(cjk_match.as_str()));
            position = cjk_match.end();
        }
        if position < run.len() {
            tokens.push(run[position..].to_string());
        }
    }
    tokens
}

/// Okapi-BM25 over the supplied candidate documents, using upstream's smoothed
/// inverse-document-frequency form. Fusion intentionally uses this
/// candidate-relative score rather than the whole-table FTS score.
pub fn bm25_scores(query: &str, documents: &[&str]) -> Vec<f32> {
    const K1: f32 = 1.5;
    const B: f32 = 0.75;

    let n_docs = documents.len();
    let query_terms: HashSet<String> = tokenize(query).into_iter().collect();
    if query_terms.is_empty() || n_docs == 0 {
        return vec![0.0; n_docs];
    }

    let tokenized: Vec<Vec<String>> = documents.iter().map(|doc| tokenize(doc)).collect();
    let doc_lens: Vec<usize> = tokenized.iter().map(Vec::len).collect();
    if !doc_lens.iter().any(|len| *len > 0) {
        return vec![0.0; n_docs];
    }
    let avgdl = (doc_lens.iter().sum::<usize>() as f32 / n_docs as f32).max(1.0);

    let mut document_frequency: HashMap<String, usize> = query_terms
        .iter()
        .map(|term| (term.clone(), 0usize))
        .collect();
    for tokens in &tokenized {
        let unique: HashSet<&str> = tokens.iter().map(String::as_str).collect();
        for term in &query_terms {
            if unique.contains(term.as_str()) {
                if let Some(count) = document_frequency.get_mut(term) {
                    *count += 1;
                }
            }
        }
    }
    let inverse_document_frequency: HashMap<String, f32> = query_terms
        .iter()
        .map(|term| {
            let df = document_frequency.get(term).copied().unwrap_or(0) as f32;
            let idf = ((n_docs as f32 - df + 0.5) / (df + 0.5) + 1.0).ln();
            (term.clone(), idf)
        })
        .collect();

    tokenized
        .iter()
        .zip(doc_lens.iter())
        .map(|(tokens, doc_len)| {
            if *doc_len == 0 {
                return 0.0;
            }
            let mut term_frequency: HashMap<&str, usize> = HashMap::new();
            for token in tokens {
                if query_terms.contains(token) {
                    *term_frequency.entry(token.as_str()).or_insert(0) += 1;
                }
            }
            let mut score = 0.0;
            for (term, frequency) in term_frequency {
                let frequency = frequency as f32;
                let numerator = frequency * (K1 + 1.0);
                let denominator = frequency + K1 * (1.0 - B + B * *doc_len as f32 / avgdl);
                let idf = inverse_document_frequency.get(term).copied().unwrap_or(0.0);
                score += idf * numerator / denominator;
            }
            score
        })
        .collect()
}

/// Builds a safe FTS5 `MATCH` expression using upstream's `\w{2,}` token rule.
/// Terms are OR-ed like upstream lexical candidates and individually quoted so
/// punctuation in user input cannot become FTS syntax.
pub fn fts_match_query(query: &str) -> Option<String> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    for token in tokenize(query) {
        if seen.insert(token.clone()) {
            terms.push(format!("\"{}\"", token.replace('"', "\"\"")));
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

/// One FTS5/BM25 lexical hit. `bm25_score` is positive (`-bm25(table)`), as in
/// upstream's SQLite backend.
#[derive(Debug, Clone)]
pub struct LexicalHit {
    pub memory: MemoryRecord,
    pub bm25_score: f32,
    pub drawer_id: Option<i64>,
}

/// Runs SQLite FTS5 lexical retrieval ranked by the built-in `bm25()` function.
///
/// All deterministic metadata constraints are enforced in SQL. No vector index,
/// embedding model, or embedder object is touched.
pub fn lexical_search(
    db: &Connection,
    query: &str,
    wing: Option<&str>,
    room: Option<&str>,
    filters: &SearchFilters,
    limit: usize,
) -> Result<Vec<LexicalHit>> {
    if limit == 0 {
        return Ok(vec![]);
    }
    let Some(match_query) = fts_match_query(query) else {
        return Ok(vec![]);
    };

    let mut sql = String::from(
        "SELECT m.id, m.text_content, m.wing, m.room, m.source_file,
                m.valid_from, m.valid_to, m.importance_score,
                bm25(memories_fts) AS rank, memories_fts.drawer_id
         FROM memories_fts
         JOIN memories m ON m.id = memories_fts.rowid
         WHERE memories_fts MATCH ?",
    );
    let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(match_query)];

    if let Some(w) = wing {
        sql.push_str(" AND m.wing = ?");
        values.push(Box::new(w.to_string()));
    }
    if let Some(r) = room {
        sql.push_str(" AND m.room = ?");
        values.push(Box::new(r.to_string()));
    }
    if let Some(source) = filters.source_file.as_deref() {
        sql.push_str(" AND m.source_file = ?");
        values.push(Box::new(source.to_string()));
    }
    if let Some(since) = filters.since_epoch {
        sql.push_str(" AND m.valid_from >= ?");
        values.push(Box::new(since));
    }
    if let Some(before) = filters.before_epoch {
        sql.push_str(" AND m.valid_from < ?");
        values.push(Box::new(before));
    }
    sql.push_str(" ORDER BY rank ASC, m.id ASC LIMIT ?");
    values.push(Box::new(limit as i64));

    let params_ref: Vec<&dyn rusqlite::ToSql> = values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = db.prepare(&sql)?;
    let hits = stmt
        .query_map(params_ref.as_slice(), |row| {
            let rank: f64 = row.get(8)?;
            let importance: f32 = row.get(7)?;
            Ok(LexicalHit {
                memory: MemoryRecord {
                    id: row.get(0)?,
                    text_content: row.get(1)?,
                    wing: row.get(2)?,
                    room: row.get(3)?,
                    source_file: row.get(4)?,
                    valid_from: row.get(5)?,
                    valid_to: row.get(6)?,
                    score: (-rank) as f32,
                    importance,
                },
                bm25_score: (-rank) as f32,
                drawer_id: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hits)
}

/// A merged candidate after vector/lexical union and fusion.
#[derive(Debug, Clone)]
pub struct HybridHit {
    pub memory: MemoryRecord,
    pub vector_distance: Option<f32>,
    pub bm25_score: Option<f32>,
    pub fused_score: f32,
    pub matched_via: String,
    pub fallback_reason: Option<String>,
    pub drawer_id: Option<i64>,
}

impl HybridHit {
    pub fn from_vector(record: MemoryRecord) -> Self {
        let distance = 1.0 - record.score;
        let fused = record.score.max(0.0);
        Self {
            memory: record,
            vector_distance: Some(distance),
            bm25_score: None,
            fused_score: fused,
            matched_via: "drawer".to_string(),
            fallback_reason: None,
            drawer_id: None,
        }
    }

    pub fn from_lexical(hit: LexicalHit) -> Self {
        let bm25 = hit.bm25_score;
        Self {
            memory: hit.memory,
            vector_distance: None,
            bm25_score: Some(bm25),
            fused_score: bm25,
            matched_via: "bm25_sqlite".to_string(),
            fallback_reason: None,
            drawer_id: hit.drawer_id,
        }
    }
}

/// Merges vector and lexical candidate sets, then applies weighted-linear or
/// reciprocal-rank fusion. Lexical-only rows may carry a vector distance when
/// the caller could recover one from the HNSW index.
pub fn merge_union_hits(
    vector_records: Vec<MemoryRecord>,
    lexical_hits: Vec<LexicalHit>,
    lexical_distances: &HashMap<i64, Option<f32>>,
    query: &str,
    fusion: HybridFusion,
    limit: usize,
) -> Vec<HybridHit> {
    let mut hits: Vec<HybridHit> = Vec::new();
    let mut positions: HashMap<i64, usize> = HashMap::new();

    for record in vector_records {
        positions.insert(record.id, hits.len());
        hits.push(HybridHit::from_vector(record));
    }

    for lexical in lexical_hits {
        let id = lexical.memory.id;
        if let Some(&position) = positions.get(&id) {
            let existing = &mut hits[position];
            existing.bm25_score = Some(lexical.bm25_score);
            existing.drawer_id = lexical.drawer_id;
        } else {
            positions.insert(id, hits.len());
            let mut hit = HybridHit::from_lexical(lexical);
            hit.vector_distance = lexical_distances.get(&id).copied().flatten();
            hits.push(hit);
        }
    }

    let documents: Vec<&str> = hits
        .iter()
        .map(|hit| hit.memory.text_content.as_str())
        .collect();
    let bm25_raw = bm25_scores(query, &documents);
    for (hit, raw) in hits.iter_mut().zip(bm25_raw.iter()) {
        hit.bm25_score = Some((raw * 1000.0).round() / 1000.0);
    }
    let max_bm25 = bm25_raw.iter().copied().fold(0.0_f32, f32::max);

    match fusion {
        HybridFusion::WeightedLinear => {
            for (hit, raw) in hits.iter_mut().zip(bm25_raw.iter()) {
                let vector_similarity = hit
                    .vector_distance
                    .map(|distance| (1.0 - distance).max(0.0))
                    .unwrap_or(0.0);
                let bm25_norm = if max_bm25 > 0.0 { *raw / max_bm25 } else { 0.0 };
                hit.fused_score = VECTOR_WEIGHT * vector_similarity + BM25_WEIGHT * bm25_norm;
            }
        }
        HybridFusion::Rrf => {
            let mut vector_order: Vec<(usize, f32)> = hits
                .iter()
                .enumerate()
                .filter_map(|(index, hit)| hit.vector_distance.map(|d| (index, d)))
                .collect();
            vector_order.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            let vector_ranks: HashMap<usize, usize> = vector_order
                .into_iter()
                .enumerate()
                .map(|(rank, (index, _))| (index, rank + 1))
                .collect();

            let mut bm25_order: Vec<(usize, f32)> = bm25_raw
                .iter()
                .enumerate()
                .filter(|(_, score)| **score > 0.0)
                .map(|(index, score)| (index, *score))
                .collect();
            bm25_order.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            let mut bm25_ranks: HashMap<usize, usize> = HashMap::new();
            let mut previous_score: Option<f32> = None;
            let mut previous_rank = 0usize;
            for (position, (index, score)) in bm25_order.into_iter().enumerate() {
                let rank = if previous_score
                    .is_some_and(|previous| previous.to_bits() == score.to_bits())
                {
                    previous_rank
                } else {
                    position + 1
                };
                previous_score = Some(score);
                previous_rank = rank;
                bm25_ranks.insert(index, rank);
            }

            for (index, hit) in hits.iter_mut().enumerate() {
                let vector_term = vector_ranks
                    .get(&index)
                    .map(|rank| 1.0 / (RRF_K + *rank as f32))
                    .unwrap_or(0.0);
                let bm25_term = bm25_ranks
                    .get(&index)
                    .map(|rank| 1.0 / (RRF_K + *rank as f32))
                    .unwrap_or(0.0);
                hit.fused_score = vector_term + bm25_term;
            }
        }
    }

    hits.sort_by(|a, b| {
        b.fused_score
            .partial_cmp(&a.fused_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| match (a.vector_distance, b.vector_distance) {
                (Some(left), Some(right)) => left
                    .partial_cmp(&right)
                    .unwrap_or(std::cmp::Ordering::Equal),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| b.memory.valid_from.cmp(&a.memory.valid_from))
            .then_with(|| a.memory.id.cmp(&b.memory.id))
    });
    for hit in &mut hits {
        hit.memory.score = hit.fused_score;
    }
    hits.truncate(limit);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: i64, text: &str, score: f32) -> MemoryRecord {
        MemoryRecord {
            id,
            text_content: text.to_string(),
            wing: "wing".to_string(),
            room: "room".to_string(),
            source_file: None,
            valid_from: 0,
            valid_to: None,
            score,
            importance: 5.0,
        }
    }

    fn lexical(id: i64, text: &str) -> LexicalHit {
        LexicalHit {
            memory: record(id, text, 1.0),
            bm25_score: 1.0,
            drawer_id: None,
        }
    }

    #[test]
    fn weighted_linear_prefers_perfect_vector_hit_over_lexical_only_signal() {
        let query = "quantum entanglement";
        let hits = merge_union_hits(
            vec![record(1, "zebra quark", 1.0)],
            vec![lexical(2, query)],
            &HashMap::from([(2, Some(1.0))]),
            query,
            HybridFusion::WeightedLinear,
            2,
        );
        assert_eq!(hits[0].memory.text_content, "zebra quark");
    }

    #[test]
    fn rrf_rewards_independent_vector_and_bm25_ranks() {
        let query = "quantum entanglement";
        let hits = merge_union_hits(
            vec![record(1, "zebra quark", 1.0)],
            vec![lexical(2, query)],
            &HashMap::from([(2, Some(1.0))]),
            query,
            HybridFusion::Rrf,
            2,
        );
        assert_eq!(hits[0].memory.text_content, query);
    }

    #[test]
    fn rrf_candidate_without_distance_gets_no_vector_rank_but_loses_tie() {
        let query = "quantum entanglement";
        let hits = merge_union_hits(
            vec![record(1, "zebra quark", 1.0)],
            vec![lexical(2, query)],
            &HashMap::new(),
            query,
            HybridFusion::Rrf,
            2,
        );
        assert_eq!(hits[0].memory.text_content, "zebra quark");
        assert_eq!(hits[1].memory.text_content, query);
    }

    #[test]
    fn cjk_tokenization_keeps_bigrams_and_whole_run() {
        let tokens = tokenize("検索語");
        assert!(tokens.iter().any(|token| token == "検索"));
        assert!(tokens.iter().any(|token| token == "索語"));
        assert!(tokens.iter().any(|token| token == "検索語"));
    }
}
