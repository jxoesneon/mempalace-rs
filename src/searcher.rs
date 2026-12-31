#[path = "lexical_search.rs"]
mod lexical_search;

use self::lexical_search::{lexical_search, merge_union_hits, HybridHit, LexicalHit};
pub use self::lexical_search::{HybridFusion, SearchOptions, SearchStrategy};
use crate::config::MempalaceConfig;
use crate::query_sanitizer::{sanitize_query, SanitizeMethod, SanitizeResult};
use crate::storage::MemoryStack;
use crate::vector_storage::{MemoryRecord, SearchFilters, VectorStorage};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::PathBuf;

// Note: Custom VectorStorage (fastembed + usearch + rusqlite) is used.

fn sanitized_search_query(query: &str) -> (String, SanitizeResult) {
    let sanitized = sanitize_query(query);
    (sanitized.clean_query.clone(), sanitized)
}

fn attach_sanitizer_report(result: &mut serde_json::Value, sanitized: &SanitizeResult) {
    if !sanitized.was_sanitized {
        return;
    }
    result["query_sanitized"] = serde_json::Value::Bool(true);
    result["sanitizer"] = serde_json::json!({
        "method": sanitized.method.to_string(),
        "original_length": sanitized.original_length,
        "clean_length": sanitized.clean_length,
        "truncated": sanitized.method == SanitizeMethod::TailTruncation,
        "clean_query": sanitized.clean_query,
        "instruction_marker": sanitized.instruction_marker,
    });
}

type HybridDisplayParts = (
    Vec<String>,
    Vec<Option<serde_json::Map<String, serde_json::Value>>>,
    Vec<f32>,
);

/// High-level search interface for retrieving context from the Palace.
pub struct Searcher {
    pub config: MempalaceConfig,
    pub store: std::sync::Mutex<Option<VectorStorage>>,
    readonly_store: std::sync::Mutex<Option<VectorStorage>>,
}

struct UnionHitInput<'a> {
    query: &'a str,
    wing: Option<&'a str>,
    room: Option<&'a str>,
    filters: &'a SearchFilters,
    n_results: usize,
    options: &'a SearchOptions,
}

fn vector_candidate_pool_size(n_results: usize, date_window_active: bool) -> usize {
    let base = if date_window_active {
        n_results.saturating_mul(15).min(500).max(n_results)
    } else {
        n_results.saturating_mul(3)
    };
    base.max(n_results)
}

impl Searcher {
    pub fn new(config: MempalaceConfig) -> Self {
        Searcher {
            config,
            store: std::sync::Mutex::new(None),
            readonly_store: std::sync::Mutex::new(None),
        }
    }

    fn open_vector_storage(&self) -> Result<std::sync::MutexGuard<'_, Option<VectorStorage>>> {
        let mut store_guard = match self.store.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                // Recovery logic: clear the poisoned state and try to lock again
                let mut guard = poisoned.into_inner();
                *guard = None;
                guard
            }
        };

        if store_guard.is_none() {
            // Vector operations must not silently downgrade to empty results when
            // the configured embedder is incompatible with the palace metadata.
            let store = VectorStorage::open_for_config(&self.config)?;
            *store_guard = Some(store);
        }
        Ok(store_guard)
    }

    fn open_vector_storage_readonly(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, Option<VectorStorage>>> {
        let mut guard = match self.readonly_store.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                *guard = None;
                guard
            }
        };
        if guard.is_none() {
            if let Some(store) = VectorStorage::open_readonly_for_config(&self.config)? {
                *guard = Some(store);
            }
        }
        Ok(guard)
    }

    pub fn add_memory(
        &self,
        text: &str,
        wing: &str,
        room: &str,
        source_file: Option<&str>,
        source_mtime: Option<f64>,
    ) -> Result<i64> {
        let mut store_guard = self.open_vector_storage()?;
        let store = store_guard.as_mut().unwrap();
        let id = store.add_memory(text, wing, room, source_file, source_mtime)?;
        store.save_index_for_config(&self.config)?;
        Ok(id)
    }

    pub fn delete_memory(&self, memory_id: i64) -> Result<()> {
        let mut store_guard = self.open_vector_storage()?;
        let store = store_guard.as_mut().unwrap();
        store.delete_memory(memory_id)?;
        store.save_index_for_config(&self.config)?;
        Ok(())
    }

    pub fn get_memory_by_id(&self, memory_id: i64) -> Result<MemoryRecord> {
        let mut store_guard = self.open_vector_storage()?;
        let store = store_guard.as_mut().unwrap();
        store.get_memory_by_id(memory_id)
    }

    pub async fn wake_up(&self, wing: Option<String>) -> Result<String> {
        let mut stack = MemoryStack::new(self.config.clone());
        Ok(stack.wake_up(wing).await)
    }

    pub fn build_where_clause(
        wing: Option<&String>,
        room: Option<&String>,
    ) -> Option<serde_json::Value> {
        let mut where_clause = HashMap::<String, serde_json::Value>::new();
        if let (Some(w), Some(r)) = (wing, room) {
            let mut and_vec = Vec::new();
            let mut w_map = HashMap::<String, serde_json::Value>::new();
            w_map.insert("wing".to_string(), serde_json::Value::String(w.to_string()));
            and_vec.push(serde_json::Value::Object(w_map.into_iter().collect()));

            let mut r_map = HashMap::<String, serde_json::Value>::new();
            r_map.insert("room".to_string(), serde_json::Value::String(r.to_string()));
            and_vec.push(serde_json::Value::Object(r_map.into_iter().collect()));

            where_clause.insert("$and".to_string(), serde_json::Value::Array(and_vec));
        } else if let Some(w) = wing {
            where_clause.insert("wing".to_string(), serde_json::Value::String(w.to_string()));
        } else if let Some(r) = room {
            where_clause.insert("room".to_string(), serde_json::Value::String(r.to_string()));
        }

        if where_clause.is_empty() {
            None
        } else {
            Some(serde_json::to_value(where_clause).unwrap())
        }
    }

    pub fn format_search_results(
        query: &str,
        wing: Option<&String>,
        room: Option<&String>,
        docs: &[String],
        metas: &[Option<serde_json::Map<String, serde_json::Value>>],
        dists: &[f32],
    ) -> String {
        if docs.is_empty() || docs[0].is_empty() {
            return format!("\n  No results found for: \"{}\"", query);
        }

        let mut output = String::new();
        output.push_str(&format!("\n{}", "=".repeat(60)));
        output.push_str(&format!("\n  Results for: \"{}\"", query));
        if let Some(w) = &wing {
            output.push_str(&format!("\n  Wing: {}", w));
        }
        if let Some(r) = &room {
            output.push_str(&format!("\n  Room: {}", r));
        }
        output.push_str(&format!("\n{}\n", "=".repeat(60)));

        for i in 0..docs.len() {
            let doc = &docs[i];
            let meta = &metas[i];
            let dist = dists[i];

            let similarity = 1.0 - dist;
            let wing_name = meta
                .as_ref()
                .and_then(|m: &serde_json::Map<String, serde_json::Value>| m.get("wing"))
                .and_then(|v: &serde_json::Value| v.as_str())
                .unwrap_or("?");
            let room_name = meta
                .as_ref()
                .and_then(|m: &serde_json::Map<String, serde_json::Value>| m.get("room"))
                .and_then(|v: &serde_json::Value| v.as_str())
                .unwrap_or("?");
            let source = meta
                .as_ref()
                .and_then(|m: &serde_json::Map<String, serde_json::Value>| m.get("source_file"))
                .and_then(|v: &serde_json::Value| v.as_str())
                .unwrap_or("");
            let source_name = PathBuf::from(source)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("?")
                .to_string();

            output.push_str(&format!("\n  [{}] {} / {}", i + 1, wing_name, room_name));
            output.push_str(&format!("\n      Source: {}", source_name));
            output.push_str(&format!("\n      Match:  {:.3}\n", similarity));

            let trimmed = doc.trim();
            for line in trimmed.split('\n') {
                output.push_str(&format!("\n      {}", line));
            }
            output.push('\n');
            output.push_str(&format!("\n  {}", "─".repeat(56)));
        }

        output
    }

    fn open_lexical_connection(&self) -> Result<Option<Connection>> {
        let db_path = self.config.vectors_db_path();
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(&db_path)?;
        VectorStorage::ensure_schema(&conn)?;
        Ok(Some(conn))
    }

    fn sqlite_table_exists(conn: &Connection, table: &str) -> Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .map_err(anyhow::Error::from)
    }

    fn open_lexical_connection_readonly(&self) -> Result<Option<Connection>> {
        let db_path = self.config.vectors_db_path();
        if !db_path.exists() {
            return Ok(None);
        }
        let conn =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if !Self::sqlite_table_exists(&conn, "memories")?
            || !Self::sqlite_table_exists(&conn, "memories_fts")?
        {
            return Ok(None);
        }
        Ok(Some(conn))
    }

    fn run_lexical_search_with_access(
        &self,
        query: &str,
        wing: Option<&str>,
        room: Option<&str>,
        filters: &SearchFilters,
        limit: usize,
        read_only: bool,
    ) -> Result<Vec<LexicalHit>> {
        let conn = if read_only {
            self.open_lexical_connection_readonly()?
        } else {
            self.open_lexical_connection()?
        };
        let Some(conn) = conn else {
            return Ok(vec![]);
        };
        lexical_search(&conn, query, wing, room, filters, limit)
    }

    fn run_lexical_search(
        &self,
        query: &str,
        wing: Option<&str>,
        room: Option<&str>,
        filters: &SearchFilters,
        limit: usize,
    ) -> Result<Vec<LexicalHit>> {
        self.run_lexical_search_with_access(query, wing, room, filters, limit, false)
    }

    fn vector_hits(
        &self,
        store: Option<&VectorStorage>,
        query: &str,
        wing: Option<&str>,
        room: Option<&str>,
        filters: &SearchFilters,
        n_results: usize,
    ) -> Result<Vec<HybridHit>> {
        let Some(store) = store else {
            return Ok(vec![]);
        };
        let date_window_active = filters.since_epoch.is_some() || filters.before_epoch.is_some();
        let mut records = store.search_filtered_with_filters(
            query,
            wing,
            room,
            vector_candidate_pool_size(n_results, date_window_active),
            None,
            Some(filters),
        )?;
        records.truncate(n_results);
        Ok(records.into_iter().map(HybridHit::from_vector).collect())
    }

    fn union_hits(
        &self,
        store: Option<&VectorStorage>,
        input: UnionHitInput<'_>,
        read_only: bool,
    ) -> Result<Vec<HybridHit>> {
        let query = input.query;
        let wing = input.wing;
        let room = input.room;
        let filters = input.filters;
        let n_results = input.n_results;
        let options = input.options;
        let mut vector_records = Vec::new();
        let mut query_vector = None;
        if let Some(store) = store {
            let date_window_active =
                filters.since_epoch.is_some() || filters.before_epoch.is_some();
            vector_records = store.search_filtered_with_filters(
                query,
                wing,
                room,
                vector_candidate_pool_size(n_results, date_window_active),
                None,
                Some(filters),
            )?;
            vector_records.truncate(n_results);
            query_vector = store.embed_single(query).ok();
        }

        let vector_ids: std::collections::HashSet<i64> =
            vector_records.iter().map(|record| record.id).collect();
        let lexical_hits = if read_only {
            self.run_lexical_search_with_access(
                query,
                wing,
                room,
                filters,
                n_results.saturating_mul(3).max(n_results),
                true,
            )?
        } else {
            self.run_lexical_search(
                query,
                wing,
                room,
                filters,
                n_results.saturating_mul(3).max(n_results),
            )?
        };

        let cutoff = filters.max_distance.filter(|distance| *distance > 0.0);
        let mut lexical_distances = HashMap::new();
        let mut admitted_lexical = Vec::new();
        for hit in lexical_hits {
            let id = hit.memory.id;
            let distance = if vector_ids.contains(&id) {
                vector_records
                    .iter()
                    .find(|record| record.id == id)
                    .map(|record| 1.0 - record.score)
            } else {
                match (store, query_vector.as_ref()) {
                    (Some(store), Some(vector)) => store.vector_distance_for_memory(vector, id),
                    _ => None,
                }
            };
            lexical_distances.insert(id, distance);
            let vector_path_missing = !vector_ids.contains(&id);
            if vector_path_missing
                && cutoff.is_some_and(|cutoff| distance.is_some_and(|d| d > cutoff))
            {
                continue;
            }
            // Upstream keeps a lexical candidate whose distance is
            // unavailable and marks it as a fallback; the vector cutoff
            // is deterministic for every candidate that has a distance.
            admitted_lexical.push(hit);
        }

        let mut merged = merge_union_hits(
            vector_records,
            admitted_lexical,
            &lexical_distances,
            query,
            options.fusion,
            n_results,
        );
        if cutoff.is_some() {
            for hit in &mut merged {
                if hit.vector_distance.is_none() && hit.bm25_score.is_some() {
                    hit.fallback_reason = Some("distance_unavailable".to_string());
                }
            }
        }
        Ok(merged)
    }

    fn search_hits_with_access(
        &self,
        query: &str,
        wing: Option<String>,
        room: Option<String>,
        n_results: usize,
        options: &SearchOptions,
        read_only: bool,
    ) -> Result<Vec<HybridHit>> {
        let filters = options.parsed_filters()?;
        match options.strategy {
            SearchStrategy::Lexical => Ok(self
                .run_lexical_search_with_access(
                    query,
                    wing.as_deref(),
                    room.as_deref(),
                    &filters,
                    n_results,
                    read_only,
                )?
                .into_iter()
                .map(HybridHit::from_lexical)
                .collect()),
            SearchStrategy::Vector => {
                if read_only {
                    let store_guard = self.open_vector_storage_readonly()?;
                    self.vector_hits(
                        store_guard.as_ref(),
                        query,
                        wing.as_deref(),
                        room.as_deref(),
                        &filters,
                        n_results,
                    )
                } else {
                    let store_guard = self.open_vector_storage()?;
                    self.vector_hits(
                        store_guard.as_ref(),
                        query,
                        wing.as_deref(),
                        room.as_deref(),
                        &filters,
                        n_results,
                    )
                }
            }
            SearchStrategy::Union => {
                if read_only {
                    let store_guard = self.open_vector_storage_readonly()?;
                    self.union_hits(
                        store_guard.as_ref(),
                        UnionHitInput {
                            query,
                            wing: wing.as_deref(),
                            room: room.as_deref(),
                            filters: &filters,
                            n_results,
                            options,
                        },
                        true,
                    )
                } else {
                    let store_guard = self.open_vector_storage()?;
                    self.union_hits(
                        store_guard.as_ref(),
                        UnionHitInput {
                            query,
                            wing: wing.as_deref(),
                            room: room.as_deref(),
                            filters: &filters,
                            n_results,
                            options,
                        },
                        false,
                    )
                }
            }
        }
    }

    fn search_hits(
        &self,
        query: &str,
        wing: Option<String>,
        room: Option<String>,
        n_results: usize,
        options: &SearchOptions,
    ) -> Result<Vec<HybridHit>> {
        self.search_hits_with_access(query, wing, room, n_results, options, false)
    }

    fn search_hits_readonly(
        &self,
        query: &str,
        wing: Option<String>,
        room: Option<String>,
        n_results: usize,
        options: &SearchOptions,
    ) -> Result<Vec<HybridHit>> {
        self.search_hits_with_access(query, wing, room, n_results, options, true)
    }

    fn hybrid_display_parts(hits: &[HybridHit]) -> HybridDisplayParts {
        let docs: Vec<String> = hits
            .iter()
            .map(|hit| hit.memory.text_content.clone())
            .collect();
        let metas: Vec<Option<serde_json::Map<String, serde_json::Value>>> = hits
            .iter()
            .map(|hit| {
                let mut meta = serde_json::Map::new();
                meta.insert(
                    "wing".to_string(),
                    serde_json::Value::String(hit.memory.wing.clone()),
                );
                meta.insert(
                    "room".to_string(),
                    serde_json::Value::String(hit.memory.room.clone()),
                );
                meta.insert(
                    "valid_from".to_string(),
                    serde_json::Value::Number(hit.memory.valid_from.into()),
                );
                if let Some(source) = hit.memory.source_file.as_ref() {
                    meta.insert(
                        "source_file".to_string(),
                        serde_json::Value::String(source.clone()),
                    );
                }
                Some(meta)
            })
            .collect();
        let dists: Vec<f32> = hits
            .iter()
            .map(|hit| {
                hit.vector_distance
                    .unwrap_or_else(|| (1.0 - hit.fused_score).clamp(0.0, 2.0))
            })
            .collect();
        (docs, metas, dists)
    }

    pub async fn search(
        &self,
        query: &str,
        wing: Option<String>,
        room: Option<String>,
        n_results: usize,
    ) -> Result<String> {
        self.search_with_options(query, wing, room, n_results, SearchOptions::default())
            .await
    }

    pub async fn search_with_options(
        &self,
        query: &str,
        wing: Option<String>,
        room: Option<String>,
        n_results: usize,
        options: SearchOptions,
    ) -> Result<String> {
        let (clean_query, _) = sanitized_search_query(query);
        let hits = self.search_hits(
            &clean_query,
            wing.clone(),
            room.clone(),
            n_results,
            &options,
        )?;
        if hits.is_empty() {
            return Ok(format!("\n  No results found for: \"{}\"", clean_query));
        }
        let (docs, metas, dists) = Self::hybrid_display_parts(&hits);
        Ok(Self::format_search_results(
            &clean_query,
            wing.as_ref(),
            room.as_ref(),
            &docs,
            &metas,
            &dists,
        ))
    }

    pub fn format_json_results(
        query: &str,
        wing: Option<&String>,
        room: Option<&String>,
        docs: &[String],
        metas: &[Option<serde_json::Map<String, serde_json::Value>>],
        dists: &[f32],
    ) -> serde_json::Value {
        let mut hits = Vec::new();
        if !docs.is_empty() && !docs[0].is_empty() {
            for i in 0..docs.len() {
                hits.push(serde_json::json!({
                    "text": docs[i],
                    "wing": metas[i].as_ref().and_then(|m: &serde_json::Map<String, serde_json::Value>| m.get("wing")).and_then(|v: &serde_json::Value| v.as_str()).unwrap_or("unknown"),
                    "room": metas[i].as_ref().and_then(|m: &serde_json::Map<String, serde_json::Value>| m.get("room")).and_then(|v: &serde_json::Value| v.as_str()).unwrap_or("unknown"),
                    "source_file": PathBuf::from(metas[i].as_ref().and_then(|m: &serde_json::Map<String, serde_json::Value>| m.get("source_file")).and_then(|v: &serde_json::Value| v.as_str()).unwrap_or("?")).file_name().and_then(|s| s.to_str()).unwrap_or("?"),
                    "similarity": 1.0 - dists[i]
                }));
            }
        }

        serde_json::json!({
            "query": query,
            "filters": {
                "wing": wing,
                "room": room
            },
            "results": hits
        })
    }

    pub fn format_hybrid_json_results(
        query: &str,
        wing: Option<&String>,
        room: Option<&String>,
        hits: &[HybridHit],
        options: &SearchOptions,
    ) -> serde_json::Value {
        let results: Vec<serde_json::Value> = hits
            .iter()
            .map(|hit| {
                let full_source = hit.memory.source_file.clone().unwrap_or_default();
                let source_name = PathBuf::from(&full_source)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("?")
                    .to_string();
                let similarity = hit.vector_distance.map(|distance| 1.0 - distance);
                serde_json::json!({
                    "id": hit.memory.id,
                    "memory_id": hit.memory.id,
                    "drawer_id": hit.drawer_id,
                    "text": hit.memory.text_content.clone(),
                    "wing": hit.memory.wing.clone(),
                    "room": hit.memory.room.clone(),
                    "source_file": source_name,
                    "source_path": full_source,
                    "valid_from": hit.memory.valid_from,
                    "similarity": similarity,
                    "distance": hit.vector_distance,
                    "bm25_score": hit.bm25_score,
                    "fused_score": hit.fused_score,
                    "matched_via": hit.matched_via.clone(),
                    "fallback_reason": hit.fallback_reason.clone(),
                    "match_type": hit.matched_via.clone(),
                })
            })
            .collect();

        let strategy = match options.strategy {
            SearchStrategy::Vector => "vector",
            SearchStrategy::Lexical => "lexical",
            SearchStrategy::Union => "union",
        };
        let fusion = match options.fusion {
            self::lexical_search::HybridFusion::WeightedLinear => "weighted_linear",
            self::lexical_search::HybridFusion::Rrf => "rrf",
        };
        serde_json::json!({
            "query": query,
            "filters": {
                "wing": wing,
                "room": room,
                "source_file": options.source_file.as_deref(),
                "since": options.since.as_deref(),
                "before": options.before.as_deref(),
            },
            "strategy": strategy,
            "fusion": fusion,
            "results": results
        })
    }

    pub async fn search_memories(
        &self,
        query: &str,
        wing: Option<String>,
        room: Option<String>,
        n_results: usize,
    ) -> Result<serde_json::Value> {
        self.search_memories_with_options(query, wing, room, n_results, SearchOptions::default())
            .await
    }

    pub async fn search_memories_with_options(
        &self,
        query: &str,
        wing: Option<String>,
        room: Option<String>,
        n_results: usize,
        options: SearchOptions,
    ) -> Result<serde_json::Value> {
        let (clean_query, sanitized) = sanitized_search_query(query);
        let hits = self.search_hits(
            &clean_query,
            wing.clone(),
            room.clone(),
            n_results,
            &options,
        )?;
        let mut result = Self::format_hybrid_json_results(
            &clean_query,
            wing.as_ref(),
            room.as_ref(),
            &hits,
            &options,
        );
        attach_sanitizer_report(&mut result, &sanitized);
        Ok(result)
    }

    pub async fn search_memories_with_options_readonly(
        &self,
        query: &str,
        wing: Option<String>,
        room: Option<String>,
        n_results: usize,
        options: SearchOptions,
    ) -> Result<serde_json::Value> {
        let (clean_query, sanitized) = sanitized_search_query(query);
        let hits = self.search_hits_readonly(
            &clean_query,
            wing.clone(),
            room.clone(),
            n_results,
            &options,
        )?;
        let mut result = Self::format_hybrid_json_results(
            &clean_query,
            wing.as_ref(),
            room.as_ref(),
            &hits,
            &options,
        );
        attach_sanitizer_report(&mut result, &sanitized);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_searcher_new() {
        let config = MempalaceConfig::default();
        let searcher = Searcher::new(config);
        assert_eq!(
            searcher.config.collection_name,
            MempalaceConfig::default().collection_name
        );
    }

    #[test]
    fn test_format_search_results_empty() {
        let res = Searcher::format_search_results("hello", None, None, &[], &[], &[]);
        assert!(res.contains("No results found for: \"hello\""));

        let res2 =
            Searcher::format_search_results("world", None, None, &[String::new()], &[None], &[0.0]);
        assert!(res2.contains("No results found for: \"world\""));
    }

    #[test]
    fn test_format_search_results_with_data() {
        let docs = vec!["this is a test document".to_string()];

        let mut meta1 = serde_json::Map::new();
        meta1.insert(
            "wing".to_string(),
            serde_json::Value::String("engineering".to_string()),
        );
        meta1.insert(
            "room".to_string(),
            serde_json::Value::String("rust".to_string()),
        );
        meta1.insert(
            "source_file".to_string(),
            serde_json::Value::String("/path/to/some/file.txt".to_string()),
        );
        let metas = vec![Some(meta1)];
        let dists = vec![0.1_f32];

        let wing = Some("engineering".to_string());
        let room = Some("rust".to_string());

        let res = Searcher::format_search_results(
            "test",
            wing.as_ref(),
            room.as_ref(),
            &docs,
            &metas,
            &dists,
        );

        assert!(res.contains("Results for: \"test\""));
        assert!(res.contains("Wing: engineering"));
        assert!(res.contains("Room: rust"));
        assert!(res.contains("[1] engineering / rust"));
        assert!(res.contains("Source: file.txt"));
        assert!(res.contains("Match:  0.900"));
        assert!(res.contains("this is a test document"));
    }

    #[test]
    fn test_format_search_results_missing_metadata() {
        let docs = vec!["missing meta".to_string()];
        let metas = vec![None];
        let dists = vec![0.5_f32];

        let res = Searcher::format_search_results("meta", None, None, &docs, &metas, &dists);
        assert!(res.contains("[1] ? / ?"));
        assert!(res.contains("Source: ?"));
    }

    #[test]
    fn test_format_json_results_empty() {
        let res = Searcher::format_json_results("hello", None, None, &[], &[], &[]);
        assert_eq!(res["query"], "hello");
        assert!(res["results"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_format_json_results_with_data() {
        let docs = vec!["this is a json doc".to_string()];

        let mut meta1 = serde_json::Map::new();
        meta1.insert(
            "wing".to_string(),
            serde_json::Value::String("ops".to_string()),
        );
        meta1.insert(
            "room".to_string(),
            serde_json::Value::String("general".to_string()),
        );
        meta1.insert(
            "source_file".to_string(),
            serde_json::Value::String("/another/path/docs.md".to_string()),
        );
        let metas = vec![Some(meta1)];
        let dists = vec![0.2_f32];

        let wing = Some("ops".to_string());

        let res = Searcher::format_json_results("json", wing.as_ref(), None, &docs, &metas, &dists);

        assert_eq!(res["query"], "json");
        assert_eq!(res["filters"]["wing"], "ops");
        assert_eq!(res["filters"]["room"], serde_json::Value::Null);

        let results = res["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        let first = &results[0];
        assert_eq!(first["text"], "this is a json doc");
        assert_eq!(first["wing"], "ops");
        assert_eq!(first["room"], "general");
        assert_eq!(first["source_file"], "docs.md");

        // Due to f32 float precision 1.0 - 0.2 might be 0.800000011920929
        let sim = first["similarity"].as_f64().unwrap();
        assert!((sim - 0.8).abs() < 0.0001);
    }

    #[test]
    fn test_format_json_results_missing_metadata() {
        let docs = vec!["no meta doc".to_string()];
        let metas = vec![None];
        let dists = vec![0.0_f32];

        let res = Searcher::format_json_results("missing", None, None, &docs, &metas, &dists);
        let results = res["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        let first = &results[0];
        assert_eq!(first["wing"], "unknown");
        assert_eq!(first["room"], "unknown");
        assert_eq!(first["source_file"], "?");
    }

    #[test]
    fn test_build_where_clause_empty() {
        let res = Searcher::build_where_clause(None, None);
        assert_eq!(res, None);
    }

    #[test]
    fn test_build_where_clause_wing_only() {
        let wing = "engineering".to_string();
        let res = Searcher::build_where_clause(Some(&wing), None).unwrap();
        assert_eq!(res["wing"], "engineering");
    }

    #[test]
    fn test_build_where_clause_room_only() {
        let room = "rust".to_string();
        let res = Searcher::build_where_clause(None, Some(&room)).unwrap();
        assert_eq!(res["room"], "rust");
    }

    #[test]
    fn test_build_where_clause_wing_and_room() {
        let wing = "engineering".to_string();
        let room = "rust".to_string();
        let res = Searcher::build_where_clause(Some(&wing), Some(&room)).unwrap();

        let and_arr = res["$and"].as_array().unwrap();
        assert_eq!(and_arr.len(), 2);

        let mut has_wing = false;
        let mut has_room = false;

        for item in and_arr {
            if item.get("wing").is_some() {
                assert_eq!(item["wing"], "engineering");
                has_wing = true;
            }
            if item.get("room").is_some() {
                assert_eq!(item["room"], "rust");
                has_room = true;
            }
        }
        assert!(has_wing);
        assert!(has_room);
    }

    #[tokio::test]
    async fn test_search_graceful_when_unavailable() {
        let config = MempalaceConfig::default();
        let searcher = Searcher::new(config);

        let res = searcher.search("query", None, None, 5).await;
        assert!(res.is_ok());

        let res2 = searcher.search_memories("query", None, None, 5).await;
        assert!(res2.is_ok());
    }

    #[test]
    fn test_format_search_results_multiline_doc() {
        let docs = vec!["line 1\nline 2\nline 3".to_string()];
        let metas = vec![None];
        let dists = vec![0.1_f32];

        let res = Searcher::format_search_results("multi", None, None, &docs, &metas, &dists);
        assert!(res.contains("line 1"));
        assert!(res.contains("line 2"));
        assert!(res.contains("line 3"));
    }

    #[test]
    fn test_format_search_results_empty_pure() {
        assert!(
            Searcher::format_search_results("none", None, None, &[], &[], &[])
                .contains("No results found")
        );
    }

    #[test]
    fn test_format_json_results_empty_pure() {
        let res = Searcher::format_json_results("none", None, None, &[], &[], &[]);
        assert_eq!(res["results"].as_array().unwrap().len(), 0);
    }
}
