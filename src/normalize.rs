//! Transcript normalization, noise stripping, and provenance extraction.
//!
//! Supported formats:
//! - Plain text and `>`-marked transcripts (pass through with line-anchored noise stripping)
//! - Claude Code JSONL (`human` / `user` / `assistant`, tool merging, timestamps)
//! - OpenAI Codex CLI JSONL (`session_meta`, `event_msg`, `response_item` fallback, subagent guard)
//! - Gemini CLI JSONL (`session_metadata`, `user` / `gemini` turns, timestamps)
//! - Pi agent JSONL (`session` + `version` header, `message` entries, `toolResult` skip)
//! - Generic JSONL (`role` + `content`/`text`/`message` fallback)
//! - Gemini CLI / Google AI Studio JSON (`contents` / `messages` / flat array, `role="model"`)
//! - Claude.ai JSON (flat list, `messages`, `chat_messages`, privacy export bundle split)
//! - ChatGPT JSON (single conversation object or top-level array export, active branch traversal)
//! - Continue.dev session JSON (`history` array with inline `[tool]` output)
//! - Slack JSON export (multi-party alternating roles, speaker sanitization, epoch timestamps)
//!
//! Pure Rust, offline-only, zero external API calls.

use chrono::DateTime;
use lazy_static::lazy_static;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Detected chat transcript format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptFormat {
    PlainText,
    QuoteTranscript,
    ClaudeCodeJsonl,
    CodexJsonl,
    GeminiJsonl,
    GeminiJson,
    PiJsonl,
    ClaudeAiJson,
    ChatGptJson,
    ChatGptExportJson,
    ContinueJson,
    SlackJson,
    GenericJsonl,
}

impl TranscriptFormat {
    /// Stable lowercase identifier for metadata and telemetry.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PlainText => "plain_text",
            Self::QuoteTranscript => "quote_transcript",
            Self::ClaudeCodeJsonl => "claude_code_jsonl",
            Self::CodexJsonl => "codex_jsonl",
            Self::GeminiJsonl => "gemini_jsonl",
            Self::GeminiJson => "gemini_json",
            Self::PiJsonl => "pi_jsonl",
            Self::ClaudeAiJson => "claude_ai_json",
            Self::ChatGptJson => "chatgpt_json",
            Self::ChatGptExportJson => "chatgpt_export_json",
            Self::ContinueJson => "continue_json",
            Self::SlackJson => "slack_json",
            Self::GenericJsonl => "generic_jsonl",
        }
    }
}

impl std::fmt::Display for TranscriptFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Normalized transcript together with provenance metadata extracted during parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedTranscript {
    /// Joined normalized text (`> user\nassistant`).
    pub text: String,
    /// Separate conversations for bundle exports (single element for non-bundles).
    pub conversations: Vec<String>,
    /// Detected source format.
    pub format: TranscriptFormat,
    /// Non-empty timestamps extracted from turns, in encounter order (deduplicated).
    pub timestamps: Vec<String>,
    /// Earliest encountered timestamp (or first in order if non-comparable).
    pub first_timestamp: Option<String>,
    /// Latest encountered timestamp (or last in order if non-comparable).
    pub last_timestamp: Option<String>,
    /// Total number of normalized user/assistant turns parsed (0 for plain text).
    pub turn_count: usize,
    /// True if any system/hook/UI noise tags or chrome were removed.
    pub noise_stripped: bool,
    /// Non-fatal provenance notes (e.g. Slack positional speaker roles).
    pub warnings: Vec<String>,
}

impl NormalizedTranscript {
    fn plain(text: String, format: TranscriptFormat, noise_stripped: bool) -> Self {
        let conversations = if text.trim().is_empty() {
            Vec::new()
        } else {
            vec![text.clone()]
        };
        Self {
            text,
            conversations,
            format,
            timestamps: Vec::new(),
            first_timestamp: None,
            last_timestamp: None,
            turn_count: 0,
            noise_stripped,
            warnings: Vec::new(),
        }
    }
}

/// Internal message tuple: (role, text, optional timestamp).
type ParsedMessage = (String, String, Option<String>);

struct ParsedBundle {
    conversations: Vec<String>,
    format: TranscriptFormat,
    timestamps: Vec<String>,
    turn_count: usize,
    noise_stripped: bool,
    warnings: Vec<String>,
}

// ── Noise stripping ──────────────────────────────────────────────────────────
// Line-anchored and refuses to cross blank lines so an unclosed tag in one
// message can never eat content from neighboring messages.

const NOISE_TAGS: &[&str] = &[
    "system-reminder",
    "command-message",
    "command-name",
    "task-notification",
    "user-prompt-submit-hook",
    "hook_output",
    "environment_context",
    "user_instructions",
    "user_shell_command",
    "turn_aborted",
];

const NOISE_LINE_PREFIXES: &[&str] = &[
    "CURRENT TIME:",
    "VERIFIED FACTS (do not contradict)",
    "AGENT SPECIALIZATION:",
    "Checking verified facts...",
    "Injecting timestamp...",
    "Starting background pipeline...",
    "Checking emotional weights...",
    "Auto-save reminder...",
    "Checking pipeline...",
    "MemPalace auto-save checkpoint.",
];

const CODEX_SYNTHETIC_USER_PREFIXES: &[&str] = &[
    "<environment_context>",
    "<user_instructions>",
    "<user_shell_command>",
    "<turn_aborted>",
    "# AGENTS.md instructions for ",
];

lazy_static! {
    static ref HOOK_LINE_RE: Regex = Regex::new(
        r"^(?:> )?Ran \d+ (?:Stop|PreCompact|PreToolUse|PostToolUse|UserPromptSubmit|Notification|SessionStart|SessionEnd) hooks?.*$"
    )
    .unwrap();
    static ref COLLAPSED_LINES_RE: Regex = Regex::new(r"^(?:> )?…\s*\+\d+ lines.*$").unwrap();
    static ref CTRL_O_RE: Regex =
        Regex::new(r"\s*\[\d+\s+tokens?\]\s*\(ctrl\+o to expand\)").unwrap();
    static ref BLANK_COLLAPSE_RE: Regex = Regex::new(r"\n{4,}").unwrap();
    static ref CODEX_IMAGE_TAG_RE: Regex = Regex::new(r"^</?image\b[^>]*>$").unwrap();
}

/// Strip line-anchored system tags, hook output, and Claude Code UI chrome.
///
/// Prose mentioning these strings inline is preserved verbatim.
pub fn strip_noise(text: &str) -> String {
    strip_noise_with_report(text).0
}

/// Strip noise and also return whether anything was removed.
pub fn strip_noise_with_report(text: &str) -> (String, bool) {
    if text.is_empty() {
        return (String::new(), false);
    }

    let (after_tags, removed_tags) = strip_noise_tags(text);
    let mut removed = removed_tags;
    let mut out_lines: Vec<String> = Vec::new();

    for line in after_tags.split_inclusive('\n') {
        let (body, nl) = if let Some(stripped) = line.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (line, "")
        };
        let check = body.strip_prefix("> ").unwrap_or(body);

        if NOISE_LINE_PREFIXES.iter().any(|p| check.starts_with(p))
            || HOOK_LINE_RE.is_match(body)
            || COLLAPSED_LINES_RE.is_match(body)
        {
            removed = true;
            continue;
        }

        let cleaned = CTRL_O_RE.replace_all(body, "");
        if cleaned.len() != body.len() {
            removed = true;
            out_lines.push(format!("{}{}", cleaned, nl));
        } else {
            out_lines.push(line.to_string());
        }
    }

    if !removed {
        return (text.to_string(), false);
    }

    let joined = out_lines.concat();
    let collapsed = BLANK_COLLAPSE_RE.replace_all(&joined, "\n\n\n");
    (collapsed.trim().to_string(), true)
}

/// Remove line-anchored `<tag ...>...</tag>` blocks without crossing blank lines.
fn strip_noise_tags(text: &str) -> (String, bool) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut output = String::with_capacity(text.len());
    let mut removed = false;
    let mut i = 0;

    while i < lines.len() {
        let line_no_nl = lines[i].strip_suffix('\n').unwrap_or(lines[i]);
        let line_no_cr = line_no_nl.strip_suffix('\r').unwrap_or(line_no_nl);
        let candidate = line_no_cr.strip_prefix("> ").unwrap_or(line_no_cr);

        let mut matched_close: Option<(usize, String)> = None;
        for tag in NOISE_TAGS {
            let open_prefix = format!("<{}", tag);
            if let Some(rest) = candidate.strip_prefix(&open_prefix) {
                let valid_open =
                    rest.starts_with('>') || rest.starts_with(' ') || rest.starts_with('\t');
                if !valid_open {
                    continue;
                }
                let close_tag = format!("</{}>", tag);
                // Same-line block check
                if let Some(close_pos) = candidate.find(&close_tag) {
                    let after = &candidate[close_pos + close_tag.len()..];
                    matched_close = Some((i, after.trim_start_matches([' ', '\t']).to_string()));
                    break;
                }
                // Multi-line block check, aborting on blank line
                let mut j = i + 1;
                while j < lines.len() {
                    let next_raw = lines[j].strip_suffix('\n').unwrap_or(lines[j]);
                    let next_clean = next_raw.strip_suffix('\r').unwrap_or(next_raw);
                    let next_inner = next_clean.strip_prefix("> ").unwrap_or(next_clean);
                    if next_inner.trim().is_empty() {
                        break;
                    }
                    if let Some(close_pos) = next_clean.find(&close_tag) {
                        let after = &next_clean[close_pos + close_tag.len()..];
                        matched_close =
                            Some((j, after.trim_start_matches([' ', '\t']).to_string()));
                        break;
                    }
                    j += 1;
                }
                break;
            }
        }

        if let Some((end_idx, trailing)) = matched_close {
            removed = true;
            if !trailing.is_empty() {
                output.push_str(&trailing);
                if lines[end_idx].ends_with('\n') {
                    output.push('\n');
                }
            }
            i = end_idx + 1;
        } else {
            output.push_str(lines[i]);
            i += 1;
        }
    }

    (output, removed)
}

// ── Public normalization entry points ────────────────────────────────────────

/// Standardize transcript to MemPalace format:
/// ```text
/// > user turn
/// ai response
///
/// > next user turn
/// next ai response
/// ```
pub fn normalize_transcript(content: &str) -> String {
    normalize_transcript_detailed(content).text
}

/// Normalize a transcript and keep each conversation in a bundle export
/// (Claude.ai privacy export, ChatGPT `conversations.json`) as its own string.
pub fn normalize_conversations(content: &str) -> Vec<String> {
    normalize_transcript_detailed(content).conversations
}

/// Normalize a transcript and return detected format, timestamps, warnings,
/// noise-stripping flag, and split conversations.
pub fn normalize_transcript_detailed(content: &str) -> NormalizedTranscript {
    if content.trim().is_empty() {
        return NormalizedTranscript::plain(
            content.to_string(),
            TranscriptFormat::PlainText,
            false,
        );
    }

    // Already has >= 3 `>` markers — pass through with safe line-anchored noise stripping.
    let quote_count = content
        .lines()
        .filter(|l| l.trim().starts_with('>'))
        .count();
    if quote_count >= 3 {
        let (cleaned, stripped) = strip_noise_with_report(content);
        return NormalizedTranscript::plain(cleaned, TranscriptFormat::QuoteTranscript, stripped);
    }

    // Try JSON / JSONL normalization when the content starts like JSON.
    let trimmed = content.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Some(bundle) = try_normalize_json_bundle(content) {
            let text = bundle.conversations.join("\n\n");
            let (timestamps, first_timestamp, last_timestamp) =
                summarize_timestamps(bundle.timestamps);
            return NormalizedTranscript {
                text,
                conversations: bundle.conversations,
                format: bundle.format,
                timestamps,
                first_timestamp,
                last_timestamp,
                turn_count: bundle.turn_count,
                noise_stripped: bundle.noise_stripped,
                warnings: bundle.warnings,
            };
        }
    }

    let (cleaned, stripped) = strip_noise_with_report(content);
    NormalizedTranscript::plain(cleaned, TranscriptFormat::PlainText, stripped)
}

// ── JSON / JSONL dispatch ────────────────────────────────────────────────────

fn try_normalize_json_bundle(content: &str) -> Option<ParsedBundle> {
    // JSONL parsers run first because multi-line JSONL is not a single JSON value.
    if let Some(bundle) = try_claude_code_jsonl(content) {
        return Some(bundle);
    }
    if let Some(bundle) = try_codex_jsonl(content) {
        return Some(bundle);
    }
    if let Some(bundle) = try_gemini_jsonl(content) {
        return Some(bundle);
    }
    if let Some(bundle) = try_pi_jsonl(content) {
        return Some(bundle);
    }

    // Single JSON document parsers.
    if let Ok(data) = serde_json::from_str::<Value>(content) {
        // Gemini JSON must run before Claude.ai JSON so `{"messages":[...]}`
        // with `role: "model"` is not claimed by Claude.ai (which would drop model turns).
        if let Some(bundle) = try_gemini_json(&data) {
            return Some(bundle);
        }
        if let Some(bundle) = try_claude_ai_json_bundle(&data) {
            return Some(bundle);
        }
        if let Some(bundle) = try_chatgpt_export_json_bundle(&data) {
            return Some(bundle);
        }
        if let Some(bundle) = try_chatgpt_json(&data) {
            return Some(bundle);
        }
        if let Some(bundle) = try_continue_json(&data) {
            return Some(bundle);
        }
        if let Some(bundle) = try_slack_json(&data) {
            return Some(bundle);
        }
    }

    // Generic JSONL fallback for custom {"role": ..., "content": ...} logs.
    if let Some(bundle) = try_generic_jsonl(content) {
        return Some(bundle);
    }

    None
}

// ── Format parsers ───────────────────────────────────────────────────────────

fn try_claude_code_jsonl(content: &str) -> Option<ParsedBundle> {
    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut tool_use_map: HashMap<String, String> = HashMap::new();
    let mut noise_stripped = false;
    let mut saw_claude_type = false;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !entry.is_object() {
            continue;
        }
        let msg_type = entry.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(msg_type, "human" | "user" | "assistant") {
            saw_claude_type = true;
        } else {
            continue;
        }
        let Some(message) = entry.get("message").and_then(|v| v.as_object()) else {
            continue;
        };
        let sent = extract_timestamp(entry.get("timestamp"));
        let msg_content = message.get("content").unwrap_or(&Value::Null);

        if msg_type == "assistant" {
            if let Some(arr) = msg_content.as_array() {
                for block in arr {
                    if block.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                        if let Some(id) = block.get("id").and_then(|v| v.as_str()) {
                            let name = block
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("Unknown");
                            tool_use_map.insert(id.to_string(), name.to_string());
                        }
                    }
                }
            }
        }

        if msg_type == "human" || msg_type == "user" {
            let is_tool_only = msg_content.as_array().is_some_and(|arr| {
                !arr.is_empty()
                    && arr
                        .iter()
                        .all(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_result"))
            });
            let raw_text = extract_content_with_tools(msg_content, &tool_use_map);
            let (text, stripped) = strip_noise_with_report(&raw_text);
            noise_stripped |= stripped;
            if text.is_empty() {
                continue;
            }
            if is_tool_only {
                if let Some(last) = messages.last_mut() {
                    if last.0 == "assistant" {
                        last.1.push('\n');
                        last.1.push_str(&text);
                        last.2 = later_timestamp(last.2.clone(), sent);
                    }
                }
            } else {
                messages.push(("user".to_string(), text, sent));
            }
        } else if msg_type == "assistant" {
            let raw_text = extract_content_with_tools(msg_content, &tool_use_map);
            let (text, stripped) = strip_noise_with_report(&raw_text);
            noise_stripped |= stripped;
            if text.is_empty() {
                continue;
            }
            if let Some(last) = messages.last_mut() {
                if last.0 == "assistant" {
                    last.1.push('\n');
                    last.1.push_str(&text);
                    last.2 = later_timestamp(last.2.clone(), sent);
                    continue;
                }
            }
            messages.push(("assistant".to_string(), text, sent));
        }
    }

    if saw_claude_type && messages.len() >= 2 {
        return Some(single_bundle(
            messages,
            TranscriptFormat::ClaudeCodeJsonl,
            noise_stripped,
            Vec::new(),
        ));
    }
    None
}

fn try_codex_jsonl(content: &str) -> Option<ParsedBundle> {
    let mut event_messages: Vec<ParsedMessage> = Vec::new();
    let mut response_messages: Vec<ParsedMessage> = Vec::new();
    let mut has_session_meta = false;
    let mut is_subagent = false;
    let mut noise_stripped = false;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let sent = extract_timestamp(obj.get("timestamp"));
        let entry_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

        if entry_type == "session_meta" {
            has_session_meta = true;
            if let Some(source) = obj
                .get("payload")
                .and_then(|p| p.get("source"))
                .and_then(|s| s.as_object())
            {
                if source.contains_key("subagent") {
                    is_subagent = true;
                }
            }
            continue;
        }

        let Some(payload) = obj.get("payload").and_then(|v| v.as_object()) else {
            continue;
        };

        if entry_type == "response_item" {
            if let Some((role, raw_text)) = codex_response_message(payload) {
                let (text, stripped) = strip_noise_with_report(&raw_text);
                noise_stripped |= stripped;
                if !text.is_empty() {
                    response_messages.push((role.to_string(), text, sent));
                }
            }
            continue;
        }

        if entry_type != "event_msg" {
            continue;
        }

        let payload_type = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let Some(msg) = payload.get("message").and_then(|v| v.as_str()) else {
            continue;
        };
        let (text, stripped) = strip_noise_with_report(msg.trim());
        noise_stripped |= stripped;
        if text.is_empty() {
            continue;
        }
        if payload_type == "user_message" {
            event_messages.push(("user".to_string(), text, sent));
        } else if payload_type == "agent_message" {
            event_messages.push(("assistant".to_string(), text, sent));
        }
    }

    if !has_session_meta {
        return None;
    }

    let messages = if !event_messages.is_empty() {
        event_messages
    } else if !is_subagent {
        response_messages
    } else {
        Vec::new()
    };

    if messages.len() >= 2 {
        return Some(single_bundle(
            messages,
            TranscriptFormat::CodexJsonl,
            noise_stripped,
            Vec::new(),
        ));
    }
    None
}

fn codex_response_message(
    payload: &serde_json::Map<String, Value>,
) -> Option<(&'static str, String)> {
    if payload.get("type").and_then(|v| v.as_str()) != Some("message") {
        return None;
    }
    let role = match payload.get("role").and_then(|v| v.as_str()) {
        Some("user") => "user",
        Some("assistant") => "assistant",
        _ => return None,
    };
    let blocks = payload.get("content").and_then(|v| v.as_array())?;
    let want_type = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };

    let kinds = if role == "user" {
        payload
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|m| m.get("content_item_kinds"))
            .and_then(|k| k.as_array())
            .filter(|k| k.len() == blocks.len())
    } else {
        None
    };

    let mut parts = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        if b.get("type").and_then(|v| v.as_str()) != Some(want_type) {
            continue;
        }
        let Some(text) = b.get("text").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(k) = kinds {
            if k[i].as_str() != Some("user.text") || CODEX_IMAGE_TAG_RE.is_match(text.trim()) {
                continue;
            }
        }
        parts.push(text);
    }

    let text = parts.join("\n").trim().to_string();
    if text.is_empty() {
        return None;
    }
    if kinds.is_none()
        && role == "user"
        && CODEX_SYNTHETIC_USER_PREFIXES
            .iter()
            .any(|p| text.starts_with(p))
    {
        return None;
    }
    Some((role, text))
}

fn try_gemini_jsonl(content: &str) -> Option<ParsedBundle> {
    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut has_session_metadata = false;
    let mut noise_stripped = false;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let entry_type = entry.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if entry_type == "session_metadata" {
            has_session_metadata = true;
            continue;
        }
        if !has_session_metadata {
            continue;
        }
        if entry_type != "user" && entry_type != "gemini" {
            continue;
        }
        let Some(blocks) = entry.get("content").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut parts = Vec::new();
        for block in blocks {
            if let Some(text) = block.get("text").and_then(|v| v.as_str()) {
                if !text.is_empty() {
                    parts.push(text);
                }
            }
        }
        let (text, stripped) = strip_noise_with_report(&parts.join(""));
        noise_stripped |= stripped;
        if text.trim().is_empty() {
            continue;
        }
        let role = if entry_type == "user" {
            "user"
        } else {
            "assistant"
        };
        messages.push((
            role.to_string(),
            text,
            extract_timestamp(entry.get("timestamp")),
        ));
    }

    if has_session_metadata && messages.len() >= 2 {
        return Some(single_bundle(
            messages,
            TranscriptFormat::GeminiJsonl,
            noise_stripped,
            Vec::new(),
        ));
    }
    None
}

fn try_pi_jsonl(content: &str) -> Option<ParsedBundle> {
    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut has_session_header = false;
    let mut noise_stripped = false;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let entry_type = entry.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if entry_type == "session" && entry.get("version").is_some() {
            has_session_header = true;
            continue;
        }
        if entry_type != "message" {
            continue;
        }
        let Some(message) = entry.get("message").and_then(|v| v.as_object()) else {
            continue;
        };
        let role = message.get("role").and_then(|v| v.as_str()).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let raw_text = extract_content(message.get("content").unwrap_or(&Value::Null));
        let (text, stripped) = strip_noise_with_report(&raw_text);
        noise_stripped |= stripped;
        if text.is_empty() {
            continue;
        }
        messages.push((
            role.to_string(),
            text,
            extract_timestamp(entry.get("timestamp")),
        ));
    }

    if has_session_header && messages.len() >= 2 {
        return Some(single_bundle(
            messages,
            TranscriptFormat::PiJsonl,
            noise_stripped,
            Vec::new(),
        ));
    }
    None
}

fn try_generic_jsonl(content: &str) -> Option<ParsedBundle> {
    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut noise_stripped = false;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let role_raw = obj
            .get("role")
            .or_else(|| obj.get("sender"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let role = match role_raw.as_str() {
            "user" | "human" => "user",
            "assistant" | "ai" | "model" => "assistant",
            _ => continue,
        };
        let raw_text = obj
            .get("content")
            .or_else(|| obj.get("text"))
            .or_else(|| obj.get("message"))
            .map(extract_content)
            .unwrap_or_default();
        let (text, stripped) = strip_noise_with_report(&raw_text);
        noise_stripped |= stripped;
        if text.is_empty() {
            continue;
        }
        let sent = extract_timestamp(
            obj.get("timestamp")
                .or_else(|| obj.get("created_at"))
                .or_else(|| obj.get("ts")),
        );
        messages.push((role.to_string(), text, sent));
    }

    if messages.len() >= 2 {
        return Some(single_bundle(
            messages,
            TranscriptFormat::GenericJsonl,
            noise_stripped,
            Vec::new(),
        ));
    }
    None
}

fn try_gemini_json(data: &Value) -> Option<ParsedBundle> {
    let contents = if let Some(obj) = data.as_object() {
        obj.get("contents")
            .or_else(|| obj.get("messages"))
            .and_then(|v| v.as_array())
    } else {
        data.as_array()
    }?;

    if contents.len() < 2 {
        return None;
    }

    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut has_model_role = false;
    let mut noise_stripped = false;

    for item in contents {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let raw_text = if let Some(parts) = obj.get("parts").and_then(|v| v.as_array()) {
            let mut text_parts = Vec::new();
            for p in parts {
                if let Some(s) = p.as_str() {
                    text_parts.push(s);
                } else if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                    text_parts.push(t);
                }
            }
            text_parts.join("").trim().to_string()
        } else {
            extract_content(obj.get("content").unwrap_or(&Value::Null))
        };
        let (text, stripped) = strip_noise_with_report(&raw_text);
        noise_stripped |= stripped;
        if text.is_empty() {
            continue;
        }
        let sent = extract_timestamp(obj.get("timestamp").or_else(|| obj.get("createTime")));
        match role {
            "user" => messages.push(("user".to_string(), text, sent)),
            "model" => {
                has_model_role = true;
                messages.push(("assistant".to_string(), text, sent));
            }
            "assistant" => messages.push(("assistant".to_string(), text, sent)),
            _ => {}
        }
    }

    if has_model_role && messages.len() >= 2 {
        return Some(single_bundle(
            messages,
            TranscriptFormat::GeminiJson,
            noise_stripped,
            Vec::new(),
        ));
    }
    None
}

fn try_claude_ai_json_bundle(data: &Value) -> Option<ParsedBundle> {
    if let Some(arr) = data.as_array() {
        // Privacy export: array of conversation objects with chat_messages/messages.
        if arr.first().is_some_and(|first| {
            first
                .as_object()
                .is_some_and(|o| o.contains_key("chat_messages") || o.contains_key("messages"))
        }) {
            let mut conversations = Vec::new();
            let mut all_timestamps = Vec::new();
            let mut total_turns = 0usize;
            let mut noise_stripped = false;

            for convo in arr {
                let Some(list) = convo
                    .get("chat_messages")
                    .or_else(|| convo.get("messages"))
                    .and_then(|v| v.as_array())
                else {
                    continue;
                };
                let (msgs, stripped) = collect_claude_ai_messages(list);
                noise_stripped |= stripped;
                if msgs.len() >= 2 {
                    total_turns += msgs.len();
                    for (_, _, ts) in &msgs {
                        if let Some(t) = ts {
                            all_timestamps.push(t.clone());
                        }
                    }
                    conversations.push(messages_to_transcript(msgs));
                }
            }

            if !conversations.is_empty() {
                return Some(ParsedBundle {
                    conversations,
                    format: TranscriptFormat::ClaudeAiJson,
                    timestamps: all_timestamps,
                    turn_count: total_turns,
                    noise_stripped,
                    warnings: Vec::new(),
                });
            }
            return None;
        }

        let (msgs, noise_stripped) = collect_claude_ai_messages(arr);
        if msgs.len() >= 2 {
            return Some(single_bundle(
                msgs,
                TranscriptFormat::ClaudeAiJson,
                noise_stripped,
                Vec::new(),
            ));
        }
        return None;
    }

    if let Some(obj) = data.as_object() {
        let list = obj
            .get("messages")
            .and_then(|v| v.as_array())
            .or_else(|| obj.get("chat_messages").and_then(|v| v.as_array()))?;
        let (msgs, noise_stripped) = collect_claude_ai_messages(list);
        if msgs.len() >= 2 {
            return Some(single_bundle(
                msgs,
                TranscriptFormat::ClaudeAiJson,
                noise_stripped,
                Vec::new(),
            ));
        }
    }
    None
}

fn collect_claude_ai_messages(list: &[Value]) -> (Vec<ParsedMessage>, bool) {
    let mut messages = Vec::new();
    let mut noise_stripped = false;

    for item in list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let role = obj
            .get("role")
            .or_else(|| obj.get("sender"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mut raw_text = extract_content(obj.get("content").unwrap_or(&Value::Null));
        if raw_text.is_empty() {
            raw_text = obj
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
        }
        let (text, stripped) = strip_noise_with_report(&raw_text);
        noise_stripped |= stripped;
        if text.is_empty() {
            continue;
        }
        let sent = extract_timestamp(
            obj.get("timestamp")
                .or_else(|| obj.get("created_at"))
                .or_else(|| obj.get("updated_at")),
        );
        if role == "user" || role == "human" {
            messages.push(("user".to_string(), text, sent));
        } else if role == "assistant" || role == "ai" {
            messages.push(("assistant".to_string(), text, sent));
        }
    }

    (messages, noise_stripped)
}

fn try_chatgpt_export_json_bundle(data: &Value) -> Option<ParsedBundle> {
    let arr = data.as_array()?;
    let mut conversations = Vec::new();
    let mut all_timestamps = Vec::new();
    let mut total_turns = 0usize;
    let mut noise_stripped = false;

    for item in arr {
        if let Some(bundle) = try_chatgpt_json(item) {
            total_turns += bundle.turn_count;
            noise_stripped |= bundle.noise_stripped;
            all_timestamps.extend(bundle.timestamps);
            conversations.extend(bundle.conversations);
        }
    }

    if !conversations.is_empty() {
        return Some(ParsedBundle {
            conversations,
            format: TranscriptFormat::ChatGptExportJson,
            timestamps: all_timestamps,
            turn_count: total_turns,
            noise_stripped,
            warnings: Vec::new(),
        });
    }
    None
}

fn try_chatgpt_json(data: &Value) -> Option<ParsedBundle> {
    let mapping = data.get("mapping").and_then(|v| v.as_object())?;

    // Prefer the active branch ending at `current_node`, falling back to root->first_child.
    let active_nodes = chatgpt_active_path(mapping, data.get("current_node"));
    let (active_msgs, active_stripped) = collect_chatgpt_messages(&active_nodes);
    if active_msgs.len() >= 2 {
        return Some(single_bundle(
            active_msgs,
            TranscriptFormat::ChatGptJson,
            active_stripped,
            Vec::new(),
        ));
    }

    let root_nodes = chatgpt_root_path(mapping);
    let (root_msgs, root_stripped) = collect_chatgpt_messages(&root_nodes);
    if root_msgs.len() >= 2 {
        return Some(single_bundle(
            root_msgs,
            TranscriptFormat::ChatGptJson,
            root_stripped,
            Vec::new(),
        ));
    }

    None
}

fn chatgpt_active_path<'a>(
    mapping: &'a serde_json::Map<String, Value>,
    current_node: Option<&Value>,
) -> Vec<&'a Value> {
    let mut path = Vec::new();
    let mut visited = HashSet::new();
    let mut current_id = current_node.and_then(|v| v.as_str());

    while let Some(id) = current_id {
        if !visited.insert(id) {
            break;
        }
        let Some(node) = mapping.get(id) else {
            break;
        };
        path.push(node);
        current_id = node.get("parent").and_then(|v| v.as_str());
    }

    path.reverse();
    path
}

fn chatgpt_root_path(mapping: &serde_json::Map<String, Value>) -> Vec<&Value> {
    let mut root_id = None;
    let mut fallback_root = None;

    for (node_id, node) in mapping {
        let has_no_parent = node.get("parent").is_none_or(|v| v.is_null());
        if has_no_parent {
            let has_no_msg = node.get("message").is_none_or(|v| v.is_null());
            if has_no_msg {
                root_id = Some(node_id.as_str());
                break;
            } else if fallback_root.is_none() {
                fallback_root = Some(node_id.as_str());
            }
        }
    }

    let mut path = Vec::new();
    let mut visited = HashSet::new();
    let mut current_id = root_id.or(fallback_root);

    while let Some(id) = current_id {
        if !visited.insert(id) {
            break;
        }
        let Some(node) = mapping.get(id) else {
            break;
        };
        path.push(node);
        current_id = node
            .get("children")
            .and_then(|v| v.as_array())
            .and_then(|v| v.first())
            .and_then(|v| v.as_str());
    }

    path
}

fn collect_chatgpt_messages(nodes: &[&Value]) -> (Vec<ParsedMessage>, bool) {
    let mut messages = Vec::new();
    let mut noise_stripped = false;

    for node in nodes {
        let Some(msg) = node.get("message").and_then(|v| v.as_object()) else {
            continue;
        };
        let role = msg
            .get("author")
            .and_then(|v| v.get("role"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mut raw_text = String::new();
        if let Some(parts) = msg
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(|v| v.as_array())
        {
            for p in parts {
                if let Some(s) = p.as_str() {
                    if !s.is_empty() {
                        if !raw_text.is_empty() {
                            raw_text.push(' ');
                        }
                        raw_text.push_str(s);
                    }
                }
            }
        }
        let (text, stripped) = strip_noise_with_report(raw_text.trim());
        noise_stripped |= stripped;
        if text.is_empty() {
            continue;
        }
        let sent = extract_timestamp(
            msg.get("create_time")
                .or_else(|| msg.get("update_time"))
                .or_else(|| msg.get("timestamp")),
        );
        if role == "user" {
            messages.push(("user".to_string(), text, sent));
        } else if role == "assistant" {
            messages.push(("assistant".to_string(), text, sent));
        }
    }

    (messages, noise_stripped)
}

fn try_continue_json(data: &Value) -> Option<ParsedBundle> {
    let history = data.get("history").and_then(|v| v.as_array())?;
    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut noise_stripped = false;
    let session_ts = extract_timestamp(data.get("dateCreated"));

    for item in history {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let raw_text = extract_content(obj.get("content").unwrap_or(&Value::Null));
        let (text, stripped) = strip_noise_with_report(&raw_text);
        noise_stripped |= stripped;
        if text.is_empty() {
            continue;
        }
        let sent = extract_timestamp(obj.get("timestamp")).or_else(|| session_ts.clone());
        match role {
            "user" => messages.push(("user".to_string(), text, sent)),
            "assistant" => messages.push(("assistant".to_string(), text, sent)),
            "tool" => {
                if let Some(last) = messages.last_mut() {
                    if last.0 == "assistant" {
                        last.1.push_str(&format!("\n[tool] {}", text));
                        last.2 = later_timestamp(last.2.clone(), sent);
                    }
                }
            }
            _ => {}
        }
    }

    if messages.len() >= 2 {
        return Some(single_bundle(
            messages,
            TranscriptFormat::ContinueJson,
            noise_stripped,
            Vec::new(),
        ));
    }
    None
}

fn try_slack_json(data: &Value) -> Option<ParsedBundle> {
    let list = data.as_array()?;
    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut seen_users: HashMap<String, &'static str> = HashMap::new();
    let mut last_role: Option<&'static str> = None;
    let mut noise_stripped = false;

    for item in list {
        if item.get("type").and_then(|v| v.as_str()) != Some("message") {
            continue;
        }
        let raw_user_id = item
            .get("user")
            .and_then(|v| v.as_str())
            .or_else(|| item.get("username").and_then(|v| v.as_str()))
            .unwrap_or("");
        let user_id = sanitize_speaker_id(raw_user_id);
        let raw_text = item
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();

        if user_id.is_empty() || raw_text.is_empty() {
            continue;
        }
        let (text, stripped) = strip_noise_with_report(raw_text);
        noise_stripped |= stripped;
        if text.is_empty() {
            continue;
        }

        let role = if let Some(&existing) = seen_users.get(&user_id) {
            existing
        } else {
            let assigned = if seen_users.is_empty() {
                "user"
            } else if last_role == Some("user") {
                "assistant"
            } else {
                "user"
            };
            seen_users.insert(user_id, assigned);
            assigned
        };
        last_role = Some(role);
        let sent = extract_timestamp(item.get("ts").or_else(|| item.get("timestamp")));
        messages.push((role.to_string(), text, sent));
    }

    if messages.len() >= 2 {
        let warnings = vec![
            "slack-export: multi-party chat — speaker roles are positional, not verified"
                .to_string(),
        ];
        return Some(single_bundle(
            messages,
            TranscriptFormat::SlackJson,
            noise_stripped,
            warnings,
        ));
    }
    None
}

// ── Extraction & formatting helpers ──────────────────────────────────────────

fn sanitize_speaker_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c == '[' || c == ']' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn extract_content(content: &Value) -> String {
    extract_content_with_tools(content, &HashMap::new())
}

fn extract_content_with_tools(content: &Value, tool_use_map: &HashMap<String, String>) -> String {
    if let Some(s) = content.as_str() {
        return s.trim().to_string();
    }
    if let Some(arr) = content.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                parts.push(s.to_string());
            } else if let Some(obj) = item.as_object() {
                match obj.get("type").and_then(|v| v.as_str()) {
                    Some("text") => {
                        if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
                            parts.push(text.to_string());
                        }
                    }
                    Some("tool_use") => {
                        let name = obj
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Unknown");
                        parts.push(format!("[tool_use: {}]", name));
                    }
                    Some("tool_result") => {
                        let tool_id = obj
                            .get("tool_use_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let name = tool_use_map
                            .get(tool_id)
                            .map(String::as_str)
                            .unwrap_or("tool");
                        let body = obj.get("content").map(extract_content).unwrap_or_default();
                        if !body.is_empty() {
                            parts.push(format!("[tool_result: {}] {}", name, body));
                        }
                    }
                    _ => {}
                }
            }
        }
        return parts.join(" ").trim().to_string();
    }
    if let Some(obj) = content.as_object() {
        if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
            return text.trim().to_string();
        }
    }
    String::new()
}

fn extract_timestamp(value: Option<&Value>) -> Option<String> {
    let val = value?;
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Slack `ts` values are numeric epoch strings like "1710000000.123456".
        if let Ok(secs) = trimmed.parse::<f64>() {
            return format_epoch_seconds(secs);
        }
        return Some(trimmed.to_string());
    }
    if let Some(secs) = val.as_f64() {
        return format_epoch_seconds(secs);
    }
    None
}

fn format_epoch_seconds(secs: f64) -> Option<String> {
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    // Heuristic: values > 1e12 are milliseconds.
    let normalized = if secs > 1_000_000_000_000.0 {
        secs / 1000.0
    } else {
        secs
    };
    let whole = normalized.floor() as i64;
    let nanos = ((normalized - normalized.floor()) * 1_000_000_000.0)
        .round()
        .clamp(0.0, 999_999_999.0) as u32;
    DateTime::from_timestamp(whole, nanos).map(|dt| dt.to_rfc3339())
}

fn later_timestamp(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(x), Some(y)) => {
            if y > x {
                Some(y)
            } else {
                Some(x)
            }
        }
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn summarize_timestamps(raw: Vec<String>) -> (Vec<String>, Option<String>, Option<String>) {
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for ts in raw {
        if seen.insert(ts.clone()) {
            unique.push(ts);
        }
    }
    let first = unique.first().cloned();
    let last = unique.last().cloned();
    (unique, first, last)
}

fn single_bundle(
    messages: Vec<ParsedMessage>,
    format: TranscriptFormat,
    noise_stripped: bool,
    warnings: Vec<String>,
) -> ParsedBundle {
    let turn_count = messages.len();
    let timestamps: Vec<String> = messages
        .iter()
        .filter_map(|(_, _, ts)| ts.clone())
        .collect();
    let transcript = messages_to_transcript(messages);
    ParsedBundle {
        conversations: vec![transcript],
        format,
        timestamps,
        turn_count,
        noise_stripped,
        warnings,
    }
}

fn messages_to_transcript(messages: Vec<ParsedMessage>) -> String {
    let mut lines = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        let (role, text, _) = &messages[i];
        if role == "user" {
            lines.push(format!("> {}", text));
            if i + 1 < messages.len() && messages[i + 1].0 == "assistant" {
                lines.push(messages[i + 1].1.clone());
                i += 2;
            } else {
                i += 1;
            }
        } else {
            lines.push(text.clone());
            i += 1;
        }
        lines.push(String::new());
    }
    lines.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_normalize_plain_text() {
        let content = "Hello world\nThis is a test";
        assert_eq!(normalize_transcript(content), content);
    }

    #[test]
    fn test_normalize_existing_transcript() {
        let content = "> hello\nworld\n\n> how are you?\nfine";
        assert_eq!(normalize_transcript(content), content);
    }

    #[test]
    fn test_normalize_claude_code() {
        let jsonl = r#"{"type": "human", "message": {"content": "hello"}}
{"type": "assistant", "message": {"content": "hi there"}}"#;
        let expected = "> hello\nhi there";
        assert_eq!(normalize_transcript(jsonl), expected);
    }

    #[test]
    fn test_normalize_claude_code_user_and_noise_and_timestamps() {
        let jsonl = r#"{"type": "user", "timestamp": "2026-01-01T10:00:00Z", "message": {"content": "<system-reminder>\nsecret hook\n</system-reminder>\nHow do I deploy?"}}
{"type": "assistant", "timestamp": "2026-01-01T10:00:05Z", "message": {"content": [{"type": "text", "text": "Run cargo build."}, {"type": "tool_use", "id": "t1", "name": "Bash"}]}}
{"type": "user", "timestamp": "2026-01-01T10:00:06Z", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "Finished release"}]}}"#;
        let res = normalize_transcript_detailed(jsonl);
        assert_eq!(res.format, TranscriptFormat::ClaudeCodeJsonl);
        assert!(res.noise_stripped);
        assert!(!res.text.contains("system-reminder"));
        assert!(!res.text.contains("secret hook"));
        assert!(res.text.contains("> How do I deploy?"));
        assert!(res.text.contains("[tool_use: Bash]"));
        assert!(res.text.contains("[tool_result: Bash] Finished release"));
        assert_eq!(res.first_timestamp.as_deref(), Some("2026-01-01T10:00:00Z"));
        assert_eq!(res.last_timestamp.as_deref(), Some("2026-01-01T10:00:06Z"));
    }

    #[test]
    fn test_normalize_codex_jsonl_event_msg() {
        let jsonl = r#"{"type":"session_meta","timestamp":"2026-02-01T12:00:00Z","payload":{"source":"cli"}}
{"type":"event_msg","timestamp":"2026-02-01T12:00:01Z","payload":{"type":"user_message","message":"Fix the bug"}}
{"type":"event_msg","timestamp":"2026-02-01T12:00:05Z","payload":{"type":"agent_message","message":"Patched the parser"}}"#;
        let res = normalize_transcript_detailed(jsonl);
        assert_eq!(res.format, TranscriptFormat::CodexJsonl);
        assert_eq!(res.text, "> Fix the bug\nPatched the parser");
        assert_eq!(res.turn_count, 2);
        assert_eq!(res.first_timestamp.as_deref(), Some("2026-02-01T12:00:01Z"));
        assert_eq!(res.last_timestamp.as_deref(), Some("2026-02-01T12:00:05Z"));
    }

    #[test]
    fn test_normalize_codex_jsonl_response_item_skips_synthetic() {
        let jsonl = r#"{"type":"session_meta","timestamp":"2026-02-01T12:00:00Z","payload":{"source":"cli"}}
{"type":"response_item","timestamp":"2026-02-01T12:00:01Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>hidden</environment_context>"}]}}
{"type":"response_item","timestamp":"2026-02-01T12:00:02Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Real question"}]}}
{"type":"response_item","timestamp":"2026-02-01T12:00:03Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Real answer"}]}}"#;
        let res = normalize_transcript_detailed(jsonl);
        assert_eq!(res.format, TranscriptFormat::CodexJsonl);
        assert_eq!(res.text, "> Real question\nReal answer");
    }

    #[test]
    fn test_normalize_codex_subagent_skips_response_item_fallback() {
        let jsonl = r#"{"type":"session_meta","timestamp":"2026-02-01T12:00:00Z","payload":{"source":{"subagent":"reviewer"}}}
{"type":"response_item","timestamp":"2026-02-01T12:00:02Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Reviewed transcript"}]}}
{"type":"response_item","timestamp":"2026-02-01T12:00:03Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Review output"}]}}"#;
        let res = normalize_transcript_detailed(jsonl);
        assert_eq!(res.format, TranscriptFormat::PlainText);
    }

    #[test]
    fn test_normalize_gemini_jsonl() {
        let jsonl = r#"{"type":"user","content":[{"text":"preamble should be dropped"}]}
{"type":"session_metadata","session_id":"abc"}
{"type":"user","timestamp":"2026-03-01T09:00:00Z","content":[{"text":"Hello "},{"text":"Gemini"}]}
{"type":"message_update","tokens":42}
{"type":"gemini","timestamp":"2026-03-01T09:00:02Z","content":[{"text":"Hello human!"}]}"#;
        let res = normalize_transcript_detailed(jsonl);
        assert_eq!(res.format, TranscriptFormat::GeminiJsonl);
        assert_eq!(res.text, "> Hello Gemini\nHello human!");
        assert!(!res.text.contains("preamble"));
        assert_eq!(res.first_timestamp.as_deref(), Some("2026-03-01T09:00:00Z"));
    }

    #[test]
    fn test_normalize_gemini_json_messages_wrapper() {
        let json = r#"{
            "messages": [
                {"role": "user", "content": "What is Rust?"},
                {"role": "model", "content": "A systems language."}
            ]
        }"#;
        let res = normalize_transcript_detailed(json);
        assert_eq!(res.format, TranscriptFormat::GeminiJson);
        assert_eq!(res.text, "> What is Rust?\nA systems language.");
    }

    #[test]
    fn test_normalize_gemini_json_contents() {
        let json = r#"{
            "contents": [
                {"role": "user", "parts": [{"text": "Explain HNSW"}]},
                {"role": "model", "parts": [{"text": "Hierarchical navigable small world graphs."}]}
            ]
        }"#;
        let res = normalize_transcript_detailed(json);
        assert_eq!(res.format, TranscriptFormat::GeminiJson);
        assert_eq!(
            res.text,
            "> Explain HNSW\nHierarchical navigable small world graphs."
        );
    }

    #[test]
    fn test_normalize_pi_jsonl() {
        let jsonl = r#"{"type":"session","version":1}
{"type":"message","timestamp":"2026-03-02T10:00:00Z","message":{"role":"user","content":"Check tests"}}
{"type":"message","timestamp":"2026-03-02T10:00:01Z","message":{"role":"toolResult","content":"ignored"}}
{"type":"message","timestamp":"2026-03-02T10:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"All passing."}]}}"#;
        let res = normalize_transcript_detailed(jsonl);
        assert_eq!(res.format, TranscriptFormat::PiJsonl);
        assert_eq!(res.text, "> Check tests\nAll passing.");
    }

    #[test]
    fn test_normalize_continue_json() {
        let json = r#"{
            "dateCreated": "2026-03-03T11:00:00Z",
            "history": [
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "Run lint"},
                {"role": "assistant", "content": "Running clippy."},
                {"role": "tool", "content": "0 warnings"}
            ]
        }"#;
        let res = normalize_transcript_detailed(json);
        assert_eq!(res.format, TranscriptFormat::ContinueJson);
        assert_eq!(res.text, "> Run lint\nRunning clippy.\n[tool] 0 warnings");
    }

    #[test]
    fn test_normalize_generic_jsonl() {
        let jsonl = r#"{"role":"user","content":"Status?","timestamp":"2026-03-04T08:00:00Z"}
{"role":"assistant","text":"Green build.","timestamp":"2026-03-04T08:00:03Z"}"#;
        let res = normalize_transcript_detailed(jsonl);
        assert_eq!(res.format, TranscriptFormat::GenericJsonl);
        assert_eq!(res.text, "> Status?\nGreen build.");
        assert_eq!(res.first_timestamp.as_deref(), Some("2026-03-04T08:00:00Z"));
    }

    #[test]
    fn test_normalize_claude_ai() {
        let json = r#"[
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "hi"}
        ]"#;
        let expected = "> hello\nhi";
        assert_eq!(normalize_transcript(json), expected);
    }

    #[test]
    fn test_normalize_chatgpt() {
        let json = r#"{
            "mapping": {
                "root": {
                    "parent": null,
                    "message": null,
                    "children": ["msg1"]
                },
                "msg1": {
                    "parent": "root",
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["hello"]}
                    },
                    "children": ["msg2"]
                },
                "msg2": {
                    "parent": "msg1",
                    "message": {
                        "author": {"role": "assistant"},
                        "content": {"parts": ["hi"]}
                    },
                    "children": []
                }
            }
        }"#;
        let expected = "> hello\nhi";
        assert_eq!(normalize_transcript(json), expected);
    }

    #[test]
    fn test_normalize_chatgpt_export_array_and_active_branch() {
        let json = r#"[
            {
                "current_node": "m2b",
                "mapping": {
                    "root": {"parent": null, "message": null, "children": ["m1"]},
                    "m1": {"parent": "root", "message": {"author": {"role": "user"}, "create_time": 1700000000, "content": {"parts": ["First"]}}, "children": ["m2a", "m2b"]},
                    "m2a": {"parent": "m1", "message": {"author": {"role": "assistant"}, "content": {"parts": ["Old draft"]}}, "children": []},
                    "m2b": {"parent": "m1", "message": {"author": {"role": "assistant"}, "create_time": 1700000010, "content": {"parts": ["Final answer"]}}, "children": []}
                }
            },
            {
                "mapping": {
                    "root": {"parent": null, "message": null, "children": ["n1"]},
                    "n1": {"parent": "root", "message": {"author": {"role": "user"}, "content": {"parts": ["Second convo"]}}, "children": ["n2"]},
                    "n2": {"parent": "n1", "message": {"author": {"role": "assistant"}, "content": {"parts": ["Second reply"]}}, "children": []}
                }
            }
        ]"#;
        let res = normalize_transcript_detailed(json);
        assert_eq!(res.format, TranscriptFormat::ChatGptExportJson);
        assert_eq!(res.conversations.len(), 2);
        assert_eq!(res.conversations[0], "> First\nFinal answer");
        assert!(!res.text.contains("Old draft"));
        assert_eq!(res.conversations[1], "> Second convo\nSecond reply");
        assert_eq!(res.timestamps.len(), 2);
    }

    #[test]
    fn test_normalize_slack() {
        let json = r#"[
            {"type": "message", "user": "U1", "text": "hello"},
            {"type": "message", "user": "U2", "text": "hi"}
        ]"#;
        let expected = "> hello\nhi";
        assert_eq!(normalize_transcript(json), expected);
    }

    #[test]
    fn test_normalize_slack_warns_positional_roles() {
        let json = r#"[
            {"type": "message", "user": "U1", "ts": "1700000000.0", "text": "hello"},
            {"type": "message", "user": "U2", "ts": "1700000005.0", "text": "hi"}
        ]"#;
        let res = normalize_transcript_detailed(json);
        assert_eq!(res.format, TranscriptFormat::SlackJson);
        assert!(!res.warnings.is_empty());
        assert_eq!(res.timestamps.len(), 2);
    }

    #[test]
    fn test_normalize_empty() {
        assert_eq!(normalize_transcript("   "), "   ");
    }

    #[test]
    fn test_normalize_passthrough() {
        let content = "> 1\n2\n\n> 3\n4\n\n> 5\n6";
        assert_eq!(normalize_transcript(content), content);
    }

    #[test]
    fn test_normalize_invalid_json() {
        let content = "{ \"invalid\": ";
        assert_eq!(normalize_transcript(content), content);
    }

    #[test]
    fn test_normalize_claude_ai_chat_messages() {
        let json = r#"{
            "chat_messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"}
            ]
        }"#;
        let expected = "> hello\nhi";
        assert_eq!(normalize_transcript(json), expected);
    }

    #[test]
    fn test_normalize_claude_ai_privacy_export_split() {
        let json = r#"[
            {"chat_messages": [{"sender": "human", "text": "Hi A"}, {"sender": "assistant", "text": "Hello A"}]},
            {"chat_messages": [{"sender": "human", "text": "Hi B"}, {"sender": "assistant", "text": "Hello B"}]}
        ]"#;
        let convos = normalize_conversations(json);
        assert_eq!(convos.len(), 2);
        assert_eq!(convos[0], "> Hi A\nHello A");
        assert_eq!(convos[1], "> Hi B\nHello B");
    }

    #[test]
    fn test_normalize_chatgpt_fallback() {
        let json = r#"{
            "mapping": {
                "root": {
                    "parent": null,
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["root msg"]}
                    },
                    "children": ["msg2"]
                },
                "msg2": {
                    "parent": "root",
                    "message": {
                        "author": {"role": "assistant"},
                        "content": {"parts": ["hi"]}
                    },
                    "children": []
                }
            }
        }"#;
        let expected = "> root msg\nhi";
        assert_eq!(normalize_transcript(json), expected);
    }

    #[test]
    fn test_normalize_slack_multiple_users() {
        let json = r#"[
            {"type": "message", "user": "U1", "text": "msg1"},
            {"type": "message", "user": "U2", "text": "msg2"},
            {"type": "message", "user": "U3", "text": "msg3"}
        ]"#;
        let res = normalize_transcript(json);
        assert!(res.contains("> msg1"));
        assert!(res.contains("msg2"));
        assert!(res.contains("> msg3"));
    }

    #[test]
    fn test_strip_noise_preserves_inline_prose_and_neighboring_messages() {
        let text = "<system-reminder>\ndangling unclosed tag\n\nImportant user note mentioning <system-reminder> inline.\nCURRENT TIME: 2026-01-01\nRan 2 Stop hooks\n… +12 lines\nOutput [120 tokens] (ctrl+o to expand)\n";
        let (cleaned, stripped) = strip_noise_with_report(text);
        assert!(stripped);
        assert!(cleaned.contains("dangling unclosed tag"));
        assert!(cleaned.contains("Important user note mentioning <system-reminder> inline."));
        assert!(!cleaned.contains("CURRENT TIME:"));
        assert!(!cleaned.contains("Ran 2 Stop hooks"));
        assert!(!cleaned.contains("… +12 lines"));
        assert!(!cleaned.contains("[120 tokens]"));
        assert!(cleaned.contains("Output"));
    }

    #[test]
    fn test_extract_content_complex() {
        let content = json!([
            {"type": "text", "text": "part1"},
            "part2",
            {"other": "ignore"}
        ]);
        assert_eq!(extract_content(&content), "part1 part2");

        let content_obj = json!({"text": "only text"});
        assert_eq!(extract_content(&content_obj), "only text");
    }

    #[test]
    fn test_messages_to_transcript_adjacent() {
        let messages = vec![
            ("assistant".to_string(), "hi".to_string(), None),
            ("assistant".to_string(), "there".to_string(), None),
        ];
        let res = messages_to_transcript(messages);
        assert_eq!(res, "hi\n\nthere");
    }
}
