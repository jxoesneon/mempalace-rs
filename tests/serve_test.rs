use std::sync::Arc;
use std::time::Duration;

use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::mcp_server::McpServer;
use mempalace_rs::serve::{start_serve_with_mcp, ServeConfig};
use reqwest::StatusCode;
use serde_json::{json, Value};

fn test_config(tempdir: &tempfile::TempDir) -> MempalaceConfig {
    MempalaceConfig::new(Some(tempdir.path().join("config")))
        .with_palace_path(tempdir.path().join("palace").to_string_lossy().to_string())
}

fn tool_call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_authentication_read_only_refusal_and_search_acceptance() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    let server = Arc::new(McpServer::new_test(config.clone()));
    let serve_config = ServeConfig::new(config)
        .with_bind("127.0.0.1", 0)
        .with_token("serve-test-token")
        .read_only(true);
    let handle = start_serve_with_mcp(serve_config, server)
        .await
        .expect("start test MCP HTTP server");
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let health = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("healthz response");
    assert_eq!(health.status(), StatusCode::OK);

    let unauthenticated = client
        .post(format!("{base}/mcp"))
        .json(&tool_call(1, "mempalace_search", json!({"query":"x"})))
        .send()
        .await
        .expect("unauthenticated response");
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

    let refusal_response = client
        .post(format!("{base}/mcp"))
        .bearer_auth("serve-test-token")
        .json(&tool_call(
            2,
            "mempalace_add_drawer",
            json!({"wing":"w","room":"r","content":"must not be written"}),
        ))
        .send()
        .await
        .expect("read-only refusal response");
    assert_eq!(refusal_response.status(), StatusCode::OK);
    let refusal: Value = refusal_response.json().await.expect("refusal json");
    assert_eq!(refusal["error"]["data"]["refusal"], "read_only");
    assert_eq!(refusal["error"]["data"]["tool"], "mempalace_add_drawer");

    let search_response = client
        .post(format!("{base}/mcp"))
        .bearer_auth("serve-test-token")
        .json(&tool_call(
            3,
            "mempalace_search",
            json!({"query":"nothing", "candidate_strategy":"lexical", "limit":1}),
        ))
        .send()
        .await
        .expect("authenticated search response");
    assert_eq!(search_response.status(), StatusCode::OK);
    let search: Value = search_response.json().await.expect("search json");
    assert!(search.get("error").is_none(), "search failed: {search}");
    let text = search["result"]["content"][0]["text"]
        .as_str()
        .expect("MCP text content");
    let inner: Value = serde_json::from_str(text).expect("tool result json");
    assert_eq!(inner["query"], "nothing");
    assert!(inner["results"]
        .as_array()
        .expect("results array")
        .is_empty());

    let light = client
        .post(format!("{base}/mcp/light"))
        .bearer_auth("serve-test-token")
        .json(&json!({"jsonrpc":"2.0","id":10,"method":"initialize","params":{}}))
        .send()
        .await
        .expect("light initialize response");
    assert_eq!(light.status(), StatusCode::OK);
    let light_json: Value = light.json().await.expect("light initialize json");
    assert_eq!(
        light_json["result"]["serverInfo"]["name"],
        "mempalace-light"
    );

    let rebind = client
        .post(format!("{base}/mcp"))
        .header(reqwest::header::HOST, "evil.example")
        .bearer_auth("serve-test-token")
        .json(&tool_call(4, "mempalace_search", json!({"query":"x"})))
        .send()
        .await
        .expect("host-pin response");
    assert_eq!(rebind.status(), StatusCode::FORBIDDEN);

    let wrong_media_type = client
        .post(format!("{base}/mcp"))
        .header(reqwest::header::CONTENT_TYPE, "text/plain")
        .bearer_auth("serve-test-token")
        .body("{}")
        .send()
        .await
        .expect("media-type response");
    assert_eq!(
        wrong_media_type.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    let cross_origin = client
        .post(format!("{base}/mcp"))
        .header(reqwest::header::ORIGIN, "https://evil.example")
        .bearer_auth("serve-test-token")
        .json(&tool_call(5, "mempalace_search", json!({"query":"x"})))
        .send()
        .await
        .expect("origin response");
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);

    let status = client
        .get(format!("{base}/statusz"))
        .bearer_auth("serve-test-token")
        .send()
        .await
        .expect("statusz response");
    assert_eq!(status.status(), StatusCode::OK);
    let status_json: Value = status.json().await.expect("statusz json");
    assert_eq!(status_json["read_only"], true);

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_self_signed_tls_dev_path_starts_and_serves_healthz() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    let server = Arc::new(McpServer::new_test(config.clone()));
    let mut serve_config = ServeConfig::new(config.clone())
        .with_bind("127.0.0.1", 0)
        .with_token("tls-test-token");
    serve_config.tls_self_signed = true;

    let handle = start_serve_with_mcp(serve_config, server)
        .await
        .expect("start TLS test server");
    assert_eq!(handle.scheme, "https");
    assert!(config
        .config_dir
        .join("serve")
        .join("tls")
        .join("dev-cert.pem")
        .is_file());

    let cert_pem = std::fs::read(
        config
            .config_dir
            .join("serve")
            .join("tls")
            .join("dev-cert.pem"),
    )
    .expect("generated dev certificate");
    let client = reqwest::Client::builder()
        .add_root_certificate(
            reqwest::Certificate::from_pem(&cert_pem).expect("dev certificate pem"),
        )
        .connect_timeout(Duration::from_secs(2))
        .build()
        .expect("TLS test client");
    let response = client
        .get(format!("https://{}/healthz", handle.addr))
        .send()
        .await
        .expect("TLS healthz response");
    assert_eq!(response.status(), StatusCode::OK);

    handle.shutdown().await;
}
