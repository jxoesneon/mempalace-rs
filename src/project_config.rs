//! Project-scoped MemPalace mining configuration.
//!
//! Upstream resolves project files in this order: `mempalace.yaml`,
//! `mempalace.yml`, `mempal.yaml`, then `mempal.yml`. Project YAML is miner
//! input, not an operational configuration overlay: it can select the wing,
//! declare rooms used for file routing, and exclude project paths from the
//! scan. Operational values such as chunk sizes still come from
//! [`crate::config::MempalaceConfig`], whose precedence is environment over
//! the global config file over built-in defaults.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use yaml_serde::Value;

/// Project config filenames in upstream resolution order. The first regular
/// file wins; the `mempal.*` names are legacy aliases.
pub const PROJECT_CONFIG_FILENAMES: [&str; 4] = [
    "mempalace.yaml",
    "mempalace.yml",
    "mempal.yaml",
    "mempal.yml",
];

/// Every file MemPalace itself writes into a project. The miner never files
/// these as project content, matching upstream.
pub const MEMPALACE_PROJECT_FILES: [&str; 5] = [
    "mempalace.yaml",
    "mempalace.yml",
    "mempal.yaml",
    "mempal.yml",
    "entities.json",
];

/// A room declaration from project YAML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRoomConfig {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Original spelling used for routing when an unsafe configured name was
    /// converted to its safe slug. This is populated while loading, mirroring
    /// upstream's `match_name`; it is not a room-config key users need to write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_name: Option<String>,
}

/// Parsed project-level `mempalace.yaml` mining settings.
///
/// These are the keys upstream's miner consumes. Unknown keys are ignored by
/// serde rather than overlaid onto operational configuration; in particular a
/// project file cannot change chunking, search, backend, credential, endpoint,
/// or palace-path settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub rooms: Vec<ProjectRoomConfig>,
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
}

/// Result of resolving a project directory's miner-owned configuration.
#[derive(Debug, Clone)]
pub struct ProjectConfigResolution {
    pub project_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub project: ProjectConfig,
}

impl ProjectConfigResolution {
    /// Wing selected by this project after upstream sanitization, if a config
    /// file supplied a wing key or an invalid wing fell back to a usable name.
    pub fn wing(&self) -> Option<&str> {
        self.project.wing.as_deref()
    }

    /// Whether a project config file participated in this resolution.
    pub fn has_project_config(&self) -> bool {
        self.config_path.is_some()
    }

    /// Effective wing for mining. A valid explicit project wing is kept as
    /// written; an invalid one falls back to the normalized wing slug and then
    /// the normalized project directory name, matching upstream `_project_wing`.
    pub fn effective_wing(&self) -> String {
        project_wing(self.project.wing.as_deref(), &self.project_dir)
    }

    /// Rooms used for file routing. Upstream falls back to a single general
    /// room when no project config exists; an empty explicit list likewise
    /// leaves every file to the detector's general fallback.
    pub fn rooms_or_default(&self) -> Vec<ProjectRoomConfig> {
        if self.project.rooms.is_empty() {
            vec![ProjectRoomConfig {
                name: "general".to_string(),
                description: Some("All project files".to_string()),
                keywords: vec!["general".to_string()],
                match_name: None,
            }]
        } else {
            self.project.rooms.clone()
        }
    }
}

fn is_safe_project_name(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 128
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains(char::from(92u8))
        || trimmed.contains('\0')
    {
        return false;
    }
    let is_edge = |c: char| c.is_alphanumeric();
    let is_body = |c: char| c.is_alphanumeric() || matches!(c, '_' | ' ' | '.' | '\'' | '-');
    trimmed.chars().next().is_some_and(is_edge)
        && trimmed.chars().next_back().is_some_and(is_edge)
        && trimmed.chars().all(is_body)
}

fn slugify_room_name(value: &str) -> String {
    let mut slug = String::new();
    let mut in_invalid_run = false;
    for c in value.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() || c == '.' {
            slug.push(c);
            in_invalid_run = false;
        } else if !in_invalid_run {
            slug.push('-');
            in_invalid_run = true;
        }
    }
    while slug.contains("..") {
        slug = slug.replace("..", ".");
    }
    slug.trim_matches(|c| c == '-' || c == '.')
        .chars()
        .take(60)
        .collect()
}

fn dirname_wing(project_dir: &Path) -> String {
    project_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(crate::tunnels::normalize_wing_name)
        .filter(|wing| !wing.is_empty())
        .unwrap_or_else(|| "project".to_string())
}

fn project_wing(raw: Option<&str>, project_dir: &Path) -> String {
    let Some(raw) = raw else {
        return dirname_wing(project_dir);
    };
    let text = raw.trim();
    if is_safe_project_name(text) {
        return text.to_string();
    }
    let normalized = crate::tunnels::normalize_wing_name(text);
    if normalized.is_empty() {
        dirname_wing(project_dir)
    } else {
        normalized
    }
}

fn yaml_type_name(value: Option<&Value>) -> &'static str {
    match value {
        None | Some(Value::Null) => "NoneType",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Number(number)) => {
            if number.is_f64() {
                "float"
            } else {
                "int"
            }
        }
        Some(Value::String(_)) => "str",
        Some(Value::Sequence(_)) => "list",
        Some(Value::Mapping(_)) => "dict",
        Some(Value::Tagged(_)) => "tagged",
    }
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(if *value { "True" } else { "False" }.to_string()),
        _ => None,
    }
}

fn ascii_repr(text: &str) -> String {
    let backslash = char::from(92u8);
    let quote = char::from(39u8);
    let mut out = String::new();
    out.push(quote);
    for c in text.chars().take(80) {
        if c == backslash {
            out.push(backslash);
            out.push(backslash);
        } else if c == quote {
            out.push(backslash);
            out.push(quote);
        } else if c == char::from(10u8) {
            out.push(backslash);
            out.push('n');
        } else if c == char::from(13u8) {
            out.push(backslash);
            out.push('r');
        } else if c == char::from(9u8) {
            out.push(backslash);
            out.push('t');
        } else if c.is_ascii() && !c.is_control() {
            out.push(c);
        } else {
            let code = c as u32;
            out.push(backslash);
            if code <= 0xff {
                out.push_str(&format!("x{:02x}", code));
            } else if code <= 0xffff {
                out.push_str(&format!("u{:04x}", code));
            } else {
                out.push_str(&format!("U{:08x}", code));
            }
        }
        if out.len() >= 240 {
            break;
        }
    }
    out.push(quote);
    if out.len() > 244 {
        out.truncate(241);
        out.push_str("...");
    }
    out
}

fn shown_invalid(value: Option<&Value>) -> String {
    let text = value.and_then(scalar_text).unwrap_or_default();
    if text.is_empty() {
        format!("of type {}", yaml_type_name(value))
    } else {
        ascii_repr(&text)
    }
}

fn invalid_wing_warning(raw: Option<&Value>, wing: &str) -> String {
    format!(
        "  Invalid wing {} in project config: using {}.",
        shown_invalid(raw),
        ascii_repr(wing)
    )
}

fn warn_invalid_wing(raw: Option<&Value>, wing: &str) {
    eprintln!("{}", invalid_wing_warning(raw, wing));
}

fn invalid_room_warning(raw: Option<&Value>, source: &str, replacement: Option<&str>) -> String {
    let outcome = replacement
        .map(|name| format!("using {}", ascii_repr(name)))
        .unwrap_or_else(|| "skipping that room".to_string());
    format!(
        "  Invalid room name {} in {}: {}.",
        shown_invalid(raw),
        source,
        outcome
    )
}

fn warn_invalid_room(raw: Option<&Value>, source: &str, replacement: Option<&str>) {
    eprintln!("{}", invalid_room_warning(raw, source, replacement));
}

fn sanitize_wing_value(raw: Option<&Value>, project_dir: &Path) -> String {
    if let Some(Value::String(text)) = raw {
        let trimmed = text.trim();
        if is_safe_project_name(trimmed) {
            return trimmed.to_string();
        }
    }

    let text = raw.and_then(scalar_text).unwrap_or_default();
    let normalized = crate::tunnels::normalize_wing_name(&text);
    let wing = if normalized.is_empty() {
        dirname_wing(project_dir)
    } else {
        normalized
    };
    warn_invalid_wing(raw, &wing);
    wing
}

fn parse_keywords(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Sequence(items)) => items.iter().filter_map(scalar_text).collect(),
        Some(value) => scalar_text(value).into_iter().collect(),
        None => Vec::new(),
    }
}

fn clean_room_values(rooms: &[Value], source: &str) -> Vec<ProjectRoomConfig> {
    let mut clean = Vec::new();
    for room in rooms {
        let mapping = match room {
            Value::Mapping(mapping) => Some(mapping),
            _ => None,
        };
        let raw = mapping.and_then(|mapping| mapping.get("name"));

        if let Some(Value::String(text)) = raw {
            let trimmed = text.trim();
            if is_safe_project_name(trimmed) {
                clean.push(ProjectRoomConfig {
                    name: trimmed.to_string(),
                    description: mapping
                        .and_then(|mapping| mapping.get("description"))
                        .and_then(scalar_text),
                    keywords: parse_keywords(mapping.and_then(|mapping| mapping.get("keywords"))),
                    match_name: None,
                });
                continue;
            }
        }

        let text = raw.and_then(scalar_text).unwrap_or_default();
        let slug = slugify_room_name(&text);
        if !text.is_empty() && is_safe_project_name(&slug) {
            warn_invalid_room(raw, source, Some(&slug));
            clean.push(ProjectRoomConfig {
                name: slug,
                description: mapping
                    .and_then(|mapping| mapping.get("description"))
                    .and_then(scalar_text),
                keywords: parse_keywords(mapping.and_then(|mapping| mapping.get("keywords"))),
                match_name: Some(text),
            });
        } else {
            warn_invalid_room(raw, source, None);
        }
    }
    clean
}

fn parse_exclude_patterns(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(pattern)) => vec![pattern.clone()],
        Some(Value::Sequence(items)) => items.iter().filter_map(scalar_text).collect(),
        _ => Vec::new(),
    }
}

fn project_config_candidates(project_dir: &Path) -> Vec<PathBuf> {
    PROJECT_CONFIG_FILENAMES
        .iter()
        .map(|name| project_dir.join(name))
        .filter(|path| path.is_file())
        .collect()
}

fn multiple_project_configs_warning(project_dir: &Path, winner: &str, ignored: &[&str]) -> String {
    format!(
        "  Multiple project configs in {}: using {}, ignoring {}.",
        project_dir.display(),
        winner,
        ignored.join(", ")
    )
}

/// Return the winning project config file for `project_dir`, if one exists.
///
/// Only regular files count. This deliberately mirrors upstream's FIFO guard:
/// a non-regular file at a config name is treated as absent rather than opened.
/// Shadowed regular files are named on stderr, also matching upstream.
pub fn find_project_config(project_dir: impl AsRef<Path>) -> Option<PathBuf> {
    let project_dir = project_dir.as_ref();
    let found = project_config_candidates(project_dir);
    if found.len() > 1 {
        let shown_dir = project_dir
            .canonicalize()
            .unwrap_or_else(|_| project_dir.to_path_buf());
        let winner = found[0]
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let shadowed = found[1..]
            .iter()
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
            .collect::<Vec<_>>();
        eprintln!(
            "{}",
            multiple_project_configs_warning(&shown_dir, winner, &shadowed)
        );
    }
    found.into_iter().next()
}

fn load_project_config_path(path: &Path, project_dir: &Path) -> Result<ProjectConfig> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read project config {}", path.display()))?;
    if content.trim().is_empty() {
        return Ok(ProjectConfig::default());
    }
    let parsed = yaml_serde::from_str::<Value>(&content)
        .with_context(|| format!("failed to parse project config {}", path.display()))?;
    let Value::Mapping(mapping) = parsed else {
        anyhow::bail!(
            "project config {} must contain a YAML mapping",
            path.display()
        );
    };

    let source = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("mempalace.yaml");
    let wing = sanitize_wing_value(mapping.get("wing"), project_dir);
    let rooms = match mapping.get("rooms") {
        Some(Value::Sequence(items)) => clean_room_values(items, source),
        _ => Vec::new(),
    };
    let exclude_patterns = parse_exclude_patterns(mapping.get("exclude_patterns"));

    Ok(ProjectConfig {
        wing: Some(wing),
        rooms,
        exclude_patterns,
    })
}

/// Load the winning project config file, returning `Ok(None)` when absent.
pub fn load_project_config(project_dir: impl AsRef<Path>) -> Result<Option<ProjectConfig>> {
    let project_dir = project_dir.as_ref();
    let Some(path) = find_project_config(project_dir) else {
        return Ok(None);
    };
    load_project_config_path(&path, project_dir).map(Some)
}

/// Resolve the miner-owned configuration for a project directory.
///
/// This resolution is intentionally independent of operational configuration:
/// project YAML supplies only `wing`, `rooms`, and `exclude_patterns` to the
/// mining pipeline.
pub fn resolve_project_config(project_dir: impl AsRef<Path>) -> Result<ProjectConfigResolution> {
    let project_dir = project_dir.as_ref().to_path_buf();
    let config_path = find_project_config(&project_dir);
    let project = match &config_path {
        Some(path) => load_project_config_path(path, &project_dir)?,
        None => ProjectConfig::default(),
    };

    Ok(ProjectConfigResolution {
        project_dir,
        config_path,
        project,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_wing_warning_is_bounded_ascii_one_line_and_types_structures() {
        let hostile = format!("日本語\n## forged{}", "x".repeat(5000));
        let warning = invalid_wing_warning(Some(&Value::String(hostile)), "dir");
        assert!(warning.is_ascii());
        assert_eq!(warning.trim().lines().count(), 1);
        assert!(warning.len() < 300);

        let list_warning = invalid_wing_warning(Some(&Value::Sequence(vec![])), "dir");
        assert!(list_warning.contains("of type list"));
        let map_warning = invalid_wing_warning(Some(&Value::Mapping(Default::default())), "dir");
        assert!(map_warning.contains("of type dict"));
    }

    #[test]
    fn multiple_project_config_warning_names_winner_and_shadowed_files() {
        let warning = multiple_project_configs_warning(
            Path::new("/project"),
            "mempalace.yaml",
            &["mempalace.yml", "mempal.yaml"],
        );
        assert!(warning.contains("using mempalace.yaml"));
        assert!(warning.contains("mempalace.yml"));
        assert!(warning.contains("mempal.yaml"));
        assert_eq!(warning.trim().lines().count(), 1);
    }

    #[test]
    fn invalid_room_warning_is_bounded_ascii_one_line_and_types_structures() {
        let hostile = format!("日本語\n## forged{}", "x".repeat(5000));
        let warning = invalid_room_warning(
            Some(&Value::String(hostile)),
            "mempalace.yaml",
            Some("safe-slug"),
        );
        assert!(warning.is_ascii());
        assert_eq!(warning.trim().lines().count(), 1);
        assert!(warning.len() < 300);

        let list_warning =
            invalid_room_warning(Some(&Value::Sequence(vec![])), "mempalace.yaml", None);
        assert!(list_warning.contains("of type list"));
        assert!(list_warning.contains("skipping that room"));
    }
}
