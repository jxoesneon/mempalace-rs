use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

struct LightServer {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl LightServer {
    fn spawn(config_dir: &std::path::Path) -> Self {
        let binary = env!("CARGO_BIN_EXE_mempalace-light-mcp");
        let mut child = Command::new(binary)
            .arg("--config-dir")
            .arg(config_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mempalace-light-mcp");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{}", serde_json::to_string(&request).unwrap()).unwrap();
        self.stdin.flush().unwrap();

        let mut line = String::new();
        self.stdout
            .read_line(&mut line)
            .expect("read JSON-RPC response");
        assert!(!line.is_empty(), "server closed stdout for {method}");
        let response: Value = serde_json::from_str(&line).expect("response is JSON");
        assert_eq!(response["id"], id);
        response
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        );
        assert!(
            response.get("error").is_none(),
            "tool {name} returned JSON-RPC error: {response}"
        );
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text content");
        serde_json::from_str(text).expect("tool payload is JSON")
    }
}

impl Drop for LightServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn json_rpc_stdio_light_server_acceptance() {
    let temp = tempfile::tempdir().unwrap();
    let mut server = LightServer::spawn(temp.path());

    let initialize = server.request(
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "acceptance-test", "version": "1.0"}
        }),
    );
    assert_eq!(initialize["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        initialize["result"]["serverInfo"]["name"],
        "mempalace-light"
    );
    assert!(initialize["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("palace_query"));

    let list = server.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["palace_query", "palace_exec", "palace_coordinate"]
    );
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(tool["inputSchema"]["properties"].is_object());
        assert_eq!(tool["annotations"]["openWorldHint"], false);
    }
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    assert!(tools[1]["inputSchema"]["properties"]["command"].is_object());
    assert!(tools[2]["inputSchema"]["properties"]["stream"].is_object());

    let initial_find = server.tool(
        "palace_query",
        json!({"query": "FIND \"auth\" IN backend/auth LIMIT 5"}),
    );
    assert_eq!(initial_find["query"], "auth");
    assert_eq!(initial_find["filters"]["wing"], "backend");
    assert_eq!(initial_find["filters"]["room"], "auth");
    assert!(initial_find["results"].is_array());
    assert_eq!(initial_find["status"], "no_matching_memories_found");
    assert_eq!(initial_find["total_found"], 0);

    let initial_status = server.tool("palace_query", json!({"query": "STATUS"}));
    assert_eq!(initial_status["total_drawers"], 0);
    assert!(initial_status["wings"].is_object());
    assert!(initial_status["rooms"].is_object());
    assert!(initial_status["protocol"]
        .as_str()
        .unwrap()
        .contains("Memory Protocol"));
    assert_eq!(initial_status["backend"], "pure-rust-usearch");

    let malformed = server.tool("palace_exec", json!({"command": "ADD IN backend/auth"}));
    assert_eq!(malformed["success"], false);
    assert_eq!(
        malformed["error"],
        "PQL exec parse error: ADD requires content to store"
    );

    let added = server.tool(
        "palace_exec",
        json!({"command": "ADD IN backend/auth \"fact\""}),
    );
    assert_eq!(added["success"], true, "add failed: {added}");
    assert_eq!(added["wing"], "backend");
    assert_eq!(added["room"], "auth");
    assert_eq!(added["chunks"], 1);
    assert!(added["drawer_id"]
        .as_str()
        .unwrap()
        .starts_with("drawer_backend_auth_"));

    let status_after_add = server.tool("palace_query", json!({"target": "status"}));
    assert_eq!(status_after_add["total_drawers"], 1);
    assert_eq!(status_after_add["wings"]["backend"], 1);
    assert_eq!(status_after_add["rooms"]["auth"], 1);

    let find_after_add = server.tool(
        "palace_query",
        json!({"query": "FIND \"auth\" IN backend/auth LIMIT 5"}),
    );
    assert_eq!(find_after_add["query"], "auth");
    let hits = find_after_add["results"].as_array().unwrap();
    assert!(
        !hits.is_empty(),
        "expected FIND to return the stored fact: {find_after_add}"
    );
    assert_eq!(hits[0]["text"], "fact");
    assert_eq!(hits[0]["wing"], "backend");
    assert_eq!(hits[0]["room"], "auth");

    let kg_add = server.tool(
        "palace_exec",
        json!({"command": "KG ADD Alice -> loves -> chess FROM 2026-01-01"}),
    );
    assert_eq!(kg_add["success"], true, "kg add failed: {kg_add}");
    assert_eq!(kg_add["fact"], "Alice → loves → chess");
    assert!(kg_add["triple_id"]
        .as_str()
        .unwrap()
        .starts_with("t_alice_loves_chess"));

    let traversal = server.tool(
        "palace_query",
        json!({"query": "KG Alice -> loves -> chess"}),
    );
    assert_eq!(traversal["entity"], "Alice");
    assert_eq!(traversal["count"], 1);
    assert_eq!(traversal["facts"][0]["predicate"], "loves");
    assert_eq!(traversal["facts"][0]["object"], "chess");
    assert_eq!(traversal["active_facts"].as_array().unwrap().len(), 1);

    let supersede = server.tool(
        "palace_exec",
        json!({"command": "KG SUPERSEDE Alice -> loves: chess => go AT 2026-02-01"}),
    );
    assert_eq!(
        supersede["success"], true,
        "kg supersede failed: {supersede}"
    );
    assert_eq!(supersede["fact"], "Alice → loves → go");
    assert_eq!(supersede["superseded"], "chess");

    let after_supersede = server.tool("palace_query", json!({"query": "KG Alice"}));
    let active_objects: Vec<&str> = after_supersede["active_facts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|fact| fact["object"].as_str())
        .collect();
    assert!(active_objects.contains(&"go"));
    assert!(!active_objects.contains(&"chess"));

    let at_boundary = server.tool(
        "palace_query",
        json!({"query": "KG Alice AS OF 2026-02-01T00:00:00Z"}),
    );
    let boundary_objects: Vec<&str> = at_boundary["facts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|fact| fact["object"].as_str())
        .collect();
    assert!(boundary_objects.contains(&"go"));
    assert!(!boundary_objects.contains(&"chess"));

    let appended = server.tool(
        "palace_coordinate",
        json!({"input": r#"EVENT APPEND type:status stream:project/test room:delegation from:agent1 to:agent2 body:"hello coordination""#}),
    );
    assert_eq!(appended["success"], true);
    assert_eq!(appended["event"]["from_agent"], "agent1");
    assert_eq!(appended["event"]["to_agent"], "agent2");
    assert_eq!(appended["event"]["body"], "hello coordination");

    let inbox = server.tool("palace_coordinate", json!({"input": "INBOX to:agent2"}));
    assert_eq!(inbox["count"], 1);
    assert_eq!(inbox["events"][0]["body"], "hello coordination");

    let artifact = server.tool(
        "palace_coordinate",
        json!({"input": r#"ARTIFACT PUT kind:note created_by:agent1 content:"exact artifact text""#}),
    );
    assert_eq!(artifact["success"], true);
    let artifact_id = artifact["artifact"]["id"].as_str().unwrap().to_string();
    assert!(artifact["artifact"].get("content").is_none());
    let got = server.tool(
        "palace_coordinate",
        json!({"input": format!("ARTIFACT GET {artifact_id}")}),
    );
    assert_eq!(got["artifact"]["content"], "exact artifact text");

    let lowercase_words = server.tool(
        "palace_query",
        json!({"query": "notes in the auth service"}),
    );
    assert_eq!(lowercase_words["query"], "notes in the auth service");
    assert!(lowercase_words["filters"]["wing"].is_null());

    let quoted_keyword = server.tool(
        "palace_query",
        json!({"query": "FIND \"SOURCE\" material for the audit"}),
    );
    assert_eq!(quoted_keyword["query"], "SOURCE material for the audit");
    assert!(quoted_keyword["filters"]["source_file"].is_null());
}
