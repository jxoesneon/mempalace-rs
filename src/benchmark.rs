use crate::dialect::Dialect;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Serialize, Deserialize)]
pub struct LongMemEvalMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LongMemEvalItem {
    pub question_id: String,
    #[serde(default)]
    pub question_type: String,
    pub question: String,
    pub answer: serde_json::Value,
    pub answer_session_ids: Vec<String>,
    pub haystack_session_ids: Vec<String>,
    pub haystack_sessions: Vec<Vec<LongMemEvalMessage>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LongMemEvalQuestionResult {
    pub question_id: String,
    pub question_type: String,
    pub answer_session_ids: Vec<String>,
    pub retrieved_session_ids: Vec<String>,
    pub first_relevant_rank: Option<usize>,
    pub hit_at_5: bool,
    pub hit_at_10: bool,
    pub recall_at_5: f64,
    pub recall_at_10: f64,
    pub ndcg_at_10: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BenchmarkResult {
    pub benchmark: String,
    pub dataset: String,
    pub fixture: String,
    pub fixture_sha256: String,
    pub mode: String,
    pub question_count: usize,
    pub recall_at_5: f64,
    pub recall_at_10: f64,
    pub ndcg_at_10: f64,
    pub questions: Vec<LongMemEvalQuestionResult>,
    #[serde(skip)]
    pub total_time_secs: f64,
    #[serde(skip)]
    pub avg_ms_per_query: f64,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    hex::encode(digest)
}

fn ndcg_at_10(retrieved: &[String], answer_session_ids: &[String]) -> f64 {
    let mut dcg = 0.0;
    for (rank, session_id) in retrieved.iter().take(10).enumerate() {
        if answer_session_ids.contains(session_id) {
            dcg += 1.0 / (rank as f64 + 2.0).log2();
        }
    }

    let mut idcg = 0.0;
    for rank in 0..std::cmp::min(answer_session_ids.len(), 10) {
        idcg += 1.0 / (rank as f64 + 2.0).log2();
    }
    if idcg > 0.0 {
        dcg / idcg
    } else {
        0.0
    }
}

pub async fn run_longmemeval(path: &Path, mode: &str) -> Result<BenchmarkResult> {
    if mode != "raw" && mode != "aaak" {
        return Err(anyhow!(
            "unsupported LongMemEval mode '{mode}'; expected 'raw' or 'aaak'"
        ));
    }

    let content = std::fs::read_to_string(path)?;
    let fixture_sha256 = sha256_hex(content.as_bytes());
    let items: Vec<LongMemEvalItem> = serde_json::from_str(&content)?;
    if items.is_empty() {
        return Err(anyhow!("LongMemEval fixture contains no questions"));
    }

    let count = items.len();
    let start_all = Instant::now();
    let dialect = Dialect::new(None, None);
    let mut questions = Vec::with_capacity(count);

    println!("Evaluating {} questions in mode '{}'...", count, mode);

    // The shared embedder is automatically cached via the global EmbedderFactory
    // inside VectorStorage::new.
    for item in &items {
        if item.haystack_session_ids.len() != item.haystack_sessions.len() {
            return Err(anyhow!(
                "question {} has {} session ids but {} sessions",
                item.question_id,
                item.haystack_session_ids.len(),
                item.haystack_sessions.len()
            ));
        }
        if item.answer_session_ids.is_empty() {
            return Err(anyhow!(
                "question {} has no answer sessions; abstention cases are outside this retrieval fixture",
                item.question_id
            ));
        }

        // Create temporary directory for isolated benchmarking.
        let temp_dir = tempfile::tempdir()?;
        let db_path = temp_dir.path().join("bench.db");
        let index_path = temp_dir.path().join("bench.index");

        let mut storage = crate::vector_storage::VectorStorage::new(&db_path, &index_path)?;

        // Map indexed i64 IDs back to their original string IDs from the dataset.
        let mut id_map = HashMap::new();

        // Index the haystack.
        for (idx, session) in item.haystack_sessions.iter().enumerate() {
            let session_id = &item.haystack_session_ids[idx];
            let mut full_text = String::new();
            for msg in session {
                full_text.push_str(&msg.content);
                full_text.push(' ');
            }

            let final_text = if mode == "aaak" {
                dialect.compress(&full_text, None)
            } else {
                full_text
            };

            // Noise Mitigation: Strip JSON metadata line before indexing to avoid vector search interference
            let indexed_text = if final_text.contains("\nJSON:{") {
                final_text
                    .split('\n')
                    .filter(|line| !line.starts_with("JSON:{"))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                final_text
            };

            let row_id = storage.add_memory(
                &indexed_text,
                "bench",
                "haystack",
                None, // source_file
                None, // source_mtime
            )?;

            id_map.insert(row_id, session_id.clone());
        }

        let results = storage.search(&item.question, 10)?;
        let mut retrieved_session_ids = Vec::new();
        for res in &results {
            if let Some(orig_id) = id_map.get(&res.id) {
                if !retrieved_session_ids.contains(orig_id) {
                    retrieved_session_ids.push(orig_id.clone());
                }
            }
        }

        let first_relevant_rank = retrieved_session_ids
            .iter()
            .position(|session_id| item.answer_session_ids.contains(session_id))
            .map(|position| position + 1);
        let hit_at_5 = first_relevant_rank.is_some_and(|rank| rank <= 5);
        let hit_at_10 = first_relevant_rank.is_some_and(|rank| rank <= 10);
        let relevant_count = item.answer_session_ids.len() as f64;
        let recall_at_5 = retrieved_session_ids
            .iter()
            .take(5)
            .filter(|session_id| item.answer_session_ids.contains(*session_id))
            .count() as f64
            / relevant_count;
        let recall_at_10 = retrieved_session_ids
            .iter()
            .take(10)
            .filter(|session_id| item.answer_session_ids.contains(*session_id))
            .count() as f64
            / relevant_count;
        let question_ndcg = ndcg_at_10(&retrieved_session_ids, &item.answer_session_ids);

        questions.push(LongMemEvalQuestionResult {
            question_id: item.question_id.clone(),
            question_type: item.question_type.clone(),
            answer_session_ids: item.answer_session_ids.clone(),
            retrieved_session_ids,
            first_relevant_rank,
            hit_at_5,
            hit_at_10,
            recall_at_5,
            recall_at_10,
            ndcg_at_10: question_ndcg,
        });
    }

    let elapsed = start_all.elapsed();
    let recall_5_total: f64 = questions.iter().map(|question| question.recall_at_5).sum();
    let recall_10_total: f64 = questions.iter().map(|question| question.recall_at_10).sum();
    let ndcg_total: f64 = questions.iter().map(|question| question.ndcg_at_10).sum();

    Ok(BenchmarkResult {
        benchmark: "longmemeval".to_string(),
        dataset: "longmemeval_s_cleaned".to_string(),
        fixture: path.to_string_lossy().replace('\\', "/"),
        fixture_sha256,
        mode: mode.to_string(),
        question_count: count,
        recall_at_5: recall_5_total / count as f64,
        recall_at_10: recall_10_total / count as f64,
        ndcg_at_10: ndcg_total / count as f64,
        questions,
        total_time_secs: elapsed.as_secs_f64(),
        avg_ms_per_query: (elapsed.as_millis() as f64) / (count as f64),
    })
}
