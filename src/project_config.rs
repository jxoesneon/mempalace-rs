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
    /// Wing explicitly selected by this project, if any.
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
    slug.chars()
        .take(60)
        .collect::<String>()
        .trim_matches(|c| c == '-' || c == '.')
        .to_string()
}

fn project_wing(raw: Option<&str>, project_dir: &Path) -> String {
    let dirname_fallback = || {
        project_dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(crate::tunnels::normalize_wing_name)
            .filter(|wing| !wing.is_empty())
            .unwrap_or_else(|| "project".to_string())
    };
    let Some(raw) = raw else {
        return dirname_fallback();
    };
    let text = raw.trim();
    if is_safe_project_name(text) {
        return text.to_string();
    }
    let normalized = crate::tunnels::normalize_wing_name(text);
    if normalized.is_empty() {
        dirname_fallback()
    } else {
        normalized
    }
}

fn clean_room_names(mut rooms: Vec<ProjectRoomConfig>, source: &Path) -> Vec<ProjectRoomConfig> {
    let mut clean = Vec::new();
    for room in rooms.drain(..) {
        let original = room.name.trim().to_string();
        if is_safe_project_name(&original) {
            clean.push(ProjectRoomConfig {
                name: original,
                match_name: None,
                ..room
            });
            continue;
        }
        let slug = slugify_room_name(&original);
        if is_safe_project_name(&slug) {
            eprintln!(
                "  Invalid room name {:?} in {}: using {:?}.",
                original,
                source.display(),
                slug
            );
            clean.push(ProjectRoomConfig {
                name: slug,
                match_name: Some(original),
                ..room
            });
        } else {
            eprintln!(
                "  Invalid room name {:?} in {}: skipping that room.",
                original,
                source.display()
            );
        }
    }
    clean
}

/// Return the winning project config file for `project_dir`, if one exists.
///
/// Only regular files count. This deliberately mirrors upstream's FIFO guard:
/// a non-regular file at a config name is treated as absent rather than opened.
pub fn find_project_config(project_dir: impl AsRef<Path>) -> Option<PathBuf> {
    let project_dir = project_dir.as_ref();
    PROJECT_CONFIG_FILENAMES
        .iter()
        .map(|name| project_dir.join(name))
        .find(|path| path.is_file())
}

/// Load the winning project config file, returning `Ok(None)` when absent.
pub fn load_project_config(project_dir: impl AsRef<Path>) -> Result<Option<ProjectConfig>> {
    let project_dir = project_dir.as_ref();
    let Some(path) = find_project_config(project_dir) else {
        return Ok(None);
    };
    let content = fs::read_to_string(&path)
        .with_context(|| format!("failed to read project config {}", path.display()))?;
    if content.trim().is_empty() {
        return Ok(Some(ProjectConfig::default()));
    }
    let mut parsed = yaml_serde::from_str::<ProjectConfig>(&content)
        .with_context(|| format!("failed to parse project config {}", path.display()))?;
    parsed.rooms = clean_room_names(parsed.rooms, &path);
    Ok(Some(parsed))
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
        Some(_) => load_project_config(&project_dir)?.unwrap_or_default(),
        None => ProjectConfig::default(),
    };

    Ok(ProjectConfigResolution {
        project_dir,
        config_path,
        project,
    })
}
