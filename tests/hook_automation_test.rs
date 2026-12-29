use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::hook_automation;
use mempalace_rs::searcher::Searcher;
use serde_json::json;
use std::fs;
use std::time::Duration;

fn test_config(root: &std::path::Path) -> MempalaceConfig {
    let mut config = MempalaceConfig::new(Some(root.join("config")));
    config.palace_path = root.join("palace").to_string_lossy().to_string();
    config
}

fn write_transcript(path: &std::path::Path, cwd: &std::path::Path) {
    let mut lines = Vec::new();
    for i in 1..=15 {
        lines.push(format!(
            "{{\"cwd\":{},\"message\":{{\"role\":\"user\",\"content\":\"needle alpha checkpoint message {i} for durable memory\"}}}}",
            serde_json::to_string(&cwd.to_string_lossy()).unwrap()
        ));
    }
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

#[tokio::test]
async fn stop_hook_defers_checkpoint_dedupes_and_files_searchable_diary() {
    std::env::set_var("MEMPALACE_HOOK_NO_SPAWN", "1");
    std::env::remove_var("MEMPAL_DIR");

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("alpha_project");
    fs::create_dir_all(&project).unwrap();
    let config = test_config(temp.path());
    fs::create_dir_all(&config.config_dir).unwrap();
    let transcript = temp.path().join("session.jsonl");
    write_transcript(&transcript, &project);

    let payload = json!({
        "session_id": "session-acceptance",
        "transcript_path": transcript.to_string_lossy(),
        "stop_hook_active": false
    });
    let (output, elapsed) =
        hook_automation::timed_handle_hook_input("stop", "claude-code", &payload, &config).unwrap();
    assert!(
        elapsed < Duration::from_millis(500),
        "fast path exceeded budget: {elapsed:?}"
    );
    assert!(
        output["systemMessage"]
            .as_str()
            .unwrap_or_default()
            .contains("checkpoint queued"),
        "unexpected hook output: {output}"
    );

    let state = hook_automation::hook_state_dir(&config);
    let checkpoint_path = state.join("diary_checkpoint_session-acceptance.json");
    assert!(
        checkpoint_path.exists(),
        "checkpoint payload was not queued"
    );

    // A repeated Stop for the same session hits the live PID slot and does not
    // replace or duplicate the already queued checkpoint payload.
    let (repeat, repeat_elapsed) =
        hook_automation::timed_handle_hook_input("stop", "claude-code", &payload, &config).unwrap();
    assert!(repeat_elapsed < Duration::from_millis(500));
    println!("stop hook fast-path timings: initial={elapsed:?}, repeat={repeat_elapsed:?}");
    assert_eq!(repeat, json!({}));
    let payload_count = fs::read_dir(&state)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("diary_checkpoint_")
        })
        .count();
    assert_eq!(payload_count, 1, "duplicate checkpoint payloads appeared");

    assert!(
        hook_automation::process_diary_checkpoint_file(&checkpoint_path, &config)
            .await
            .unwrap(),
        "detached checkpoint worker did not file its diary drawer"
    );

    // After the worker advances the save marker, another unchanged Stop is a
    // no-op rather than diary spam.
    let after =
        hook_automation::handle_hook_input("stop", "claude-code", &payload, &config).unwrap();
    assert_eq!(after, json!({}));
    assert!(!checkpoint_path.exists());

    let searcher = Searcher::new(config.clone());
    let hits = searcher
        .search_memories(
            "needle alpha checkpoint",
            Some("alpha_project".to_string()),
            Some("diary".to_string()),
            5,
        )
        .await
        .unwrap();
    let results = hits["results"].as_array().unwrap();
    assert!(
        results.iter().any(|hit| {
            hit["wing"] == "alpha_project"
                && hit["room"] == "diary"
                && hit["text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("CHECKPOINT:")
                && hit["text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("needle alpha checkpoint")
        }),
        "compressed checkpoint was not searchable with wing/room scoping: {hits}"
    );

    let server = mempalace_rs::mcp_server::McpServer::new(config.clone())
        .await
        .unwrap();
    let mcp_hits = server
        .mempalace_search(&json!({
            "query": "needle alpha checkpoint",
            "wing": "alpha_project",
            "room": "diary",
            "n_results": 5
        }))
        .await
        .unwrap();
    assert!(
        mcp_hits["results"].as_array().unwrap().iter().any(|hit| {
            hit["text"]
                .as_str()
                .unwrap_or_default()
                .contains("CHECKPOINT:")
        }),
        "mempalace_search did not return the checkpoint diary drawer: {mcp_hits}"
    );

    let entries =
        mempalace_rs::diary::read_palace_diary(&config, "claude", 10, Some("alpha_project"))
            .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].topic.as_deref(), Some("checkpoint"));
    assert_eq!(entries[0].wing.as_deref(), Some("alpha_project"));
    assert!(entries[0].content.contains("session:session-acceptance"));
    let tagged_entries = mempalace_rs::diary::read_palace_diary(
        &config,
        "claude (via MCP)",
        10,
        Some("alpha_project"),
    )
    .unwrap();
    assert_eq!(
        tagged_entries.len(),
        1,
        "MCP-tagged diary reads must discover hook checkpoints filed for the base agent"
    );

    std::env::remove_var("MEMPALACE_HOOK_NO_SPAWN");
}

#[test]
fn transcript_count_cursor_commits_appends_and_recounts_rewrites() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    let transcript = temp.path().join("cursor.jsonl");
    let line = |i: usize| {
        format!("{{\"message\":{{\"role\":\"user\",\"content\":\"cursor message {i}\"}}}}")
    };
    fs::write(
        &transcript,
        format!(
            "{}
",
            line(1)
        ),
    )
    .unwrap();
    let path = transcript.to_string_lossy().to_string();
    assert_eq!(
        hook_automation::count_human_messages_with_config(&path, &config),
        1
    );

    fs::write(
        &transcript,
        format!(
            "{}
{}
",
            line(1),
            line(2)
        ),
    )
    .unwrap();
    assert_eq!(
        hook_automation::count_human_messages_with_config(&path, &config),
        2,
        "append cursor must carry forward the committed count"
    );

    fs::write(
        &transcript,
        format!(
            "{}
",
            line(9)
        ),
    )
    .unwrap();
    assert_eq!(
        hook_automation::count_human_messages_with_config(&path, &config),
        1,
        "anchor mismatch after rewrite must force a recount"
    );
}

#[test]
fn codex_response_items_are_fallbacks_not_duplicates() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    let transcript = temp.path().join("codex.jsonl");
    let canonical = json!({
        "type": "event_msg",
        "payload": {"type": "user_message", "message": "canonical user words"}
    })
    .to_string();
    let fallback = json!({
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "fallback copy"}]
        }
    })
    .to_string();
    fs::write(
        &transcript,
        format!(
            "{canonical}
{fallback}
"
        ),
    )
    .unwrap();
    let path = transcript.to_string_lossy().to_string();
    assert_eq!(
        hook_automation::count_human_messages_with_config(&path, &config),
        1,
        "response_item rows must not duplicate canonical Codex event messages"
    );

    let fallback_only = temp.path().join("codex-fallback.jsonl");
    fs::write(
        &fallback_only,
        format!(
            "{fallback}
"
        ),
    )
    .unwrap();
    assert_eq!(
        hook_automation::count_human_messages_with_config(
            &fallback_only.to_string_lossy(),
            &config
        ),
        1,
        "response_item rows remain countable when no canonical events exist"
    );
}

#[test]
fn project_wing_matches_upstream_fallbacks() {
    assert_eq!(
        hook_automation::project_wing(
            "/home/alice/.claude/projects/-home-alice-dev-customer-portal/session.jsonl"
        ),
        "customer_portal"
    );
    assert_eq!(
        hook_automation::project_wing("/tmp/-Projects-Legacy-Project/session.jsonl"),
        "legacy_project"
    );
    assert_eq!(hook_automation::project_wing(""), "sessions");
}

#[test]
fn pid_slots_dedupe_live_targets_and_reclaim_dead_ones() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let first = hook_automation::claim_pid_slot(&state, "same-target").unwrap();
    assert!(first.is_some());
    assert!(hook_automation::claim_pid_slot(&state, "same-target")
        .unwrap()
        .is_none());
    assert!(hook_automation::claim_pid_slot(&state, "other-target")
        .unwrap()
        .is_some());
    hook_automation::release_pid_slot(&first.unwrap());
    assert!(hook_automation::claim_pid_slot(&state, "same-target")
        .unwrap()
        .is_some());
}
