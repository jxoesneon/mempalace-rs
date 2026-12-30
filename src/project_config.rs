//! Project-scoped MemPalace configuration.
//!
//! Upstream resolves project files in this order: `mempalace.yaml`,
//! `mempalace.yml`, `mempal.yaml`, then `mempal.yml`.  Project YAML is the
//! highest-precedence configuration layer supported here.  The effective
//! chain is `project > environment > global config.json > built-in default`:
//! callers pass a [`MempalaceConfig`] that has already applied its global file
//! and environment layers, and this module overlays only explicit project
//! keys on that value.
//!
//! For parity and safety the project overlay is operational, not credential or
//! backend routing configuration: palace/backend paths, service URLs, tokens,
//! and LLM endpoints are never taken from a checked-out project file.

use crate::config::MempalaceConfig;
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

/// Human-readable precedence implemented by [`resolve_project_config`].
pub const PROJECT_CONFIG_PRECEDENCE: &str = "project > env > global > default";

/// A room declaration from project YAML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRoomConfig {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
}

/// Parsed project-level `mempalace.yaml` settings.
///
/// `wing`, `rooms`, and `exclude_patterns` are the upstream miner-owned keys.
/// The optional numeric/search/operational keys are explicit project overlays
/// for settings that are otherwise read from the environment, global config,
/// or defaults. Unknown keys are ignored rather than failing, matching
/// upstream's forward-compatible treatment of hand-written YAML.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectConfig {
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub default_wing: Option<String>,
    #[serde(default)]
    pub rooms: Vec<ProjectRoomConfig>,
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
    #[serde(default)]
    pub chunk_size: Option<usize>,
    #[serde(default)]
    pub chunk_overlap: Option<usize>,
    #[serde(default)]
    pub min_chunk_size: Option<usize>,
    #[serde(default)]
    pub max_chunks_per_file: Option<usize>,
    #[serde(default)]
    pub mine_timeout_hours: Option<u64>,
    #[serde(default)]
    pub search_results: Option<usize>,
    #[serde(default)]
    pub hybrid_vector_weight: Option<f32>,
    #[serde(default)]
    pub hybrid_bm25_weight: Option<f32>,
    #[serde(default)]
    pub hybrid_fusion: Option<String>,
    #[serde(default)]
    pub entity_languages: Option<Vec<String>>,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub convo_spellcheck: Option<bool>,
    #[serde(default)]
    pub topic_tunnel_min_count: Option<usize>,
    #[serde(default)]
    pub hallway_min_count: Option<usize>,
    #[serde(default)]
    pub hallway_auto_max_wing_drawers: Option<usize>,
    #[serde(default)]
    pub post_mine_integrity_check: Option<String>,
    #[serde(default)]
    pub integrity_full_check_interval_hours: Option<f64>,
    #[serde(default)]
    pub max_backups: Option<usize>,
}

/// Result of resolving a project directory against a global configuration.
#[derive(Debug, Clone)]
pub struct ProjectConfigResolution {
    pub project_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub project: ProjectConfig,
    /// Effective configuration after project keys are overlaid.
    pub config: MempalaceConfig,
    /// Names of config fields overlaid by explicit project keys.
    pub applied_overrides: Vec<String>,
}

impl ProjectConfigResolution {
    /// Wing explicitly selected by this project, if any.
    pub fn wing(&self) -> Option<&str> {
        self.project
            .wing
            .as_deref()
            .or(self.project.default_wing.as_deref())
    }

    /// Whether a project config file participated in this resolution.
    pub fn has_project_config(&self) -> bool {
        self.config_path.is_some()
    }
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
    let parsed = yaml_serde::from_str::<ProjectConfig>(&content)
        .with_context(|| format!("failed to parse project config {}", path.display()))?;
    Ok(Some(parsed))
}

/// Resolve project configuration over an already environment-resolved global
/// configuration.
///
/// The precedence is [`PROJECT_CONFIG_PRECEDENCE`]. Since the input config has
/// already applied environment variables, each explicit project key overlaid
/// here deterministically wins over environment, global file, and default
/// values. Projects without a config file receive the input unchanged.
pub fn resolve_project_config(
    project_dir: impl AsRef<Path>,
    global_config: &MempalaceConfig,
) -> Result<ProjectConfigResolution> {
    let project_dir = project_dir.as_ref().to_path_buf();
    let config_path = find_project_config(&project_dir);
    let project = match &config_path {
        Some(_) => load_project_config(&project_dir)?.unwrap_or_default(),
        None => ProjectConfig::default(),
    };
    let mut config = global_config.clone();
    let mut applied_overrides = Vec::new();

    if let Some(wing) = project
        .wing
        .as_deref()
        .or(project.default_wing.as_deref())
        .map(str::trim)
        .filter(|wing| !wing.is_empty())
    {
        config.default_wing = wing.to_string();
        applied_overrides.push("default_wing".to_string());
    }
    if let Some(value) = project.chunk_size {
        config.chunk_size = value;
        applied_overrides.push("chunk_size".to_string());
    }
    if let Some(value) = project.chunk_overlap {
        config.chunk_overlap = value;
        applied_overrides.push("chunk_overlap".to_string());
    }
    if let Some(value) = project.min_chunk_size {
        config.min_chunk_size = value;
        applied_overrides.push("min_chunk_size".to_string());
    }
    if let Some(value) = project.max_chunks_per_file {
        config.max_chunks_per_file = value;
        applied_overrides.push("max_chunks_per_file".to_string());
    }
    if let Some(value) = project.mine_timeout_hours {
        config.mine_timeout_hours = value;
        applied_overrides.push("mine_timeout_hours".to_string());
    }
    if let Some(value) = project.search_results {
        config.search_results = value;
        applied_overrides.push("search_results".to_string());
    }
    if let Some(value) = project.hybrid_vector_weight {
        if value.is_finite() {
            config.hybrid_vector_weight = value;
            applied_overrides.push("hybrid_vector_weight".to_string());
        }
    }
    if let Some(value) = project.hybrid_bm25_weight {
        if value.is_finite() {
            config.hybrid_bm25_weight = value;
            applied_overrides.push("hybrid_bm25_weight".to_string());
        }
    }
    if let Some(value) = project
        .hybrid_fusion
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        config.hybrid_fusion = value.to_ascii_lowercase();
        applied_overrides.push("hybrid_fusion".to_string());
    }
    if let Some(values) = &project.entity_languages {
        let values: Vec<String> = values
            .iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect();
        if !values.is_empty() {
            config.entity_languages = values;
            applied_overrides.push("entity_languages".to_string());
        }
    }
    if let Some(value) = project
        .lang
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        config.lang = Some(value.to_string());
        applied_overrides.push("lang".to_string());
    }
    if let Some(value) = project.convo_spellcheck {
        config.convo_spellcheck = value;
        applied_overrides.push("convo_spellcheck".to_string());
    }
    if let Some(value) = project.topic_tunnel_min_count {
        config.topic_tunnel_min_count = value.max(1);
        applied_overrides.push("topic_tunnel_min_count".to_string());
    }
    if let Some(value) = project.hallway_min_count {
        config.hallway_min_count = value.max(1);
        applied_overrides.push("hallway_min_count".to_string());
    }
    if let Some(value) = project.hallway_auto_max_wing_drawers {
        config.hallway_auto_max_wing_drawers = value;
        applied_overrides.push("hallway_auto_max_wing_drawers".to_string());
    }
    if let Some(value) = project
        .post_mine_integrity_check
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let normalized = value.to_ascii_lowercase();
        if matches!(normalized.as_str(), "scoped" | "full") {
            config.post_mine_integrity_check = normalized;
            applied_overrides.push("post_mine_integrity_check".to_string());
        }
    }
    if let Some(value) = project.integrity_full_check_interval_hours {
        if value.is_finite() && value >= 0.0 {
            config.integrity_full_check_interval_hours = value;
            applied_overrides.push("integrity_full_check_interval_hours".to_string());
        }
    }
    if let Some(value) = project.max_backups {
        config.max_backups = value;
        applied_overrides.push("max_backups".to_string());
    }

    Ok(ProjectConfigResolution {
        project_dir,
        config_path,
        project,
        config,
        applied_overrides,
    })
}

/// Argument-order convenience wrapper used by callers that think of the
/// global config as the value being resolved.
pub fn resolve_for_project(
    global_config: &MempalaceConfig,
    project_dir: impl AsRef<Path>,
) -> Result<ProjectConfigResolution> {
    resolve_project_config(project_dir, global_config)
}
