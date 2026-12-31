use std::sync::Arc;

use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::mcp_server::McpServer;
use mempalace_rs::serve::{start_serve_with_mcp, ServeConfig};
use mempalace_rs::vector_storage::VectorStorage;
use reqwest::StatusCode;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

fn test_config(tempdir: &tempfile::TempDir) -> MempalaceConfig {
    MempalaceConfig::new(Some(tempdir.path().join("config")))
        .with_palace_path(tempdir.path().join("palace").to_string_lossy().to_string())
}

fn seed_drawer(config: &MempalaceConfig, text: &str) -> i64 {
    std::fs::create_dir_all(config.palace_dir()).expect("create palace dir");
    let conn = Connection::open(config.vectors_db_path()).expect("open vectors db");
    VectorStorage::ensure_schema(&conn).expect("ensure vectors schema");
    conn.execute(
        "INSERT INTO memories (text_content, wing, room, source_file, valid_from, importance_score)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            text,
            "explore",
            "notes",
            "notes/zephyr.md",
            1_700_000_000i64,
            5.0f64,
        ],
    )
    .expect("insert memory");
    let memory_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO drawers (content, wing, room, source_file, filed_at, embedding_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            text,
            "explore",
            "notes",
            "notes/zephyr.md",
            "2023-11-14T22:13:20Z",
            memory_id,
        ],
    )
    .expect("insert drawer");
    memory_id
}

async fn start_test_server(config: MempalaceConfig, ui: bool) -> mempalace_rs::serve::ServeHandle {
    let server = Arc::new(McpServer::new_test(config.clone()));
    let serve_config = ServeConfig::new(config)
        .with_bind("127.0.0.1", 0)
        .with_token("webui-test-token")
        .read_only(true)
        .with_ui(ui);
    start_serve_with_mcp(serve_config, server)
        .await
        .expect("start test webui server")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webui_shell_and_api_require_auth_and_cookie_login_works() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    let handle = start_test_server(config, true).await;
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let unauthenticated_shell = client
        .get(format!("{base}/ui/"))
        .send()
        .await
        .expect("unauthenticated shell response");
    assert_eq!(unauthenticated_shell.status(), StatusCode::UNAUTHORIZED);

    let unauthenticated_api = client
        .post(format!("{base}/api/drawers"))
        .json(&json!({}))
        .send()
        .await
        .expect("unauthenticated api response");
    assert_eq!(unauthenticated_api.status(), StatusCode::UNAUTHORIZED);
    let unauthenticated_bodyless_api = client
        .post(format!("{base}/api/drawers"))
        .send()
        .await
        .expect("unauthenticated bodyless api response");
    assert_eq!(
        unauthenticated_bodyless_api.status(),
        StatusCode::UNAUTHORIZED
    );

    let login_page = client
        .get(format!("{base}/ui/login"))
        .send()
        .await
        .expect("login page response");
    assert_eq!(login_page.status(), StatusCode::OK);
    assert!(login_page
        .text()
        .await
        .expect("login page text")
        .contains("MemPalace Explorer"));

    let login = client
        .post(format!("{base}/ui/session"))
        .json(&json!({"token": "webui-test-token"}))
        .send()
        .await
        .expect("login response");
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .expect("session cookie")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string();
    assert!(cookie.starts_with("mempalace_ui_token="));

    let shell = client
        .get(format!("{base}/ui/"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await
        .expect("cookie shell response");
    assert_eq!(shell.status(), StatusCode::OK);
    let html = shell.text().await.expect("shell html");
    assert!(html.contains("tab-btn-palace"));
    assert!(html.contains("Search verbatim memories"));

    let bearer_shell = client
        .get(format!("{base}/ui/"))
        .bearer_auth("webui-test-token")
        .send()
        .await
        .expect("bearer shell response");
    assert_eq!(bearer_shell.status(), StatusCode::OK);

    let app_js = client
        .get(format!("{base}/app.js"))
        .bearer_auth("webui-test-token")
        .send()
        .await
        .expect("app.js response");
    assert_eq!(app_js.status(), StatusCode::OK);
    assert!(app_js
        .text()
        .await
        .expect("app js text")
        .contains("/api/drawers"));

    let ping = client
        .post(format!("{base}/api/ping"))
        .bearer_auth("webui-test-token")
        .json(&json!({}))
        .send()
        .await
        .expect("ping response");
    assert_eq!(ping.status(), StatusCode::OK);
    let ping: Value = ping.json().await.expect("ping json");
    assert_eq!(ping["data"]["hub_connected"], true);

    let refusal = client
        .post(format!("{base}/mcp"))
        .bearer_auth("webui-test-token")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "mempalace_add_drawer",
                "arguments": {"wing":"w","room":"r","content":"must not be written"}
            }
        }))
        .send()
        .await
        .expect("read-only refusal response");
    assert_eq!(refusal.status(), StatusCode::OK);
    let refusal: Value = refusal.json().await.expect("refusal json");
    assert_eq!(refusal["error"]["data"]["refusal"], "read_only");

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webui_browse_endpoints_return_real_drawer_data() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    let sentinel = "zephyr webui explorer verbatim drawer sentinel";
    let memory_id = seed_drawer(&config, sentinel);
    let handle = start_test_server(config, true).await;
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let overview = client
        .post(format!("{base}/api/overview"))
        .bearer_auth("webui-test-token")
        .json(&json!({}))
        .send()
        .await
        .expect("overview response");
    assert_eq!(overview.status(), StatusCode::OK);
    let overview: Value = overview.json().await.expect("overview json");
    assert_eq!(overview["ok"], true);
    assert_eq!(
        overview["data"]["taxonomy"]["taxonomy"]["explore"]["notes"],
        1
    );
    assert_eq!(overview["data"]["status"]["total_drawers"], 1);

    let drawers = client
        .post(format!("{base}/api/drawers"))
        .bearer_auth("webui-test-token")
        .json(&json!({"wing":"explore","room":"notes","sort":"recent","limit":10}))
        .send()
        .await
        .expect("drawers response");
    assert_eq!(drawers.status(), StatusCode::OK);
    let drawers: Value = drawers.json().await.expect("drawers json");
    assert_eq!(drawers["ok"], true);
    assert_eq!(drawers["data"]["total"], 1);
    assert_eq!(drawers["data"]["has_more"], false);
    assert_eq!(
        drawers["data"]["drawers"][0]["drawer_id"],
        memory_id.to_string()
    );
    assert_eq!(drawers["data"]["drawers"][0]["wing"], "explore");
    assert_eq!(drawers["data"]["drawers"][0]["room"], "notes");
    assert_eq!(drawers["data"]["drawers"][0]["content"], sentinel);

    let drawer = client
        .post(format!("{base}/api/drawer"))
        .bearer_auth("webui-test-token")
        .json(&json!({"drawer_id": memory_id}))
        .send()
        .await
        .expect("drawer response");
    assert_eq!(drawer.status(), StatusCode::OK);
    let drawer: Value = drawer.json().await.expect("drawer json");
    assert_eq!(drawer["ok"], true);
    assert_eq!(drawer["data"]["content"], sentinel);

    let search = client
        .post(format!("{base}/api/search"))
        .bearer_auth("webui-test-token")
        .json(&json!({"query":"zephyr","strategy":"lexical","wing":"explore","limit":5}))
        .send()
        .await
        .expect("search response");
    assert_eq!(search.status(), StatusCode::OK);
    let search: Value = search.json().await.expect("search json");
    assert_eq!(search["ok"], true);
    assert_eq!(search["data"]["results"][0]["text"], sentinel);
    assert_eq!(search["data"]["results"][0]["wing"], "explore");

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webui_routes_are_disabled_without_ui_flag() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    let handle = start_test_server(config, false).await;
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let shell = client
        .get(format!("{base}/ui/"))
        .bearer_auth("webui-test-token")
        .send()
        .await
        .expect("disabled shell response");
    assert_eq!(shell.status(), StatusCode::NOT_FOUND);
    let api = client
        .post(format!("{base}/api/drawers"))
        .bearer_auth("webui-test-token")
        .json(&json!({}))
        .send()
        .await
        .expect("disabled api response");
    assert_eq!(api.status(), StatusCode::NOT_FOUND);

    handle.shutdown().await;
}
