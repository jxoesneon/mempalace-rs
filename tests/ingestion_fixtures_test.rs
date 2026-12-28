use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::convo_miner::{
    get_mineable_convo_files_with_options, mine_convos_with_options,
    process_convo_file_with_options, ConvoMineOptions,
};
use mempalace_rs::corpus_origin::detect_origin_heuristic;
use mempalace_rs::extractor::{extract_general, ExtractionMode, GeneralExtractionOptions};
use mempalace_rs::miner::{
    get_mineable_files_with_options, mine_project_with_options, process_project_file_with_options,
    ProjectMineOptions,
};
use mempalace_rs::normalize::{
    normalize_transcript_detailed, strip_noise_with_report, TranscriptFormat,
};
use mempalace_rs::storage::Storage;
use mempalace_rs::write_routing::{WriteRoutingPolicy, WriteRoutingTarget};
use std::fs;
use std::path::Path;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("ingestion")
        .join(name);
    fs::read_to_string(path).expect("fixture must exist")
}

#[test]
fn test_mixed_conversation_fixtures_normalize_with_provenance() {
    let claude_raw = fixture("claude_code.jsonl");
    let claude = normalize_transcript_detailed(&claude_raw);
    assert_eq!(claude.format, TranscriptFormat::ClaudeCodeJsonl);
    assert!(claude.noise_stripped);
    assert!(!claude.text.contains("system-reminder"));
    assert!(!claude.text.contains("CURRENT TIME:"));
    assert!(claude.text.contains("[tool_use: Bash]"));
    assert!(claude
        .text
        .contains("[tool_result: Bash] All 42 tests passed."));
    assert_eq!(
        claude.first_timestamp.as_deref(),
        Some("2026-05-01T10:00:00Z")
    );
    assert_eq!(
        claude.last_timestamp.as_deref(),
        Some("2026-05-01T10:00:10Z")
    );

    let codex_raw = fixture("codex_rollout.jsonl");
    let codex = normalize_transcript_detailed(&codex_raw);
    assert_eq!(codex.format, TranscriptFormat::CodexJsonl);
    assert!(codex.text.contains("crashing on malformed JSON"));
    assert_eq!(
        codex.first_timestamp.as_deref(),
        Some("2026-05-02T09:00:02Z")
    );

    let gemini_jsonl_raw = fixture("gemini_session.jsonl");
    let gemini_jsonl = normalize_transcript_detailed(&gemini_jsonl_raw);
    assert_eq!(gemini_jsonl.format, TranscriptFormat::GeminiJsonl);
    assert!(!gemini_jsonl.text.contains("preamble noise"));
    assert!(gemini_jsonl
        .text
        .contains("hybrid BM25 plus vector ranking"));

    let gemini_json_raw = fixture("gemini_api.json");
    let gemini_json = normalize_transcript_detailed(&gemini_json_raw);
    assert_eq!(gemini_json.format, TranscriptFormat::GeminiJson);
    assert!(gemini_json.text.contains("SQLite FTS5"));
    assert!(gemini_json.text.contains("HNSW vectors"));

    let chatgpt_raw = fixture("chatgpt_export.json");
    let chatgpt = normalize_transcript_detailed(&chatgpt_raw);
    assert_eq!(chatgpt.format, TranscriptFormat::ChatGptExportJson);
    assert_eq!(chatgpt.conversations.len(), 2);
    assert!(!chatgpt.text.contains("Draft response"));
    assert!(chatgpt.text.contains("tokio async Rust"));
    assert!(chatgpt.text.contains("grateful and proud"));
    assert!(!chatgpt.timestamps.is_empty());
}

#[test]
fn test_noise_stripping_fixture_preserves_inline_mentions() {
    let raw = fixture("noisy_plain.md");
    let (cleaned, stripped) = strip_noise_with_report(&raw);
    assert!(stripped);
    assert!(!cleaned.contains("Injected reminder"));
    assert!(!cleaned.contains("CURRENT TIME:"));
    assert!(!cleaned.contains("Ran 2 Stop hooks"));
    assert!(!cleaned.contains("… +18 lines"));
    assert!(!cleaned.contains("[140 tokens]"));
    assert!(cleaned.contains("How do we document <system-reminder> tags safely"));
    assert!(cleaned.contains("Verified facts stay verbatim"));
}

#[test]
fn test_general_extraction_api_on_mixed_fixtures() {
    let claude_raw = fixture("claude_code.jsonl");
    let opts = GeneralExtractionOptions {
        source_file: Some("claude_code.jsonl".to_string()),
        agent: Some("claude-code".to_string()),
        origin: Some("ai_dialogue".to_string()),
        ..Default::default()
    };
    let result = extract_general(&claude_raw, &opts);
    assert_eq!(result.normalized_format, "claude_code_jsonl");
    assert!(result.noise_stripped);
    assert!(!result.memories.is_empty());
    assert!(result.facts.is_some());
    assert!(result
        .memories
        .iter()
        .all(|m| !m.content.contains("hook secret context")));
    assert!(result
        .memories
        .iter()
        .all(|m| m.metadata["source_file"] == "claude_code.jsonl"));
    assert!(result
        .memories
        .iter()
        .all(|m| m.metadata["agent"] == "claude-code"));
    assert!(result
        .memories
        .iter()
        .all(|m| m.metadata["origin"] == "ai_dialogue"));
    assert!(result
        .memories
        .iter()
        .all(|m| m.metadata["authored_at"] == "2026-05-01T10:00:00Z"));
}

#[test]
fn test_convo_file_processing_bundle_and_chunk_cap() {
    let chatgpt_raw = fixture("chatgpt_export.json");
    let origin = detect_origin_heuristic(&[
        "User: ChatGPT helped migrate the architecture.\nAssistant: Glad to help.".to_string(),
    ]);
    let opts = ConvoMineOptions {
        agent: Some("importer".to_string()),
        max_chunks_per_file: Some(1),
        ..Default::default()
    };
    let ((_ids, docs, metas), fmt) = process_convo_file_with_options(
        &chatgpt_raw,
        "imports",
        "chatgpt_export.json",
        &opts,
        Some(&origin),
    )
    .expect("should produce normalized docs");
    assert_eq!(fmt, TranscriptFormat::ChatGptExportJson);
    assert_eq!(docs.len(), 1);
    assert_eq!(metas[0]["truncated"], true);
    assert_eq!(metas[0]["agent"], "importer");
    assert_eq!(metas[0]["origin"], "ai_dialogue");
    assert_eq!(metas[0]["transcript_format"], "chatgpt_export_json");
    assert_eq!(metas[0]["source_file"], "chatgpt_export.json");
}

#[test]
fn test_convo_general_mode_routes_rooms_and_provenance() {
    let raw = fixture("claude_code.jsonl");
    let opts = ConvoMineOptions {
        extract_mode: ExtractionMode::General,
        agent: Some("claude-code".to_string()),
        ..Default::default()
    };
    let ((_ids, docs, metas), fmt) =
        process_convo_file_with_options(&raw, "mempalace", "claude_code.jsonl", &opts, None)
            .expect("general extraction should emit memories");
    assert_eq!(fmt, TranscriptFormat::ClaudeCodeJsonl);
    assert!(!docs.is_empty());
    for meta in &metas {
        assert_eq!(meta["extract_mode"], "general");
        assert_eq!(meta["ingest_mode"], "convos");
        assert_eq!(meta["wing"], "mempalace");
        assert!(matches!(
            meta["room"].as_str(),
            Some("decisions" | "preferences" | "milestones" | "problems" | "emotional")
        ));
    }
}

#[tokio::test]
async fn test_mixed_convo_dir_dry_run_and_ignored_filtering() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();

    fs::write(root.join(".gitignore"), "ignored.md\n").unwrap();
    for name in [
        "claude_code.jsonl",
        "codex_rollout.jsonl",
        "gemini_session.jsonl",
        "gemini_api.json",
        "chatgpt_export.json",
        "noisy_plain.md",
    ] {
        fs::write(root.join(name), fixture(name)).unwrap();
    }
    fs::write(
        root.join("ignored.md"),
        "This ignored conversation file is long enough to be chunked into a drawer.",
    )
    .unwrap();
    fs::create_dir_all(root.join("tool-results")).unwrap();
    fs::write(
        root.join("tool-results").join("dump.txt"),
        "raw tool output dump that should never be mined as conversation memory.",
    )
    .unwrap();
    fs::create_dir_all(root.join("subagents")).unwrap();
    fs::write(
        root.join("subagents").join("worker.jsonl"),
        fixture("codex_rollout.jsonl"),
    )
    .unwrap();

    let default_files = get_mineable_convo_files_with_options(root, false, false);
    assert_eq!(default_files.len(), 6);
    assert!(!default_files.iter().any(|p| p.ends_with("ignored.md")));
    assert!(!default_files.iter().any(|p| p.ends_with("worker.jsonl")));
    assert!(!default_files.iter().any(|p| p.ends_with("dump.txt")));

    let all_files = get_mineable_convo_files_with_options(root, true, true);
    assert_eq!(all_files.len(), 8);
    assert!(all_files.iter().any(|p| p.ends_with("ignored.md")));
    assert!(all_files.iter().any(|p| p.ends_with("worker.jsonl")));
    assert!(!all_files.iter().any(|p| p.ends_with("dump.txt")));

    let cfg_dir = tempfile::tempdir().unwrap();
    let config = MempalaceConfig::new(Some(cfg_dir.path().to_path_buf()));
    let storage = Storage::new(cfg_dir.path().join("palace.db").to_str().unwrap()).unwrap();

    let report = mine_convos_with_options(
        root.to_str().unwrap(),
        &storage,
        &config,
        ConvoMineOptions {
            wing_override: Some("fixture_wing".to_string()),
            agent: Some("test-runner".to_string()),
            dry_run: true,
            redetect_origin: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(report.wing, "fixture_wing");
    assert_eq!(report.files_scanned, 6);
    assert_eq!(report.files_processed, 6);
    assert!(report.drawers_filed >= 6);
    assert!(report.formats_detected.contains_key("claude_code_jsonl"));
    assert!(report.formats_detected.contains_key("codex_jsonl"));
    assert!(report.formats_detected.contains_key("gemini_jsonl"));
    assert!(report.formats_detected.contains_key("gemini_json"));
    assert!(report.formats_detected.contains_key("chatgpt_export_json"));
    assert!(report.detected_origin.is_some());
    assert_eq!(
        report.routing_decision.unwrap().target,
        WriteRoutingTarget::Direct
    );
}

#[tokio::test]
async fn test_project_mining_options_ignored_chunk_limit_origin_and_routing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();

    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fixture-proj\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join(".gitignore"), "secret.rs\n").unwrap();
    fs::write(
        root.join("main.rs"),
        "fn main() {\n    println!(\"hello world\");\n}\n".repeat(40),
    )
    .unwrap();
    fs::write(
        root.join("secret.rs"),
        "pub fn ignored_helper() -> usize {\n    42\n}\n".repeat(10),
    )
    .unwrap();
    fs::create_dir_all(root.join("build")).unwrap();
    fs::write(
        root.join("build").join("gen.rs"),
        "pub fn generated_artifact() -> &'static str {\n    \"ok\"\n}\n".repeat(5),
    )
    .unwrap();

    let default_files = get_mineable_files_with_options(root, false, false, false);
    assert!(!default_files.iter().any(|p| p.ends_with("secret.rs")));
    assert!(!default_files.iter().any(|p| p.ends_with("gen.rs")));

    let included_files = get_mineable_files_with_options(root, false, true, false);
    assert!(included_files.iter().any(|p| p.ends_with("secret.rs")));
    assert!(included_files.iter().any(|p| p.ends_with("gen.rs")));

    let cfg_dir = tempfile::tempdir().unwrap();
    let config = MempalaceConfig::new(Some(cfg_dir.path().to_path_buf()));
    let storage = Storage::new(cfg_dir.path().join("palace.db").to_str().unwrap()).unwrap();

    let opts = ProjectMineOptions {
        wing_override: Some("fixture_proj".to_string()),
        include_ignored: true,
        agent: Some("ci-bot".to_string()),
        max_chunks_per_file: Some(1),
        chunk_size: Some(200),
        chunk_overlap: Some(40),
        min_chunk_size: Some(20),
        redetect_origin: true,
        dry_run: true,
        write_routing_policy: Some(WriteRoutingPolicy::Prefer),
        daemon_available: false,
        daemon_can_start: false,
        ..Default::default()
    };

    let report = mine_project_with_options(root.to_str().unwrap(), &storage, &config, opts.clone())
        .await
        .unwrap();

    assert_eq!(report.wing, "fixture_proj");
    assert_eq!(report.files_scanned, 4); // Cargo.toml, main.rs, secret.rs, build/gen.rs
    assert!(report.files_truncated_by_chunk_limit >= 1);
    assert!(report.detected_origin.is_some());
    assert!(report.project_info.is_some());
    assert_eq!(
        report.routing_decision.unwrap().target,
        WriteRoutingTarget::Direct
    );

    let main_content = fs::read_to_string(root.join("main.rs")).unwrap();
    let (_room, _ids, docs, metas) = process_project_file_with_options(
        &main_content,
        "fixture_proj",
        "main.rs",
        &root.join("main.rs"),
        &config,
        root,
        &opts,
    )
    .unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(metas[0]["truncated"], true);
    assert_eq!(metas[0]["author"], "ci-bot");
    assert_eq!(metas[0]["ingest_mode"], "projects");
    assert!(metas[0]["line_start"].as_u64().unwrap() >= 1);

    // Require policy with unavailable daemon must fail closed.
    let blocked = ProjectMineOptions {
        write_routing_policy: Some(WriteRoutingPolicy::Require),
        daemon_available: false,
        daemon_can_start: false,
        ..opts
    };
    let err = mine_project_with_options(root.to_str().unwrap(), &storage, &config, blocked).await;
    assert!(err.is_err());
}
