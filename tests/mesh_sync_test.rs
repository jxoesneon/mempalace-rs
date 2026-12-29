use std::sync::Arc;
use std::time::{Duration, Instant};

use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::events::{EventAppend, EventFilter};
use mempalace_rs::mcp_server::McpServer;
use mempalace_rs::mesh_sync::sync_with_peer;
use mempalace_rs::serve::{start_serve_with_mcp, ServeConfig};
use sha2::{Digest, Sha256};

fn test_config(tempdir: &tempfile::TempDir) -> MempalaceConfig {
    MempalaceConfig::new(Some(tempdir.path().join("config")))
        .with_palace_path(tempdir.path().join("palace").to_string_lossy().to_string())
}

async fn test_palace(
    tempdir: &tempfile::TempDir,
    token: &str,
) -> (Arc<McpServer>, mempalace_rs::serve::ServeHandle) {
    let config = test_config(tempdir);
    let server = Arc::new(McpServer::new_test(config.clone()));
    let serve_config = ServeConfig::new(config)
        .with_bind("127.0.0.1", 0)
        .with_token(token);
    let handle = start_serve_with_mcp(serve_config, Arc::clone(&server))
        .await
        .expect("start palace serve instance");
    (server, handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_sync_replicates_events_artifacts_and_wakes_waiters() {
    let temp_a = tempfile::tempdir().expect("temp palace A");
    let temp_b = tempfile::tempdir().expect("temp palace B");
    let (server_a, handle_a) = test_palace(&temp_a, "mesh-token-a").await;
    let (server_b, handle_b) = test_palace(&temp_b, "mesh-token-b").await;
    let ls_a = server_a.logstream();
    let ls_b = server_b.logstream();
    assert_ne!(ls_a.replica_id(), ls_b.replica_id());

    let task = ls_a
        .create_task(
            "mempalace-rs",
            "agent-a",
            "agent-b",
            "implement mesh replication acceptance",
            "parity/mesh",
            "0123456789abcdef",
            "replicate the request and return a byte-exact patch artifact",
        )
        .expect("create task on A");
    let correlation_id = task["task"]["correlation_id"]
        .as_str()
        .expect("task correlation id")
        .to_string();

    let base_a = format!("http://{}", handle_a.addr);
    let first_round = sync_with_peer(&ls_b, &base_a, "mesh-token-a")
        .await
        .expect("pull A into B");
    assert_eq!(first_round["pulled_events"].as_i64(), Some(1));
    let replicated = ls_b
        .list_events(
            &EventFilter {
                event_type: Some("task.request".into()),
                correlation_id: Some(correlation_id.clone()),
                ..Default::default()
            },
            10,
        )
        .expect("list replicated task on B");
    assert_eq!(
        replicated.len(),
        1,
        "task.request must replicate to palace B"
    );
    assert_eq!(
        replicated[0]["origin_replica"].as_str(),
        Some(ls_a.replica_id())
    );

    let patch = "diff --git a/mesh.txt b/mesh.txt\nnew file mode 100644\nindex 0000000..3be9c81\n--- /dev/null\n+++ b/mesh.txt\n@@ -0,0 +1 @@\n+hello mesh\n";
    let submitted = ls_b
        .submit_patch(
            patch,
            "agent-b",
            "project/mempalace-rs",
            Some("patches"),
            Some("agent-a"),
            Some(&correlation_id),
            Some("parity/mesh"),
            Some("0123456789abcdef"),
            "patch ready",
            None,
            None,
        )
        .expect("submit patch on B");
    let artifact_id = submitted["artifact"]["id"]
        .as_str()
        .expect("patch artifact id")
        .to_string();

    let base_b = format!("http://{}", handle_b.addr);
    let second_round = sync_with_peer(&ls_a, &base_b, "mesh-token-b")
        .await
        .expect("pull B into A");
    assert_eq!(second_round["pulled_events"].as_i64(), Some(1));
    assert_eq!(second_round["pulled_artifacts"].as_i64(), Some(1));

    let artifact_on_a = ls_a
        .get_artifact(&artifact_id)
        .expect("read artifact on A")
        .expect("artifact replicated to A");
    let artifact_on_b = ls_b
        .get_artifact(&artifact_id)
        .expect("read artifact on B")
        .expect("artifact present on B");
    assert_eq!(artifact_on_a["content"].as_str(), Some(patch));
    assert_eq!(artifact_on_a["content"], artifact_on_b["content"]);
    assert_eq!(artifact_on_a["sha256"], artifact_on_b["sha256"]);
    let expected_sha = hex::encode(Sha256::digest(patch.as_bytes()));
    assert_eq!(
        artifact_on_a["sha256"].as_str(),
        Some(expected_sha.as_str())
    );

    let cursor = ls_a.latest_event_id().expect("latest cursor");
    let waiter_ls = ls_a.clone();
    let waiter = tokio::spawn(async move {
        waiter_ls
            .wait_events(
                2_000,
                &EventFilter {
                    event_type: Some("test.wake".into()),
                    since_event_id: cursor,
                    ..Default::default()
                },
                1,
            )
            .await
            .expect("waiter result")
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    let wake_started = Instant::now();
    ls_a.append_event(EventAppend {
        event_type: "test.wake".into(),
        stream: "project/mempalace-rs".into(),
        room: "test".into(),
        from_agent: "agent-a".into(),
        body: "wake".into(),
        ..Default::default()
    })
    .expect("append wake event");
    let woke = waiter.await.expect("join waiter");
    assert_eq!(woke["timed_out"], false);
    assert!(
        wake_started.elapsed() < Duration::from_millis(500),
        "event_wait took {:?} to wake",
        wake_started.elapsed()
    );

    handle_a.shutdown().await;
    handle_b.shutdown().await;
}
