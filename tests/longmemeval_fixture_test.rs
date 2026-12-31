use flate2::read::GzDecoder;
use mempalace_rs::benchmark::run_longmemeval;
use sha2::Digest;
use std::io::Read;
use std::path::{Path, PathBuf};

fn fixture_path() -> PathBuf {
    PathBuf::from("benchmarks/fixtures/longmemeval_s_smoke.json")
}

#[test]
fn longmemeval_dev50_archive_matches_upstream_split_and_hashes() {
    let archive_path = PathBuf::from("benchmarks/fixtures/longmemeval_s_dev50.json.gz");
    let archive = std::fs::read(&archive_path).expect("read dev50 archive");
    assert_eq!(
        hex::encode(sha2::Sha256::digest(&archive)),
        "3fc303c1748b6a2770420bbbfe52c9be283a32c8b37819fbcac04992ed95560b"
    );

    let mut raw = Vec::new();
    GzDecoder::new(archive.as_slice())
        .read_to_end(&mut raw)
        .expect("decompress dev50 archive");
    assert_eq!(
        hex::encode(sha2::Sha256::digest(&raw)),
        "1a3fe073301d541ca23ef76f7cd6791f03e44c0d10247ffa055a0daffdcc9bba"
    );

    let items: Vec<serde_json::Value> = serde_json::from_slice(&raw).expect("parse dev50 fixture");
    assert_eq!(items.len(), 50);
    assert_eq!(
        items
            .iter()
            .map(|item| item["haystack_sessions"].as_array().unwrap().len())
            .sum::<usize>(),
        2381
    );
    let mut type_counts = std::collections::BTreeMap::new();
    for item in &items {
        *type_counts
            .entry(item["question_type"].as_str().unwrap().to_string())
            .or_insert(0usize) += 1;
    }
    assert_eq!(type_counts["multi-session"], 18);
    assert_eq!(type_counts["knowledge-update"], 9);
    assert_eq!(type_counts["temporal-reasoning"], 9);
    assert_eq!(type_counts["single-session-user"], 7);
    assert_eq!(type_counts["single-session-preference"], 5);
    assert_eq!(type_counts["single-session-assistant"], 2);
}

#[tokio::test]
async fn longmemeval_fixture_emits_deterministic_json() {
    std::env::set_var("MEMPALACE_EMBEDDER_MODEL", "AllMiniLML6V2");
    std::env::set_var("MEMPALACE_EMBEDDING_DIMENSIONS", "384");

    let fixture = fixture_path();
    let first = run_longmemeval(&fixture, "raw")
        .await
        .expect("LongMemEval fixture benchmark should run");

    assert_eq!(first.benchmark, "longmemeval");
    assert_eq!(first.dataset, "longmemeval_s_cleaned");
    assert_eq!(first.question_count, 5);
    assert_eq!(first.fixture_question_count, 5);
    assert_eq!(first.upstream_question_count, 500);
    assert_eq!(first.evaluated_scale_ratio, 0.01);
    assert_eq!(
        first.fixture_sha256,
        "3a3cd2d3c45100e665c65ba7b5e73952ef2691b10b68004eb8b11e31457421b1"
    );
    assert_eq!(first.questions.len(), 5);
    assert!((0.0..=1.0).contains(&first.recall_any_at_5));
    assert!((0.0..=1.0).contains(&first.recall_all_at_5));
    assert!(first.recall_any_at_10 >= first.recall_any_at_5);
    assert!(first.recall_all_at_10 >= first.recall_all_at_5);
    assert!((0.0..=1.0).contains(&first.ndcg_at_10));
    assert!(!first.per_question_type.is_empty());

    let first_json = serde_json::to_string_pretty(&first).expect("serialize first result");
    let encoded: serde_json::Value = serde_json::from_str(&first_json).expect("valid JSON result");
    assert_eq!(encoded["benchmark"], "longmemeval");
    assert_eq!(encoded["mode"], "raw");
    assert_eq!(encoded["embedding_model"], "minilm");
    assert_eq!(encoded["embedding_dimensions"], 384);
    assert_eq!(
        encoded["metric_definition"],
        "upstream-session-raw:user-turn-documents; recall-any/all; corpus-normalized-ndcg"
    );
    assert!(encoded.get("total_time_secs").is_none());
    assert!(encoded.get("avg_ms_per_query").is_none());

    let output_path = std::env::var("MEMPALACE_LONGMEMEVAL_OUTPUT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("longmemeval-fixture-results.json")
        });
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent).expect("create benchmark output directory");
    }
    std::fs::write(&output_path, format!("{first_json}\n")).expect("write benchmark JSON");
    println!("{first_json}");

    if std::env::var("MEMPALACE_LONGMEMEVAL_TWICE").is_ok() {
        let second = run_longmemeval(&fixture, "raw")
            .await
            .expect("second LongMemEval fixture benchmark should run");
        let second_json = serde_json::to_string_pretty(&second).expect("serialize second result");
        assert_eq!(
            first_json, second_json,
            "fixture JSON must be deterministic across repeated runs"
        );
    }
}
