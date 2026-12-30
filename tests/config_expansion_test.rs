use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::project_config::{
    find_project_config, resolve_for_project, resolve_project_config, PROJECT_CONFIG_PRECEDENCE,
};
use mempalace_rs::write_routing::WriteRoutingPolicy;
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
    "MEMPALACE_VECTOR_BACKEND",
    "MEMPALACE_BACKEND",
    "MEMPALACE_CHUNK_SIZE",
    "MEMPALACE_SEARCH_RESULTS",
    "MEMPALACE_QDRANT_URL",
    "MEMPALACE_QDRANT_LIVE_URL",
    "MEMPALACE_QDRANT_TIMEOUT",
    "MEMPALACE_PGVECTOR_NAMESPACE",
    "MEMPALACE_LLM_ENDPOINT",
    "MEMPALACE_LLM_MODEL",
    "MEMPALACE_ACCEPT_EXTERNAL_LLM",
    "MEMPALACE_CONVO_SPELLCHECK",
    "MEMPALACE_HYBRID_VECTOR_WEIGHT",
    "MEMPALACE_TOPIC_TUNNEL_MIN_COUNT",
    "MEMPALACE_POST_MINE_INTEGRITY_CHECK",
    "MEMPALACE_MCP_IDLE_HOURS",
    "MEMPALACE_EMBEDDINGGEMMA2_DIMENSION",
    "MEMPALACE_EMBEDDINGGEMMA2_MODALITIES",
    "MEMPALACE_HNSW_MAX_LINK_RATIO",
    "MEMPALACE_SEARCH_RERANKER",
    "MEMPALACE_HOOK_WRITE_ROUTING",
    "MEMPALACE_CLI_WRITE_ROUTING",
    "MEMPALACE_WRITE_ROUTING",
    "MEMPALACE_LANG",
    "MEMPAL_LANG",
    "MEMPALACE_ENTITY_LANGUAGES",
    "MEMPALACE_MAX_BACKUPS",
];

fn clear_env() {
    for name in ENV_NAMES {
        std::env::remove_var(name);
    }
}

#[test]
fn env_override_matrix_precedence_is_deterministic() {
    let _lock = env_lock().lock().unwrap();
    let _guard = EnvGuard::capture(ENV_NAMES);
    clear_env();

    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.json"),
        r#"{
            "vector_backend": "sqlite_exact",
            "chunk_size": 700,
            "search_results": 8,
            "qdrant_url": "http://file-qdrant",
            "qdrant_timeout": 11,
            "pgvector_namespace": "file_pg",
            "llm_endpoint": "http://file-llm",
            "llm_model": "file-model",
            "accept_external_llm": false,
            "convo": {"spellcheck": true},
            "hybrid_rank_vector_weight": 0.55,
            "topic_tunnel_min_count": 2,
            "post_mine_integrity_check": "full",
            "mcp_idle_hours": 4.0,
            "embeddinggemma2_dimension": 768,
            "embeddinggemma2_modalities": "text",
            "hnsw_max_link_ratio": 8.0,
            "search_reranker": "file-reranker",
            "write_routing": {"hooks": "prefer"},
            "lang": "en",
            "entity_languages": ["en"],
            "max_backups": 5
        }"#,
    )
    .unwrap();

    let file_config = MempalaceConfig::new(Some(config_dir.clone()));
    assert_eq!(file_config.vector_backend, "sqlite_exact");
    assert_eq!(file_config.chunk_size, 700);
    assert_eq!(file_config.search_results, 8);
    assert_eq!(
        file_config.qdrant_url.as_deref(),
        Some("http://file-qdrant")
    );
    assert_eq!(file_config.qdrant_timeout_seconds, 11);
    assert_eq!(file_config.pgvector_namespace.as_deref(), Some("file_pg"));
    assert_eq!(file_config.llm_endpoint.as_deref(), Some("http://file-llm"));
    assert_eq!(file_config.llm_model.as_deref(), Some("file-model"));
    assert!(!file_config.accept_external_llm);
    assert!(file_config.convo_spellcheck);
    assert!((file_config.hybrid_vector_weight - 0.55).abs() < f32::EPSILON);
    assert_eq!(file_config.topic_tunnel_min_count, 2);
    assert_eq!(file_config.post_mine_integrity_check, "full");
    assert_eq!(file_config.mcp_idle_hours, 4.0);
    assert_eq!(file_config.embeddinggemma2_dimension, 768);
    assert_eq!(file_config.embeddinggemma2_modalities, "text");
    assert_eq!(file_config.hnsw_max_link_ratio, 8.0);
    assert_eq!(
        file_config.search_reranker.as_deref(),
        Some("file-reranker")
    );
    assert_eq!(
        file_config.hook_write_routing_policy,
        WriteRoutingPolicy::Prefer
    );
    assert_eq!(file_config.lang.as_deref(), Some("en"));
    assert_eq!(file_config.entity_languages, vec!["en"]);
    assert_eq!(file_config.max_backups, 5);

    let env_rows = [
        ("MEMPALACE_VECTOR_BACKEND", "qdrant"),
        ("MEMPALACE_CHUNK_SIZE", "901"),
        ("MEMPALACE_SEARCH_RESULTS", "13"),
        ("MEMPALACE_QDRANT_URL", "http://env-qdrant"),
        ("MEMPALACE_QDRANT_TIMEOUT", "17"),
        ("MEMPALACE_PGVECTOR_NAMESPACE", "env_pg"),
        ("MEMPALACE_LLM_ENDPOINT", "http://env-llm"),
        ("MEMPALACE_LLM_MODEL", "env-model"),
        ("MEMPALACE_ACCEPT_EXTERNAL_LLM", "true"),
        ("MEMPALACE_CONVO_SPELLCHECK", "false"),
        ("MEMPALACE_HYBRID_VECTOR_WEIGHT", "0.7"),
        ("MEMPALACE_TOPIC_TUNNEL_MIN_COUNT", "3"),
        ("MEMPALACE_POST_MINE_INTEGRITY_CHECK", "scoped"),
        ("MEMPALACE_MCP_IDLE_HOURS", "6.5"),
        ("MEMPALACE_EMBEDDINGGEMMA2_DIMENSION", "512"),
        ("MEMPALACE_EMBEDDINGGEMMA2_MODALITIES", "all"),
        ("MEMPALACE_HNSW_MAX_LINK_RATIO", "4.5"),
        ("MEMPALACE_SEARCH_RERANKER", "env-reranker"),
        ("MEMPALACE_HOOK_WRITE_ROUTING", "require"),
        ("MEMPALACE_LANG", "es"),
        ("MEMPALACE_ENTITY_LANGUAGES", "es,en"),
        ("MEMPALACE_MAX_BACKUPS", "7"),
    ];
    for (name, value) in env_rows {
        std::env::set_var(name, value);
    }

    let env_config = MempalaceConfig::new(Some(config_dir));
    assert_eq!(env_config.vector_backend, "qdrant");
    assert_eq!(env_config.chunk_size, 901);
    assert_eq!(env_config.search_results, 13);
    assert_eq!(env_config.qdrant_url.as_deref(), Some("http://env-qdrant"));
    assert_eq!(env_config.qdrant_timeout_seconds, 17);
    assert_eq!(env_config.pgvector_namespace.as_deref(), Some("env_pg"));
    assert_eq!(env_config.llm_endpoint.as_deref(), Some("http://env-llm"));
    assert_eq!(env_config.llm_model.as_deref(), Some("env-model"));
    assert!(env_config.accept_external_llm);
    assert!(!env_config.convo_spellcheck);
    assert!((env_config.hybrid_vector_weight - 0.7).abs() < f32::EPSILON);
    assert_eq!(env_config.topic_tunnel_min_count, 3);
    assert_eq!(env_config.post_mine_integrity_check, "scoped");
    assert_eq!(env_config.mcp_idle_hours, 6.5);
    assert_eq!(env_config.embeddinggemma2_dimension, 512);
    assert_eq!(env_config.embeddinggemma2_modalities, "all");
    assert_eq!(env_config.hnsw_max_link_ratio, 4.5);
    assert_eq!(env_config.search_reranker.as_deref(), Some("env-reranker"));
    assert_eq!(
        env_config.hook_write_routing_policy,
        WriteRoutingPolicy::Require
    );
    assert_eq!(env_config.lang.as_deref(), Some("es"));
    assert_eq!(env_config.entity_languages, vec!["es", "en"]);
    assert_eq!(env_config.max_backups, 7);

    clear_env();
    let defaults_dir = temp.path().join("empty-config");
    let defaults = MempalaceConfig::new(Some(defaults_dir));
    assert_eq!(defaults.chunk_size, 800);
    assert_eq!(defaults.search_results, 5);
    assert_eq!(defaults.qdrant_timeout_seconds, 10);
    assert_eq!(defaults.embeddinggemma2_dimension, 768);
    assert_eq!(defaults.post_mine_integrity_check, "scoped");
    assert_eq!(
        defaults.hook_write_routing_policy,
        WriteRoutingPolicy::Direct
    );
}

#[test]
fn project_config_overrides_env_and_global_without_leaking_to_sibling() {
    let _lock = env_lock().lock().unwrap();
    let _guard = EnvGuard::capture(ENV_NAMES);
    clear_env();
    assert_eq!(
        PROJECT_CONFIG_PRECEDENCE,
        "project > env > global > default"
    );

    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.json"),
        r#"{
            "chunk_size": 700,
            "search_results": 8,
            "max_chunks_per_file": 50,
            "default_wing": "global_wing",
            "hybrid_rank_vector_weight": 0.55,
            "entity_languages": ["en"]
        }"#,
    )
    .unwrap();
    std::env::set_var("MEMPALACE_CHUNK_SIZE", "900");
    std::env::set_var("MEMPALACE_SEARCH_RESULTS", "12");
    std::env::set_var("MEMPALACE_ENTITY_LANGUAGES", "es");

    let global = MempalaceConfig::new(Some(config_dir));
    assert_eq!(global.chunk_size, 900);
    assert_eq!(global.search_results, 12);
    assert_eq!(global.entity_languages, vec!["es"]);

    let project = temp.path().join("project-alpha");
    let sibling = temp.path().join("project-beta");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(
        project.join("mempalace.yaml"),
        r#"wing: project_alpha
chunk_size: 1200
search_results: 21
max_chunks_per_file: 12
hybrid_vector_weight: 0.9
entity_languages: [fr, en]
exclude_patterns:
  - secret/
rooms:
  - name: general
    description: Project notes
    keywords: [notes]
"#,
    )
    .unwrap();

    let resolved = resolve_project_config(&project, &global).unwrap();
    assert!(resolved.has_project_config());
    assert_eq!(resolved.wing(), Some("project_alpha"));
    assert_eq!(resolved.config.default_wing, "project_alpha");
    assert_eq!(resolved.config.chunk_size, 1200);
    assert_eq!(resolved.config.search_results, 21);
    assert_eq!(resolved.config.max_chunks_per_file, 12);
    assert!((resolved.config.hybrid_vector_weight - 0.9).abs() < f32::EPSILON);
    assert_eq!(resolved.config.entity_languages, vec!["fr", "en"]);
    assert_eq!(resolved.project.exclude_patterns, vec!["secret/"]);
    assert_eq!(resolved.project.rooms[0].name, "general");
    assert!(resolved
        .applied_overrides
        .contains(&"chunk_size".to_string()));

    let sibling_resolution = resolve_project_config(&sibling, &global).unwrap();
    assert!(!sibling_resolution.has_project_config());
    assert_eq!(sibling_resolution.config.default_wing, global.default_wing);
    assert_eq!(sibling_resolution.config.chunk_size, 900);
    assert_eq!(sibling_resolution.config.search_results, 12);
    assert_eq!(sibling_resolution.config.entity_languages, vec!["es"]);

    let wrapper = resolve_for_project(&global, &project).unwrap();
    assert_eq!(wrapper.config.chunk_size, 1200);
}

#[test]
fn project_config_filename_resolution_matches_upstream_order() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    for name in ["mempal.yml", "mempal.yaml", "mempalace.yml"] {
        std::fs::write(project.join(name), "wing: shadowed\n").unwrap();
    }
    assert_eq!(
        find_project_config(project).unwrap().file_name().unwrap(),
        "mempalace.yml"
    );
    std::fs::write(project.join("mempalace.yaml"), "wing: winner\n").unwrap();
    assert_eq!(
        find_project_config(project).unwrap().file_name().unwrap(),
        "mempalace.yaml"
    );
}
