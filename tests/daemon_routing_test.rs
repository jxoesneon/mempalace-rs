use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::daemon::{Daemon, DaemonClient, DaemonConfig};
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
        "fn notes() { /* local memory routing fixture with enough content to become a drawer and exercise the daemon worker path */ }",
    )
    .unwrap();

    let mut config = MempalaceConfig::new(Some(config_dir));
    config.palace_path = palace_dir.to_string_lossy().to_string();
    config.write_routing_policy = WriteRoutingPolicy::Prefer;
    (config, palace_dir, source_dir)
}

async fn start_daemon(config: &MempalaceConfig, palace_dir: &std::path::Path) -> Daemon {
    let daemon_config = DaemonConfig::new(palace_dir, &config.config_dir)
        .with_interval(std::time::Duration::from_secs(60))
        .with_lock_defer_backoff(std::time::Duration::from_millis(200));
    let mut daemon = Daemon::new(daemon_config);
    daemon.start().await.unwrap();
    daemon
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_http_queue_requires_bearer_token() {
    let root = tempfile::tempdir().unwrap();
    let (config, palace_dir, _source_dir) = routed_fixture(&root);
    let mut daemon = start_daemon(&config, &palace_dir).await;
    let endpoint: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(daemon.state_dir().join("endpoint.json")).unwrap(),
    )
    .unwrap();
    let url = format!(
        "http://{}:{}/jobs",
        endpoint["host"].as_str().unwrap(),
        endpoint["port"].as_u64().unwrap()
    );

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

    daemon.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefer_routing_submits_mine_to_authenticated_daemon_worker() {
    let root = tempfile::tempdir().unwrap();
    let (config, palace_dir, source_dir) = routed_fixture(&root);
    let storage_path = palace_dir.join("palace.db");
    let storage = Storage::new(storage_path.to_str().unwrap()).unwrap();
    let mut daemon = start_daemon(&config, &palace_dir).await;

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

    let client = DaemonClient::connect(&config).await.unwrap();
    let jobs = client.list_jobs(10).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].kind, "mine");
    assert_eq!(jobs[0].state, "succeeded");
    assert!(
        jobs[0].finished_at.is_some(),
        "job did not complete through the daemon worker path"
    );

    let vectors = VectorStorage::new(
        config.config_dir.join("vectors.db"),
        config.config_dir.join("vectors.usearch"),
    )
    .unwrap();
    let memories = vectors.get_memories(Some("daemon-wing"), None, 10).unwrap();
    assert!(
        !memories.is_empty(),
        "daemon worker completed but no drawers were written"
    );

    daemon.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lock_contention_defers_daemon_job_then_retries_after_release() {
    let root = tempfile::tempdir().unwrap();
    let (config, palace_dir, source_dir) = routed_fixture(&root);
    let storage_path = palace_dir.join("palace.db");
    let storage = Storage::new(storage_path.to_str().unwrap()).unwrap();
    let mut daemon = start_daemon(&config, &palace_dir).await;
    let contention = try_acquire_write_lock(&config.config_dir).unwrap();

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

    let client = DaemonClient::connect(&config).await.unwrap();
    let jobs = client.list_jobs(10).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, "queued");
    assert!(
        mempalace_rs::daemon::job_deferred_by_lock(&jobs[0]),
        "job was not marked with the upstream lock-deferral class: {:?}",
        jobs[0].error
    );
    assert_eq!(
        jobs[0].attempts, 0,
        "lock deferral must refund the claim attempt"
    );
    let job_id = jobs[0].id.clone();

    drop(contention);
    let completed = client
        .wait(&job_id, std::time::Duration::from_secs(10), false)
        .await
        .unwrap();
    assert_eq!(completed.state, "succeeded");

    daemon.stop().await.unwrap();
}
