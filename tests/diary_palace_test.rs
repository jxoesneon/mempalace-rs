use mempalace_rs::compress::{compress_drawers, CompressOptions};
use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::diary::{self, Diary};
use mempalace_rs::searcher::Searcher;
use mempalace_rs::sync::{prune_orphans, OrphanSyncOptions};
use rusqlite::{params, Connection};
use std::fs;

fn test_config(root: &std::path::Path) -> MempalaceConfig {
    let mut config = MempalaceConfig::new(Some(root.join("config")));
    config.palace_path = root.join("palace").to_string_lossy().to_string();
    config
}

#[tokio::test]
async fn legacy_diary_db_imports_once_and_becomes_searchable() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    fs::create_dir_all(&config.config_dir).unwrap();

    let legacy = Diary::new(config.config_dir.join("diary.db")).unwrap();
    legacy
        .write_entry("legacy-agent", "legacy migration needle preserved verbatim")
        .unwrap();
    drop(legacy);

    assert_eq!(diary::migrate_legacy_diary(&config).unwrap(), 1);
    assert_eq!(
        diary::migrate_legacy_diary(&config).unwrap(),
        0,
        "stable legacy source identities must make migration idempotent"
    );
    assert!(config.config_dir.join("diary.db").exists());
    assert!(config
        .config_dir
        .join("diary_palace_migration.json")
        .exists());

    let entries = diary::read_palace_diary(&config, "legacy-agent", 10, None).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].content,
        "legacy migration needle preserved verbatim"
    );

    let searcher = Searcher::new(config.clone());
    let hits = searcher
        .search_memories(
            "legacy migration needle",
            Some("wing_legacy_agent".to_string()),
            Some("diary".to_string()),
            5,
        )
        .await
        .unwrap();
    assert!(
        hits["results"].as_array().unwrap().iter().any(|hit| {
            hit["wing"] == "wing_legacy_agent"
                && hit["room"] == "diary"
                && hit["text"] == "legacy migration needle preserved verbatim"
        }),
        "migrated legacy diary row is not searchable: {hits}"
    );
}

#[tokio::test]
async fn palace_diary_chunks_oversized_entries_without_losing_verbatim_text() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = test_config(temp.path());
    config.chunk_size = 64;
    fs::create_dir_all(&config.config_dir).unwrap();

    let content = format!("{}needle-marker{}", "x".repeat(80), "y".repeat(80));
    let write = diary::write_palace_diary(
        &config,
        "chunk-agent",
        &content,
        "checkpoint",
        Some("project_wing"),
    )
    .unwrap();
    assert!(write.chunks > 1);

    let entries =
        diary::read_palace_diary(&config, "chunk-agent", 5, Some("project_wing")).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].content, content);

    let searcher = Searcher::new(config.clone());
    let hits = searcher
        .search_memories(
            "needle-marker",
            Some("project_wing".to_string()),
            Some("diary".to_string()),
            5,
        )
        .await
        .unwrap();
    assert!(
        hits["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| { hit["wing"] == "project_wing" && hit["room"] == "diary" }),
        "chunked diary entry is not wing-scoped searchable: {hits}"
    );
}

#[test]
fn palace_diary_rows_stamp_preserved_metadata_and_survive_scoped_orphan_prune() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    fs::create_dir_all(&config.config_dir).unwrap();

    let write = diary::write_palace_diary(
        &config,
        "retention-agent",
        "diary retention sentinel memory",
        "checkpoint",
        Some("diary_retention_wing"),
    )
    .unwrap();
    assert!(!write.memory_ids.is_empty());

    let conn = Connection::open(config.vectors_db_path()).unwrap();
    for id in &write.memory_ids {
        let metadata_json: Option<String> = conn
            .query_row(
                "SELECT metadata_json FROM memories WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        let metadata_json = metadata_json.expect("diary row must stamp metadata_json");
        let metadata: serde_json::Value = serde_json::from_str(&metadata_json).unwrap();
        assert_eq!(metadata["type"], "diary_entry");
        assert_eq!(metadata["hall"], "hall_diary");
        assert_eq!(metadata["agent"], "retention-agent");
        assert!(mempalace_rs::retention::is_preserved_metadata_json(Some(
            &metadata_json
        )));
    }
    drop(conn);

    let report = prune_orphans(
        config.vectors_db_path(),
        None,
        &OrphanSyncOptions {
            wing: Some(write.wing.clone()),
            roots: Vec::new(),
            dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(report.preserved, write.chunks);
    assert_eq!(report.deleted, 0);
    assert!(report.orphans.is_empty());

    let conn = Connection::open(config.vectors_db_path()).unwrap();
    for id in &write.memory_ids {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "diary row {id} was pruned despite preservation");
    }
}

#[test]
fn palace_diary_write_uses_shared_writer_lock() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    fs::create_dir_all(&config.config_dir).unwrap();

    let contention = mempalace_rs::write_routing::try_acquire_write_lock(&config).unwrap();
    let err = diary::write_palace_diary(
        &config,
        "lock-agent",
        "locked diary write must not reach the palace",
        "checkpoint",
        Some("locked_wing"),
    )
    .unwrap_err();
    assert!(
        err.chain().any(|cause| cause
            .downcast_ref::<mempalace_rs::write_routing::WriteLockHeld>()
            .is_some()),
        "diary write did not surface the shared writer-lock error: {err}"
    );

    drop(contention);
    let write = diary::write_palace_diary(
        &config,
        "lock-agent",
        "unlocked diary write reaches the palace",
        "checkpoint",
        Some("locked_wing"),
    )
    .unwrap();
    assert_eq!(write.wing, "locked_wing");
}

#[test]
fn palace_diary_write_honors_configured_embedder_identity() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    fs::create_dir_all(&config.config_dir).unwrap();
    let (_old, recorded) =
        mempalace_rs::embedder::set_palace_embedder_identity(&config, None, false).unwrap();
    assert_eq!(
        recorded,
        mempalace_rs::embedder::EmbedderIdentity::new("minilm", 384)
    );

    let mut mismatched = config.clone();
    mismatched.embedding_model = "openai-compat".into();
    mismatched.embedding_api_url = Some("http://127.0.0.1:9".into());
    mismatched.embedding_api_model = Some("mock-embedding".into());
    mismatched.embedding_dimensions = 768;
    let err = diary::write_palace_diary(
        &mismatched,
        "embedder-agent",
        "must not be written with the wrong vector identity",
        "checkpoint",
        Some("embedder_wing"),
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .to_ascii_lowercase()
            .contains("dimension mismatch"),
        "diary write did not honor palace_meta embedder dimensions: {err}"
    );
    let entries = diary::read_palace_diary(&config, "embedder-agent", 10, None).unwrap();
    assert!(
        entries.is_empty(),
        "mismatched diary write was partially filed"
    );
}

#[test]
fn contended_compress_and_diary_writes_share_writer_lock_domain() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    fs::create_dir_all(&config.config_dir).unwrap();

    let mut vectors =
        mempalace_rs::vector_storage::VectorStorage::open_for_config(&config).unwrap();
    vectors
        .add_memory(
            "Alice wrote a durable local memory note about offline search and retrieval quality.",
            "compress_wing",
            "notes",
            Some("compress-fixture.md"),
            Some(1.0),
        )
        .unwrap();
    vectors.save_index_for_config(&config).unwrap();
    drop(vectors);

    let contention = mempalace_rs::write_routing::try_acquire_write_lock(&config).unwrap();
    let compress_err = compress_drawers(
        &config,
        CompressOptions {
            wing: Some("compress_wing".to_string()),
            dry_run: false,
            config_path: None,
        },
    )
    .unwrap_err();
    assert!(
        compress_err.chain().any(|cause| cause
            .downcast_ref::<mempalace_rs::write_routing::WriteLockHeld>()
            .is_some()),
        "compression did not surface the shared writer-lock error: {compress_err}"
    );
    let diary_err = diary::write_palace_diary(
        &config,
        "lock-agent",
        "concurrent checkpoint bytes must wait for compression",
        "checkpoint",
        Some("compress_wing"),
    )
    .unwrap_err();
    assert!(
        diary_err.chain().any(|cause| cause
            .downcast_ref::<mempalace_rs::write_routing::WriteLockHeld>()
            .is_some()),
        "diary write did not surface the shared writer-lock error: {diary_err}"
    );
    drop(contention);

    let report = compress_drawers(
        &config,
        CompressOptions {
            wing: Some("compress_wing".to_string()),
            dry_run: false,
            config_path: None,
        },
    )
    .unwrap();
    assert_eq!(report.compressed, 1);
    diary::write_palace_diary(
        &config,
        "lock-agent",
        "checkpoint bytes written after compression lock release",
        "checkpoint",
        Some("compress_wing"),
    )
    .unwrap();
}
