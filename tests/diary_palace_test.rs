use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::diary::{self, Diary};
use mempalace_rs::searcher::Searcher;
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
