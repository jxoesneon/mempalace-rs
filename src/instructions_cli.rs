//! Instructions CLI — manage per-agent and system instructions for the memory palace.
//!
//! This is a minimal Rust forward-port of the instruction/template management
//! surface found in upstream Python tooling. It stores text templates under the
//! configured MemPalace directory and lets users list, read, write, and delete
//! named instructions.

use crate::config::MempalaceConfig;
use crate::shared::{load_json_file, save_json_file};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

/// Built-in instruction names supported by `mempalace instructions <name>`.
pub const BUILTIN_INSTRUCTION_NAMES: &[&str] =
    &["init", "search", "mine", "help", "status", "audit"];

/// Return the built-in system instruction text for a known upstream subcommand.
pub fn builtin_instruction(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "init" => Some(
            "INIT:\n\
             You are an AI with a structured memory palace. Run `mempalace init <DIR> --yes` \
             to detect rooms and entities locally, optionally with `--auto-mine` to ingest the project. \
             Use `mempalace_add_drawer` to store critical facts across sessions.",
        ),
        "search" => Some(
            "SEARCH:\n\
             Use `mempalace search <QUERY>` (or MCP `mempalace_search`) to query the palace. \
             Filter with `--wing` and `--room` and rely on concrete keywords and identifiers when possible.",
        ),
        "mine" => Some(
            "MINE:\n\
             Ingest codebases and docs with `mempalace mine <DIR> --mode projects` \
             or chat exports with `mempalace mine <DIR> --mode convos`. \
             Use `--dry-run` to preview before writing.",
        ),
        "help" => Some(
            "HELP:\n\
             Core commands: init, mine, search, wake-up, status, export, sync, backup, \
             repair, repair-status, integrity-check, hallways, instructions, compress, prune, split.",
        ),
        "status" => Some(
            "STATUS:\n\
             Run `mempalace status` (or MCP `mempalace_status`) to inspect drawer counts, wings, and rooms. \
             Run `mempalace repair-status` and `mempalace integrity-check` for read-only health verification.",
        ),
        "audit" => Some(
            "AUDIT:\n\
             Review palace health with `mempalace repair-status` (SQLite vs HNSW counts), \
             `mempalace integrity-check` (SQLite quick_check), and `mempalace sync --dry-run` \
             to inspect drawers pointing to missing or gitignored files.",
        ),
        _ => None,
    }
}

/// Format the combined summary of all built-in instruction sections.
pub fn builtin_summary() -> String {
    let mut lines = vec![
        "System Prompts for AI Agents".to_string(),
        "============================".to_string(),
        String::new(),
    ];
    for name in BUILTIN_INSTRUCTION_NAMES {
        if let Some(text) = builtin_instruction(name) {
            lines.push(text.to_string());
            lines.push(String::new());
        }
    }
    lines.join("\n").trim_end().to_string()
}

/// A single named instruction template.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Instruction {
    pub name: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    pub updated_at: i64,
}

impl Instruction {
    pub fn new(name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            content: content.into(),
            description: None,
            tags: None,
            updated_at: chrono::Utc::now().timestamp(),
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = Some(tags);
        self
    }
}

/// Instructions manager.
#[derive(Debug, Clone)]
pub struct InstructionsCli {
    dir: PathBuf,
}

impl InstructionsCli {
    pub fn new(config: &MempalaceConfig) -> Self {
        Self {
            dir: config.config_dir.join("instructions"),
        }
    }

    pub fn from_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn ensure_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.dir).with_context(|| format!("creating {:?}", self.dir))?;
        Ok(())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.txt"))
    }

    fn meta_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    /// Sanitize a name so it is safe for a filename.
    pub fn sanitize_name(name: &str) -> String {
        name.chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .to_string()
    }

    /// Save or update an instruction.
    pub fn save(&self, instruction: &Instruction) -> Result<()> {
        self.ensure_dir()?;
        let name = Self::sanitize_name(&instruction.name);
        let content_path = self.path(&name);
        let meta_path = self.meta_path(&name);
        fs::write(&content_path, &instruction.content)
            .with_context(|| format!("writing instruction content to {content_path:?}"))?;
        save_json_file(&meta_path, instruction)
            .with_context(|| format!("writing instruction meta to {meta_path:?}"))?;
        Ok(())
    }

    /// Load a named instruction.
    pub fn load(&self, name: &str) -> Result<Instruction> {
        let name = Self::sanitize_name(name);
        let meta_path = self.meta_path(&name);
        let content = fs::read_to_string(self.path(&name))
            .with_context(|| format!("reading instruction {name}"))?;
        let mut instruction: Instruction = if meta_path.exists() {
            load_json_file(&meta_path).with_context(|| format!("parsing meta for {name}"))?
        } else {
            Instruction::new(name.clone(), content.clone())
        };
        instruction.content = content;
        Ok(instruction)
    }

    /// List all stored instruction names.
    pub fn list(&self) -> Result<Vec<String>> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if let Some(ext) = path.extension() {
                if ext == "txt" {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        names.push(stem.to_string());
                    }
                }
            }
        }
        names.sort();
        Ok(names)
    }

    /// Return all instructions as a map.
    pub fn load_all(&self) -> Result<HashMap<String, Instruction>> {
        let mut map = HashMap::new();
        for name in self.list()? {
            let inst = self.load(&name)?;
            map.insert(name, inst);
        }
        Ok(map)
    }

    /// Delete a named instruction.
    pub fn delete(&self, name: &str) -> Result<bool> {
        let name = Self::sanitize_name(name);
        let content_path = self.path(&name);
        let meta_path = self.meta_path(&name);
        let mut removed = false;
        if content_path.exists() {
            fs::remove_file(&content_path)?;
            removed = true;
        }
        if meta_path.exists() {
            fs::remove_file(&meta_path)?;
        }
        Ok(removed)
    }

    /// Get a rendered system prompt from an instruction by name, if it exists.
    pub fn render(&self, name: &str) -> Result<Option<String>> {
        if self.path(&Self::sanitize_name(name)).exists() {
            let inst = self.load(name)?;
            Ok(Some(inst.content))
        } else {
            Ok(None)
        }
    }

    /// Resolve an instruction by checking user-saved templates first, then built-ins.
    pub fn resolve(&self, name: &str) -> Result<Option<String>> {
        if let Some(content) = self.render(name)? {
            return Ok(Some(content));
        }
        Ok(builtin_instruction(name).map(ToString::to_string))
    }

    /// Search saved instruction templates (name, description, tags, content) case-insensitively.
    pub fn search(&self, query: &str) -> Result<Vec<Instruction>> {
        let needle = query.trim().to_ascii_lowercase();
        let mut names = self.list()?;
        names.sort();
        let mut matches = Vec::new();
        for name in names {
            let inst = self.load(&name)?;
            if needle.is_empty()
                || inst.name.to_ascii_lowercase().contains(&needle)
                || inst.content.to_ascii_lowercase().contains(&needle)
                || inst
                    .description
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains(&needle))
                || inst.tags.as_ref().is_some_and(|tags| {
                    tags.iter()
                        .any(|t| t.to_ascii_lowercase().contains(&needle))
                })
            {
                matches.push(inst);
            }
        }
        Ok(matches)
    }

    /// Search built-in instructions case-insensitively.
    pub fn search_builtins(query: &str) -> Vec<(&'static str, &'static str)> {
        let needle = query.trim().to_ascii_lowercase();
        BUILTIN_INSTRUCTION_NAMES
            .iter()
            .filter_map(|&name| {
                let text = builtin_instruction(name)?;
                if needle.is_empty()
                    || name.contains(&needle)
                    || text.to_ascii_lowercase().contains(&needle)
                {
                    Some((name, text))
                } else {
                    None
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn test_cli() -> InstructionsCli {
        InstructionsCli::from_dir(tempdir().unwrap().keep())
    }

    #[test]
    fn test_sanitize_name() {
        assert_eq!(InstructionsCli::sanitize_name("hello world"), "hello_world");
        assert_eq!(InstructionsCli::sanitize_name("!!!foo"), "foo");
    }

    #[test]
    fn test_save_and_load() {
        let cli = test_cli();
        let inst = Instruction::new("greeting", "Say hello.").with_description("greet");
        cli.save(&inst).unwrap();
        let loaded = cli.load("greeting").unwrap();
        assert_eq!(loaded.name, "greeting");
        assert_eq!(loaded.content, "Say hello.");
        assert_eq!(loaded.description, Some("greet".to_string()));
    }

    #[test]
    fn test_list() {
        let cli = test_cli();
        cli.save(&Instruction::new("a", "A")).unwrap();
        cli.save(&Instruction::new("b", "B")).unwrap();
        let names = cli.list().unwrap();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn test_load_all() {
        let cli = test_cli();
        cli.save(&Instruction::new("x", "X")).unwrap();
        let all = cli.load_all().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all["x"].content, "X");
    }

    #[test]
    fn test_delete() {
        let cli = test_cli();
        cli.save(&Instruction::new("d", "D")).unwrap();
        assert!(cli.delete("d").unwrap());
        assert!(!cli.delete("d").unwrap());
    }

    #[test]
    fn test_render_missing() {
        let cli = test_cli();
        assert!(cli.render("missing").unwrap().is_none());
    }

    #[test]
    fn test_render_existing() {
        let cli = test_cli();
        cli.save(&Instruction::new("sys", "You are helpful."))
            .unwrap();
        assert_eq!(cli.render("sys").unwrap().unwrap(), "You are helpful.");
    }

    #[test]
    fn test_load_without_meta() {
        let cli = test_cli();
        cli.ensure_dir().unwrap();
        fs::write(cli.path("raw"), "raw content").unwrap();
        let loaded = cli.load("raw").unwrap();
        assert_eq!(loaded.content, "raw content");
        assert_eq!(loaded.name, "raw");
    }

    #[test]
    fn test_search_and_resolve_with_builtins() {
        let cli = test_cli();
        cli.save(
            &Instruction::new("deploy", "Always run cargo test before deploying.")
                .with_description("Release checklist")
                .with_tags(vec!["ci".to_string(), "rust".to_string()]),
        )
        .unwrap();

        let hits = cli.search("checklist").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "deploy");

        let tag_hits = cli.search("rust").unwrap();
        assert_eq!(tag_hits.len(), 1);

        assert!(cli.resolve("init").unwrap().unwrap().contains("INIT:"));
        assert_eq!(
            cli.resolve("deploy").unwrap().unwrap(),
            "Always run cargo test before deploying."
        );
        assert!(cli.resolve("nonexistent").unwrap().is_none());

        // Override a built-in with a saved template
        cli.save(&Instruction::new("init", "Custom init instructions"))
            .unwrap();
        assert_eq!(
            cli.resolve("init").unwrap().unwrap(),
            "Custom init instructions"
        );

        let builtin_hits = InstructionsCli::search_builtins("quick_check");
        assert!(builtin_hits.iter().any(|(name, _)| *name == "audit"));
        assert!(builtin_summary().contains("AUDIT:"));
    }
}
