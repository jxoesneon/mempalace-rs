use std::sync::Arc;

use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::mcp_server::McpServer;
use mempalace_rs::serve::{start_serve_with_mcp, ServeConfig};
use mempalace_rs::vector_storage::VectorStorage;
use reqwest::StatusCode;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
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

fn seed_passive_bridge_room(config: &MempalaceConfig) {
    std::fs::create_dir_all(config.palace_dir()).expect("create palace dir");
    let conn = Connection::open(config.vectors_db_path()).expect("open vectors db");
    VectorStorage::ensure_schema(&conn).expect("ensure vectors schema");
    for (wing, hall, date) in [
        ("alpha", "hall_alpha", "2024-01-02"),
        ("beta", "hall_beta", "2024-01-03"),
    ] {
        let metadata = json!({
            "wing": wing,
            "room": "shared",
            "hall": hall,
            "date": date,
        })
        .to_string();
        conn.execute(
            "INSERT INTO memories (text_content, wing, room, source_file, valid_from, importance_score, metadata_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                format!("{wing} shared passive bridge memory"),
                wing,
                "shared",
                format!("{wing}/shared.md"),
                1_700_000_000i64,
                5.0f64,
                metadata,
            ],
        )
        .expect("insert passive bridge memory");
    }
}

fn memory_count(config: &MempalaceConfig) -> i64 {
    let conn =
        Connection::open_with_flags(config.vectors_db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open vectors db read-only");
    conn.query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .expect("count memories")
}

fn sqlite_table_exists(config: &MempalaceConfig, table: &str) -> bool {
    let conn =
        Connection::open_with_flags(config.vectors_db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open vectors db read-only");
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        params![table],
        |_| Ok(()),
    )
    .optional()
    .expect("probe sqlite schema")
    .is_some()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webui_post_parser_rejects_attack_surface_and_oversized_bodies() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    let handle = start_test_server(config, true).await;
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let cases: &[(&str, &str)] = &[
        ("[]", "object"),
        ("true", "object"),
        ("\"scalar\"", "object"),
        ("{\"filter\":{\"nested\":true}}", "nested"),
        ("{\"filter\":[\"nested\"]}", "nested"),
        ("{\"a\":1,\"a\":2}", "duplicate"),
        ("{\"a\":\"\\uD800\"}", "surrogate"),
        ("{\"a\":1} trailing", "trailing"),
        ("{\"a\":\"unterminated", "unterminated"),
    ];
    for (body, expected_error) in cases {
        let response = client
            .post(format!("{base}/api/drawers"))
            .bearer_auth("webui-test-token")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(*body)
            .send()
            .await
            .expect("attack response");
        assert_eq!(response.status(), StatusCode::OK);
        let payload: Value = response.json().await.expect("attack json");
        assert_eq!(payload["ok"], false, "body {body} was accepted");
        assert!(
            payload["error"]
                .as_str()
                .unwrap_or_default()
                .contains(expected_error),
            "error for {body} did not mention {expected_error}: {payload}"
        );
    }

    for content_type in ["text/plain", "application/x-www-form-urlencoded"] {
        let response = client
            .post(format!("{base}/api/drawers"))
            .bearer_auth("webui-test-token")
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body("{}")
            .send()
            .await
            .expect("wrong content-type response");
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let missing_content_type = client
        .post(format!("{base}/api/drawers"))
        .bearer_auth("webui-test-token")
        .body("{}")
        .send()
        .await
        .expect("missing content-type response");
    assert_eq!(
        missing_content_type.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    let oversized = format!("{{\"pad\":\"{}\"}}", "x".repeat(300 * 1024));
    let response = client
        .post(format!("{base}/api/drawers"))
        .bearer_auth("webui-test-token")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(oversized)
        .send()
        .await
        .expect("oversized response");
    let payload: Value = response.json().await.expect("oversized json");
    assert_eq!(payload["ok"], false);
    assert!(payload["error"]
        .as_str()
        .unwrap_or_default()
        .contains("exceeds"));

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webui_drawers_reject_huge_offsets_without_panicking() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    seed_drawer(&config, "pagination sentinel");
    let handle = start_test_server(config, true).await;
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    for offset in [u64::MAX, i64::MAX as u64] {
        let response = client
            .post(format!("{base}/api/drawers"))
            .bearer_auth("webui-test-token")
            .json(&json!({"offset": offset}))
            .send()
            .await
            .expect("huge offset response");
        assert_eq!(response.status(), StatusCode::OK);
        let payload: Value = response.json().await.expect("huge offset json");
        assert_eq!(payload["ok"], false, "offset {offset} was accepted");
        assert!(payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("offset exceeds"));

        let response = client
            .post(format!("{base}/api/drawers"))
            .bearer_auth("webui-test-token")
            .json(&json!({"offset": offset.to_string()}))
            .send()
            .await
            .expect("huge string offset response");
        let payload: Value = response.json().await.expect("huge string offset json");
        assert_eq!(payload["ok"], false, "string offset {offset} was accepted");

        let response = client
            .get(format!("{base}/api/drawers?offset={offset}"))
            .bearer_auth("webui-test-token")
            .send()
            .await
            .expect("huge GET offset response");
        let payload: Value = response.json().await.expect("huge GET offset json");
        assert_eq!(payload["ok"], false, "GET offset {offset} was accepted");
    }

    let still_alive = client
        .post(format!("{base}/api/drawers"))
        .bearer_auth("webui-test-token")
        .json(&json!({"limit": 1}))
        .send()
        .await
        .expect("post-probe response");
    let payload: Value = still_alive.json().await.expect("post-probe json");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["data"]["total"], 1);

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webui_tunnels_derive_passive_bridge_rooms() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    seed_passive_bridge_room(&config);
    let handle = start_test_server(config.clone(), true).await;
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/api/tunnels"))
        .bearer_auth("webui-test-token")
        .json(&json!({"wing_a":"alpha","wing_b":"beta"}))
        .send()
        .await
        .expect("passive tunnels response");
    assert_eq!(response.status(), StatusCode::OK);
    let payload: Value = response.json().await.expect("passive tunnels json");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["data"]["total"], 1);
    assert_eq!(payload["data"]["count"], 1);
    let tunnel = &payload["data"]["tunnels"][0];
    assert_eq!(tunnel["room"], "shared");
    assert_eq!(tunnel["wings"], json!(["alpha", "beta"]));
    assert_eq!(tunnel["halls"], json!(["hall_alpha", "hall_beta"]));
    assert_eq!(tunnel["count"], 2);
    assert_eq!(tunnel["recent"], "2024-01-03");

    let explicit_response = client
        .post(format!("{base}/api/tunnels"))
        .bearer_auth("webui-test-token")
        .json(&json!({}))
        .send()
        .await
        .expect("explicit tunnels response");
    let explicit_payload: Value = explicit_response
        .json()
        .await
        .expect("explicit tunnels json");
    assert_eq!(explicit_payload["ok"], true);
    assert_eq!(explicit_payload["data"]["total"], 0);

    let conn = Connection::open(config.vectors_db_path()).expect("open vectors db");
    conn.execute(
        "INSERT INTO memories (text_content, wing, room, source_file, valid_from, importance_score)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            "post-start traversal probe",
            "alpha",
            "post_start",
            "alpha/post_start.md",
            1_700_000_000i64,
            5.0f64,
        ],
    )
    .expect("insert post-start room");
    drop(conn);

    let traversal = client
        .post(format!("{base}/api/tunnels"))
        .bearer_auth("webui-test-token")
        .json(&json!({"start_room":"shared","max_hops":1}))
        .send()
        .await
        .expect("traversal response");
    let traversal_payload: Value = traversal.json().await.expect("traversal json");
    assert_eq!(traversal_payload["ok"], true);
    assert!(traversal_payload["data"].is_array());
    assert_eq!(traversal_payload["data"][0]["room"], "shared");
    assert_eq!(traversal_payload["data"][0]["hop"], 0);
    assert!(
        traversal_payload["data"]
            .as_array()
            .expect("traversal rows")
            .iter()
            .any(|row| row["room"] == "post_start"
                && row["hop"] == 1
                && row["connected_via"] == json!(["alpha"])),
        "fresh post-start room missing from traversal: {traversal_payload}"
    );

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webui_readonly_overview_and_diary_do_not_mutate_storage() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    std::fs::create_dir_all(config.palace_dir()).expect("create palace dir");
    let vectors = Connection::open(config.vectors_db_path()).expect("open vectors db");
    VectorStorage::ensure_schema(&vectors).expect("ensure vectors schema");
    drop(vectors);
    let legacy = Connection::open(config.diary_db_path()).expect("open legacy diary db");
    legacy
        .execute(
            "CREATE TABLE diary_entries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                agent TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )",
            [],
        )
        .expect("create legacy diary schema");
    legacy
        .execute(
            "INSERT INTO diary_entries (agent, content, timestamp) VALUES (?1, ?2, ?3)",
            params![
                "tester",
                "legacy diary must not migrate during read-only explore",
                "2024-01-01T00:00:00Z"
            ],
        )
        .expect("insert legacy diary row");
    drop(legacy);

    let handle = start_test_server(config.clone(), true).await;
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();
    assert_eq!(memory_count(&config), 0);
    assert!(!sqlite_table_exists(&config, "tunnels"));

    let overview = client
        .post(format!("{base}/api/overview"))
        .bearer_auth("webui-test-token")
        .json(&json!({}))
        .send()
        .await
        .expect("overview response");
    let overview_payload: Value = overview.json().await.expect("overview json");
    assert_eq!(overview_payload["ok"], true);
    assert!(
        !sqlite_table_exists(&config, "tunnels"),
        "read-only overview created the tunnels table"
    );

    let diary = client
        .post(format!("{base}/api/diary"))
        .bearer_auth("webui-test-token")
        .json(&json!({"agent_name":"tester","last_n":10}))
        .send()
        .await
        .expect("diary response");
    let diary_payload: Value = diary.json().await.expect("diary json");
    assert_eq!(diary_payload["ok"], true);
    assert_eq!(diary_payload["data"]["result"]["total"], 0);
    assert_eq!(
        memory_count(&config),
        0,
        "read-only diary migrated legacy rows into memories"
    );
    assert!(
        !config
            .config_dir
            .join("diary_palace_migration.json")
            .exists(),
        "read-only diary wrote migration bookkeeping"
    );

    handle.shutdown().await;
}

fn fts_row_count(config: &MempalaceConfig) -> i64 {
    let conn =
        Connection::open_with_flags(config.vectors_db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open vectors db read-only");
    conn.query_row("SELECT COUNT(*) FROM memories_fts", [], |row| row.get(0))
        .expect("count memories_fts")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webui_readonly_lexical_search_does_not_repair_fts_drift() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    seed_drawer(&config, "zephyr read-only drift needle");
    let conn = Connection::open(config.vectors_db_path()).expect("open vectors db");
    conn.execute("DELETE FROM memories_fts", [])
        .expect("wipe memories_fts");
    drop(conn);
    assert_eq!(fts_row_count(&config), 0);

    let handle = start_test_server(config.clone(), true).await;
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/search"))
        .bearer_auth("webui-test-token")
        .json(&json!({"query":"zephyr","strategy":"lexical","limit":5}))
        .send()
        .await
        .expect("read-only lexical search response");
    assert_eq!(response.status(), StatusCode::OK);
    let payload: Value = response
        .json()
        .await
        .expect("read-only lexical search json");
    assert_eq!(payload["ok"], true);
    assert_eq!(
        fts_row_count(&config),
        0,
        "read-only lexical search repaired memories_fts drift"
    );

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webui_readonly_vector_search_does_not_create_or_label_schema() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let config = test_config(&tempdir);
    std::fs::create_dir_all(config.palace_dir()).expect("create palace dir");
    let conn = Connection::open(config.vectors_db_path()).expect("open vectors db");
    conn.execute_batch(
        "CREATE TABLE memories (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            text_content TEXT NOT NULL,
            wing TEXT NOT NULL,
            room TEXT NOT NULL
        );",
    )
    .expect("create minimal legacy memories table");
    drop(conn);

    let handle = start_test_server(config.clone(), true).await;
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/search"))
        .bearer_auth("webui-test-token")
        .json(&json!({"query":"zephyr","strategy":"vector","limit":5}))
        .send()
        .await
        .expect("read-only vector search response");
    assert_eq!(response.status(), StatusCode::OK);
    let payload: Value = response.json().await.expect("read-only vector search json");
    assert_eq!(payload["ok"], true);
    assert!(
        !sqlite_table_exists(&config, "palace_meta"),
        "read-only vector search created palace_meta"
    );
    assert!(
        !sqlite_table_exists(&config, "memories_fts"),
        "read-only vector search created memories_fts"
    );
    assert!(
        !sqlite_table_exists(&config, "vector_backend_rows"),
        "read-only vector search created sqlite_exact vector schema"
    );

    handle.shutdown().await;
}
