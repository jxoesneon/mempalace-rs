use anyhow::Result;
use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::dialect::AAAK_VERSION;
use mempalace_rs::mcp_server::{McpServer, SUPPORTED_PROTOCOL_VERSIONS};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

struct HomeGuard {
    prev: Option<std::ffi::OsString>,
}

impl HomeGuard {
    fn set(path: &std::path::Path) -> Self {
        let prev = std::env::var_os("HOME");
        std::env::set_var("HOME", path);
        Self { prev }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }
}

fn setup_server_dir() -> (MempalaceConfig, tempfile::TempDir) {
    let temp_dir = tempfile::tempdir().unwrap();
    let config = MempalaceConfig::new(Some(temp_dir.path().to_path_buf()));
    (config, temp_dir)
}

async fn setup_server() -> Result<(Arc<McpServer>, tempfile::TempDir)> {
    let (config, td) = setup_server_dir();
    let server = Arc::new(McpServer::new(config).await?);
    Ok((server, td))
}

async fn call_tool(server: &Arc<McpServer>, name: &str, arguments: Value) -> Result<Value> {
    let raw = server
        .handle_tools_call(Some(json!({ "name": name, "arguments": arguments })))
        .await?;
    let text = raw["content"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Tool response missing text content for {name}"))?;
    Ok(serde_json::from_str(text)?)
}

async fn rpc_call(server: &Arc<McpServer>, payload: Value) -> Option<Value> {
    let line = serde_json::to_string(&payload).unwrap();
    let resp = server.process_json_rpc_line(&line).await?;
    Some(serde_json::from_str(&resp).unwrap())
}

#[tokio::test]
async fn test_protocol_version_negotiation_and_jsonrpc_hygiene() -> Result<()> {
    let (server, _td) = setup_server().await?;

    // Every advertised upstream version is echoed verbatim.
    for version in SUPPORTED_PROTOCOL_VERSIONS {
        let resp = rpc_call(
            &server,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": version }
            }),
        )
        .await
        .expect("initialize must respond");
        assert!(resp.get("error").is_none());
        assert_eq!(resp["result"]["protocolVersion"], *version);
        assert_eq!(resp["result"]["serverInfo"]["name"], "mempalace-rs");
    }

    // Omitted protocolVersion defaults to the baseline 2024-11-05.
    let resp = rpc_call(
        &server,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize" }),
    )
    .await
    .unwrap();
    assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");

    // Unsupported future version negotiates to latest supported.
    let resp = rpc_call(
        &server,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "initialize",
            "params": { "protocolVersion": "2099-01-01" }
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        resp["result"]["protocolVersion"],
        SUPPORTED_PROTOCOL_VERSIONS[0]
    );

    // ping -> {}
    let ping = rpc_call(
        &server,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" }),
    )
    .await
    .unwrap();
    assert!(ping.get("error").is_none());
    assert_eq!(ping["result"], json!({}));

    // Unknown method -> JSON-RPC -32601
    let unknown = rpc_call(
        &server,
        json!({ "jsonrpc": "2.0", "id": 5, "method": "does/not/exist" }),
    )
    .await
    .unwrap();
    assert_eq!(unknown["error"]["code"], -32601);
    assert!(unknown["error"]["message"]
        .as_str()
        .unwrap()
        .contains("does/not/exist"));
    assert_eq!(unknown["id"], 5);

    // Malformed JSON -> -32700 Parse error
    let parse_err_raw = server
        .process_json_rpc_line("{not valid json")
        .await
        .expect("parse error must respond");
    let parse_err: Value = serde_json::from_str(&parse_err_raw)?;
    assert_eq!(parse_err["error"]["code"], -32700);

    // Invalid JSON-RPC envelope (wrong version) -> -32600
    let invalid_ver = rpc_call(
        &server,
        json!({ "jsonrpc": "1.0", "id": 6, "method": "ping" }),
    )
    .await
    .unwrap();
    assert_eq!(invalid_ver["error"]["code"], -32600);

    // Invalid JSON-RPC envelope (non-string method) -> -32600
    let invalid_method = rpc_call(&server, json!({ "jsonrpc": "2.0", "id": 7, "method": 42 }))
        .await
        .unwrap();
    assert_eq!(invalid_method["error"]["code"], -32600);

    // Non-object JSON -> -32600
    let non_obj_raw = server
        .process_json_rpc_line("[1, 2, 3]")
        .await
        .expect("invalid request must respond");
    let non_obj: Value = serde_json::from_str(&non_obj_raw)?;
    assert_eq!(non_obj["error"]["code"], -32600);

    // Notifications receive no response.
    assert!(rpc_call(
        &server,
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
    )
    .await
    .is_none());
    assert!(
        rpc_call(&server, json!({ "jsonrpc": "2.0", "method": "ping" }))
            .await
            .is_none()
    );
    assert!(rpc_call(
        &server,
        json!({ "jsonrpc": "2.0", "id": 8, "method": "notifications/cancelled" })
    )
    .await
    .is_none());

    // Malformed tools/call params -> -32602
    let bad_call = rpc_call(
        &server,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": 123, "arguments": {} }
        }),
    )
    .await
    .unwrap();
    assert_eq!(bad_call["error"]["code"], -32602);

    let bad_args = rpc_call(
        &server,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "mempalace_status", "arguments": "nope" }
        }),
    )
    .await
    .unwrap();
    assert_eq!(bad_args["error"]["code"], -32602);

    Ok(())
}

#[tokio::test]
async fn test_tools_list_advertises_upstream_names_and_core_tools() -> Result<()> {
    let (server, _td) = setup_server().await?;
    let resp = rpc_call(
        &server,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await
    .unwrap();

    let tools = resp["result"]["tools"].as_array().unwrap();
    let names: std::collections::HashSet<&str> =
        tools.iter().map(|t| t["name"].as_str().unwrap()).collect();

    for required in [
        "mempalace_status",
        "mempalace_list_wings",
        "mempalace_list_rooms",
        "mempalace_get_taxonomy",
        "mempalace_search",
        "mempalace_check_duplicate",
        "mempalace_get_aaak_spec",
        "mempalace_traverse",
        "mempalace_traverse_graph",
        "mempalace_find_tunnels",
        "mempalace_graph_stats",
        "mempalace_add_drawer",
        "mempalace_get_drawer",
        "mempalace_get_drawers",
        "mempalace_list_drawers",
        "mempalace_update_drawer",
        "mempalace_delete_drawer",
        "mempalace_delete_drawers",
        "mempalace_delete_by_source",
        "mempalace_kg_query",
        "mempalace_kg_add",
        "mempalace_kg_invalidate",
        "mempalace_kg_supersede",
        "mempalace_kg_timeline",
        "mempalace_kg_stats",
        "mempalace_diary_write",
        "mempalace_diary_read",
        "mempalace_prune",
        "mempalace_checkpoint",
        "mempalace_reconnect",
    ] {
        assert!(names.contains(required), "missing tool {required}");
    }

    // Verify upstream-style schema properties are advertised cleanly.
    let schema_of = |tool_name: &str| -> &Value {
        &tools
            .iter()
            .find(|t| t["name"].as_str() == Some(tool_name))
            .unwrap()["inputSchema"]
    };

    assert!(schema_of("mempalace_search")["properties"]
        .get("limit")
        .is_some());
    assert!(schema_of("mempalace_search")["properties"]
        .get("n_results")
        .is_some());
    assert!(schema_of("mempalace_check_duplicate")["properties"]
        .get("content")
        .is_some());
    assert!(schema_of("mempalace_check_duplicate")["properties"]
        .get("text")
        .is_some());
    assert!(schema_of("mempalace_delete_drawer")["properties"]
        .get("drawer_id")
        .is_some());
    assert!(schema_of("mempalace_delete_drawer")["properties"]
        .get("memory_id")
        .is_some());
    assert!(schema_of("mempalace_diary_write")["properties"]
        .get("agent_name")
        .is_some());
    assert!(schema_of("mempalace_diary_write")["properties"]
        .get("entry")
        .is_some());
    assert!(schema_of("mempalace_diary_read")["properties"]
        .get("agent_name")
        .is_some());
    assert!(schema_of("mempalace_kg_supersede")["properties"]
        .get("old_object")
        .is_some());
    assert!(schema_of("mempalace_kg_supersede")["properties"]
        .get("new_object")
        .is_some());
    assert!(schema_of("mempalace_kg_query")["properties"]
        .get("as_of")
        .is_some());
    assert!(schema_of("mempalace_kg_add")["properties"]
        .get("source_drawer_id")
        .is_some());
    assert!(schema_of("mempalace_kg_invalidate")["properties"]
        .get("ended")
        .is_some());
    assert!(schema_of("mempalace_kg_timeline")["properties"]
        .get("limit")
        .is_some());
    assert!(schema_of("mempalace_list_drawers")["properties"]
        .get("include_content")
        .is_some());

    Ok(())
}

#[tokio::test]
async fn test_status_taxonomy_and_list_wings_report_real_counts() -> Result<()> {
    let (server, _td) = setup_server().await?;

    // Status AAAK spec matches dialect::AAAK_VERSION (V:3.2).
    let status_empty = call_tool(&server, "mempalace_status", json!({})).await?;
    assert_eq!(status_empty["aaak_spec"], AAAK_VERSION);
    assert_eq!(status_empty["aaak_spec"], "V:3.2");
    assert_eq!(status_empty["total_memories"], 0);
    assert_eq!(status_empty["total_drawers"], 0);

    // Seed 3 drawers in backend/auth (1 room), 1 drawer in backend/db (2nd room),
    // and 2 drawers in frontend/ui (1 room).
    call_tool(
        &server,
        "mempalace_add_drawer",
        json!({ "wing": "backend", "room": "auth", "content": "JWT signing key rotation policy" }),
    )
    .await?;
    call_tool(
        &server,
        "mempalace_add_drawer",
        json!({ "wing": "backend", "room": "auth", "content": "OAuth2 PKCE redirect URI rules" }),
    )
    .await?;
    call_tool(
        &server,
        "mempalace_add_drawer",
        json!({ "wing": "backend", "room": "auth", "content": "Session revocation TTL window" }),
    )
    .await?;
    call_tool(
        &server,
        "mempalace_add_drawer",
        json!({ "wing": "backend", "room": "db", "content": "SQLite WAL checkpoint schedule" }),
    )
    .await?;
    call_tool(
        &server,
        "mempalace_add_drawer",
        json!({ "wing": "frontend", "room": "ui", "content": "Design token spacing grid" }),
    )
    .await?;
    call_tool(
        &server,
        "mempalace_add_drawer",
        json!({ "wing": "frontend", "room": "ui", "content": "Dark mode contrast verification" }),
    )
    .await?;

    let status = call_tool(&server, "mempalace_status", json!({})).await?;
    assert_eq!(status["total_memories"], 6);
    assert_eq!(status["total_drawers"], 6);
    assert_eq!(status["wings"], 2);
    assert_eq!(status["rooms"], 3);

    // list_wings must count DRAWERS (4 and 2), NOT rooms (2 and 1).
    let wings = call_tool(&server, "mempalace_list_wings", json!({})).await?;
    assert_eq!(wings["wings"]["backend"], 4);
    assert_eq!(wings["wings"]["frontend"], 2);
    assert_eq!(wings["capped"], false);

    // get_taxonomy must report real per-room drawer counts, never hardcoded 0.
    let taxonomy = call_tool(&server, "mempalace_get_taxonomy", json!({})).await?;
    assert_eq!(taxonomy["taxonomy"]["backend"]["auth"], 3);
    assert_eq!(taxonomy["taxonomy"]["backend"]["db"], 1);
    assert_eq!(taxonomy["taxonomy"]["frontend"]["ui"], 2);
    assert_eq!(taxonomy["capped"], false);

    Ok(())
}

#[tokio::test]
async fn test_checkpoint_non_empty_dedup_and_diary_aliases() -> Result<()> {
    let _guard = ENV_LOCK.lock().await;
    let diary_home = tempfile::tempdir().unwrap();
    let _home = HomeGuard::set(diary_home.path());

    let (config, _td) = setup_server_dir();
    let unified_diary_db = config.diary_db_path();
    let diary_db = diary_home.path().join(".mempalace").join("diary.db");
    let server = Arc::new(McpServer::new(config).await?);

    // First checkpoint: non-empty items (regression for content/text mismatch crash)
    // plus upstream-style diary payload (agent_name + entry).
    let cp1 = call_tool(
        &server,
        "mempalace_checkpoint",
        json!({
            "items": [
                {
                    "wing": "proj",
                    "room": "decisions",
                    "content": "We selected SQLite WAL mode for embedded durability across restarts."
                },
                {
                    "wing": "proj",
                    "room": "backend",
                    "text": "Legacy text alias item: HTTP timeout defaults to thirty seconds."
                }
            ],
            "diary": {
                "agent_name": "parity-tester",
                "entry": "SESSION:2026-12-27|fixed.checkpoint.bug|★"
            },
            "dedup_threshold": 0.9,
            "created_by": "test-suite"
        }),
    )
    .await?;

    assert_eq!(cp1["status"], "success");
    assert_eq!(cp1["filed_count"], 2);
    assert_eq!(cp1["skipped_count"], 0);
    assert_eq!(cp1["diary_written"], true);

    // Second checkpoint with identical item: dedups cleanly without failing.
    let cp2 = call_tool(
        &server,
        "mempalace_checkpoint",
        json!({
            "items": [
                {
                    "wing": "proj",
                    "room": "decisions",
                    "content": "We selected SQLite WAL mode for embedded durability across restarts."
                }
            ],
            "dedup_threshold": 0.9
        }),
    )
    .await?;
    assert_eq!(cp2["status"], "success");
    assert_eq!(cp2["filed_count"], 0);
    assert_eq!(cp2["skipped_count"], 1);
    assert_eq!(cp2["items"][0]["status"], "skipped_duplicate");

    // Read diary back using upstream agent_name alias.
    let diary_res = call_tool(
        &server,
        "mempalace_diary_read",
        json!({ "agent_name": "parity-tester", "last_n": 5 }),
    )
    .await?;
    let entries = diary_res["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]["content"],
        "SESSION:2026-12-27|fixed.checkpoint.bug|★"
    );

    // Write diary via upstream aliases and read via legacy agent alias.
    call_tool(
        &server,
        "mempalace_diary_write",
        json!({ "agent_name": "parity-tester", "entry": "second entry via entry key" }),
    )
    .await?;
    let diary_legacy = call_tool(
        &server,
        "mempalace_diary_read",
        json!({ "agent": "parity-tester", "last_n": 5 }),
    )
    .await?;
    let entries2 = diary_legacy["entries"].as_array().unwrap();
    assert_eq!(entries2.len(), 2);
    assert_eq!(entries2[1]["content"], "second entry via entry key");
    assert!(
        unified_diary_db.exists(),
        "MCP diary must be written to unified config diary_db_path"
    );
    assert!(
        !diary_db.exists(),
        "MCP diary must use unified config path, not $HOME/.mempalace/diary.db"
    );

    Ok(())
}

#[tokio::test]
async fn test_search_check_duplicate_delete_and_traverse_aliases() -> Result<()> {
    let (server, _td) = setup_server().await?;

    let a1 = call_tool(
        &server,
        "mempalace_add_drawer",
        json!({
            "wing": "alpha",
            "room": "shared",
            "content": "Rust ownership eliminates data races at compile time.",
            "added_by": "alice"
        }),
    )
    .await?;
    assert_eq!(a1["added_by"], "alice");
    let id1_str = a1["drawer_id"].as_str().unwrap().to_string();

    let a2 = call_tool(
        &server,
        "mempalace_add_drawer",
        json!({
            "wing": "beta",
            "room": "shared",
            "content": "Python asyncio runs coroutines on a single-threaded event loop.",
            "from_agent": "bob"
        }),
    )
    .await?;
    assert_eq!(a2["added_by"], "bob");
    let id2_int = a2["memory_id"].as_i64().unwrap();

    call_tool(
        &server,
        "mempalace_add_drawer",
        json!({ "wing": "beta", "room": "testing", "content": "Property testing finds edge cases." }),
    )
    .await?;

    // mempalace_search accepts limit and legacy n_results.
    let s_limit = call_tool(
        &server,
        "mempalace_search",
        json!({ "query": "ownership data races", "limit": 1 }),
    )
    .await?;
    assert_eq!(s_limit["results"].as_array().unwrap().len(), 1);

    let s_n = call_tool(
        &server,
        "mempalace_search",
        json!({ "query": "ownership data races", "n_results": 2 }),
    )
    .await?;
    assert_eq!(s_n["results"].as_array().unwrap().len(), 2);

    // max_distance filters distant hits.
    let s_strict = call_tool(
        &server,
        "mempalace_search",
        json!({
            "query": "ownership data races",
            "limit": 5,
            "max_distance": 0.01
        }),
    )
    .await?;
    assert!(s_strict.get("filtered_by_max_distance").is_some());

    // mempalace_check_duplicate accepts content and legacy text.
    let dup_content = call_tool(
        &server,
        "mempalace_check_duplicate",
        json!({
            "content": "Rust ownership eliminates data races at compile time.",
            "threshold": 0.9
        }),
    )
    .await?;
    assert_eq!(dup_content["is_duplicate"], true);

    let dup_text = call_tool(
        &server,
        "mempalace_check_duplicate",
        json!({
            "text": "Rust ownership eliminates data races at compile time.",
            "threshold": 0.9
        }),
    )
    .await?;
    assert_eq!(dup_text["is_duplicate"], true);

    // mempalace_traverse matches mempalace_traverse_graph.
    let trav1 = call_tool(
        &server,
        "mempalace_traverse",
        json!({ "start_room": "shared", "max_hops": 2 }),
    )
    .await?;
    let trav2 = call_tool(
        &server,
        "mempalace_traverse_graph",
        json!({ "start_room": "shared", "max_hops": 2 }),
    )
    .await?;
    assert_eq!(trav1, trav2);
    assert!(trav1["connected"]
        .as_array()
        .unwrap()
        .contains(&json!("testing")));

    // delete_drawer accepts string drawer_id and integer memory_id.
    let d1 = call_tool(
        &server,
        "mempalace_delete_drawer",
        json!({ "drawer_id": id1_str }),
    )
    .await?;
    assert_eq!(d1["status"], "success");

    let d2 = call_tool(
        &server,
        "mempalace_delete_drawer",
        json!({ "memory_id": id2_int }),
    )
    .await?;
    assert_eq!(d2["status"], "success");

    Ok(())
}

#[tokio::test]
async fn test_drawer_crud_bulk_and_delete_by_source() -> Result<()> {
    let (server, _td) = setup_server().await?;

    let d1 = call_tool(
        &server,
        "mempalace_add_drawer",
        json!({
            "wing": "docs",
            "room": "api",
            "content": "Initial API contract v1",
            "source_file": "/repo/docs/api.md"
        }),
    )
    .await?;
    let d2 = call_tool(
        &server,
        "mempalace_add_drawer",
        json!({
            "wing": "docs",
            "room": "api",
            "content": "Second API contract entry",
            "source_file": "/repo/docs/api.md"
        }),
    )
    .await?;
    let d_protected = call_tool(
        &server,
        "mempalace_add_drawer",
        json!({
            "wing": "audit",
            "room": "log",
            "content": "Protected audit record",
            "source_file": "/repo/docs/api.md"
        }),
    )
    .await?;

    let id1 = d1["drawer_id"].as_str().unwrap().to_string();
    let id2 = d2["drawer_id"].as_str().unwrap().to_string();
    let id_prot = d_protected["drawer_id"].as_str().unwrap().to_string();

    // get_drawer
    let fetched = call_tool(&server, "mempalace_get_drawer", json!({ "drawer_id": id1 })).await?;
    assert_eq!(fetched["content"], "Initial API contract v1");
    assert_eq!(fetched["wing"], "docs");
    assert_eq!(fetched["room"], "api");
    assert_eq!(fetched["metadata"]["source_file"], "/repo/docs/api.md");

    // get_drawer missing -> Err
    assert!(call_tool(
        &server,
        "mempalace_get_drawer",
        json!({ "drawer_id": "999999" })
    )
    .await
    .is_err());

    // get_drawers bulk (preserves order, counts missing errors)
    let bulk_get = call_tool(
        &server,
        "mempalace_get_drawers",
        json!({ "drawer_ids": [id2, "999999", id1] }),
    )
    .await?;
    assert_eq!(bulk_get["found"], 2);
    assert_eq!(bulk_get["errors"], 1);
    let results = bulk_get["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["drawer_id"], id2);
    assert!(results[1].get("error").is_some());
    assert_eq!(results[2]["drawer_id"], id1);

    // get_drawers rejects empty list
    assert!(call_tool(
        &server,
        "mempalace_get_drawers",
        json!({ "drawer_ids": [] })
    )
    .await
    .is_err());

    // list_drawers pagination + include_content + filters
    let list_p1 = call_tool(
        &server,
        "mempalace_list_drawers",
        json!({ "wing": "docs", "room": "api", "limit": 1, "offset": 0, "sort": "storage", "include_content": true }),
    )
    .await?;
    assert_eq!(list_p1["total"], 2);
    assert_eq!(list_p1["count"], 1);
    assert_eq!(list_p1["drawers"][0]["drawer_id"], id1);
    assert_eq!(list_p1["drawers"][0]["content"], "Initial API contract v1");

    let list_p2 = call_tool(
        &server,
        "mempalace_list_drawers",
        json!({ "wing": "docs", "room": "api", "limit": 1, "offset": 1, "sort": "storage", "include_content": false }),
    )
    .await?;
    assert_eq!(list_p2["drawers"][0]["drawer_id"], id2);
    assert!(list_p2["drawers"][0].get("content").is_none());
    assert!(list_p2["drawers"][0]["content_preview"].is_string());

    // update_drawer (content + wing + room)
    let updated = call_tool(
        &server,
        "mempalace_update_drawer",
        json!({
            "drawer_id": id1,
            "content": "Updated GraphQL schema contract v2 with federation",
            "wing": "specs",
            "room": "graphql"
        }),
    )
    .await?;
    assert_eq!(updated["status"], "success");
    assert_eq!(updated["wing"], "specs");
    assert_eq!(updated["room"], "graphql");

    let refetched = call_tool(&server, "mempalace_get_drawer", json!({ "drawer_id": id1 })).await?;
    assert_eq!(
        refetched["content"],
        "Updated GraphQL schema contract v2 with federation"
    );
    assert_eq!(refetched["wing"], "specs");
    assert_eq!(refetched["room"], "graphql");

    let search_updated = call_tool(
        &server,
        "mempalace_search",
        json!({ "query": "GraphQL federation contract", "wing": "specs", "limit": 2 }),
    )
    .await?;
    assert!(search_updated["results"][0]["text"]
        .as_str()
        .unwrap()
        .contains("GraphQL"));

    // delete_by_source dry_run=true default does not delete anything
    let dry = call_tool(
        &server,
        "mempalace_delete_by_source",
        json!({ "source_file": "/repo/docs/api.md" }),
    )
    .await?;
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["matched"], 3);
    assert_eq!(dry["deleted"], 0);
    assert_eq!(dry["skipped_protected"], 1);

    // delete_by_source dry_run=false removes non-protected rows and skips protected wing
    let committed = call_tool(
        &server,
        "mempalace_delete_by_source",
        json!({ "source_file": "/repo/docs/api.md", "dry_run": false }),
    )
    .await?;
    assert_eq!(committed["dry_run"], false);
    assert_eq!(committed["deleted"], 2);
    assert_eq!(committed["skipped_protected"], 1);

    // Protected audit drawer remains intact.
    let still_there = call_tool(
        &server,
        "mempalace_get_drawer",
        json!({ "drawer_id": id_prot }),
    )
    .await?;
    assert_eq!(still_there["wing"], "audit");

    // delete_drawers bulk (valid + missing + protected)
    let d3 = call_tool(
        &server,
        "mempalace_add_drawer",
        json!({ "wing": "tmp", "room": "scratch", "content": "Disposable note" }),
    )
    .await?;
    let id3 = d3["drawer_id"].as_str().unwrap().to_string();

    let bulk_del = call_tool(
        &server,
        "mempalace_delete_drawers",
        json!({ "drawer_ids": [id3, "999999", id_prot] }),
    )
    .await?;
    assert_eq!(bulk_del["deleted"], 1);
    assert_eq!(bulk_del["errors"], 2);

    // Empty delete_drawers list rejected
    assert!(call_tool(
        &server,
        "mempalace_delete_drawers",
        json!({ "drawer_ids": [] })
    )
    .await
    .is_err());

    Ok(())
}

#[tokio::test]
async fn test_kg_supersede_as_of_provenance_and_timeline_pagination() -> Result<()> {
    let (server, _td) = setup_server().await?;

    // Add initial fact with provenance and valid_from.
    let add = call_tool(
        &server,
        "mempalace_kg_add",
        json!({
            "subject": "App",
            "predicate": "uses_model",
            "object": "model-v1",
            "valid_from": "2026-01-01",
            "source_drawer_id": "42",
            "source_file": "/notes/arch.md"
        }),
    )
    .await?;
    assert_eq!(add["status"], "success");

    // Supersede at exact boundary 2026-06-01.
    let sup = call_tool(
        &server,
        "mempalace_kg_supersede",
        json!({
            "subject": "App",
            "predicate": "uses_model",
            "old_object": "model-v1",
            "new_object": "model-v2",
            "at": "2026-06-01"
        }),
    )
    .await?;
    assert_eq!(sup["success"], true);
    assert_eq!(sup["at"], "2026-06-01");

    // Before boundary -> only model-v1.
    let before = call_tool(
        &server,
        "mempalace_kg_query",
        json!({ "entity": "App", "as_of": "2026-03-15", "direction": "outgoing" }),
    )
    .await?;
    let before_objs: Vec<&str> = before["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["object"].as_str().unwrap())
        .collect();
    assert_eq!(before_objs, vec!["model-v1"]);
    assert_eq!(before["results"][0]["source_drawer_id"], "42");

    // At boundary -> ONLY model-v2 (half-open interval prevents overlap).
    let at_boundary = call_tool(
        &server,
        "mempalace_kg_query",
        json!({ "entity": "App", "as_of": "2026-06-01", "direction": "outgoing" }),
    )
    .await?;
    let at_objs: Vec<&str> = at_boundary["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["object"].as_str().unwrap())
        .collect();
    assert_eq!(at_objs, vec!["model-v2"]);

    // Invalidate model-v2 with explicit ended date.
    let inv = call_tool(
        &server,
        "mempalace_kg_invalidate",
        json!({
            "subject": "App",
            "predicate": "uses_model",
            "object": "model-v2",
            "ended": "2026-12-01"
        }),
    )
    .await?;
    assert_eq!(inv["success"], true);
    assert_eq!(inv["matched"], 1);
    assert_eq!(inv["ended"], "2026-12-01");

    // Invalidating again matches nothing.
    let inv_again = call_tool(
        &server,
        "mempalace_kg_invalidate",
        json!({
            "subject": "App",
            "predicate": "uses_model",
            "object": "model-v2",
            "ended": "2026-12-02"
        }),
    )
    .await?;
    assert_eq!(inv_again["success"], false);
    assert_eq!(inv_again["matched"], 0);

    // Timeline supports optional entity and pagination.
    let tl_page = call_tool(
        &server,
        "mempalace_kg_timeline",
        json!({ "limit": 1, "offset": 0 }),
    )
    .await?;
    assert_eq!(tl_page["total"], 2);
    assert_eq!(tl_page["count"], 1);

    let tl_page2 = call_tool(
        &server,
        "mempalace_kg_timeline",
        json!({ "entity": "App", "limit": 1, "offset": 1 }),
    )
    .await?;
    assert_eq!(tl_page2["total"], 2);
    assert_eq!(tl_page2["count"], 1);
    assert_eq!(tl_page2["timeline"][0]["object"], "model-v2");

    Ok(())
}

#[tokio::test]
async fn test_reconnect_reloads_external_sqlite_writes() -> Result<()> {
    let (config, _td) = setup_server_dir();
    let db_path = config.vectors_db_path();
    let server = Arc::new(McpServer::new(config).await?);

    // Ensure DB initialized via a normal drawer add.
    call_tool(
        &server,
        "mempalace_add_drawer",
        json!({ "wing": "core", "room": "init", "content": "Initial memory" }),
    )
    .await?;

    // Simulate an external CLI/script inserting directly into vectors.db without updating HNSW.
    let conn = rusqlite::Connection::open(&db_path)?;
    let now = chrono::Utc::now().timestamp();
    conn.execute(
        "INSERT INTO memories (text_content, wing, room, source_file, source_mtime, valid_from, last_accessed, access_count, importance_score)
         VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?4, 0, 5.0)",
        rusqlite::params!["External rocket launch checklist", "ops", "launch", now],
    )?;
    drop(conn);

    let rec = call_tool(&server, "mempalace_reconnect", json!({})).await?;
    assert_eq!(rec["status"], "success");
    assert_eq!(rec["reconnected"], true);
    assert_eq!(rec["total_memories"], 2);
    assert_eq!(rec["repaired"], 1);

    let wings = call_tool(&server, "mempalace_list_wings", json!({})).await?;
    assert_eq!(wings["wings"]["ops"], 1);

    let found = call_tool(
        &server,
        "mempalace_search",
        json!({ "query": "rocket launch checklist", "wing": "ops", "limit": 1 }),
    )
    .await?;
    assert!(found["results"][0]["text"]
        .as_str()
        .unwrap()
        .contains("rocket launch"));

    Ok(())
}
