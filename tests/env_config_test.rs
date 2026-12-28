use mempalace_rs::config::{resolve_config_dir, MempalaceConfig};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct EnvGuard {
    names: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn capture(names: &[&'static str]) -> Self {
        Self {
            names: names
                .iter()
                .map(|name| (*name, std::env::var(name).ok()))
                .collect(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.names {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

const ENV_NAMES: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "XDG_CONFIG_HOME",
    "MEMPALACE_CONFIG_DIR",
    "MEMPALACE_PALACE_PATH",
    "MEMPALACE_PALACE",
    "MEMPAL_PALACE_PATH",
    "MEMPALACE_COLLECTION_NAME",
    "MEMPALACE_EMBEDDER_MODEL",
    "MEMPALACE_EMBEDDING_MODEL",
    "MEMPALACE_EMBEDDER_BASE_URL",
    "MEMPALACE_EMBEDDING_API_URL",
    "MEMPALACE_EMBEDDER_API_KEY",
    "MEMPALACE_EMBEDDING_API_KEY",
    "MEMPALACE_EMBEDDER_API_KEY_FILE",
    "MEMPALACE_EMBEDDING_API_KEY_FILE",
    "MEMPALACE_EMBEDDER_API_MODEL",
    "MEMPALACE_EMBEDDING_API_MODEL",
    "MEMPALACE_EMBEDDING_DEVICE",
    "MEMPALACE_EMBEDDING_THREADS",
    "MEMPALACE_EMBEDDER_BATCH_SIZE",
    "MEMPALACE_EMBEDDER_TIMEOUT_SECONDS",
    "MEMPALACE_EMBEDDING_DIMENSIONS",
    "MEMPALACE_SEARCH_RESULTS",
    "MEMPALACE_HYBRID_VECTOR_WEIGHT",
    "MEMPALACE_HYBRID_BM25_WEIGHT",
    "MEMPALACE_HYBRID_FUSION",
    "MEMPALACE_CHUNK_SIZE",
    "MEMPALACE_CHUNK_OVERLAP",
    "MEMPALACE_MIN_CHUNK_SIZE",
    "MEMPALACE_MAX_CHUNKS_PER_FILE",
    "MEMPALACE_MINE_TIMEOUT_HOURS",
    "MEMPALACE_MINE_ALLOWED_ROOTS",
    "MEMPALACE_DIARY_PATH",
    "MEMPALACE_WING",
    "MEMPALACE_ENTITY_LANGUAGES",
    "MEMPALACE_HOOKS_AUTO_SAVE",
    "MEMPALACE_MAX_BACKUPS",
];

fn clear_env() {
    for name in ENV_NAMES {
        std::env::remove_var(name);
    }
}

#[test]
fn xdg_precedence_matches_upstream_legacy_install_rule() {
    let _lock = env_lock().lock().unwrap();
    let _guard = EnvGuard::capture(ENV_NAMES);
    clear_env();

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let xdg = temp.path().join("xdg");
    std::fs::create_dir_all(home.join(".mempalace")).unwrap();
    std::fs::write(home.join(".mempalace").join("config.json"), "{}").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("USERPROFILE", &home);
    std::env::set_var("XDG_CONFIG_HOME", &xdg);

    assert_eq!(resolve_config_dir(), home.join(".mempalace"));

    std::fs::remove_file(home.join(".mempalace").join("config.json")).unwrap();
    assert_eq!(resolve_config_dir(), xdg.join("mempalace"));

    let explicit = temp.path().join("explicit");
    std::env::set_var("MEMPALACE_CONFIG_DIR", &explicit);
    assert_eq!(resolve_config_dir(), explicit);
}

#[test]
fn config_env_overrides_cover_embedding_search_mining_and_diary_defaults() {
    let _lock = env_lock().lock().unwrap();
    let _guard = EnvGuard::capture(ENV_NAMES);
    clear_env();

    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    let palace = temp.path().join("palace");
    std::fs::create_dir_all(&palace).unwrap();

    std::env::set_var("MEMPALACE_PALACE_PATH", &palace);
    std::env::set_var("MEMPALACE_COLLECTION_NAME", "env_collection");
    std::env::set_var("MEMPALACE_EMBEDDER_MODEL", "openai-compat");
    std::env::set_var("MEMPALACE_EMBEDDER_BASE_URL", "http://127.0.0.1:1234");
    std::env::set_var("MEMPALACE_EMBEDDER_API_KEY", "test-key");
    std::env::set_var("MEMPALACE_EMBEDDER_API_MODEL", "local-embedding");
    std::env::set_var("MEMPALACE_EMBEDDING_DEVICE", "cpu");
    std::env::set_var("MEMPALACE_EMBEDDING_THREADS", "3");
    std::env::set_var("MEMPALACE_EMBEDDER_BATCH_SIZE", "7");
    std::env::set_var("MEMPALACE_EMBEDDER_TIMEOUT_SECONDS", "9");
    std::env::set_var("MEMPALACE_EMBEDDING_DIMENSIONS", "384");
    std::env::set_var("MEMPALACE_SEARCH_RESULTS", "11");
    std::env::set_var("MEMPALACE_HYBRID_VECTOR_WEIGHT", "0.7");
    std::env::set_var("MEMPALACE_HYBRID_BM25_WEIGHT", "0.3");
    std::env::set_var("MEMPALACE_HYBRID_FUSION", "weighted");
    std::env::set_var("MEMPALACE_CHUNK_SIZE", "900");
    std::env::set_var("MEMPALACE_CHUNK_OVERLAP", "90");
    std::env::set_var("MEMPALACE_MIN_CHUNK_SIZE", "45");
    std::env::set_var("MEMPALACE_MAX_CHUNKS_PER_FILE", "77");
    std::env::set_var("MEMPALACE_MINE_TIMEOUT_HOURS", "4");
    std::env::set_var("MEMPALACE_MINE_ALLOWED_ROOTS", "/tmp/a,/tmp/b");
    std::env::set_var("MEMPALACE_DIARY_PATH", "~/custom-diary.db");
    std::env::set_var("MEMPALACE_WING", "envwing");
    std::env::set_var("MEMPALACE_ENTITY_LANGUAGES", "en,es");
    std::env::set_var("MEMPALACE_HOOKS_AUTO_SAVE", "false");
    std::env::set_var("MEMPALACE_MAX_BACKUPS", "6");

    let config = MempalaceConfig::new(Some(config_dir));
    assert_eq!(PathBuf::from(&config.palace_path), palace);
    assert_eq!(config.collection_name, "env_collection");
    assert_eq!(config.embedding_model, "openai-compat");
    assert_eq!(
        config.embedding_api_url.as_deref(),
        Some("http://127.0.0.1:1234")
    );
    assert_eq!(config.embedding_api_key.as_deref(), Some("test-key"));
    assert_eq!(
        config.embedding_api_model.as_deref(),
        Some("local-embedding")
    );
    assert_eq!(config.embedding_device, "cpu");
    assert_eq!(config.embedding_threads, 3);
    assert_eq!(config.embedding_batch_size, 7);
    assert_eq!(config.embedding_timeout_seconds, 9);
    assert_eq!(config.embedding_dimensions, 384);
    assert_eq!(config.search_results, 11);
    assert!((config.hybrid_vector_weight - 0.7).abs() < f32::EPSILON);
    assert!((config.hybrid_bm25_weight - 0.3).abs() < f32::EPSILON);
    assert_eq!(config.hybrid_fusion, "weighted");
    assert_eq!(config.chunk_size, 900);
    assert_eq!(config.chunk_overlap, 90);
    assert_eq!(config.min_chunk_size, 45);
    assert_eq!(config.max_chunks_per_file, 77);
    assert_eq!(config.mine_timeout_hours, 4);
    assert_eq!(config.mine_allowed_roots, vec!["/tmp/a", "/tmp/b"]);
    assert!(config.diary_path.ends_with("custom-diary.db"));
    assert_eq!(config.default_wing, "envwing");
    assert_eq!(config.entity_languages, vec!["en", "es"]);
    assert!(!config.hooks_auto_save);
    assert_eq!(config.max_backups, 6);

    let settings = config.openai_compat_settings().unwrap();
    assert_eq!(settings.base_url, "http://127.0.0.1:1234");
    assert_eq!(settings.model, "local-embedding");
}

#[test]
fn file_config_embedding_values_and_aliases_resolve_without_network() {
    let _lock = env_lock().lock().unwrap();
    let _guard = EnvGuard::capture(ENV_NAMES);
    clear_env();

    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.json"),
        r#"{
            "embedding_model": "openai-compat",
            "embedding_api_url": "http://localhost:11434/v1",
            "embedding_api_model": "qwen3-embedding",
            "embedding_batch_size": 5,
            "embedding_timeout_seconds": 3
        }"#,
    )
    .unwrap();

    let config = MempalaceConfig::new(Some(config_dir));
    assert!(config.uses_openai_compat_embedder());
    let settings = config.openai_compat_settings().unwrap();
    assert_eq!(settings.base_url, "http://localhost:11434/v1");
    assert_eq!(settings.model, "qwen3-embedding");
    assert_eq!(settings.batch_size, 5);
    assert_eq!(settings.timeout_seconds, 3);
}

#[test]
fn embedding_api_key_file_override_stays_local_and_trims_secret() {
    let _lock = env_lock().lock().unwrap();
    let _guard = EnvGuard::capture(ENV_NAMES);
    clear_env();

    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    let key_file = temp.path().join("embedding-key");
    std::fs::write(&key_file, "  file-key\n").unwrap();
    std::env::set_var("MEMPALACE_EMBEDDER_MODEL", "openai-compat");
    std::env::set_var("MEMPALACE_EMBEDDER_BASE_URL", "http://127.0.0.1:1234");
    std::env::set_var("MEMPALACE_EMBEDDER_API_MODEL", "local-embedding");
    std::env::set_var("MEMPALACE_EMBEDDING_API_KEY_FILE", &key_file);

    let config = MempalaceConfig::new(Some(config_dir));
    assert_eq!(config.embedding_api_key.as_deref(), Some("file-key"));
}
