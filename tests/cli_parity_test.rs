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
    path.pop(); // test exe
    path.pop(); // deps
    if cfg!(windows) {
        path.push("mempalace-rs.exe");
    } else {
        path.push("mempalace-rs");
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
    cmd.output().expect("failed to execute mempalace-rs")
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn test_cli_init_instructions_backup_and_integrity_without_embedder() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let palace = tmp.path().join("palace");
    let project = tmp.path().join("sample_project");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&palace).unwrap();
    fs::create_dir_all(project.join("backend")).unwrap();
    fs::create_dir_all(project.join("docs")).unwrap();
    fs::write(
        project.join("backend").join("api.rs"),
        "pub fn handle_health() { /* health check endpoint */ }\n",
    )
    .unwrap();

    // Missing dir fails cleanly
    let bad_init = run_cli(
        &home,
        &palace,
        &["init", project.join("nope").to_str().unwrap(), "--yes"],
    );
    assert!(!bad_init.status.success());

    // Real init --yes uses dir, detects rooms, writes mempalace.yaml + bootstrapped files
    let init_out = run_cli(
        &home,
        &palace,
        &[
            "init",
            project.to_str().unwrap(),
            "--yes",
            "--lang",
            "es",
            "--no-llm",
        ],
    );
    assert!(
        init_out.status.success(),
        "init failed:\nstdout: {}\nstderr: {}",
        stdout_str(&init_out),
        stderr_str(&init_out)
    );
    assert!(project.join("mempalace.yaml").exists());
    let config_dir = home.join(".config").join("mempalace");
    assert!(config_dir.join("entity_registry.json").exists());
    assert!(config_dir.join("aaak_entities.md").exists());
    assert!(config_dir.join("critical_facts.md").exists());
    assert!(stdout_str(&init_out).contains("CLI locale set to: es"));
    assert!(stdout_str(&init_out).contains("Local-only mode enabled"));

    // Instructions CRUD + built-ins + search + use
    let inst_summary = run_cli(&home, &palace, &["instructions"]);
    assert!(inst_summary.status.success());
    assert!(stdout_str(&inst_summary).contains("AUDIT:"));

    let inst_init = run_cli(&home, &palace, &["instructions", "init"]);
    assert!(inst_init.status.success());
    assert!(stdout_str(&inst_init).contains("INIT:"));

    let inst_save = run_cli(
        &home,
        &palace,
        &[
            "instructions",
            "save",
            "release",
            "--content",
            "Run cargo clippy and cargo test before release.",
            "--description",
            "Release workflow",
            "--tags",
            "ci,release",
        ],
    );
    assert!(inst_save.status.success(), "{}", stderr_str(&inst_save));

    let inst_search = run_cli(&home, &palace, &["instructions", "search", "clippy"]);
    assert!(inst_search.status.success());
    assert!(stdout_str(&inst_search).contains("[saved] release"));

    let inst_use = run_cli(&home, &palace, &["instructions", "use", "release"]);
    assert!(inst_use.status.success());
    assert!(stdout_str(&inst_use).contains("cargo clippy"));

    let inst_use_missing = run_cli(&home, &palace, &["instructions", "use", "missing-tmpl"]);
    assert!(!inst_use_missing.status.success());

    let inst_del = run_cli(&home, &palace, &["instructions", "delete", "release"]);
    assert!(inst_del.status.success());

    // Backup create, list, restore, prune
    let backup_dir = tmp.path().join("backups");
    let bk_create = run_cli(
        &home,
        &palace,
        &[
            "backup",
            "create",
            "--output-dir",
            backup_dir.to_str().unwrap(),
        ],
    );
    assert!(bk_create.status.success(), "{}", stderr_str(&bk_create));

    let bk_list = run_cli(
        &home,
        &palace,
        &[
            "backup",
            "list",
            "--backup-dir",
            backup_dir.to_str().unwrap(),
        ],
    );
    assert!(bk_list.status.success());
    assert!(stdout_str(&bk_list).contains("palace-backup-"));

    let zip_path = fs::read_dir(&backup_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let restore_dir = tmp.path().join("restored");
    let bk_restore = run_cli(
        &home,
        &palace,
        &[
            "backup",
            "restore",
            zip_path.to_str().unwrap(),
            "--target",
            restore_dir.to_str().unwrap(),
        ],
    );
    assert!(bk_restore.status.success(), "{}", stderr_str(&bk_restore));
    assert!(restore_dir.join("entity_registry.json").exists());

    // Integrity check on healthy DBs
    let ic = run_cli(&home, &palace, &["integrity-check", "--json"]);
    assert!(ic.status.success(), "{}", stderr_str(&ic));
    let ic_json: Value = serde_json::from_str(&stdout_str(&ic)).unwrap();
    assert_eq!(ic_json["ok"], true);

    // Corrupt a DB file in the explicit palace dir and confirm integrity-check fails non-zero
    fs::write(palace.join("knowledge.db"), b"not a sqlite database").unwrap();
    let ic_bad = run_cli(&home, &palace, &["integrity-check", "--json"]);
    assert!(!ic_bad.status.success());
    let ic_bad_json: Value = serde_json::from_str(&stdout_str(&ic_bad)).unwrap();
    assert_eq!(ic_bad_json["ok"], false);
}

#[test]
fn test_cli_export_and_sync_orphan_lifecycle_without_embedder() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let palace = tmp.path().join("palace");
    let config_dir = home.join(".config").join("mempalace");
    let project = tmp.path().join("repo");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&palace).unwrap();
    fs::create_dir_all(&project).unwrap();

    let live_file = project.join("keep.rs");
    let deleted_file = project.join("gone.rs");
    let ignored_file = project.join("ignored.log");
    fs::write(&live_file, "pub fn keep() {}").unwrap();
    fs::write(&ignored_file, "temporary log").unwrap();
    fs::write(project.join(".gitignore"), "*.log\n").unwrap();

    // Seed vectors.db directly in the explicit palace dir so this test verifies offline read-only export & orphan sync
    let db_path = palace.join("vectors.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE memories (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            text_content TEXT NOT NULL,
            wing TEXT NOT NULL,
            room TEXT NOT NULL,
            source_file TEXT,
            source_mtime REAL,
            valid_from INTEGER NOT NULL,
            valid_to INTEGER,
            last_accessed INTEGER DEFAULT 0,
            access_count INTEGER DEFAULT 0,
            importance_score REAL DEFAULT 5.0
        );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memories (text_content, wing, room, source_file, valid_from) VALUES (?1, 'proj', 'backend', ?2, 1700000000)",
        rusqlite::params!["keep me around", live_file.to_string_lossy().as_ref()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memories (text_content, wing, room, source_file, valid_from) VALUES (?1, 'proj', 'backend', ?2, 1700000000)",
        rusqlite::params!["deleted file content", deleted_file.to_string_lossy().as_ref()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memories (text_content, wing, room, source_file, valid_from) VALUES (?1, 'proj', 'logs', ?2, 1700000000)",
        rusqlite::params!["ignored log content", ignored_file.to_string_lossy().as_ref()],
    )
    .unwrap();
    drop(conn);

    // Export markdown tree
    let md_out = tmp.path().join("export_md");
    let exp_md = run_cli(&home, &palace, &["export", md_out.to_str().unwrap()]);
    assert!(exp_md.status.success(), "{}", stderr_str(&exp_md));
    assert!(md_out.join("index.md").exists());
    let room_md = fs::read_to_string(md_out.join("proj").join("backend.md")).unwrap();
    assert!(room_md.contains("keep me around"));

    // Export JSON
    let json_out = tmp.path().join("export.json");
    let exp_json = run_cli(
        &home,
        &palace,
        &["export", json_out.to_str().unwrap(), "--format", "json"],
    );
    assert!(exp_json.status.success(), "{}", stderr_str(&exp_json));
    let parsed: Vec<Value> = serde_json::from_str(&fs::read_to_string(&json_out).unwrap()).unwrap();
    assert_eq!(parsed.len(), 3);

    // repair-status fails when SQLite has rows but index is missing
    let rs = run_cli(&home, &palace, &["repair-status", "--json"]);
    assert!(!rs.status.success());
    let rs_json: Value = serde_json::from_str(&stdout_str(&rs)).unwrap();
    assert_eq!(rs_json["status"], "index_missing");
    assert_eq!(rs_json["sqlite_memories"], 3);

    // sync --dry-run reports 2 orphans without deleting
    let sync_dry = run_cli(
        &home,
        &palace,
        &["sync", project.to_str().unwrap(), "--dry-run", "--json"],
    );
    assert!(sync_dry.status.success(), "{}", stderr_str(&sync_dry));
    let dry_json: Value = serde_json::from_str(&stdout_str(&sync_dry)).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["orphans"].as_array().unwrap().len(), 2);
    assert_eq!(dry_json["deleted"], 0);

    // sync --apply without --wing or root fails
    let sync_unsafe = run_cli(&home, &palace, &["sync", "--apply"]);
    assert!(!sync_unsafe.status.success());

    // sync --apply deletes the 2 orphans
    let sync_apply = run_cli(
        &home,
        &palace,
        &[
            "sync",
            project.to_str().unwrap(),
            "--wing",
            "proj",
            "--apply",
            "--json",
        ],
    );
    assert!(sync_apply.status.success(), "{}", stderr_str(&sync_apply));
    let apply_json: Value = serde_json::from_str(&stdout_str(&sync_apply)).unwrap();
    assert_eq!(apply_json["deleted"], 2);

    // Hallways list & missing delete exit codes
    let hw_list = run_cli(&home, &palace, &["hallways", "list", "--json"]);
    assert!(hw_list.status.success());
    let hw_json: Value = serde_json::from_str(&stdout_str(&hw_list)).unwrap();
    assert_eq!(hw_json.as_array().unwrap().len(), 0);
    let hw_del = run_cli(&home, &palace, &["hallways", "delete", "missing_id"]);
    assert!(!hw_del.status.success());
}

#[test]
fn test_cli_end_to_end_mine_search_wakeup_repair_with_embedder() {
    if real_models_dir().is_none() {
        eprintln!("Skipping embedder E2E test: no local fastembed cache found.");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let palace = tmp.path().join("palace");
    let project = tmp.path().join("myproj");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&palace).unwrap();
    fs::create_dir_all(project.join("backend")).unwrap();

    // Initialize a git repo so ignore crate honors .gitignore
    let _ = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&project)
        .output();
    fs::write(project.join(".gitignore"), "secret_notes.md\n").unwrap();
    fs::write(
        project.join("backend").join("auth.rs"),
        "pub fn verify_quantum_token() { /* Quantum authentication token verification routine for MemPalace parity testing. */ }\n",
    )
    .unwrap();
    fs::write(
        project.join("secret_notes.md"),
        "Ignored secret needle: COBALT_IGNORE_MARKER_99123 is present inside a gitignored markdown note.\n",
    )
    .unwrap();

    // Unknown mine mode must fail
    let bad_mode = run_cli(
        &home,
        &palace,
        &["mine", project.to_str().unwrap(), "--mode", "bogus"],
    );
    assert!(!bad_mode.status.success());

    // mine --mode projects (upstream plural spelling)
    let mine_out = run_cli(
        &home,
        &palace,
        &[
            "mine",
            project.to_str().unwrap(),
            "--mode",
            "projects",
            "--wing",
            "myproj",
        ],
    );
    assert!(
        mine_out.status.success(),
        "mine --mode projects failed:\nstdout: {}\nstderr: {}",
        stdout_str(&mine_out),
        stderr_str(&mine_out)
    );

    // search finds mined content
    let search_out = run_cli(
        &home,
        &palace,
        &["search", "quantum token verification", "--wing", "myproj"],
    );
    assert!(
        search_out.status.success(),
        "search failed: {}",
        stderr_str(&search_out)
    );
    assert!(stdout_str(&search_out).contains("verify_quantum_token"));

    // mine --mode project --include-ignored actually indexes the gitignored file
    let mine_ignored = run_cli(
        &home,
        &palace,
        &[
            "mine",
            project.to_str().unwrap(),
            "--mode",
            "project",
            "--wing",
            "myproj",
            "--include-ignored",
        ],
    );
    assert!(
        mine_ignored.status.success(),
        "mine --include-ignored failed: {}",
        stderr_str(&mine_ignored)
    );
    let search_ignored = run_cli(
        &home,
        &palace,
        &["search", "COBALT_IGNORE_MARKER_99123", "--wing", "myproj"],
    );
    assert!(search_ignored.status.success());
    assert!(stdout_str(&search_ignored).contains("COBALT_IGNORE_MARKER_99123"));

    // Both wake-up and wakeup succeed
    let wu1 = run_cli(&home, &palace, &["wake-up", "--wing", "myproj"]);
    assert!(wu1.status.success(), "{}", stderr_str(&wu1));
    assert!(stdout_str(&wu1).contains("L0"));

    let wu2 = run_cli(&home, &palace, &["wakeup", "--wing", "myproj"]);
    assert!(wu2.status.success(), "{}", stderr_str(&wu2));
    assert!(stdout_str(&wu2).contains("L0"));

    // repair-status is healthy right after mining
    let rs = run_cli(&home, &palace, &["repair-status", "--json"]);
    assert!(rs.status.success(), "{}", stdout_str(&rs));
    let rs_json: Value = serde_json::from_str(&stdout_str(&rs)).unwrap();
    assert_eq!(rs_json["status"], "healthy");

    // repair --dry-run succeeds without creating backups
    let repair_dry = run_cli(&home, &palace, &["repair", "--dry-run"]);
    assert!(repair_dry.status.success());
    assert!(stdout_str(&repair_dry).contains("[DRY RUN]"));
    assert!(!home
        .join(".config")
        .join("mempalace")
        .join("backups")
        .exists());

    // repair creates a pre-repair backup and rebuilds index cleanly
    let repair_out = run_cli(&home, &palace, &["repair", "--backup"]);
    assert!(repair_out.status.success(), "{}", stderr_str(&repair_out));
    assert!(stdout_str(&repair_out).contains("Pre-repair backup written"));
    assert!(home
        .join(".config")
        .join("mempalace")
        .join("backups")
        .exists());
}
