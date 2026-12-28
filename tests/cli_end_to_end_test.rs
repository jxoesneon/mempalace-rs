use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

fn bin_path() -> PathBuf {
    if let Ok(p) = env::var("CARGO_BIN_EXE_mempalace-rs") {
        return PathBuf::from(p);
    }
    let mut path = env::current_exe().unwrap();
    path.pop();
    path.pop();
    if cfg!(windows) {
        path.push("mempalace-rs.exe");
    } else {
        path.push("mempalace-rs");
    }
    path
}

fn alias_bin_path(name: &str) -> PathBuf {
    if let Ok(p) = env::var(format!("CARGO_BIN_EXE_{name}")) {
        return PathBuf::from(p);
    }
    let mut path = env::current_exe().unwrap();
    path.pop();
    path.pop();
    if cfg!(windows) {
        path.push(format!("{name}.exe"));
    } else {
        path.push(name);
    }
    path
}

fn real_models_dir() -> Option<PathBuf> {
    if let Ok(dir) = env::var("MEMPALACE_MODELS_DIR") {
        let p = PathBuf::from(dir);
        if p.exists() {
            return Some(p);
        }
    }
    let home = env::var("HOME").or_else(|_| env::var("USERPROFILE")).ok()?;
    let cache = PathBuf::from(home).join(".fastembed_cache");
    cache.exists().then_some(cache)
}

fn run_cli(home: &Path, palace_dir: &Path, args: &[&str]) -> Output {
    run_cli_with_env(home, palace_dir, args, &[])
}

fn run_cli_with_env(
    home: &Path,
    palace_dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &Path)],
) -> Output {
    let mut cmd = Command::new(bin_path());
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("MEMPALACE_TEST_MODE")
        .env_remove("MEMPALACE_CONFIG_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("MEMPALACE_PALACE_PATH")
        .env_remove("MEMPAL_PALACE_PATH")
        .arg("--palace")
        .arg(palace_dir)
        .args(args);
    if let Some(models) = real_models_dir() {
        cmd.env("MEMPALACE_MODELS_DIR", models);
    }
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("failed to execute mempalace-rs")
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn assert_success(out: &Output, label: &str) {
    assert!(
        out.status.success(),
        "{label} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        stdout_str(out),
        stderr_str(out)
    );
}

fn memory_count(palace: &Path, needle: &str) -> i64 {
    let conn = rusqlite::Connection::open(palace.join("vectors.db")).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM memories WHERE text_content LIKE ?1",
        rusqlite::params![format!("%{needle}%")],
        |row| row.get(0),
    )
    .unwrap()
}

fn total_memory_count(palace: &Path) -> i64 {
    let conn = rusqlite::Connection::open(palace.join("vectors.db")).unwrap();
    conn.query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .unwrap()
}

fn read_markdown_tree(dir: &Path) -> String {
    let mut text = String::new();
    for entry in walkdir::WalkDir::new(dir).into_iter().flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            text.push_str(&fs::read_to_string(path).unwrap());
            text.push('\n');
        }
    }
    text
}

#[test]
fn test_cli_p0_acceptance_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let palace = tmp.path().join("palace");
    let project = tmp.path().join("acceptproj");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&palace).unwrap();
    fs::create_dir_all(project.join("backend")).unwrap();

    let _ = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&project)
        .output();
    fs::write(project.join(".gitignore"), "secret_notes.md\n").unwrap();
    fs::write(
        project.join("backend").join("auth.rs"),
        "pub fn acceptance_auth() { /* NORMAL_MARKER acceptance authentication memory with enough surrounding text to be mined and indexed reliably. */ }\n",
    )
    .unwrap();
    fs::write(
        project.join("secret_notes.md"),
        "# Ignored acceptance note\n\nIGNORED_MARKER should be indexed only when mine is invoked with --include-ignored. This sentence makes the note large enough for normal ingestion.\n",
    )
    .unwrap();
    fs::write(
        project.join("orphan.rs"),
        "pub fn orphan() { /* ORPHAN_MARKER is mined first, then the source file is deleted so sync can verify dry-run and apply behavior. */ }\n",
    )
    .unwrap();

    // init <dir> --yes --auto-mine --lang en --no-llm
    let init = run_cli(
        &home,
        &palace,
        &[
            "init",
            project.to_str().unwrap(),
            "--yes",
            "--auto-mine",
            "--lang",
            "en",
            "--no-llm",
        ],
    );
    assert_success(&init, "init --yes --auto-mine");
    assert!(project.join("mempalace.yaml").exists());
    let config_dir = home.join(".mempalace");
    assert!(config_dir.join("entity_registry.json").exists());
    assert!(config_dir.join("aaak_entities.md").exists());
    assert!(config_dir.join("critical_facts.md").exists());
    assert!(palace.join("vectors.db").exists());
    assert!(
        memory_count(&palace, "NORMAL_MARKER") > 0,
        "auto-mine did not index the normal project file"
    );
    assert_eq!(
        memory_count(&palace, "IGNORED_MARKER"),
        0,
        "auto-mine unexpectedly indexed the gitignored file"
    );

    // mine --mode projects --include-ignored
    let mine = run_cli(
        &home,
        &palace,
        &[
            "mine",
            project.to_str().unwrap(),
            "--mode",
            "projects",
            "--include-ignored",
        ],
    );
    assert_success(&mine, "mine --mode projects --include-ignored");
    assert!(
        memory_count(&palace, "IGNORED_MARKER") > 0,
        "--include-ignored did not index the gitignored file"
    );

    // wake-up and wakeup both use the embedder-free path.
    let empty_model_cache = tmp.path().join("empty-model-cache");
    fs::create_dir_all(&empty_model_cache).unwrap();
    let wake = run_cli_with_env(
        &home,
        &palace,
        &["wake-up", "--wing", "acceptproj"],
        &[("MEMPALACE_MODELS_DIR", empty_model_cache.as_path())],
    );
    assert_success(&wake, "wake-up");
    let wake_text = stdout_str(&wake);
    assert!(wake_text.contains("## L0 — IDENTITY"));
    assert!(wake_text.contains("## L1"));
    assert!(
        wake_text.contains("NORMAL_MARKER") || wake_text.contains("IGNORED_MARKER"),
        "wake-up did not render mined memory content:\n{wake_text}"
    );
    assert!(
        fs::read_dir(&empty_model_cache).unwrap().next().is_none(),
        "wake-up initialized or downloaded an embedding model despite its fast path"
    );

    let wake_alias = run_cli(&home, &palace, &["wakeup", "--wing", "acceptproj"]);
    assert_success(&wake_alias, "wakeup alias");
    assert!(stdout_str(&wake_alias).contains("## L0 — IDENTITY"));

    // export writes a browsable markdown tree.
    let export_dir = tmp.path().join("export-tree");
    let export = run_cli(&home, &palace, &["export", export_dir.to_str().unwrap()]);
    assert_success(&export, "export");
    assert!(export_dir.join("index.md").exists());
    let exported = read_markdown_tree(&export_dir);
    assert!(exported.contains("NORMAL_MARKER"));
    assert!(exported.contains("IGNORED_MARKER"));

    // Remove one mined source file. Bare --dry-run must report it without mutation;
    // --apply is intentionally scoped to the wing, matching the upstream safety rule.
    fs::remove_file(project.join("orphan.rs")).unwrap();
    let before_dry = total_memory_count(&palace);
    let sync_dry = run_cli(&home, &palace, &["sync", "--dry-run", "--json"]);
    assert_success(&sync_dry, "sync --dry-run");
    let dry_json: Value = serde_json::from_str(&stdout_str(&sync_dry)).unwrap();
    assert!(
        dry_json["orphans"].as_array().unwrap().iter().any(|entry| {
            entry["source_file"]
                .as_str()
                .is_some_and(|source| source.ends_with("orphan.rs"))
        }),
        "sync --dry-run did not report orphan.rs: {dry_json}"
    );
    assert_eq!(total_memory_count(&palace), before_dry);

    let sync_apply = run_cli(
        &home,
        &palace,
        &["sync", "--apply", "--wing", "acceptproj", "--json"],
    );
    assert_success(&sync_apply, "sync --apply --wing acceptproj");
    let apply_json: Value = serde_json::from_str(&stdout_str(&sync_apply)).unwrap();
    assert!(apply_json["deleted"].as_i64().unwrap() > 0);
    assert_eq!(memory_count(&palace, "ORPHAN_MARKER"), 0);
    assert!(total_memory_count(&palace) < before_dry);

    // repair --backup writes a palace archive before rebuilding the vector index.
    let repair = run_cli(&home, &palace, &["repair", "--backup"]);
    assert_success(&repair, "repair --backup");
    assert!(stdout_str(&repair).contains("Pre-repair backup written"));
    let backup_dir = config_dir.join("backups");
    let backup_path = fs::read_dir(&backup_dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("zip"))
        .expect("repair --backup did not create a zip archive");
    let backup_file = fs::File::open(backup_path).unwrap();
    let mut archive = zip::ZipArchive::new(backup_file).unwrap();
    assert!(
        archive.by_name("vectors.db").is_ok(),
        "repair backup did not contain the palace vectors.db"
    );

    // repair-status and integrity-check are read-only health commands.
    let repair_status = run_cli(&home, &palace, &["repair-status", "--json"]);
    assert_success(&repair_status, "repair-status");
    let repair_json: Value = serde_json::from_str(&stdout_str(&repair_status)).unwrap();
    assert_eq!(repair_json["status"], "healthy");
    assert_eq!(repair_json["healthy"], true);

    let integrity = run_cli(&home, &palace, &["integrity-check", "--json"]);
    assert_success(&integrity, "integrity-check");
    let integrity_json: Value = serde_json::from_str(&stdout_str(&integrity)).unwrap();
    assert_eq!(integrity_json["ok"], true);

    // instructions search succeeds both as the built-in instruction renderer and as a query.
    let instructions_bare = run_cli(&home, &palace, &["instructions", "search"]);
    assert_success(&instructions_bare, "instructions search");
    assert!(stdout_str(&instructions_bare).contains("SEARCH:"));

    let instructions_query = run_cli(&home, &palace, &["instructions", "search", "memory"]);
    assert_success(&instructions_query, "instructions search memory");
    assert!(stdout_str(&instructions_query).contains("[builtin] init"));
}

#[test]
fn test_mempalace_bin_aliases_are_packaged() {
    let cargo =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    assert!(cargo.contains("name = \"mempalace\""));
    assert!(cargo.contains("name = \"mempalace-mcp\""));

    let mempalace = alias_bin_path("mempalace");
    assert!(mempalace.exists(), "mempalace alias was not built");
    let version = Command::new(&mempalace).arg("--version").output().unwrap();
    assert_success(&version, "mempalace --version");
    assert!(stdout_str(&version).contains("mempalace"));

    // mempalace-mcp is a long-running stdio server when executed; packaging is
    // verified here without launching a server that would intentionally block.
    let mcp = alias_bin_path("mempalace-mcp");
    assert!(mcp.exists(), "mempalace-mcp alias was not built");
}
