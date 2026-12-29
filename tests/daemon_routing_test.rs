use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::daemon::{
    read_daemon_endpoint, read_daemon_token, start_http_queue, wait_for_job, Daemon, DaemonConfig,
    DaemonHttpConfig, DaemonHttpHandle, DaemonJob,
};
use mempalace_rs::miner::{mine_project, MineOptions};
use mempalace_rs::storage::Storage;
use mempalace_rs::vector_storage::VectorStorage;
use mempalace_rs::write_routing::{try_acquire_write_lock, WriteRoutingPolicy};

fn routed_fixture(
    root: &tempfile::TempDir,
) -> (MempalaceConfig, std::path::PathBuf, std::path::PathBuf) {
    let config_dir = root.path().join("config");
    let palace_dir = root.path().join("palace");
    let source_dir = root.path().join("source");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&palace_dir).unwrap();
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(
        source_dir.join("notes.rs"),
        "fn notes() { /* local memory routing fixture with enough content to become a drawer and exercise the daemon worker path through the authenticated queue */ }",
    )
    .unwrap();

    let mut config = MempalaceConfig::new(Some(config_dir));
    config.palace_path = palace_dir.to_string_lossy().to_string();
    config.write_routing_policy = WriteRoutingPolicy::Prefer;
    (config, palace_dir, source_dir)
}

fn queue_palace_path(config: &MempalaceConfig) -> std::path::PathBuf {
    let raw = config.resolved_palace_path();
    std::path::absolute(&raw).unwrap_or(raw)
}

fn queue_state_dir(config: &MempalaceConfig, palace_path: &std::path::Path) -> std::path::PathBuf {
    Daemon::new(DaemonConfig::new(palace_path, &config.config_dir))
        .state_dir()
        .to_path_buf()
}

async fn start_queue(config: &MempalaceConfig) -> DaemonHttpHandle {
    let palace_path = queue_palace_path(config);
    let state_dir = queue_state_dir(config, &palace_path);
    start_http_queue(DaemonHttpConfig {
        palace_path,
        state_dir,
        port: 0,
        config_dir: Some(config.config_dir.clone()),
        lock_defer_backoff: Some(std::time::Duration::from_millis(200)),
    })
    .await
    .expect("start authenticated daemon queue")
}

async fn list_jobs(state_dir: &std::path::Path) -> Vec<DaemonJob> {
    let endpoint = read_daemon_endpoint(state_dir).unwrap();
    let token = read_daemon_token(state_dir).unwrap();
    let response = reqwest::Client::new()
        .get(endpoint.url("/jobs"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let body: serde_json::Value = response.json().await.unwrap();
    serde_json::from_value(body["jobs"].clone()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_http_queue_requires_bearer_token() {
    let root = tempfile::tempdir().unwrap();
    let (config, _palace_dir, _source_dir) = routed_fixture(&root);
    let handle = start_queue(&config).await;
    let endpoint = read_daemon_endpoint(&handle.state_dir).unwrap();
    let url = endpoint.url("/jobs");

    let client = reqwest::Client::new();
    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    assert_eq!(
        client
            .get(&url)
            .bearer_auth("wrong-token")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefer_routing_submits_mine_to_authenticated_daemon_worker() {
    let root = tempfile::tempdir().unwrap();
    let (config, _palace_dir, source_dir) = routed_fixture(&root);
    let storage = Storage::open_for_config(&config).unwrap();
    let handle = start_queue(&config).await;

    mine_project(
        source_dir.to_str().unwrap(),
        &storage,
        &config,
        MineOptions {
            wing_override: Some("daemon-wing".to_string()),
            ..MineOptions::default()
        },
    )
    .await
    .unwrap();

    let jobs = list_jobs(&handle.state_dir).await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].kind, "mine");
    assert_eq!(jobs[0].state, "succeeded");
    assert!(
        jobs[0].finished_at.is_some(),
        "job did not complete through the daemon worker path"
    );

    let vectors = VectorStorage::open_for_config(&config).unwrap();
    let memories = vectors.get_memories(Some("daemon-wing"), None, 10).unwrap();
    assert!(
        !memories.is_empty(),
        "daemon worker completed but no drawers were written"
    );

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lock_contention_defers_daemon_job_then_retries_after_release() {
    let root = tempfile::tempdir().unwrap();
    let (config, _palace_dir, source_dir) = routed_fixture(&root);
    let storage = Storage::open_for_config(&config).unwrap();
    let handle = start_queue(&config).await;
    let contention = try_acquire_write_lock(&config).unwrap();

    let result = mine_project(
        source_dir.to_str().unwrap(),
        &storage,
        &config,
        MineOptions {
            wing_override: Some("deferred-wing".to_string()),
            ..MineOptions::default()
        },
    )
    .await;
    assert!(
        result.is_err(),
        "contended interactive mine should report the deferred job"
    );

    let jobs = list_jobs(&handle.state_dir).await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, "queued");
    assert!(
        mempalace_rs::write_routing::job_deferred_by_lock(&jobs[0]),
        "job was not marked with the upstream lock-deferral class: {:?}",
        jobs[0].error
    );
    assert_eq!(
        jobs[0].attempts, 0,
        "lock deferral must refund the claim attempt"
    );
    let job_id = jobs[0].id.clone();

    drop(contention);
    let endpoint = read_daemon_endpoint(&handle.state_dir).unwrap();
    let token = read_daemon_token(&handle.state_dir).unwrap();
    let completed = wait_for_job(
        &endpoint,
        &token,
        &job_id,
        std::time::Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert_eq!(completed.state, "succeeded");

    handle.shutdown().await;
}
