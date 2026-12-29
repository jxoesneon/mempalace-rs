use axum::{routing::post, Json, Router};
use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::embedder::{
    read_palace_embedder_identity, set_palace_embedder_identity, EmbedderIdentity,
};
use mempalace_rs::miner::{mine_project_with_options, ProjectMineOptions};
use mempalace_rs::searcher::{SearchOptions, Searcher};
use mempalace_rs::storage::Storage;
use mempalace_rs::vector_storage::VectorStorage;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

fn bin_path() -> PathBuf {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_mempalace-rs") {
        return PathBuf::from(path);
    }
    let mut path = std::env::current_exe().unwrap();
    path.pop();
    path.pop();
    path.push(if cfg!(windows) {
        "mempalace-rs.exe"
    } else {
        "mempalace-rs"
    });
    path
}

fn config_for(root: &Path) -> MempalaceConfig {
    let config_dir = root.join("config");
    let mut config = MempalaceConfig::new(Some(config_dir));
    config.palace_path = root.join("palace").to_string_lossy().into_owned();
    config.embedding_model = "minilm".into();
    config.embedding_api_url = None;
    config.embedding_api_key = None;
    config.embedding_api_model = None;
    config.embedding_dimensions = 384;
    config.embedding_batch_size = 2;
    config.embedding_timeout_seconds = 5;
    config
}

fn openai_config(root: &Path, base_url: &str, dimensions: usize) -> MempalaceConfig {
    let mut config = config_for(root);
    config.embedding_model = "openai-compat".into();
    config.embedding_api_url = Some(base_url.into());
    config.embedding_api_model = Some("mock-embedding".into());
    config.embedding_dimensions = dimensions;
    config
}

fn seed_one_memory(config: &MempalaceConfig, text: &str) {
    let conn = Connection::open(config.vectors_db_path()).unwrap();
    conn.execute(
        "INSERT INTO memories (text_content, wing, room, valid_from) VALUES (?1, 'default', 'notes', 1)",
        params![text],
    )
    .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn mismatched_dimension_open_is_a_clear_error_and_preserves_palace_rows() {
    let temp = tempfile::tempdir().unwrap();
    let config = config_for(temp.path());
    let (_old, recorded) = set_palace_embedder_identity(&config, None, false).unwrap();
    assert_eq!(recorded, EmbedderIdentity::new("minilm", 384));
    seed_one_memory(&config, "default embedder memory must survive");

    let mismatched = openai_config(temp.path(), "http://127.0.0.1:9", 768);
    let err = match VectorStorage::open_for_config(&mismatched) {
        Err(err) => err,
        Ok(_) => panic!("mismatched embedder must refuse to open vector storage"),
    };
    let message = err.to_string().to_ascii_lowercase();
    assert!(
        message.contains("dimension mismatch"),
        "expected a dimension mismatch error, got: {err}"
    );

    let searcher = Searcher::new(mismatched);
    let err = searcher
        .search_with_options("memory", None, None, 3, SearchOptions::default())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .to_ascii_lowercase()
            .contains("dimension mismatch"),
        "search must surface the mismatch rather than returning empty results: {err}"
    );

    let conn = Connection::open(config.vectors_db_path()).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .unwrap();
    let stored_text: String = conn
        .query_row("SELECT text_content FROM memories LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(stored_text, "default embedder memory must survive");
    assert_eq!(
        read_palace_embedder_identity(&conn).unwrap(),
        Some(EmbedderIdentity::new("minilm", 384))
    );
}

static MOCK_REQUESTS: AtomicUsize = AtomicUsize::new(0);
static MOCK_MAX_BATCH: AtomicUsize = AtomicUsize::new(0);

async fn mock_embeddings(Json(payload): Json<Value>) -> Json<Value> {
    let input_count = payload
        .get("input")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    MOCK_REQUESTS.fetch_add(1, Ordering::SeqCst);
    MOCK_MAX_BATCH.fetch_max(input_count, Ordering::SeqCst);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_compat_loopback_server_supports_mine_and_search_end_to_end() {
    let temp = tempfile::tempdir().unwrap();
    let base_url = start_mock_embedding_server().await;
    let config = openai_config(temp.path(), &base_url, 4);

    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let long_note = "Operational embedding configuration uses a loopback mock server. ".repeat(40);
    std::fs::write(project.join("notes.txt"), long_note).unwrap();

    let storage = Storage::open_for_config(&config).unwrap();
    let report = mine_project_with_options(
        project.to_str().unwrap(),
        &storage,
        &config,
        ProjectMineOptions {
            wing_override: Some("technical".into()),
            no_gitignore: true,
            limit: Some(1),
            use_project_scanner: false,
            ..ProjectMineOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(
        report.drawers_filed > 0,
        "mine should file at least one drawer"
    );
    assert!(
        MOCK_REQUESTS.load(Ordering::SeqCst) >= 2,
        "mining multiple chunks should use more than one bounded batch request"
    );
    assert!(
        MOCK_MAX_BATCH.load(Ordering::SeqCst) <= config.embedding_batch_size,
        "provider must respect the configured embedding batch size"
    );

    let searcher = Searcher::new(config.clone());
    let results = searcher
        .search_with_options(
            "loopback embedding",
            None,
            None,
            3,
            SearchOptions::default(),
        )
        .await
        .unwrap();
    assert!(
        !results.contains("No results found"),
        "expected vector search results through the mock provider, got: {results}"
    );

    let conn = Connection::open(config.vectors_db_path()).unwrap();
    assert_eq!(
        read_palace_embedder_identity(&conn).unwrap(),
        Some(EmbedderIdentity::new("openai-compat", 4))
    );
}

#[test]
fn palace_set_embedder_is_deterministic_and_requires_force_for_model_swaps() {
    let temp = tempfile::tempdir().unwrap();
    let config = config_for(temp.path());

    let home = temp.path().join("home");
    let palace = temp.path().join("cli-palace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&palace).unwrap();
    let cli_output = Command::new(bin_path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env_remove("MEMPALACE_TEST_MODE")
        .env_remove("MEMPALACE_CONFIG_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .arg("--palace")
        .arg(&palace)
        .args(["palace", "set-embedder", "--model", "minilm"])
        .output()
        .expect("failed to execute mempalace-rs palace set-embedder");
    assert!(
        cli_output.status.success(),
        "CLI set-embedder failed: stdout={} stderr={}",
        String::from_utf8_lossy(&cli_output.stdout),
        String::from_utf8_lossy(&cli_output.stderr)
    );
    let cli_conn = Connection::open(palace.join("vectors.db")).unwrap();
    assert_eq!(
        read_palace_embedder_identity(&cli_conn).unwrap(),
        Some(EmbedderIdentity::new("minilm", 384))
    );

    let (old, new) = set_palace_embedder_identity(&config, Some("minilm"), false).unwrap();
    assert!(old.is_none());
    assert_eq!(new, EmbedderIdentity::new("minilm", 384));

    let err = set_palace_embedder_identity(&config, Some("embeddinggemma"), false).unwrap_err();
    assert!(err.to_string().contains("--force"));

    let (_old, new) = set_palace_embedder_identity(&config, Some("embeddinggemma"), true).unwrap();
    assert_eq!(new, EmbedderIdentity::new("embeddinggemma", 384));

    let conn = Connection::open(config.vectors_db_path()).unwrap();
    assert_eq!(read_palace_embedder_identity(&conn).unwrap(), Some(new));
}

#[test]
fn embeddinggemma_identity_resolves_mrl_width_without_model_download() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = config_for(temp.path());
    config.embedding_model = "embeddinggemma".into();
    config.embedding_dimensions = 384;

    let identity = mempalace_rs::embedder::configured_embedder_identity(&config).unwrap();
    assert_eq!(identity, EmbedderIdentity::new("embeddinggemma", 384));

    config.embedding_dimensions = 1024;
    let err = mempalace_rs::embedder::configured_embedder_identity(&config).unwrap_err();
    assert!(err.to_string().contains("384-dimensional Matryoshka width"));
}
