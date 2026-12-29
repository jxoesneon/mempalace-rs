use mempalace_rs::compress::{compress_drawers, revisions_path, CompressOptions};
use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::vector_storage::VectorStorage;

fn fixture_config(root: &tempfile::TempDir) -> (MempalaceConfig, std::path::PathBuf) {
    let config_dir = root.path().join("config");
    let palace_dir = root.path().join("palace");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&palace_dir).unwrap();
    let mut config = MempalaceConfig::new(Some(config_dir));
    config.palace_path = palace_dir.to_string_lossy().to_string();
    (config, palace_dir)
}

#[test]
fn compress_rewrites_drawer_journals_revision_and_dry_run_preserves_bytes() {
    let root = tempfile::tempdir().unwrap();
    let (config, palace_dir) = fixture_config(&root);
    std::fs::write(
        palace_dir.join("entities.json"),
        r#"{"entities":{"Alice":"ZZX"},"skip_names":[]}"#,
    )
    .unwrap();

    let db_path = config.config_dir.join("vectors.db");
    let index_path = config.config_dir.join("vectors.usearch");
    let mut storage = VectorStorage::new(&db_path, &index_path).unwrap();
    let original = "Alice met Bob in the technical room. They wrote notes about local memory storage and offline search quality. The notes mention indexing, retrieval, and durable transcripts.";
    let untouched = "Carol keeps a separate note in another wing that must remain verbatim.";
    let id = storage
        .add_memory(
            original,
            "technical",
            "notes",
            Some("fixture.md"),
            Some(1.0),
        )
        .unwrap();
    let other_id = storage
        .add_memory(untouched, "other", "notes", Some("other.md"), Some(1.0))
        .unwrap();
    storage.save_index(&index_path).unwrap();
    drop(storage);

    let entity_config = palace_dir.join("entities.json");
    let dry = compress_drawers(
        &config,
        CompressOptions {
            wing: Some("technical".to_string()),
            dry_run: true,
            config_path: Some(entity_config.clone()),
        },
    )
    .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.compressed, 0);

    let storage = VectorStorage::new(&db_path, &index_path).unwrap();
    assert_eq!(storage.get_memory_by_id(id).unwrap().text_content, original);
    assert!(!revisions_path(&config).exists());
    drop(storage);

    let report = compress_drawers(
        &config,
        CompressOptions {
            wing: Some("technical".to_string()),
            dry_run: false,
            config_path: Some(entity_config),
        },
    )
    .unwrap();
    assert_eq!(report.compressed, 1);
    assert!(report.compressed_chars > 0);

    let storage = VectorStorage::new(&db_path, &index_path).unwrap();
    let compressed = storage.get_memory_by_id(id).unwrap().text_content;
    assert_ne!(compressed, original);
    assert!(
        compressed.starts_with("V:3.2") || compressed.starts_with("RAW|FBF|"),
        "drawer was not rewritten to AAAK compressed form: {}",
        compressed
    );
    assert!(
        compressed.contains("ZZX"),
        "entity config code missing from compressed drawer: {}",
        compressed
    );
    assert_eq!(
        storage.get_memory_by_id(other_id).unwrap().text_content,
        untouched,
        "wing filter rewrote a drawer outside the selected wing"
    );
    drop(storage);

    let revision_text = std::fs::read_to_string(revisions_path(&config)).unwrap();
    let lines: Vec<&str> = revision_text.lines().collect();
    assert_eq!(lines.len(), 1);
    let revision: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(revision["drawer_id"].as_str().unwrap(), id.to_string());
    assert_eq!(revision["content"].as_str().unwrap(), original);
    assert_eq!(
        revision["metadata"]["revision_reason"].as_str().unwrap(),
        "compress"
    );
    assert!(revision["revision_id"].as_str().unwrap().len() >= 16);
}
