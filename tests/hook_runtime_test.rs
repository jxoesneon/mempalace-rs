use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Instant;

fn mempalace_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mempalace-rs")
}

fn run_hook(
    hook: &str,
    harness: &str,
    payload: &str,
    config_dir: &std::path::Path,
) -> (String, String, std::time::Duration, bool) {
    let start = Instant::now();
    let mut child = Command::new(mempalace_bin())
        .args(["hook", "run", "--hook", hook, "--harness", harness])
        .env("MEMPALACE_CONFIG_DIR", config_dir)
        .env_remove("MEMPALACE_TEST_MODE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        start.elapsed(),
        output.status.success(),
    )
}

fn assert_valid_fast_json(hook: &str, harness: &str, payload: &str) -> Value {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path()).unwrap();
    let (stdout, stderr, elapsed, success) = run_hook(hook, harness, payload, temp.path());
    assert!(success, "hook failed: {stderr}");
    assert!(
        elapsed.as_millis() < 500,
        "{harness} stop-class hook exceeded budget: {}ms",
        elapsed.as_millis()
    );
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("stdout is not valid JSON for {harness}: {e}; stdout={stdout:?}; stderr={stderr:?}")
    })
}

#[test]
fn claude_code_stop_payload_emits_valid_json_within_budget() {
    let payload =
        r#"{"session_id":"claude-session","stop_hook_active":false,"transcript_path":""}"#;
    let json = assert_valid_fast_json("stop", "claude-code", payload);
    assert!(json.is_object());
}

#[test]
fn codex_stop_payload_emits_valid_json_within_budget() {
    let payload = r#"{"payload":{"session_id":"codex-session","transcript_path":""},"stop_hook_active":false}"#;
    let json = assert_valid_fast_json("stop", "codex", payload);
    assert!(json.is_object());
}

#[test]
fn cursor_stop_payload_emits_valid_json_within_budget() {
    let payload = r#"{"sessionId":"cursor-session","transcriptPath":"","stopHookActive":false}"#;
    let json = assert_valid_fast_json("stop", "cursor", payload);
    assert!(json.is_object());
}

#[test]
fn malformed_stdin_still_produces_valid_json_for_known_hook() {
    let json = assert_valid_fast_json("stop", "claude-code", "not-json");
    assert_eq!(json, serde_json::json!({}));
}

#[test]
fn stop_hook_counts_claude_transcript_and_emits_checkpoint_message() {
    let temp = tempfile::tempdir().unwrap();
    let transcript = temp.path().join("transcript.jsonl");
    let mut lines = String::new();
    for index in 0..15 {
        lines.push_str(&format!(
            "{{\"message\":{{\"role\":\"user\",\"content\":\"message {index}\"}},\"cwd\":\"/tmp/project\"}}\n"
        ));
    }
    std::fs::write(&transcript, lines).unwrap();
    let payload = serde_json::json!({
        "session_id": "checkpoint-session",
        "stop_hook_active": false,
        "transcript_path": transcript.to_string_lossy(),
    })
    .to_string();

    let json = assert_valid_fast_json("stop", "claude-code", &payload);
    assert!(
        json.get("systemMessage")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .contains("checkpoint"),
        "unexpected hook output: {json}"
    );
}

#[test]
fn non_blocking_hooks_emit_valid_json() {
    for hook in ["session-start", "session-end", "precompact"] {
        let payload = r#"{"session_id":"s","transcript_path":""}"#;
        let json = assert_valid_fast_json(hook, "claude-code", payload);
        assert!(json.is_object());
    }
}

#[test]
fn unknown_hook_or_harness_fails_before_emitting_contract_json() {
    let temp = tempfile::tempdir().unwrap();
    let (_stdout, stderr, _elapsed, success) =
        run_hook("missing", "claude-code", "{}", temp.path());
    assert!(!success);
    assert!(stderr.contains("unknown hook"));

    let (_stdout, stderr, _elapsed, success) =
        run_hook("stop", "unknown-harness", "{}", temp.path());
    assert!(!success);
    assert!(stderr.contains("unknown harness"));
}
