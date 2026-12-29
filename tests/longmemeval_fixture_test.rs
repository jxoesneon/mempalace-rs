use mempalace_rs::benchmark::run_longmemeval;
use std::path::{Path, PathBuf};

fn fixture_path() -> PathBuf {
    PathBuf::from("benchmarks/fixtures/longmemeval_s_smoke.json")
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
    assert_eq!(
        first.fixture_sha256,
        "3a3cd2d3c45100e665c65ba7b5e73952ef2691b10b68004eb8b11e31457421b1"
    );
    assert_eq!(first.questions.len(), 5);
    assert!((0.0..=1.0).contains(&first.recall_at_5));
    assert!(first.recall_at_10 >= first.recall_at_5);
    assert!((0.0..=1.0).contains(&first.ndcg_at_10));

    let first_json = serde_json::to_string_pretty(&first).expect("serialize first result");
    let encoded: serde_json::Value = serde_json::from_str(&first_json).expect("valid JSON result");
    assert_eq!(encoded["benchmark"], "longmemeval");
    assert_eq!(encoded["mode"], "raw");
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
