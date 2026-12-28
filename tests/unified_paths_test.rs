use mempalace_rs::config::{default_config_dir, expand_tilde, MempalaceConfig};
use mempalace_rs::diary::{
    get_diary_path_for_config, read_diary, read_diary_for_config, write_diary,
    write_diary_for_config,
};
use mempalace_rs::knowledge_graph::KnowledgeGraph;
use mempalace_rs::searcher::Searcher;
use mempalace_rs::storage::Storage;
use mempalace_rs::vector_storage::{VectorStorage, DEFAULT_EMBEDDER_MODEL, VECTOR_DIMS};
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

const TRACKED_VARS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "MEMPALACE_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "MEMPALACE_PALACE_PATH",
    "MEMPAL_PALACE_PATH",
    "MEMPALACE_MODELS_DIR",
];

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
    _lock: MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn lock_isolated(fake_home: &std::path::Path) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = TRACKED_VARS
            .iter()
            .map(|&k| (k, std::env::var(k).ok()))
            .collect();

        // Preserve existing real home fastembed cache location if not explicitly set,
        // so tests never try to download models over the network when HOME is overridden.
        if std::env::var("MEMPALACE_MODELS_DIR").is_err() {
            if let Ok(real_home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
                let shared_cache = PathBuf::from(real_home).join(".fastembed_cache");
                if shared_cache.exists() {
                    std::env::set_var("MEMPALACE_MODELS_DIR", shared_cache);
                }
            }
        }

        std::env::set_var("HOME", fake_home);
        std::env::set_var("USERPROFILE", fake_home);
        std::env::remove_var("MEMPALACE_CONFIG_DIR");
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var("MEMPALACE_PALACE_PATH");
        std::env::remove_var("MEMPAL_PALACE_PATH");

        Self { saved, _lock: lock }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, val) in &self.saved {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn test_expand_tilde_variants() {
    let fake_home = tempdir().unwrap();
    let _guard = EnvGuard::lock_isolated(fake_home.path());

    assert_eq!(
        PathBuf::from(expand_tilde("~")),
        fake_home.path().to_path_buf()
    );
    assert_eq!(
        PathBuf::from(expand_tilde("~/palaces/work")),
        fake_home.path().join("palaces").join("work")
    );
    assert_eq!(
        PathBuf::from(expand_tilde(r"~\palaces\home")),
        fake_home.path().join("palaces").join("home")
    );
    assert_eq!(expand_tilde("/abs/path"), "/abs/path");
    assert_eq!(expand_tilde("relative/path"), "relative/path");
}

#[test]
fn test_default_config_dir_env_and_xdg_precedence() {
    let root = tempdir().unwrap();
    let fake_home = root.path().join("home");
    let xdg_home = root.path().join("xdg");
    let explicit_cfg = root.path().join("explicit_cfg");
    fs::create_dir_all(&fake_home).unwrap();
    let _guard = EnvGuard::lock_isolated(&fake_home);

    // 1. Default without env vars or a real legacy install -> ~/.config/mempalace.
    assert_eq!(
        default_config_dir(),
        fake_home.join(".config").join("mempalace")
    );

    // 2. Absolute XDG_CONFIG_HOME is used when no real legacy install exists.
    std::env::set_var("XDG_CONFIG_HOME", &xdg_home);
    assert_eq!(default_config_dir(), xdg_home.join("mempalace"));

    // 3. A bare legacy directory is not enough to hijack the XDG location.
    let legacy_dir = fake_home.join(".mempalace");
    fs::create_dir_all(&legacy_dir).unwrap();
    assert_eq!(default_config_dir(), xdg_home.join("mempalace"));

    // 4. Even an existing XDG directory loses once ~/.mempalace holds a real install.
    let xdg_mempalace = xdg_home.join("mempalace");
    fs::create_dir_all(&xdg_mempalace).unwrap();
    assert_eq!(default_config_dir(), xdg_mempalace);
    fs::write(legacy_dir.join("config.json"), "{}").unwrap();
    assert_eq!(default_config_dir(), legacy_dir);

    // 5. MEMPALACE_CONFIG_DIR always wins (including ~ expansion)
    std::env::set_var("MEMPALACE_CONFIG_DIR", &explicit_cfg);
    assert_eq!(default_config_dir(), explicit_cfg);
    std::env::set_var("MEMPALACE_CONFIG_DIR", "~/custom_cfg");
    assert_eq!(default_config_dir(), fake_home.join("custom_cfg"));
}

#[test]
fn test_palace_directory_paths_unified() {
    let root = tempdir().unwrap();
    let fake_home = root.path().join("home");
    let cfg_dir = root.path().join("cfg");
    let palace_dir = root.path().join("my_palace");
    fs::create_dir_all(&fake_home).unwrap();
    let _guard = EnvGuard::lock_isolated(&fake_home);

    let config = MempalaceConfig::new(Some(cfg_dir.clone()))
        .with_palace_path(palace_dir.to_string_lossy().into_owned());

    assert!(!config.is_db_file_palace());
    assert!(!config.uses_default_palace_dir());
    assert_eq!(config.config_dir(), cfg_dir);
    assert_eq!(config.palace_dir(), palace_dir);
    assert_eq!(config.palace_db_path(), palace_dir.join("palace.db"));
    assert_eq!(config.vectors_db_path(), palace_dir.join("vectors.db"));
    assert_eq!(
        config.vectors_index_path(),
        palace_dir.join("vectors.usearch")
    );
    assert_eq!(config.knowledge_db_path(), palace_dir.join("knowledge.db"));
    assert_eq!(config.diary_dir(), palace_dir.join("diary"));
    assert_eq!(config.diary_db_path(), palace_dir.join("diary.db"));
    assert_eq!(config.wal_dir(), palace_dir.join("wal"));
    assert_eq!(config.identity_path(), cfg_dir.join("identity.txt"));
    assert!(!fake_home.join(".mempalace").exists());
}

#[test]
fn test_palace_db_file_sibling_paths_and_non_collision() {
    let root = tempdir().unwrap();
    let fake_home = root.path().join("home");
    let cfg_dir = root.path().join("cfg");
    let shared_dir = root.path().join("palaces");
    fs::create_dir_all(&fake_home).unwrap();
    let _guard = EnvGuard::lock_isolated(&fake_home);

    // palace.db uses the same sibling names as passing its parent directory
    let palace_db = shared_dir.join("palace.db");
    let cfg_palace_db = MempalaceConfig::new(Some(cfg_dir.clone()))
        .with_palace_path(palace_db.to_string_lossy().into_owned());
    assert!(cfg_palace_db.is_db_file_palace());
    assert_eq!(cfg_palace_db.palace_dir(), shared_dir);
    assert_eq!(cfg_palace_db.palace_db_path(), palace_db);
    assert_eq!(
        cfg_palace_db.vectors_db_path(),
        shared_dir.join("vectors.db")
    );
    assert_eq!(
        cfg_palace_db.vectors_index_path(),
        shared_dir.join("vectors.usearch")
    );
    assert_eq!(
        cfg_palace_db.knowledge_db_path(),
        shared_dir.join("knowledge.db")
    );
    assert_eq!(cfg_palace_db.diary_db_path(), shared_dir.join("diary.db"));
    assert_eq!(cfg_palace_db.wal_dir(), shared_dir.join("wal"));

    // Custom .db filenames get deterministic, non-colliding siblings
    let alpha_db = shared_dir.join("alpha.db");
    let beta_db = shared_dir.join("beta.sqlite");
    let cfg_alpha = MempalaceConfig::new(Some(cfg_dir.clone()))
        .with_palace_path(alpha_db.to_string_lossy().into_owned());
    let cfg_beta = MempalaceConfig::new(Some(cfg_dir))
        .with_palace_path(beta_db.to_string_lossy().into_owned());

    assert_eq!(
        cfg_alpha.vectors_db_path(),
        shared_dir.join("alpha.vectors.db")
    );
    assert_eq!(
        cfg_alpha.vectors_index_path(),
        shared_dir.join("alpha.vectors.usearch")
    );
    assert_eq!(
        cfg_alpha.knowledge_db_path(),
        shared_dir.join("alpha.knowledge.db")
    );
    assert_eq!(cfg_alpha.diary_db_path(), shared_dir.join("alpha.diary.db"));
    assert_eq!(cfg_alpha.diary_dir(), shared_dir.join("alpha.diary"));
    assert_eq!(cfg_alpha.wal_dir(), shared_dir.join("alpha.wal"));

    assert_eq!(
        cfg_beta.vectors_db_path(),
        shared_dir.join("beta.vectors.db")
    );
    assert_ne!(cfg_alpha.vectors_db_path(), cfg_beta.vectors_db_path());
    assert_ne!(
        cfg_alpha.vectors_index_path(),
        cfg_beta.vectors_index_path()
    );
}

#[test]
fn test_env_palace_path_preserves_nonexistent_and_db_file() {
    let root = tempdir().unwrap();
    let fake_home = root.path().join("home");
    let cfg_dir = root.path().join("cfg");
    fs::create_dir_all(&fake_home).unwrap();
    let _guard = EnvGuard::lock_isolated(&fake_home);

    std::env::set_var("MEMPALACE_CONFIG_DIR", &cfg_dir);

    // Nonexistent directory must NOT be dropped
    let new_dir = root.path().join("future_palace");
    std::env::set_var("MEMPALACE_PALACE_PATH", &new_dir);
    let cfg = MempalaceConfig::default();
    assert_eq!(cfg.palace_dir(), new_dir);
    assert_eq!(cfg.vectors_db_path(), new_dir.join("vectors.db"));

    // Nonexistent .db file via MEMPAL_PALACE_PATH alias must NOT be dropped
    std::env::remove_var("MEMPALACE_PALACE_PATH");
    let new_db = root.path().join("nested").join("team.db");
    std::env::set_var("MEMPAL_PALACE_PATH", &new_db);
    let cfg_db = MempalaceConfig::default();
    assert_eq!(cfg_db.palace_db_path(), new_db);
    assert_eq!(
        cfg_db.vectors_db_path(),
        root.path().join("nested").join("team.vectors.db")
    );

    // Tilde expansion via MEMPALACE_PALACE_PATH and config.json
    std::env::remove_var("MEMPAL_PALACE_PATH");
    std::env::set_var("MEMPALACE_PALACE_PATH", "~/env_palace");
    let cfg_tilde = MempalaceConfig::default();
    assert_eq!(cfg_tilde.palace_dir(), fake_home.join("env_palace"));

    std::env::remove_var("MEMPALACE_PALACE_PATH");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.json"),
        r#"{"palace_path": "~/json_palace"}"#,
    )
    .unwrap();
    let cfg_json = MempalaceConfig::new(Some(cfg_dir));
    assert_eq!(cfg_json.palace_dir(), fake_home.join("json_palace"));
    assert_eq!(
        cfg_json.vectors_db_path(),
        fake_home.join("json_palace").join("vectors.db")
    );
}

#[test]
fn test_legacy_fallback_only_for_default_palace_dir() {
    let root = tempdir().unwrap();
    let fake_home = root.path().join("home");
    let cfg_dir = root.path().join("cfg");
    let explicit_palace = root.path().join("explicit");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(&cfg_dir).unwrap();
    let _guard = EnvGuard::lock_isolated(&fake_home);

    // Seed legacy files directly in cfg_dir
    fs::write(cfg_dir.join("vectors.db"), b"legacy-vec").unwrap();
    fs::write(cfg_dir.join("knowledge.db"), b"legacy-kg").unwrap();
    fs::write(cfg_dir.join("diary.db"), b"legacy-diary").unwrap();
    fs::create_dir_all(cfg_dir.join("wal")).unwrap();

    // Default palace dir falls back to legacy files inside the same cfg_dir.
    // Note: vectors_index_path stays co-located with legacy vectors.db.
    let default_cfg = MempalaceConfig::new(Some(cfg_dir.clone()));
    assert!(default_cfg.uses_default_palace_dir());
    assert_eq!(default_cfg.vectors_db_path(), cfg_dir.join("vectors.db"));
    assert_eq!(
        default_cfg.vectors_index_path(),
        cfg_dir.join("vectors.usearch")
    );
    assert_eq!(
        default_cfg.knowledge_db_path(),
        cfg_dir.join("knowledge.db")
    );
    assert_eq!(default_cfg.diary_db_path(), cfg_dir.join("diary.db"));
    assert_eq!(default_cfg.wal_dir(), cfg_dir.join("wal"));

    // Explicit palace dir must NEVER fall back to legacy cfg_dir files
    let explicit_cfg = MempalaceConfig::new(Some(cfg_dir.clone()))
        .with_palace_path(explicit_palace.to_string_lossy().into_owned());
    assert_eq!(
        explicit_cfg.vectors_db_path(),
        explicit_palace.join("vectors.db")
    );
    assert_eq!(
        explicit_cfg.vectors_index_path(),
        explicit_palace.join("vectors.usearch")
    );
    assert_eq!(
        explicit_cfg.knowledge_db_path(),
        explicit_palace.join("knowledge.db")
    );
    assert_eq!(
        explicit_cfg.diary_db_path(),
        explicit_palace.join("diary.db")
    );
    assert_eq!(explicit_cfg.wal_dir(), explicit_palace.join("wal"));

    // Once canonical palace_dir/vectors.db exists, canonical wins over legacy
    let canonical_palace = cfg_dir.join("palace");
    fs::create_dir_all(&canonical_palace).unwrap();
    fs::write(canonical_palace.join("vectors.db"), b"canonical-vec").unwrap();
    assert_eq!(
        default_cfg.vectors_db_path(),
        canonical_palace.join("vectors.db")
    );
    assert_eq!(
        default_cfg.vectors_index_path(),
        canonical_palace.join("vectors.usearch")
    );
}

#[test]
fn test_diary_config_isolation_and_env_respect() {
    let root = tempdir().unwrap();
    let fake_home = root.path().join("home");
    let cfg_dir = root.path().join("cfg");
    let palace_dir = root.path().join("isolated_palace");
    fs::create_dir_all(&fake_home).unwrap();
    let _guard = EnvGuard::lock_isolated(&fake_home);

    let config = MempalaceConfig::new(Some(cfg_dir.clone()))
        .with_palace_path(palace_dir.to_string_lossy().into_owned());
    assert_eq!(
        get_diary_path_for_config(&config),
        palace_dir.join("diary.db")
    );

    write_diary_for_config(&config, "alpha", "isolated diary entry").unwrap();
    let entries = read_diary_for_config(&config, "alpha", 5).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].content, "isolated diary entry");
    assert!(palace_dir.join("diary.db").exists());
    assert!(!fake_home.join(".mempalace").exists());

    // Legacy zero-config functions also honor MEMPALACE_CONFIG_DIR / MEMPALACE_PALACE_PATH
    std::env::set_var("MEMPALACE_CONFIG_DIR", &cfg_dir);
    let env_palace = root.path().join("env_diary_palace");
    std::env::set_var("MEMPALACE_PALACE_PATH", &env_palace);
    write_diary("beta", "env diary entry").unwrap();
    let env_entries = read_diary("beta", 5).unwrap();
    assert_eq!(env_entries.len(), 1);
    assert_eq!(env_entries[0].content, "env diary entry");
    assert!(env_palace.join("diary.db").exists());
    assert!(!fake_home.join(".mempalace").exists());
}

#[test]
fn test_vector_storage_save_reopen_and_embedder_meta() {
    let root = tempdir().unwrap();
    let fake_home = root.path().join("home");
    let cfg_dir = root.path().join("cfg");
    let palace_dir = root.path().join("vec_palace");
    fs::create_dir_all(&fake_home).unwrap();
    let _guard = EnvGuard::lock_isolated(&fake_home);

    let config = MempalaceConfig::new(Some(cfg_dir))
        .with_palace_path(palace_dir.to_string_lossy().into_owned());

    // Brand-new directory created automatically on open
    {
        let mut vs = VectorStorage::open_for_config(&config).unwrap();
        assert_eq!(
            vs.embedder_model().unwrap().as_deref(),
            Some(DEFAULT_EMBEDDER_MODEL)
        );
        assert_eq!(vs.embedder_dimensions().unwrap(), Some(VECTOR_DIMS));

        vs.add_memory("unified storage path test", "eng", "storage", None, None)
            .unwrap();
        vs.save_index_for_config(&config).unwrap();
    }

    assert!(palace_dir.join("vectors.db").exists());
    assert!(palace_dir.join("vectors.usearch").exists());
    assert!(!fake_home.join(".mempalace").exists());

    // Reopen and verify search finds persisted memory
    {
        let vs = VectorStorage::open_for_config(&config).unwrap();
        assert_eq!(vs.memory_count().unwrap(), 1);
        let hits = vs.search("unified storage path", 3).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text_content, "unified storage path test");

        // Record incompatible dimensions and ensure reopen rejects it
        vs.set_meta("dimensions", "768").unwrap();
    }

    let mismatch = VectorStorage::open_for_config(&config);
    assert!(mismatch.is_err());
    assert!(mismatch
        .err()
        .unwrap()
        .to_string()
        .contains("dimension mismatch"));
}

#[tokio::test]
async fn test_searcher_storage_and_knowledge_unified_on_db_file() {
    let root = tempdir().unwrap();
    let fake_home = root.path().join("home");
    let cfg_dir = root.path().join("cfg");
    let db_file = root.path().join("workspace").join("team.db");
    fs::create_dir_all(&fake_home).unwrap();
    let _guard = EnvGuard::lock_isolated(&fake_home);

    let config = MempalaceConfig::new(Some(cfg_dir))
        .with_palace_path(db_file.to_string_lossy().into_owned());

    // 1. Relational Storage
    let storage = Storage::open_for_config(&config).unwrap();
    assert!(db_file.exists());

    // 2. KnowledgeGraph
    let kg_path = config.knowledge_db_path();
    let kg = KnowledgeGraph::new(kg_path.to_str().unwrap()).unwrap();
    kg.add_entity("mempalace", "project", None).unwrap();
    assert!(root
        .path()
        .join("workspace")
        .join("team.knowledge.db")
        .exists());

    // 3. Searcher add / get / search / delete
    let searcher = Searcher::new(config.clone());
    let id = searcher
        .add_memory("sibling vector index check", "core", "paths", None, None)
        .unwrap();
    assert!(root
        .path()
        .join("workspace")
        .join("team.vectors.db")
        .exists());
    assert!(root
        .path()
        .join("workspace")
        .join("team.vectors.usearch")
        .exists());

    let rec = searcher.get_memory_by_id(id).unwrap();
    assert_eq!(rec.text_content, "sibling vector index check");

    let json = searcher
        .search_memories("sibling vector index", Some("core".into()), None, 5)
        .await
        .unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 1);

    // 4. Storage repair & prune share the exact same store
    storage.repair(&config).await.unwrap();
    let report = storage
        .prune_memories(&config, 0.99, true, Some("core".into()))
        .await
        .unwrap();
    assert_eq!(report.clusters_found, 0);

    searcher.delete_memory(id).unwrap();
    assert!(searcher.get_memory_by_id(id).is_err());

    // Never wrote to $HOME/.mempalace
    assert!(!fake_home.join(".mempalace").exists());
}
