//! Canonical shared-brain rules renderer.
//!
//! Rust port of upstream `mempalace/instructions_cli.py` rules behavior. The
//! template is kept byte-identical to upstream
//! `mempalace/instructions/shared_brain_rules.md`.

use anyhow::{bail, Result};

const SHARED_BRAIN_RULES: &str = include_str!("instructions/shared_brain_rules.md");
const RULES_MARKER_END: &str = "<!-- mempalace-shared-brain:end -->";
const COORDINATION_HEADING: &str = "Coordination (logstream):\n";
const INBOX_RULE: &str = "- Inbox:";

/// Longest-first substitutions for the lightweight MCP tool surface.
pub const MCP_LIGHT_SUBSTITUTIONS: &[(&str, &str)] = &[
    ("mempalace_kg_supersede", "palace_exec KG SUPERSEDE"),
    ("mempalace_kg_invalidate", "palace_exec KG INVALIDATE"),
    ("mempalace_kg_query", "palace_query KG"),
    ("mempalace_kg_add", "palace_exec KG ADD"),
    ("mempalace_add_drawer", "palace_exec ADD"),
    ("mempalace_event_append", "palace_coordinate EVENT APPEND"),
    ("mempalace_event_list", "palace_coordinate EVENT LIST"),
    ("mempalace_event_wait", "palace_coordinate EVENT WAIT"),
    ("mempalace_event_ack", "palace_coordinate EVENT ACK"),
    ("mempalace_patch_submit", "palace_coordinate PATCH SUBMIT"),
    ("mempalace_artifact_get", "palace_coordinate ARTIFACT GET"),
    ("mempalace_search", "palace_query FIND"),
];

pub const COORDINATION_SKILL_POINTER: &str = "- When the user asks you to listen, coordinate or delegate, or you\n  accept a task, load the `mempalace-logstream` skill before any\n  logstream event call: it holds the inbox, watcher, ack, topic,\n  delegation and patch rules.\n";

fn validate_identity_component(name: &str, value: &str) -> Result<String> {
    let value = value.trim();
    let valid = !value.is_empty()
        && value.chars().enumerate().all(|(index, c)| {
            c.is_ascii_lowercase()
                || c.is_ascii_digit()
                || (index > 0 && matches!(c, '.' | '_' | '-'))
        });
    if !valid {
        bail!(
            "--{name} must be a stable lowercase token like windows, grok, or mempalace (letters, digits, '.', '_', '-'; no colons, no uppercase)"
        );
    }
    Ok(value.to_string())
}

/// Swap classic MCP tool names for the lightweight triad, or leave as-is.
pub fn apply_mcp_shape(body: &str, mcp: &str) -> Result<String> {
    match mcp {
        "full" => Ok(body.to_string()),
        "light" => {
            let mut body = body.to_string();
            for (full_name, light_name) in MCP_LIGHT_SUBSTITUTIONS {
                body = body.replace(full_name, light_name);
            }
            Ok(body)
        }
        _ => bail!("--mcp must be 'full' or 'light'"),
    }
}

fn normalize_line_endings(body: &str) -> String {
    body.replace("\r\n", "\n").replace('\r', "\n")
}

/// Keep the coordination section inline, or replace it with a skill pointer.
pub fn apply_coordination_shape(body: &str, coordination: &str) -> Result<String> {
    let normalized_body = normalize_line_endings(body);
    match coordination {
        "inline" => Ok(normalized_body),
        "skill" => {
            let Some(heading_pos) = normalized_body.find(COORDINATION_HEADING) else {
                bail!("rules template lost its 'Coordination (logstream):' section");
            };
            let section_start = heading_pos + COORDINATION_HEADING.len();
            let section = &normalized_body[section_start..];
            let Some(inbox_pos) = section.find(INBOX_RULE) else {
                bail!("rules template lost its logstream inbox rule");
            };
            Ok(format!(
                "{}{}{}",
                &normalized_body[..section_start],
                &section[..inbox_pos],
                COORDINATION_SKILL_POINTER
            ))
        }
        _ => bail!("--coordination must be 'inline' or 'skill'"),
    }
}

fn rules_marker_start(host: &str, harness: &str, project: &str, flags: &str) -> String {
    format!(
        "<!-- mempalace-shared-brain:start (canonical source: mempalace repo integrations/shared/coordination-protocol.md — edit there, re-render with `mempalace rules --host {host} --harness {harness} --project {project}{flags}`) -->"
    )
}

/// Render the canonical shared-brain rules block for one agent identity.
pub fn render_shared_brain_rules(
    host: &str,
    harness: &str,
    project: &str,
    mcp: &str,
    coordination: &str,
) -> Result<String> {
    let host = validate_identity_component("host", host)?;
    let harness = validate_identity_component("harness", harness)?;
    let project = validate_identity_component("project", project)?;

    let body = normalize_line_endings(SHARED_BRAIN_RULES)
        .replace("<HOST>", &host)
        .replace("<HARNESS>", &harness)
        .replace("<PROJECT>", &project);
    let body = apply_coordination_shape(&body, coordination)?;
    let body = apply_mcp_shape(&body, mcp)?;

    let mut flag_parts = Vec::new();
    if mcp == "light" {
        flag_parts.push("--mcp light");
    }
    if coordination == "skill" {
        flag_parts.push("--coordination skill");
    }
    let flags = if flag_parts.is_empty() {
        String::new()
    } else {
        format!(" {}", flag_parts.join(" "))
    };

    Ok(format!(
        "{}\n\n{}\n\n{}",
        rules_marker_start(&host, &harness, &project, &flags),
        body.trim_end_matches('\n'),
        RULES_MARKER_END
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_identity_and_markers() {
        let rendered =
            render_shared_brain_rules("windows", "grok", "mempalace", "full", "inline").unwrap();
        assert!(rendered.contains("windows:grok:<project>"));
        assert!(rendered.contains("windows:grok:mempalace"));
        assert!(rendered.contains("mempalace_event_list"));
        assert!(rendered.starts_with("<!-- mempalace-shared-brain:start"));
        assert!(rendered.ends_with("<!-- mempalace-shared-brain:end -->"));
    }

    #[test]
    fn rejects_bad_identity_components() {
        for bad in ["", "two words", "Windows", "grok:tui", "x-->", "a{b}"] {
            assert!(render_shared_brain_rules(bad, "grok", "mempalace", "full", "inline").is_err());
            assert!(
                render_shared_brain_rules("windows", bad, "mempalace", "full", "inline").is_err()
            );
            assert!(render_shared_brain_rules("windows", "grok", bad, "full", "inline").is_err());
        }
    }

    #[test]
    fn light_mode_substitutes_tool_names() {
        let light = render_shared_brain_rules("mac", "claude", "myapp", "light", "inline").unwrap();
        assert!(light.contains("palace_coordinate EVENT LIST"));
        assert!(!light.contains("mempalace_event_list"));
        assert!(light.lines().next().unwrap().contains("--mcp light"));
    }

    #[test]
    fn skill_mode_replaces_coordination_detail() {
        let skill = render_shared_brain_rules("mac", "claude", "myapp", "full", "skill").unwrap();
        assert!(!skill.contains("mempalace_event_list"));
        assert!(skill.contains("load the `mempalace-logstream` skill"));
        assert!(skill.contains("mempalace_search"));
        assert!(skill
            .lines()
            .next()
            .unwrap()
            .contains("--coordination skill"));
    }

    #[test]
    fn skill_mode_replaces_coordination_detail_with_crlf_input() {
        let crlf = "intro\r\nCoordination (logstream):\r\n\r\n- Inbox:\r\n  detail\r\n";
        let skill = apply_coordination_shape(crlf, "skill").unwrap();
        assert!(!skill.contains("  detail"));
        assert!(skill.contains("load the `mempalace-logstream` skill"));
        assert!(!skill.contains('\r'));
    }

    #[test]
    fn inline_mode_normalizes_crlf_input() {
        let crlf = "one\r\ntwo\rthree";
        assert_eq!(
            apply_coordination_shape(crlf, "inline").unwrap(),
            "one\ntwo\nthree"
        );
    }
}
