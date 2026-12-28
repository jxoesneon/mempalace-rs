use chrono::{Local, TimeZone};
use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::searcher::lexical_search::{HybridFusion, SearchOptions, SearchStrategy};
use mempalace_rs::searcher::Searcher;
use mempalace_rs::vector_storage::VectorStorage;
use rusqlite::{params, Connection};
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

const TOKEN: &str = "ERR_X99Z4";

fn test_config(root: &Path) -> (MempalaceConfig, std::path::PathBuf) {
    let cfg_dir = root.join("cfg");
    let palace_dir = root.join("palace");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&palace_dir).unwrap();
    (
        MempalaceConfig::new(Some(cfg_dir))
            .with_palace_path(palace_dir.to_string_lossy().into_owned()),
        palace_dir,
    )
}

fn iso_local(epoch: i64) -> String {
    Local
        .timestamp_opt(epoch, 0)
        .single()
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string()
}

fn insert_memory(
    conn: &Connection,
    text: &str,
    wing: &str,
    room: &str,
    source_file: &str,
    valid_from: i64,
) -> i64 {
    conn.execute(
        "INSERT INTO memories (text_content, wing, room, source_file, valid_from, last_accessed, access_count, importance_score)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, 0, 5.0)",
        params![text, wing, room, source_file, valid_from],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[test]
fn test_fts5_sync_backfill_and_lexical_cli_with_impossible_embedder_cache() {
    let root = tempdir().unwrap();
    let (config, palace_dir) = test_config(root.path());
    let conn = Connection::open(config.vectors_db_path()).unwrap();
    VectorStorage::ensure_schema(&conn).unwrap();

    // Insert/update/delete synchronization is exercised before the fixture row.
    let sync_id = insert_memory(
        &conn,
        "transient lexical synchronization probe",
        "ops",
        "sync",
        "/fixtures/sync.txt",
        1_700_000_000,
    );
    let synced: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'transient'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(synced, 1);
    conn.execute(
        "UPDATE memories SET text_content = 'replacement synchronization probe' WHERE id = ?1",
        params![sync_id],
    )
    .unwrap();
    let stale: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'transient'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let replacement: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'replacement'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!((stale, replacement), (0, 1));
    conn.execute("DELETE FROM memories WHERE id = ?1", params![sync_id])
        .unwrap();
    let deleted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'replacement'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(deleted, 0);

    let long_prose = format!(
        "Incident response narrative with substantial surrounding prose. The runbook discusses queues, caches, deployment rollback, paging, and postmortem detail before preserving the exact diagnostic token {TOKEN} inside this long paragraph for deterministic retrieval."
    );
    let token_id = insert_memory(
        &conn,
        &long_prose,
        "engineering",
        "incidents",
        "/fixtures/err_token.txt",
        1_704_067_200, // 2024-01-01T00:00:00Z
    );
    insert_memory(
        &conn,
        "Distributed cache failover notes with no diagnostic token.",
        "engineering",
        "incidents",
        "/fixtures/cache.txt",
        1_735_689_600, // 2025-01-01T00:00:00Z
    );

    // Deleting an FTS row and re-applying the schema proves idempotent backfill.
    conn.execute(
        "DELETE FROM memories_fts WHERE rowid = ?1",
        params![token_id],
    )
    .unwrap();
    VectorStorage::ensure_schema(&conn).unwrap();
    let backfilled: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories_fts WHERE rowid = ?1 AND memory_id = ?1",
            params![token_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(backfilled, 1);
    drop(conn);

    // A lexical CLI search must never construct fastembed. MEMPALACE_MODELS_DIR
    // points at an existing regular file, so embedder construction would fail:
    // success here is the zero-embedder acceptance proof.
    let impossible_cache_file = root.path().join("models-not-a-directory");
    std::fs::write(&impossible_cache_file, b"not a cache directory").unwrap();
    let fake_home = root.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_mempalace-rs"))
        .arg("--palace")
        .arg(&palace_dir)
        .arg("search")
        .arg(TOKEN)
        .arg("--strategy")
        .arg("lexical")
        .arg("--results")
        .arg("5")
        .env("HOME", &fake_home)
        .env("USERPROFILE", &fake_home)
        .env("MEMPALACE_MODELS_DIR", &impossible_cache_file)
        .env_remove("MEMPALACE_TEST_MODE")
        .env_remove("MEMPALACE_CONFIG_DIR")
        .env_remove("MEMPALACE_PALACE_PATH")
        .env_remove("MEMPAL_PALACE_PATH")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "lexical CLI failed; stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(TOKEN), "stdout missing token: {stdout}");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("fastembed"),
        "lexical search touched fastembed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn test_union_filters_and_max_distance_acceptance() {
    let root = tempdir().unwrap();
    let (config, _palace_dir) = test_config(root.path());
    let searcher = Searcher::new(config.clone());

    let token_text = format!(
        "Long operational prose about deploys, queues, rollback, dashboards, pagination, caching, and incident review. The exact sentinel {TOKEN} is embedded deep inside this otherwise ordinary incident memory."
    );
    let token_id = searcher
        .add_memory(
            &token_text,
            "engineering",
            "incidents",
            Some("/fixtures/err_token.txt"),
            None,
        )
        .unwrap();
    let cache_id = searcher
        .add_memory(
            "Distributed cache failover playbook with shard evacuation and warmup steps.",
            "engineering",
            "incidents",
            Some("/fixtures/cache.txt"),
            None,
        )
        .unwrap();
    let billing_id = searcher
        .add_memory(
            "Billing reconciliation procedure for invoices, taxes, ledgers, and audits.",
            "finance",
            "billing",
            Some("/fixtures/billing.txt"),
            None,
        )
        .unwrap();

    let conn = Connection::open(config.vectors_db_path()).unwrap();
    conn.execute(
        "UPDATE memories SET valid_from = ?2 WHERE id = ?1",
        params![token_id, 1_704_067_200],
    )
    .unwrap();
    conn.execute(
        "UPDATE memories SET valid_from = ?2 WHERE id = ?1",
        params![cache_id, 1_735_689_600],
    )
    .unwrap();
    conn.execute(
        "UPDATE memories SET valid_from = ?2 WHERE id = ?1",
        params![billing_id, 1_767_225_600],
    )
    .unwrap();
    drop(conn);

    let query = format!("{TOKEN} distributed cache failover");
    let union_options = SearchOptions {
        strategy: SearchStrategy::Union,
        fusion: HybridFusion::WeightedLinear,
        ..SearchOptions::default()
    };
    let union = searcher
        .search_memories_with_options(&query, None, None, 5, union_options)
        .await
        .unwrap();
    let union_hits = union["results"].as_array().unwrap();
    assert!(
        union_hits
            .iter()
            .any(|hit| hit["text"].as_str().unwrap().contains(TOKEN)),
        "union missing lexical token hit: {union}"
    );
    assert!(
        union_hits
            .iter()
            .any(|hit| !hit["text"].as_str().unwrap().contains(TOKEN)),
        "union missing merged vector hits: {union}"
    );
    let token_hit = union_hits
        .iter()
        .find(|hit| hit["text"].as_str().unwrap().contains(TOKEN))
        .unwrap();
    assert!(token_hit["bm25_score"].is_number());
    assert!(
        union_hits.iter().any(|hit| hit["distance"].is_number()),
        "union has no vector-distance-bearing hit: {union}"
    );

    let rrf_options = SearchOptions {
        strategy: SearchStrategy::Union,
        fusion: HybridFusion::Rrf,
        ..SearchOptions::default()
    };
    let rrf = searcher
        .search_memories_with_options(&query, None, None, 5, rrf_options)
        .await
        .unwrap();
    assert!(rrf["results"]
        .as_array()
        .unwrap()
        .iter()
        .any(|hit| hit["text"].as_str().unwrap().contains(TOKEN)));

    // `since` is inclusive at the exact instant; `before` is exclusive.
    let exact_start = iso_local(1_704_067_200);
    let inclusive = searcher
        .search_memories_with_options(
            TOKEN,
            None,
            None,
            5,
            SearchOptions {
                strategy: SearchStrategy::Lexical,
                since: Some(exact_start.clone()),
                ..SearchOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(inclusive["results"]
        .as_array()
        .unwrap()
        .iter()
        .any(|hit| hit["text"].as_str().unwrap().contains(TOKEN)));

    let exclusive = searcher
        .search_memories_with_options(
            TOKEN,
            None,
            None,
            5,
            SearchOptions {
                strategy: SearchStrategy::Lexical,
                before: Some(exact_start),
                ..SearchOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(exclusive["results"].as_array().unwrap().is_empty());

    // Exact stored source-file filtering.
    let exact_source = searcher
        .search_memories_with_options(
            TOKEN,
            None,
            None,
            5,
            SearchOptions {
                strategy: SearchStrategy::Lexical,
                source_file: Some("/fixtures/err_token.txt".to_string()),
                ..SearchOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(exact_source["results"].as_array().unwrap().len(), 1);
    let wrong_source = searcher
        .search_memories_with_options(
            TOKEN,
            None,
            None,
            5,
            SearchOptions {
                strategy: SearchStrategy::Lexical,
                source_file: Some("err_token.txt".to_string()),
                ..SearchOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(wrong_source["results"].as_array().unwrap().is_empty());

    // Determine actual positive vector distances, then verify a tighter cosine
    // cutoff filters every hit while the permissive cutoff returns hits.
    let vector = searcher
        .search_memories_with_options(&query, None, None, 5, SearchOptions::default())
        .await
        .unwrap();
    let distances: Vec<f64> = vector["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|hit| hit["distance"].as_f64())
        .collect();
    assert!(!distances.is_empty(), "vector search returned no hits");
    let min_distance = distances.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        min_distance > 0.0,
        "test query unexpectedly produced a zero-distance hit"
    );
    let tight = searcher
        .search_memories_with_options(
            &query,
            None,
            None,
            5,
            SearchOptions {
                max_distance: Some((min_distance / 2.0) as f32),
                ..SearchOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(
        tight["results"].as_array().unwrap().is_empty(),
        "tight max_distance did not filter hits: {tight}"
    );
    let permissive = searcher
        .search_memories_with_options(
            &query,
            None,
            None,
            5,
            SearchOptions {
                max_distance: Some(2.0),
                ..SearchOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(!permissive["results"].as_array().unwrap().is_empty());
}
