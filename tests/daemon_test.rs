use std::time::Duration;

use mempalace_rs::daemon::{
    read_daemon_endpoint, start_http_queue, wait_for_job, DaemonHttpConfig,
};
use reqwest::StatusCode;
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_job_submit_wait_roundtrip_acceptance() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let state_dir = tempdir.path().join("daemon-state");
    let palace_path = tempdir.path().join("palace");
    let handle = start_http_queue(DaemonHttpConfig {
        palace_path,
        state_dir: state_dir.clone(),
        port: 0,
        config_dir: Some(tempdir.path().join("config")),
        lock_defer_backoff: None,
    })
    .await
    .expect("start daemon queue");

    let endpoint = read_daemon_endpoint(&state_dir).expect("published endpoint");
    assert_eq!(endpoint.port, handle.addr.port());
    assert_eq!(endpoint.host, "127.0.0.1");

    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let unauthenticated = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("unauthenticated health response");
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

    let submitted = client
        .post(format!("{base}/jobs"))
        .bearer_auth(&handle.token)
        .json(&json!({
            "kind": "echo",
            "payload": {"roundtrip": true, "value": 42},
            "dedupe_key": "acceptance-roundtrip",
            "priority": 1
        }))
        .send()
        .await
        .expect("submit response");
    assert_eq!(submitted.status(), StatusCode::ACCEPTED);
    let submitted_body: Value = submitted.json().await.expect("submit json");
    let job_id = submitted_body["job"]["id"]
        .as_str()
        .expect("submitted job id")
        .to_string();

    let finished = wait_for_job(&endpoint, &handle.token, &job_id, Duration::from_secs(5))
        .await
        .expect("job reaches terminal state");
    assert_eq!(finished.state, "succeeded");
    assert_eq!(
        finished.result.as_ref().expect("job result")["exit_code"],
        0
    );
    assert_eq!(
        finished.result.as_ref().expect("job result")["payload"]["roundtrip"],
        true
    );

    let redacted = client
        .get(format!("{base}/jobs/{job_id}"))
        .bearer_auth(&handle.token)
        .send()
        .await
        .expect("redacted get response");
    assert_eq!(redacted.status(), StatusCode::OK);
    let redacted_body: Value = redacted.json().await.expect("redacted json");
    assert!(redacted_body["job"]["payload"].is_null());

    let included = client
        .get(format!("{base}/jobs/{job_id}?include_payload=true"))
        .bearer_auth(&handle.token)
        .send()
        .await
        .expect("include-payload get response");
    assert_eq!(included.status(), StatusCode::OK);
    let included_body: Value = included.json().await.expect("include-payload json");
    assert_eq!(included_body["job"]["payload"]["value"], 42);

    // mcp_tool is deliberately a write-only durable surface. A read tool must
    // fail before the embedding-backed MCP runtime is constructed.
    let rejected = client
        .post(format!("{base}/jobs"))
        .bearer_auth(&handle.token)
        .json(&json!({
            "kind": "mcp_tool",
            "payload": {"name":"mempalace_search", "arguments": {"query":"x"}}
        }))
        .send()
        .await
        .expect("mcp_tool submit response");
    assert_eq!(rejected.status(), StatusCode::ACCEPTED);
    let rejected_body: Value = rejected.json().await.expect("mcp_tool submit json");
    let rejected_id = rejected_body["job"]["id"]
        .as_str()
        .expect("rejected job id");
    let rejected_finished = wait_for_job(
        &endpoint,
        &handle.token,
        rejected_id,
        Duration::from_secs(5),
    )
    .await
    .expect("read-only mcp_tool rejection reaches terminal state");
    assert_eq!(rejected_finished.state, "failed");
    assert!(
        rejected_finished.result.as_ref().expect("rejection result")["error"]
            .as_str()
            .unwrap_or_default()
            .contains("only accepts write tools")
    );

    let list = client
        .get(format!("{base}/jobs?limit=5&include_payload=true"))
        .bearer_auth(&handle.token)
        .send()
        .await
        .expect("list response");
    assert_eq!(list.status(), StatusCode::OK);
    let list_body: Value = list.json().await.expect("list json");
    assert!(list_body["jobs"]
        .as_array()
        .expect("jobs array")
        .iter()
        .all(|job| job["payload"].is_null()));

    handle.shutdown().await;
    assert!(!state_dir.join("endpoint.json").exists());
}
