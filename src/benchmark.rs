use crate::dialect::Dialect;
use anyhow::{anyhow, Context, Result};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::time::Instant;

const UPSTREAM_LONGMEMEVAL_S_QUESTION_COUNT: usize = 500;
const BENCHMARK_BATCH_SIZE: usize = 16;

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
    #[serde(default)]
    pub haystack_dates: Vec<String>,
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
    pub recall_any_at_5: f64,
    pub recall_any_at_10: f64,
    pub recall_all_at_5: f64,
    pub recall_all_at_10: f64,
    pub ndcg_at_10: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LongMemEvalTypeBreakdown {
    pub question_type: String,
    pub question_count: usize,
    pub recall_any_at_5: f64,
    pub recall_any_at_10: f64,
    pub recall_all_at_5: f64,
    pub recall_all_at_10: f64,
    pub ndcg_at_10: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BenchmarkResult {
    pub benchmark: String,
    pub dataset: String,
    pub fixture: String,
    /// SHA-256 of LF-normalized logical JSON bytes after transparent gzip decompression.
    pub fixture_sha256: String,
    /// SHA-256 of the compressed archive bytes when the input is `.json.gz`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fixture_archive_sha256: Option<String>,
    pub mode: String,
    pub embedding_model: String,
    pub embedding_dimensions: usize,
    pub fixture_question_count: usize,
    pub question_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_limit: Option<usize>,
    pub upstream_question_count: usize,
    pub evaluated_scale_ratio: f64,
    pub corpus_document_count: usize,
    pub metric_definition: String,
    pub recall_any_at_5: f64,
    pub recall_any_at_10: f64,
    pub recall_all_at_5: f64,
    pub recall_all_at_10: f64,
    pub ndcg_at_10: f64,
    pub per_question_type: Vec<LongMemEvalTypeBreakdown>,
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

fn normalize_json_line_endings(bytes: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' {
            normalized.push(b'\n');
            if bytes.get(index + 1) == Some(&b'\n') {
                index += 1;
            }
        } else {
            normalized.push(bytes[index]);
        }
        index += 1;
    }
    normalized
}

fn read_fixture_bytes(path: &Path) -> Result<(Vec<u8>, Option<String>)> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed to read LongMemEval fixture {}", path.display()))?;
    if path.extension().is_some_and(|extension| extension == "gz") {
        let archive_sha256 = sha256_hex(&bytes);
        let mut decompressed = Vec::new();
        GzDecoder::new(bytes.as_slice())
            .read_to_end(&mut decompressed)
            .with_context(|| format!("failed to decompress gzip fixture {}", path.display()))?;
        // JSON fixtures must hash identically on Unix and Windows checkouts.
        // gzip member bytes are pinned separately above; the logical fixture
        // hash uses LF-normalized JSON bytes in both compressed and plain paths.
        Ok((
            normalize_json_line_endings(&decompressed),
            Some(archive_sha256),
        ))
    } else {
        Ok((normalize_json_line_endings(&bytes), None))
    }
}

fn dcg(relevances: impl IntoIterator<Item = f64>, k: usize) -> f64 {
    relevances
        .into_iter()
        .take(k)
        .enumerate()
        .map(|(index, relevance)| relevance / (index as f64 + 2.0).log2())
        .sum()
}

/// Upstream LongMemEval NDCG: rank-graded relevant hits divided by the ideal
/// ranking across the full corpus, not merely across the retrieved prefix.
fn ndcg_at_k(
    retrieved: &[String],
    correct_ids: &HashSet<&str>,
    corpus_ids: &[String],
    k: usize,
) -> f64 {
    let actual = dcg(
        retrieved
            .iter()
            .map(|session_id| f64::from(correct_ids.contains(session_id.as_str()))),
        k,
    );
    let relevant_in_corpus = corpus_ids
        .iter()
        .filter(|session_id| correct_ids.contains(session_id.as_str()))
        .count();
    let ideal = dcg(std::iter::repeat_n(1.0, relevant_in_corpus.min(k)), k);
    if ideal > 0.0 {
        actual / ideal
    } else {
        0.0
    }
}

fn evaluate_at_k(
    retrieved: &[String],
    correct_ids: &HashSet<&str>,
    corpus_ids: &[String],
    k: usize,
) -> (f64, f64, f64) {
    let top_k: HashSet<&str> = retrieved.iter().take(k).map(String::as_str).collect();
    let recall_any = f64::from(correct_ids.iter().any(|correct| top_k.contains(correct)));
    let recall_all = f64::from(
        !correct_ids.is_empty() && correct_ids.iter().all(|correct| top_k.contains(correct)),
    );
    let ndcg = ndcg_at_k(retrieved, correct_ids, corpus_ids, k);
    (recall_any, recall_all, ndcg)
}

fn strip_empty_user_sessions(
    item: &LongMemEvalItem,
    mode: &str,
    dialect: &Dialect,
) -> (Vec<String>, Vec<String>) {
    let mut texts = Vec::new();
    let mut session_ids = Vec::new();
    for (index, session) in item.haystack_sessions.iter().enumerate() {
        let session_id = &item.haystack_session_ids[index];
        let user_turns: Vec<&str> = session
            .iter()
            .filter(|message| message.role == "user")
            .map(|message| message.content.as_str())
            .collect();
        if user_turns.is_empty() {
            continue;
        }

        // Upstream raw mode indexes one document per session and joins user-role
        // turns with newlines. Assistant turns are deliberately excluded here.
        let user_text = user_turns.join("\n");
        let indexed_text = if mode == "aaak" {
            let mut metadata = HashMap::new();
            if let Some(date) = item.haystack_dates.get(index) {
                metadata.insert("date".to_string(), date.clone());
            }
            dialect.compress(&user_text, Some(metadata))
        } else {
            user_text
        };
        texts.push(indexed_text);
        session_ids.push(session_id.clone());
    }
    (texts, session_ids)
}

/// Run the deterministic LongMemEval retrieval fixture with the upstream raw-mode
/// methodology: user-turn session documents, session-level recall-any, recall-all,
/// and corpus-normalized NDCG. `limit` is applied in fixture order and exists only
/// to select a smaller deterministic CI subset; omit it for the full input file.
pub async fn run_longmemeval_with_limit(
    path: &Path,
    mode: &str,
    limit: Option<usize>,
) -> Result<BenchmarkResult> {
    if mode != "raw" && mode != "aaak" {
        return Err(anyhow!(
            "unsupported LongMemEval mode '{mode}'; expected 'raw' or 'aaak'"
        ));
    }
    if limit == Some(0) {
        return Err(anyhow!("LongMemEval limit must be greater than zero"));
    }

    let benchmark_config = crate::config::MempalaceConfig::default();
    let embedding_identity = crate::embedder::configured_embedder_identity(&benchmark_config)?;
    let (content, fixture_archive_sha256) = read_fixture_bytes(path)?;
    let fixture_sha256 = sha256_hex(&content);
    let items: Vec<LongMemEvalItem> = serde_json::from_slice(&content)
        .with_context(|| format!("invalid LongMemEval JSON fixture {}", path.display()))?;
    if items.is_empty() {
        return Err(anyhow!("LongMemEval fixture contains no questions"));
    }
    let fixture_question_count = items.len();
    let selected_items: Vec<&LongMemEvalItem> =
        items.iter().take(limit.unwrap_or(items.len())).collect();
    let count = selected_items.len();

    let start_all = Instant::now();
    let dialect = Dialect::new(None, None);
    let mut questions = Vec::with_capacity(count);
    let mut corpus_document_count = 0usize;

    println!("Evaluating {} questions in mode '{}'...", count, mode);

    // The shared embedder is automatically cached via the global EmbedderFactory
    // inside VectorStorage::new.
    for item in selected_items {
        if item.haystack_session_ids.len() != item.haystack_sessions.len() {
            return Err(anyhow!(
                "question {} has {} session ids but {} sessions",
                item.question_id,
                item.haystack_session_ids.len(),
                item.haystack_sessions.len()
            ));
        }
        if !item.haystack_dates.is_empty()
            && item.haystack_dates.len() != item.haystack_sessions.len()
        {
            return Err(anyhow!(
                "question {} has {} dates but {} sessions",
                item.question_id,
                item.haystack_dates.len(),
                item.haystack_sessions.len()
            ));
        }
        if item.answer_session_ids.is_empty() {
            return Err(anyhow!(
                "question {} has no answer sessions; empty-evidence abstention cases are outside this retrieval fixture",
                item.question_id
            ));
        }

        // Create temporary directory for isolated benchmarking.
        let temp_dir = tempfile::tempdir()?;
        let db_path = temp_dir.path().join("bench.db");
        let index_path = temp_dir.path().join("bench.index");
        let mut storage = crate::vector_storage::VectorStorage::new(&db_path, &index_path)?;

        let (texts, corpus_ids) = strip_empty_user_sessions(item, mode, &dialect);
        corpus_document_count += corpus_ids.len();
        let mut id_map = HashMap::new();

        // Batch insertion mirrors upstream's collection.add(document list) shape
        // while keeping ONNX tokenization batches bounded on CI CPUs.
        for (texts_chunk, ids_chunk) in texts
            .chunks(BENCHMARK_BATCH_SIZE)
            .zip(corpus_ids.chunks(BENCHMARK_BATCH_SIZE))
        {
            let chunk_len = texts_chunk.len();
            let row_ids = storage.add_memories_batch(
                texts_chunk.to_vec(),
                vec!["bench".to_string(); chunk_len],
                vec!["haystack".to_string(); chunk_len],
                vec![None; chunk_len],
                vec![None; chunk_len],
            )?;
            for (row_id, session_id) in row_ids.into_iter().zip(ids_chunk.iter()) {
                id_map.insert(row_id, session_id.clone());
            }
        }

        let results = storage.search(&item.question, 10)?;
        let mut retrieved_session_ids = Vec::new();
        for result in &results {
            if let Some(original_id) = id_map.get(&result.id) {
                if !retrieved_session_ids.contains(original_id) {
                    retrieved_session_ids.push(original_id.clone());
                }
            }
        }

        let correct_ids: HashSet<&str> =
            item.answer_session_ids.iter().map(String::as_str).collect();
        let (recall_any_at_5, recall_all_at_5, _) =
            evaluate_at_k(&retrieved_session_ids, &correct_ids, &corpus_ids, 5);
        let (recall_any_at_10, recall_all_at_10, ndcg_at_10) =
            evaluate_at_k(&retrieved_session_ids, &correct_ids, &corpus_ids, 10);
        let first_relevant_rank = retrieved_session_ids
            .iter()
            .position(|session_id| correct_ids.contains(session_id.as_str()))
            .map(|position| position + 1);

        questions.push(LongMemEvalQuestionResult {
            question_id: item.question_id.clone(),
            question_type: item.question_type.clone(),
            answer_session_ids: item.answer_session_ids.clone(),
            retrieved_session_ids,
            first_relevant_rank,
            hit_at_5: recall_any_at_5 > 0.0,
            hit_at_10: recall_any_at_10 > 0.0,
            recall_any_at_5,
            recall_any_at_10,
            recall_all_at_5,
            recall_all_at_10,
            ndcg_at_10,
        });
    }

    let elapsed = start_all.elapsed();
    let mean = |selector: fn(&LongMemEvalQuestionResult) -> f64| -> f64 {
        questions.iter().map(selector).sum::<f64>() / count as f64
    };

    let mut type_groups: BTreeMap<String, Vec<&LongMemEvalQuestionResult>> = BTreeMap::new();
    for question in &questions {
        type_groups
            .entry(question.question_type.clone())
            .or_default()
            .push(question);
    }
    let per_question_type = type_groups
        .into_iter()
        .map(|(question_type, group)| {
            let group_count = group.len() as f64;
            let type_mean = |selector: fn(&LongMemEvalQuestionResult) -> f64| -> f64 {
                group.iter().map(|question| selector(question)).sum::<f64>() / group_count
            };
            LongMemEvalTypeBreakdown {
                question_type,
                question_count: group.len(),
                recall_any_at_5: type_mean(|question| question.recall_any_at_5),
                recall_any_at_10: type_mean(|question| question.recall_any_at_10),
                recall_all_at_5: type_mean(|question| question.recall_all_at_5),
                recall_all_at_10: type_mean(|question| question.recall_all_at_10),
                ndcg_at_10: type_mean(|question| question.ndcg_at_10),
            }
        })
        .collect();

    Ok(BenchmarkResult {
        benchmark: "longmemeval".to_string(),
        dataset: "longmemeval_s_cleaned".to_string(),
        fixture: path.to_string_lossy().replace('\\', "/"),
        fixture_sha256,
        fixture_archive_sha256,
        mode: mode.to_string(),
        embedding_model: embedding_identity.model_name,
        embedding_dimensions: embedding_identity.dimensions,
        fixture_question_count,
        question_count: count,
        requested_limit: limit,
        upstream_question_count: UPSTREAM_LONGMEMEVAL_S_QUESTION_COUNT,
        evaluated_scale_ratio: count as f64 / UPSTREAM_LONGMEMEVAL_S_QUESTION_COUNT as f64,
        corpus_document_count,
        metric_definition:
            "upstream-session-raw:user-turn-documents; recall-any/all; corpus-normalized-ndcg"
                .to_string(),
        recall_any_at_5: mean(|question| question.recall_any_at_5),
        recall_any_at_10: mean(|question| question.recall_any_at_10),
        recall_all_at_5: mean(|question| question.recall_all_at_5),
        recall_all_at_10: mean(|question| question.recall_all_at_10),
        ndcg_at_10: mean(|question| question.ndcg_at_10),
        per_question_type,
        questions,
        total_time_secs: elapsed.as_secs_f64(),
        avg_ms_per_query: (elapsed.as_millis() as f64) / (count as f64),
    })
}

pub async fn run_longmemeval(path: &Path, mode: &str) -> Result<BenchmarkResult> {
    run_longmemeval_with_limit(path, mode, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn upstream_recall_any_is_hit_when_one_evidence_session_is_retrieved() {
        let retrieved = ids(&["noise", "answer-a"]);
        let correct = HashSet::from(["answer-a", "answer-b"]);
        let corpus = ids(&["noise", "answer-a", "answer-b"]);
        let (any, all, _) = evaluate_at_k(&retrieved, &correct, &corpus, 2);
        assert_eq!(any, 1.0);
        assert_eq!(all, 0.0);
    }

    #[test]
    fn upstream_ndcg_uses_full_corpus_ideal() {
        let retrieved = ids(&["answer-a", "noise"]);
        let correct = HashSet::from(["answer-a", "answer-b"]);
        let corpus = ids(&["noise", "answer-a", "answer-b"]);
        let (_, _, ndcg) = evaluate_at_k(&retrieved, &correct, &corpus, 2);
        let expected = 1.0 / (1.0 + 1.0 / 3.0_f64.log2());
        assert!((ndcg - expected).abs() < 1e-12);
    }

    #[test]
    fn fixture_json_hash_normalizes_checkout_line_endings() {
        assert_eq!(
            normalize_json_line_endings(b"{\r\n  \"a\": 1\r\n}\r\n"),
            b"{\n  \"a\": 1\n}\n"
        );
    }

    #[test]
    fn upstream_ndcg_ignores_correct_ids_absent_from_corpus() {
        let retrieved = ids(&["answer-a", "noise"]);
        let correct = HashSet::from(["answer-a", "absent"]);
        let corpus = ids(&["noise", "answer-a", "answer-b"]);
        let (_, _, ndcg) = evaluate_at_k(&retrieved, &correct, &corpus, 2);
        assert_eq!(ndcg, 1.0);
    }
}
