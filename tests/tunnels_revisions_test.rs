use anyhow::Result;
use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::revisions::{
    append_drawer_revision, list_drawer_revisions, purge_drawer_revisions, revisions_path,
};
use mempalace_rs::tunnels::{create_tunnel, follow_tunnels, list_tunnels};
use mempalace_rs::vector_storage::VectorStorage;
use rusqlite::{params, Connection};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;

fn test_config(td: &TempDir) -> Result<MempalaceConfig> {
    let config_dir = td.path().join("config");
    let palace = td.path().join("palace");
    fs::create_dir_all(&palace)?;
    Ok(MempalaceConfig::new(Some(config_dir))
        .with_palace_path(palace.to_string_lossy().to_string()))
}

fn insert_memory(config: &MempalaceConfig, text: &str, wing: &str, room: &str) -> Result<i64> {
    let conn = Connection::open(config.vectors_db_path())?;
    VectorStorage::ensure_schema(&conn)?;
    conn.execute(
        "INSERT INTO memories (text_content, wing, room, source_file, source_mtime, valid_from, valid_to)
         VALUES (?1, ?2, ?3, NULL, NULL, 1, NULL)",
        params![text, wing, room],
    )?;
    Ok(conn.last_insert_rowid())
}

fn bin_path() -> PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_mempalace-rs") {
        return PathBuf::from(p);
    }
    let mut path = std::env::current_exe().unwrap();
    path.pop();
    path.pop();
    if cfg!(windows) {
        path.push("mempalace-rs.exe");
    } else {
        path.push("mempalace-rs");
    }
    path
}

#[test]
fn tunnel_create_then_follow_returns_connected_room() -> Result<()> {
    let td = tempfile::tempdir()?;
    let config = test_config(&td)?;
    insert_memory(&config, "API design", "project_api", "design")?;
    insert_memory(&config, "Database schema", "project_db", "schema")?;

    let tunnel = create_tunnel(
        &config,
        "project_api",
        "design",
        "project_db",
        "schema",
        "API uses schema",
        None,
        None,
        "explicit",
    )?;
    assert!(list_tunnels(&config, None)?
        .iter()
        .any(|t| t.id == tunnel.id));

    let followed = follow_tunnels(&config, "project_api", "design", true)?;
    assert_eq!(followed.len(), 1);
    assert_eq!(followed[0]["connected_wing"], "project_db");
    assert_eq!(followed[0]["connected_room"], "schema");
    assert_eq!(followed[0]["direction"], "outgoing");

    let inverse = follow_tunnels(&config, "project_db", "schema", false)?;
    assert_eq!(inverse.len(), 1);
    assert_eq!(inverse[0]["connected_wing"], "project_api");
    assert_eq!(inverse[0]["direction"], "incoming");
    Ok(())
}

#[test]
fn drawer_revision_recorded_then_purged() -> Result<()> {
    let td = tempfile::tempdir()?;
    let config = test_config(&td)?;
    let revision = append_drawer_revision(
        &config.palace_dir(),
        "42",
        "old verbatim content",
        Some(serde_json::json!({"wing":"w","room":"r"})),
    )?;
    assert!(revisions_path(&config.palace_dir()).is_file());
    let rows = list_drawer_revisions(&config.palace_dir(), "42")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].revision_id, revision.revision_id);
    assert_eq!(rows[0].content, "old verbatim content");

    let purged = purge_drawer_revisions(&config.palace_dir(), &["42".to_string()], None)?;
    assert_eq!(purged, 1);
    assert!(!revisions_path(&config.palace_dir()).exists());
    Ok(())
}

#[test]
fn audit_json_fail_under_zero_emits_valid_json() -> Result<()> {
    let td = tempfile::tempdir()?;
    let home = td.path().join("home");
    fs::create_dir_all(&home)?;
    let config = test_config(&td)?;
    insert_memory(&config, "memory", "wing", "general")?;

    let mut cmd = Command::new(bin_path());
    let output = cmd
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        // CI sets MEMPALACE_TEST_MODE=1 for in-process CLI tests; the spawned
        // binary must not inherit it or run_app returns before dispatching.
        .env_remove("MEMPALACE_TEST_MODE")
        .arg("--palace")
        .arg(config.palace_dir())
        .arg("audit")
        .arg("--json")
        .arg("--fail-under")
        .arg("0")
        .arg("--quiet")
        .output()?;
    assert!(
        output.status.success(),
        "audit failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert!(report["overall_score"].is_number());
    assert!(report["sections"].is_object());
    assert_eq!(report["schema_version"], 1);
    Ok(())
}
