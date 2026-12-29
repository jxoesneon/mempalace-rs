use serde_json::Value;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("{} is not valid JSON: {err}", path.display()))
}

fn assert_common_manifest_shape(manifest: &Value) {
    assert_eq!(manifest["name"], "mempalace");
    assert!(manifest["description"].as_str().unwrap().len() >= 30);
    assert!(manifest["author"]["name"].as_str().unwrap().len() > 0);
    assert_eq!(manifest["license"], "MIT");
    assert_eq!(
        manifest["repository"],
        "https://github.com/MemPalace/mempalace"
    );
    assert!(manifest["keywords"].as_array().unwrap().len() >= 5);
}

#[test]
fn claude_plugin_manifest_and_hooks_match_upstream_schema() {
    let plugin_dir = root().join(".claude-plugin");
    let manifest = read_json(&plugin_dir.join("plugin.json"));
    assert_common_manifest_shape(&manifest);
    assert_eq!(manifest["version"], "3.13.0");
    assert!(manifest["commands"].as_array().unwrap().is_empty());
    assert_eq!(
        manifest["mcpServers"]["mempalace"]["command"],
        "mempalace-mcp"
    );

    let marketplace = read_json(&plugin_dir.join("marketplace.json"));
    assert_eq!(marketplace["plugins"][0]["name"], "mempalace");
    assert_eq!(marketplace["plugins"][0]["source"], "./.claude-plugin");

    let mcp = read_json(&plugin_dir.join(".mcp.json"));
    assert_eq!(mcp["mempalace"]["command"], "mempalace-mcp");

    let hooks = read_json(&plugin_dir.join("hooks/hooks.json"));
    for (event, wrapper, timeout) in [
        ("Stop", "mempal-stop-hook.sh", 30),
        ("SessionEnd", "mempal-session-end-hook.sh", 10),
        ("PreCompact", "mempal-precompact-hook.sh", 90),
    ] {
        let command = hooks["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert_eq!(
            command,
            format!("bash \"${{CLAUDE_PLUGIN_ROOT}}/hooks/{wrapper}\"")
        );
        assert_eq!(hooks["hooks"][event][0]["hooks"][0]["timeout"], timeout);
        assert!(plugin_dir.join("hooks").join(wrapper).is_file());
    }
    assert!(plugin_dir.join("hooks/mempal_hook_run.sh").is_file());
}

#[test]
fn codex_plugin_manifest_hooks_and_support_files_match_upstream_schema() {
    let plugin_dir = root().join(".codex-plugin");
    let manifest = read_json(&plugin_dir.join("plugin.json"));
    assert_common_manifest_shape(&manifest);
    assert_eq!(manifest["version"], "3.13.0");
    assert_eq!(manifest["skills"], "./skills/");
    assert_eq!(manifest["mcpServers"], "./.mcp.json");
    assert!(manifest.get("hooks").is_none());
    assert_eq!(manifest["interface"]["displayName"], "MemPalace");
    assert_eq!(manifest["interface"]["category"], "Coding");

    let hooks = read_json(&plugin_dir.join("hooks.json"));
    for (event, arg) in [
        ("SessionStart", "session-start"),
        ("Stop", "stop"),
        ("PreCompact", "precompact"),
    ] {
        assert_eq!(
            hooks["hooks"][event][0]["hooks"][0]["command"],
            format!("\"${{CODEX_PLUGIN_ROOT}}/hooks/mempal-hook.sh\" {arg}")
        );
    }
    assert!(plugin_dir.join("hooks/mempal-hook.sh").is_file());
    assert!(plugin_dir.join("hooks/mempal_hook_run.sh").is_file());

    let marketplace = read_json(&root().join(".agents/plugins/marketplace.json"));
    assert_eq!(marketplace["plugins"][0]["name"], "mempalace");
    assert_eq!(
        marketplace["plugins"][0]["source"],
        serde_json::json!({"source": "local", "path": "./"})
    );
    let mcp = read_json(&root().join(".mcp.json"));
    assert_eq!(mcp["mcpServers"]["mempalace"]["command"], "mempalace-mcp");
}

#[test]
fn cursor_plugin_layout_and_optional_hook_installer_match_upstream() {
    let plugin_dir = root().join(".cursor-plugin");
    let manifest = read_json(&plugin_dir.join("plugin.json"));
    assert_common_manifest_shape(&manifest);
    assert!(manifest.get("version").is_none());
    assert_eq!(
        manifest["homepage"],
        "https://github.com/MemPalace/mempalace"
    );

    let marketplace = read_json(&plugin_dir.join("marketplace.json"));
    assert_eq!(marketplace["plugins"][0]["name"], "mempalace");
    assert_eq!(marketplace["plugins"][0]["source"], ".");

    let mcp = read_json(&plugin_dir.join("mcp.json"));
    assert_eq!(mcp["mcpServers"]["mempalace"]["command"], "mempalace-mcp");

    for command in [
        "mempalace-audit.md",
        "mempalace-help.md",
        "mempalace-init.md",
        "mempalace-mine.md",
        "mempalace-search.md",
        "mempalace-status.md",
    ] {
        assert!(root().join("commands").join(command).is_file());
    }
    for skill in [
        "mempalace",
        "mempalace-recall",
        "mempalace-task",
        "mempalace-logstream",
    ] {
        assert!(root().join("skills").join(skill).join("SKILL.md").is_file());
    }
    assert!(root().join("rules/mempalace-recall.mdc").is_file());

    for installer_file in [
        "install.sh",
        "lib/common.sh",
        "mempal_precompact_hook_cursor.sh",
        "mempal_save_hook_cursor.sh",
        "mempal_wake_hook_cursor.sh",
    ] {
        assert!(root().join("hooks/cursor").join(installer_file).is_file());
    }
}

#[test]
fn every_json_file_in_plugin_directories_is_valid() {
    for dir in [
        ".claude-plugin",
        ".codex-plugin",
        ".cursor-plugin",
        ".agents",
    ] {
        for entry in walkdir::WalkDir::new(root().join(dir)) {
            let entry = entry.unwrap();
            if entry.path().extension().and_then(|ext| ext.to_str()) == Some("json")
                || entry.file_name() == ".mcp.json"
            {
                read_json(entry.path());
            }
        }
    }
}
