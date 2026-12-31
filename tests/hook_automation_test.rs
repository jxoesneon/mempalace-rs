use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::daemon::{
    start_http_queue, wait_for_job, Daemon, DaemonConfig, DaemonHttpConfig,
};
use mempalace_rs::hook_automation;
use mempalace_rs::searcher::Searcher;
use mempalace_rs::write_routing::{try_acquire_write_lock, WriteRoutingPolicy};
use serde_json::json;
use std::fs;
use std::time::Duration;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    let _env_guard = ENV_LOCK.lock().await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefer_daemon_submits_checkpoint_job_and_dedupes_inflight_hook() {
    let _env_guard = ENV_LOCK.lock().await;
    std::env::set_var("MEMPALACE_HOOK_NO_SPAWN", "1");
    std::env::remove_var("MEMPAL_DIR");

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("daemon_project");
    fs::create_dir_all(&project).unwrap();
    let mut config = test_config(temp.path());
    config.write_routing_policy = WriteRoutingPolicy::Prefer;
    fs::create_dir_all(&config.config_dir).unwrap();
    let transcript = temp.path().join("daemon-session.jsonl");
    write_transcript(&transcript, &project);

    let palace_path = std::path::absolute(config.resolved_palace_path()).unwrap();
    let state_dir = Daemon::new(DaemonConfig::new(&palace_path, &config.config_dir))
        .state_dir()
        .to_path_buf();
    let handle = start_http_queue(DaemonHttpConfig {
        palace_path,
        state_dir,
        port: 0,
        config_dir: Some(config.config_dir.clone()),
    })
    .await
    .unwrap();

    let payload = json!({
        "session_id": "daemon-session",
        "transcript_path": transcript.to_string_lossy(),
        "stop_hook_active": false
    });
    let (output, elapsed) =
        hook_automation::timed_handle_hook_input("stop", "claude-code", &payload, &config).unwrap();
    assert!(elapsed < Duration::from_millis(500));
    println!("daemon-routed stop hook fast-path timing: {elapsed:?}");
    assert!(output["systemMessage"]
        .as_str()
        .unwrap_or_default()
        .contains("checkpoint queued"));

    let checkpoint_path =
        hook_automation::hook_state_dir(&config).join("diary_checkpoint_daemon-session.json");
    let checkpoint: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&checkpoint_path).unwrap()).unwrap();
    let job_id = checkpoint["daemon_job_id"]
        .as_str()
        .expect("daemon-routed checkpoint did not record its job id")
        .to_string();

    let client = reqwest::Client::new();
    let base = format!("http://{}", handle.addr);
    let job_response = client
        .get(format!("{base}/jobs/{job_id}?include_payload=true"))
        .bearer_auth(&handle.token)
        .send()
        .await
        .unwrap();
    assert_eq!(job_response.status(), reqwest::StatusCode::OK);
    let job: serde_json::Value = job_response.json().await.unwrap();
    assert_eq!(job["job"]["kind"], "diary_write");
    assert_eq!(job["job"]["payload"]["agent_name"], "claude");
    assert_eq!(job["job"]["payload"]["topic"], "checkpoint");
    assert_eq!(job["job"]["payload"]["wing"], "daemon_project");
    assert!(job["job"]["payload"]["entry"]
        .as_str()
        .unwrap_or_default()
        .contains("CHECKPOINT:"));

    let (repeat, repeat_elapsed) =
        hook_automation::timed_handle_hook_input("stop", "claude-code", &payload, &config).unwrap();
    assert!(repeat_elapsed < Duration::from_millis(500));
    assert_eq!(repeat, json!({}));
    let jobs_response = client
        .get(format!("{base}/jobs?limit=20&include_payload=true"))
        .bearer_auth(&handle.token)
        .send()
        .await
        .unwrap();
    let jobs: serde_json::Value = jobs_response.json().await.unwrap();
    let diary_jobs = jobs["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|job| job["kind"] == "diary_write")
        .count();
    assert_eq!(
        diary_jobs, 1,
        "in-flight hook checkpoint duplicated its daemon job"
    );

    handle.shutdown().await;
    std::env::remove_var("MEMPALACE_HOOK_NO_SPAWN");
}

#[test]
fn hooks_noop_without_touching_disk_when_palace_and_config_are_absent() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("uninitialized_project");
    fs::create_dir_all(&project).unwrap();
    let missing_config_root = temp.path().join("missing-config");
    let mut config = MempalaceConfig::new(Some(missing_config_root.clone()));
    config.palace_path = temp
        .path()
        .join("missing-palace")
        .to_string_lossy()
        .to_string();
    let transcript = temp.path().join("uninitialized.jsonl");
    write_transcript(&transcript, &project);
    let payload = json!({
        "session_id": "uninitialized-session",
        "transcript_path": transcript.to_string_lossy(),
        "stop_hook_active": false
    });

    let output =
        hook_automation::handle_hook_input("stop", "claude-code", &payload, &config).unwrap();

    assert_eq!(output, json!({}));
    assert!(!missing_config_root.exists());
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_worker_waits_for_shared_writer_lock() {
    let _env_guard = ENV_LOCK.lock().await;
    std::env::set_var("MEMPALACE_HOOK_NO_SPAWN", "1");
    std::env::remove_var("MEMPAL_DIR");

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("lock_project");
    fs::create_dir_all(&project).unwrap();
    let config = test_config(temp.path());
    fs::create_dir_all(&config.config_dir).unwrap();
    let transcript = temp.path().join("lock-session.jsonl");
    write_transcript(&transcript, &project);
    let payload = json!({
        "session_id": "lock-retry-session",
        "transcript_path": transcript.to_string_lossy(),
        "stop_hook_active": false
    });
    let output =
        hook_automation::handle_hook_input("stop", "claude-code", &payload, &config).unwrap();
    assert!(output["systemMessage"]
        .as_str()
        .unwrap_or_default()
        .contains("checkpoint queued"));

    let checkpoint_path =
        hook_automation::hook_state_dir(&config).join("diary_checkpoint_lock-retry-session.json");
    let mut checkpoint: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&checkpoint_path).unwrap()).unwrap();
    checkpoint["ingest_transcript"] = json!("");
    fs::write(
        &checkpoint_path,
        serde_json::to_vec_pretty(&checkpoint).unwrap(),
    )
    .unwrap();

    let contention = try_acquire_write_lock(&config).unwrap();
    let worker_config = config.clone();
    let worker_path = checkpoint_path.clone();
    let worker = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(hook_automation::process_diary_checkpoint_file(
            &worker_path,
            &worker_config,
        ))
    });
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        checkpoint_path.exists(),
        "checkpoint completed despite the shared writer lock being held"
    );
    drop(contention);

    assert!(
        worker.await.unwrap().unwrap(),
        "checkpoint worker did not file after the shared writer lock was released"
    );
    let entries =
        mempalace_rs::diary::read_palace_diary(&config, "claude", 10, Some("lock_project"))
            .unwrap();
    assert_eq!(entries.len(), 1);
    std::env::remove_var("MEMPALACE_HOOK_NO_SPAWN");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_diary_write_defers_on_shared_writer_lock_then_retries() {
    let _env_guard = ENV_LOCK.lock().await;
    std::env::set_var("MEMPALACE_HOOK_NO_SPAWN", "1");
    std::env::set_var("MEMPALACE_DAEMON_LOCK_BACKOFF_SECONDS", "0.2");
    std::env::remove_var("MEMPAL_DIR");

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("daemon_lock_project");
    fs::create_dir_all(&project).unwrap();
    let mut config = test_config(temp.path());
    config.write_routing_policy = WriteRoutingPolicy::Prefer;
    fs::create_dir_all(&config.config_dir).unwrap();
    let transcript = temp.path().join("daemon-lock-session.jsonl");
    write_transcript(&transcript, &project);

    let palace_path = std::path::absolute(config.resolved_palace_path()).unwrap();
    let state_dir = Daemon::new(DaemonConfig::new(&palace_path, &config.config_dir))
        .state_dir()
        .to_path_buf();
    let handle = start_http_queue(DaemonHttpConfig {
        palace_path,
        state_dir,
        port: 0,
        config_dir: Some(config.config_dir.clone()),
    })
    .await
    .unwrap();

    let contention = try_acquire_write_lock(&config).unwrap();
    let payload = json!({
        "session_id": "daemon-lock-session",
        "transcript_path": transcript.to_string_lossy(),
        "stop_hook_active": false
    });
    let output =
        hook_automation::handle_hook_input("stop", "claude-code", &payload, &config).unwrap();
    assert!(output["systemMessage"]
        .as_str()
        .unwrap_or_default()
        .contains("checkpoint queued"));

    let checkpoint_path =
        hook_automation::hook_state_dir(&config).join("diary_checkpoint_daemon-lock-session.json");
    let checkpoint: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&checkpoint_path).unwrap()).unwrap();
    let job_id = checkpoint["daemon_job_id"].as_str().unwrap().to_string();
    let client = reqwest::Client::new();
    let job_url = format!("http://{}/jobs/{job_id}", handle.addr);
    let mut deferred = false;
    for _ in 0..100 {
        let job: serde_json::Value = client
            .get(&job_url)
            .bearer_auth(&handle.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if job["job"]["state"] == "queued"
            && job["job"]["error"]["error_class"]
                == mempalace_rs::write_routing::LOCK_REFUSAL_ERROR_CLASS
        {
            deferred = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        deferred,
        "daemon diary_write job was not deferred with the shared lock refusal class"
    );

    drop(contention);
    let endpoint = mempalace_rs::daemon::read_daemon_endpoint(&handle.state_dir).unwrap();
    let token = mempalace_rs::daemon::read_daemon_token(&handle.state_dir).unwrap();
    let completed = wait_for_job(&endpoint, &token, &job_id, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(completed.state, "succeeded");

    assert!(
        hook_automation::process_diary_checkpoint_file(&checkpoint_path, &config)
            .await
            .unwrap(),
        "checkpoint worker did not observe the daemon diary write"
    );
    let entries = mempalace_rs::diary::read_palace_diary(
        &config,
        "claude (via MCP)",
        10,
        Some("daemon_lock_project"),
    )
    .unwrap();
    assert_eq!(
        entries.len(),
        1,
        "daemon-filed checkpoint diary was not readable"
    );

    handle.shutdown().await;
    std::env::remove_var("MEMPALACE_HOOK_NO_SPAWN");
    std::env::remove_var("MEMPALACE_DAEMON_LOCK_BACKOFF_SECONDS");
}
