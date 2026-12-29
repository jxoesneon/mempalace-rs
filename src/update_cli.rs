//! Opt-in, cached release awareness without automatic installation.
//!
//! Rust port of upstream `mempalace/update_awareness.py` semantics. Checks are
//! explicit or explicitly configured; `plan` only describes commands and never
//! executes them.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

use crate::shared::{load_json_file, save_json_file};

pub const POLICY_FILE: &str = "updates.json";
pub const CACHE_FILE: &str = "updates-cache.json";
pub const INSTALLED_VERSION: &str = env!("CARGO_PKG_VERSION");
const INSTALLERS: &[&str] = &["uv-tool", "pipx", "pip"];

fn config_dir_path(config_dir: Option<&Path>) -> PathBuf {
    config_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(crate::config::default_config_dir)
}

fn read_json(name: &str, config_dir: Option<&Path>) -> Map<String, Value> {
    let path = config_dir_path(config_dir).join(name);
    match load_json_file::<Value>(&path) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn write_json(name: &str, value: &Map<String, Value>, config_dir: Option<&Path>) -> Result<()> {
    save_json_file(
        &config_dir_path(config_dir).join(name),
        &Value::Object(value.clone()),
    )
}

fn valid_installer(installer: &str) -> bool {
    INSTALLERS.contains(&installer)
}

fn installer_action(installer: &str) -> Value {
    let argv = match installer {
        "uv-tool" => json!(["uv", "tool", "upgrade", "mempalace"]),
        "pipx" => json!(["pipx", "upgrade", "mempalace"]),
        "pip" => json!(["python", "-m", "pip", "install", "--upgrade", "mempalace"]),
        _ => json!([]),
    };
    json!({ "kind": "command", "argv": argv })
}

fn stable_version_key(version: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ))
}

fn utc_text(value: DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn result_state(state: &Map<String, Value>, installed: &str, checked: bool) -> Value {
    let mut result = Map::new();
    result.insert(
        "enabled".into(),
        json!(state
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)),
    );
    result.insert("installed".into(), json!(installed));

    let latest_valid = state
        .get("latest")
        .and_then(Value::as_str)
        .and_then(stable_version_key)
        .is_some();
    if latest_valid && state.get("checked_at").and_then(Value::as_str).is_some() {
        let latest = state["latest"].as_str().unwrap();
        let available = match (stable_version_key(latest), stable_version_key(installed)) {
            (Some(latest_key), Some(installed_key)) => latest_key > installed_key,
            _ => false,
        };
        result.insert("latest".into(), json!(latest));
        result.insert("available".into(), json!(available));
        result.insert("checked".into(), json!(checked));
        result.insert("checked_at".into(), state["checked_at"].clone());
        result.insert("restart_required_after_upgrade".into(), json!(true));
    } else {
        result.insert("checked".into(), json!(checked));
    }
    Value::Object(result)
}

fn merged_state(policy: &Map<String, Value>, cache: &Map<String, Value>) -> Map<String, Value> {
    let mut state = policy.clone();
    for (key, value) in cache {
        state.insert(key.clone(), value.clone());
    }
    state
}

/// Persist explicit release-check consent and return the resulting policy.
pub fn configure_updates(
    enabled: bool,
    interval_days: i64,
    installer: Option<&str>,
    config_dir: Option<&Path>,
) -> Result<Value> {
    if interval_days < 1 {
        bail!("interval_days must be a positive integer");
    }
    let existing = read_json(POLICY_FILE, config_dir);
    let installer = installer.map(str::to_string).or_else(|| {
        existing
            .get("installer")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    if enabled
        && installer
            .as_deref()
            .is_none_or(|value| !valid_installer(value))
    {
        bail!("enabling checks requires --installer uv-tool, pipx, or pip");
    }
    if let Some(value) = installer.as_deref() {
        if !valid_installer(value) {
            bail!("installer must be uv-tool, pipx, or pip");
        }
    }

    let mut policy = Map::new();
    policy.insert("enabled".into(), json!(enabled));
    policy.insert("interval_days".into(), json!(interval_days));
    policy.insert("channel".into(), json!("stable"));
    if let Some(value) = installer {
        policy.insert("installer".into(), json!(value));
    }
    write_json(POLICY_FILE, &policy, config_dir)?;
    Ok(Value::Object(policy))
}

/// Return the latest stable version advertised by the official PyPI project.
pub async fn fetch_latest_stable() -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .context("building update-check HTTP client")?;
    let payload: Value = client
        .get("https://pypi.org/pypi/mempalace/json")
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "mempalace-update-check")
        .send()
        .await
        .context("checking the stable MemPalace release")?
        .error_for_status()
        .context("PyPI rejected the stable MemPalace release check")?
        .json()
        .await
        .context("decoding the stable MemPalace release response")?;
    let version = payload
        .get("info")
        .and_then(|info| info.get("version"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if stable_version_key(version).is_none() {
        bail!("PyPI returned an invalid stable MemPalace version");
    }
    Ok(version.to_string())
}

fn parse_cached_time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let text = value?.as_str()?;
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Check or read cached stable-release state without ever installing it.
pub async fn check_updates(
    force: bool,
    config_dir: Option<&Path>,
    installed_version: &str,
) -> Result<Value> {
    let policy = read_json(POLICY_FILE, config_dir);
    let mut cache = read_json(CACHE_FILE, config_dir);
    let enabled = policy
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled && !force {
        return Ok(json!({"enabled": false, "installed": installed_version, "checked": false}));
    }

    let now = Utc::now();
    let attempted_at = cache
        .get("attempted_at")
        .or_else(|| cache.get("checked_at"))
        .cloned();
    if !force {
        if let Some(last) = parse_cached_time(attempted_at.as_ref()) {
            let interval = policy
                .get("interval_days")
                .and_then(Value::as_i64)
                .unwrap_or(7);
            if interval > 0 && now - last < Duration::days(interval) {
                return Ok(result_state(
                    &merged_state(&policy, &cache),
                    installed_version,
                    false,
                ));
            }
        }
    }

    let attempted_at = utc_text(now);
    cache.insert("attempted_at".into(), json!(attempted_at.clone()));
    write_json(CACHE_FILE, &cache, config_dir)?;
    let latest = fetch_latest_stable().await?;
    cache.insert("latest".into(), json!(latest));
    cache.insert("checked_at".into(), json!(attempted_at));
    write_json(CACHE_FILE, &cache, config_dir)?;
    Ok(result_state(
        &merged_state(&policy, &cache),
        installed_version,
        true,
    ))
}

/// Return agent-safe cached state without performing network access.
pub fn cached_update_status(config_dir: Option<&Path>, installed_version: &str) -> Value {
    let policy = read_json(POLICY_FILE, config_dir);
    if !policy
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({"enabled": false, "installed": installed_version});
    }
    let cache = read_json(CACHE_FILE, config_dir);
    result_state(&merged_state(&policy, &cache), installed_version, false)
}

/// Describe an upgrade without executing or authorizing it.
pub fn prepare_upgrade(
    config_dir: Option<&Path>,
    installed_version: &str,
    installer: Option<&str>,
) -> Value {
    let policy = read_json(POLICY_FILE, config_dir);
    let cache = read_json(CACHE_FILE, config_dir);
    let status = result_state(&merged_state(&policy, &cache), installed_version, false);
    if !status
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({"available": false, "installed": installed_version, "actions": []});
    }

    let installer = installer.map(str::to_string).or_else(|| {
        policy
            .get("installer")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let latest = status.get("latest").cloned().unwrap_or(Value::Null);
    if installer
        .as_deref()
        .is_none_or(|value| !valid_installer(value))
    {
        let installers = json!({
            "uv-tool": installer_action("uv-tool"),
            "pipx": installer_action("pipx"),
            "pip": installer_action("pip"),
        });
        return json!({
            "available": true,
            "installed": installed_version,
            "latest": latest,
            "requires_installer_selection": true,
            "installers": installers,
            "actions": [],
        });
    }

    json!({
        "available": true,
        "installed": installed_version,
        "latest": latest,
        "requires_user_authorization": true,
        "actions": [
            installer_action(installer.as_deref().unwrap()),
            {"kind": "command", "argv": ["npx", "skills", "update", "mempalace", "mempalace-recall", "mempalace-task", "mempalace-logstream"]},
            {"kind": "instruction", "text": "restart the MemPalace MCP server or shared hub"},
            {"kind": "instruction", "text": "refresh agent MCP tool lists"},
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configure_persists_policy() {
        let temp = tempfile::tempdir().unwrap();
        let policy = configure_updates(true, 14, Some("uv-tool"), Some(temp.path())).unwrap();
        assert_eq!(policy["enabled"], true);
        assert_eq!(policy["interval_days"], 14);
        assert_eq!(policy["installer"], "uv-tool");
        let stored = read_json(POLICY_FILE, Some(temp.path()));
        assert_eq!(stored["channel"], "stable");
    }

    #[test]
    fn enabling_requires_installer() {
        let temp = tempfile::tempdir().unwrap();
        assert!(configure_updates(true, 7, None, Some(temp.path())).is_err());
        assert!(configure_updates(false, 7, None, Some(temp.path())).is_ok());
    }

    #[test]
    fn plan_without_cache_has_no_actions() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(
            prepare_upgrade(Some(temp.path()), "0.6.0", None),
            json!({"available": false, "installed": "0.6.0", "actions": []})
        );
    }

    #[test]
    fn plan_describes_but_does_not_execute() {
        let temp = tempfile::tempdir().unwrap();
        let mut cache = Map::new();
        cache.insert("latest".to_string(), json!("9.9.9"));
        cache.insert("checked_at".to_string(), json!("2026-08-28T12:00:00Z"));
        write_json(CACHE_FILE, &cache, Some(temp.path())).unwrap();
        configure_updates(true, 7, Some("uv-tool"), Some(temp.path())).unwrap();
        let plan = prepare_upgrade(Some(temp.path()), "0.6.0", None);
        assert_eq!(plan["available"], true);
        assert_eq!(plan["requires_user_authorization"], true);
        assert_eq!(
            plan["actions"][0]["argv"],
            json!(["uv", "tool", "upgrade", "mempalace"])
        );
    }

    #[test]
    fn version_validation_matches_stable_shape() {
        assert_eq!(stable_version_key("3.13.0"), Some((3, 13, 0)));
        assert_eq!(stable_version_key("3.13.0rc1"), None);
        assert_eq!(stable_version_key("3.13"), None);
    }
}
