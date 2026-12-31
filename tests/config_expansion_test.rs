use axum::{routing::post, Json, Router};
use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::miner::{
    chunk_text_with_config, detect_room_with_rooms, mine_project_with_options, ProjectMineOptions,
};
use mempalace_rs::project_config::{find_project_config, resolve_project_config};
use mempalace_rs::storage::Storage;
use mempalace_rs::write_routing::WriteRoutingPolicy;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;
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
fn project_config_resolution_is_miner_owned_and_sibling_independent() {
    let temp = tempfile::tempdir().unwrap();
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

    let resolved = resolve_project_config(&project).unwrap();
    assert!(resolved.has_project_config());
    assert_eq!(resolved.wing(), Some("project_alpha"));
    assert_eq!(resolved.effective_wing(), "project_alpha");
    assert_eq!(resolved.project.exclude_patterns, vec!["secret/"]);
    assert_eq!(resolved.project.rooms[0].name, "general");
    assert_eq!(resolved.rooms_or_default()[0].keywords, vec!["notes"]);

    let sibling_resolution = resolve_project_config(&sibling).unwrap();
    assert!(!sibling_resolution.has_project_config());
    assert_eq!(sibling_resolution.effective_wing(), "project_beta");
    assert_eq!(sibling_resolution.rooms_or_default()[0].name, "general");
}

#[test]
fn project_config_sanitizes_cloned_wing_and_room_names_before_routing() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("fallback-project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("mempalace.yaml"),
        r#"wing: ../Unsafe Wing
rooms:
  - name: Backend/API
    keywords: [rust]
  - name: ///
"#,
    )
    .unwrap();

    let resolved = resolve_project_config(&project).unwrap();
    assert_eq!(resolved.effective_wing(), "unsafe_wing");
    let rooms = resolved.rooms_or_default();
    assert_eq!(rooms.len(), 1);
    assert_eq!(rooms[0].name, "backend-api");
    assert_eq!(rooms[0].match_name.as_deref(), Some("Backend/API"));
    assert_eq!(
        detect_room_with_rooms(
            &project.join("backend").join("notes.txt"),
            "no keyword match",
            &rooms,
            &project,
        ),
        "backend-api"
    );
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

#[test]
fn structured_project_wing_falls_back_to_directory_wing_without_fatal() {
    let temp = tempfile::tempdir().unwrap();
    for (dirname, wing_yaml, expected) in [
        ("wing-list", "wing: [a, b]\n", "wing_list"),
        ("wing-map", "wing: {a: 1}\n", "wing_map"),
    ] {
        let project = temp.path().join(dirname);
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("mempalace.yaml"),
            format!("{}rooms:\n  - name: general\n", wing_yaml),
        )
        .unwrap();

        let resolved = resolve_project_config(&project).unwrap();
        assert_eq!(resolved.effective_wing(), expected);
    }
}

#[test]
fn scalar_project_wing_values_follow_upstream_project_wing_rules() {
    let temp = tempfile::tempdir().unwrap();
    let numeric = temp.path().join("numeric-project");
    std::fs::create_dir_all(&numeric).unwrap();
    std::fs::write(numeric.join("mempalace.yaml"), "wing: 2024\nrooms: []\n").unwrap();
    assert_eq!(
        resolve_project_config(&numeric).unwrap().effective_wing(),
        "2024"
    );

    let empty = temp.path().join("My-Project");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(empty.join("mempalace.yaml"), "wing: ''\nrooms: []\n").unwrap();
    assert_eq!(
        resolve_project_config(&empty).unwrap().effective_wing(),
        "my_project"
    );
}

#[test]
fn valid_project_room_names_are_kept_exactly() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("valid-rooms");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("mempalace.yaml"),
        "wing: valid_rooms\nrooms:\n  - name: general\n  - name: Backend API\n  - name: release-3.6.0\n  - name: résumé\n  - name: 日本語\n",
    )
    .unwrap();

    let resolved = resolve_project_config(&project).unwrap();
    let names: Vec<&str> = resolved
        .project
        .rooms
        .iter()
        .map(|room| room.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "general",
            "Backend API",
            "release-3.6.0",
            "résumé",
            "日本語"
        ]
    );
}

#[test]
fn malformed_project_rooms_are_skipped_individually_without_fatal() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("rooms-project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("mempalace.yaml"),
        r#"wing: rooms_wing
rooms:
  - name: [a, b]
  - name: {a: 1}
  - keywords: [missing_name]
  - plain
  - name: +++
  - name: kept
    keywords: [keep]
"#,
    )
    .unwrap();

    let resolved = resolve_project_config(&project).unwrap();
    assert_eq!(resolved.project.rooms.len(), 1);
    assert_eq!(resolved.project.rooms[0].name, "kept");
    assert_eq!(
        detect_room_with_rooms(
            &project.join("kept").join("notes.txt"),
            "no keyword match",
            &resolved.rooms_or_default(),
            &project,
        ),
        "kept"
    );
}

#[test]
fn non_list_rooms_key_is_tolerated_without_blocking_mining_input() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("non-list-rooms");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("mempalace.yaml"), "wing: w\nrooms: nope\n").unwrap();

    let resolved = resolve_project_config(&project).unwrap();
    assert_eq!(resolved.effective_wing(), "w");
    assert!(resolved.project.rooms.is_empty());
    assert_eq!(resolved.rooms_or_default()[0].name, "general");
}

#[test]
fn single_string_exclude_patterns_coerce_to_one_element_list() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("exclude-project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("mempalace.yaml"),
        "wing: exclude_wing\nexclude_patterns: secret/\nrooms: []\n",
    )
    .unwrap();

    let resolved = resolve_project_config(&project).unwrap();
    assert_eq!(resolved.project.exclude_patterns, vec!["secret/"]);
}

async fn mock_embeddings(Json(payload): Json<Value>) -> Json<Value> {
    let input_count = payload
        .get("input")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let data: Vec<Value> = (0..input_count)
        .map(|index| {
            json!({
                "object": "embedding",
                "index": index,
                "embedding": [1.0, 0.0, 0.0, 0.0]
            })
        })
        .collect();
    Json(json!({
        "object": "list",
        "data": data,
        "model": "mock-embedding"
    }))
}

async fn start_mock_embedding_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/v1/embeddings", post(mock_embeddings));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

fn mining_config(root: &Path, base_url: &str) -> MempalaceConfig {
    let mut config = MempalaceConfig::new(Some(root.join("config")));
    config.palace_path = root.join("palace").to_string_lossy().into_owned();
    config.vector_backend = "sqlite_exact".into();
    config.embedding_model = "openai-compat".into();
    config.embedding_api_url = Some(base_url.into());
    config.embedding_api_key = None;
    config.embedding_api_model = Some("mock-embedding".into());
    config.embedding_dimensions = 4;
    config.embedding_batch_size = 16;
    config.embedding_timeout_seconds = 5;
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_mining_loads_legacy_project_config_and_routes_files_end_to_end() {
    let temp = tempfile::tempdir().unwrap();
    let base_url = start_mock_embedding_server().await;
    let config = mining_config(temp.path(), &base_url);
    let project = temp.path().join("project-alpha");
    let backend = project.join("backend");
    let secret = project.join("secret");
    std::fs::create_dir_all(&backend).unwrap();
    std::fs::create_dir_all(&secret).unwrap();
    std::fs::write(
        project.join("mempal.yaml"),
        r#"wing: alpha_wing
rooms:
  - name: backend
    description: Backend source
    keywords: [rust]
exclude_patterns:
  - secret/
"#,
    )
    .unwrap();
    std::fs::write(
        backend.join("notes.txt"),
        "Rust backend notes routed by project config. ".repeat(8),
    )
    .unwrap();
    std::fs::write(
        secret.join("hidden.txt"),
        "This excluded secret note must never reach the palace. ".repeat(8),
    )
    .unwrap();

    let storage = Storage::open_for_config(&config).unwrap();
    let report = mine_project_with_options(
        project.to_str().unwrap(),
        &storage,
        &config,
        ProjectMineOptions {
            use_project_scanner: false,
            write_routing_policy: Some(WriteRoutingPolicy::Direct),
            ..ProjectMineOptions::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(report.wing, "alpha_wing");
    assert_eq!(report.files_scanned, 1);
    assert!(report.drawers_filed > 0);

    let conn = Connection::open(config.vectors_db_path()).unwrap();
    let mut stmt = conn
        .prepare("SELECT wing, room, source_file FROM memories")
        .unwrap();
    let rows: Vec<(String, String, String)> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(!rows.is_empty());
    assert!(rows
        .iter()
        .all(|(wing, room, _)| wing == "alpha_wing" && room == "backend"));
    assert!(rows
        .iter()
        .any(|(_, _, source)| source.ends_with("notes.txt")));
    assert!(!rows
        .iter()
        .any(|(_, _, source)| source.contains("hidden.txt")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_mining_bad_room_names_do_not_cost_files_end_to_end() {
    let temp = tempfile::tempdir().unwrap();
    let base_url = start_mock_embedding_server().await;
    let config = mining_config(temp.path(), &base_url);
    let project = temp.path().join("proj");
    let cpp = project.join("c++");
    std::fs::create_dir_all(&cpp).unwrap();
    std::fs::write(
        project.join("mempalace.yaml"),
        r#"wing: bad_rooms_wing
rooms:
  - name: c++
    keywords: [c++]
  - name: +++
    keywords: [alpha]
"#,
    )
    .unwrap();
    let body = "A line long enough for the miner to keep as a drawer.\n".repeat(5);
    std::fs::write(cpp.join("a.md"), &body).unwrap();
    std::fs::write(project.join("b.md"), format!("alpha {}", body)).unwrap();

    let storage = Storage::open_for_config(&config).unwrap();
    let report = mine_project_with_options(
        project.to_str().unwrap(),
        &storage,
        &config,
        ProjectMineOptions {
            use_project_scanner: false,
            write_routing_policy: Some(WriteRoutingPolicy::Direct),
            ..ProjectMineOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(report.files_scanned, 2);

    let conn = Connection::open(config.vectors_db_path()).unwrap();
    let mut stmt = conn
        .prepare("SELECT source_file, room FROM memories")
        .unwrap();
    let rows: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let mut a_rooms: Vec<&str> = rows
        .iter()
        .filter(|(source, _)| source.ends_with("a.md"))
        .map(|(_, room)| room.as_str())
        .collect();
    a_rooms.sort_unstable();
    a_rooms.dedup();
    let mut b_rooms: Vec<&str> = rows
        .iter()
        .filter(|(source, _)| source.ends_with("b.md"))
        .map(|(_, room)| room.as_str())
        .collect();
    b_rooms.sort_unstable();
    b_rooms.dedup();
    assert_eq!(a_rooms, vec!["c"]);
    assert_eq!(b_rooms, vec!["general"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operational_keys_in_project_yaml_do_not_override_env_or_global_end_to_end() {
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.json"),
        r#"{"chunk_size": 700, "vector_backend": "sqlite_exact"}"#,
    )
    .unwrap();

    let base_url = start_mock_embedding_server().await;
    let config = {
        let _lock = env_lock().lock().unwrap();
        let _guard = EnvGuard::capture(ENV_NAMES);
        clear_env();
        std::env::set_var("MEMPALACE_CHUNK_SIZE", "120");
        let config = mining_config(temp.path(), &base_url);
        assert_eq!(config.chunk_size, 120);
        config
    };

    let project = temp.path().join("project-negative");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("mempalace.yaml"),
        r#"wing: negative_wing
chunk_size: 24
chunk_overlap: 20
min_chunk_size: 5000
max_chunks_per_file: 1
rooms: []
"#,
    )
    .unwrap();
    let content = "abcdefghijklmnopqrstuvwxyz0123456789".repeat(9);
    std::fs::write(project.join("notes.txt"), &content).unwrap();

    let (expected_size, expected_overlap) = config.validate_chunk_config();
    let expected_chunks = chunk_text_with_config(&content, expected_size, expected_overlap, 50)
        .unwrap()
        .len();
    assert!(expected_chunks > 1);

    let storage = Storage::open_for_config(&config).unwrap();
    let report = mine_project_with_options(
        project.to_str().unwrap(),
        &storage,
        &config,
        ProjectMineOptions {
            use_project_scanner: false,
            write_routing_policy: Some(WriteRoutingPolicy::Direct),
            ..ProjectMineOptions::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(report.wing, "negative_wing");
    assert_eq!(report.drawers_filed, expected_chunks);
    let count: i64 = Connection::open(config.vectors_db_path())
        .unwrap()
        .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count as usize, expected_chunks);
}
