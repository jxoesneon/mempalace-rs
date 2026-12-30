//! Shared daemon-routing policy for MemPalace write operations.
//! Transport-agnostic policy matching upstream `write_routing.py`.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WriteRoutingPolicy {
    Direct,
    Prefer,
    Require,
}

impl WriteRoutingPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Prefer => "prefer",
            Self::Require => "require",
        }
    }
}

impl fmt::Display for WriteRoutingPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for WriteRoutingPolicy {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_lowercase().as_str() {
            "direct" => Ok(Self::Direct),
            "prefer" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            _ => bail!(
                "invalid write routing policy '{}'; expected direct, prefer, or require",
                s
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WriteRoutingTarget {
    Direct,
    Daemon,
    Blocked,
}

impl WriteRoutingTarget {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Daemon => "daemon",
            Self::Blocked => "blocked",
        }
    }
}

impl fmt::Display for WriteRoutingTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct RoutingPolicyCandidate {
    pub source: String,
    pub value: String,
    pub legacy_boolean: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedWriteRoutingPolicy {
    pub policy: WriteRoutingPolicy,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteRoutingDecision {
    pub policy: WriteRoutingPolicy,
    pub target: WriteRoutingTarget,
    pub auto_start_daemon: bool,
    pub reason: String,
}

impl WriteRoutingDecision {
    pub fn use_daemon(&self) -> bool {
        self.target == WriteRoutingTarget::Daemon
    }

    pub fn is_blocked(&self) -> bool {
        self.target == WriteRoutingTarget::Blocked
    }
}

pub fn parse_write_routing_policy(value: &str, legacy_boolean: bool) -> Result<WriteRoutingPolicy> {
    let normalized = value.trim().to_lowercase();
    if let Ok(policy) = WriteRoutingPolicy::from_str(&normalized) {
        return Ok(policy);
    }

    if legacy_boolean {
        match normalized.as_str() {
            "1" | "true" | "yes" | "on" | "daemon" => return Ok(WriteRoutingPolicy::Prefer),
            "0" | "false" | "no" | "off" => return Ok(WriteRoutingPolicy::Direct),
            _ => {}
        }
    }

    bail!(
        "invalid write routing policy '{}'; expected direct, prefer, or require",
        value
    );
}

pub fn resolve_write_routing_policy(
    candidates: &[RoutingPolicyCandidate],
    default_policy: WriteRoutingPolicy,
) -> Result<ResolvedWriteRoutingPolicy> {
    for candidate in candidates {
        if candidate.value.trim().is_empty() {
            continue;
        }
        match parse_write_routing_policy(&candidate.value, candidate.legacy_boolean) {
            Ok(policy) => {
                return Ok(ResolvedWriteRoutingPolicy {
                    policy,
                    source: candidate.source.clone(),
                });
            }
            Err(e) => {
                bail!("{}: {}", candidate.source, e);
            }
        }
    }

    Ok(ResolvedWriteRoutingPolicy {
        policy: default_policy,
        source: "default".to_string(),
    })
}

pub fn choose_write_route(
    policy: WriteRoutingPolicy,
    daemon_available: bool,
    daemon_can_start: bool,
) -> WriteRoutingDecision {
    if policy == WriteRoutingPolicy::Direct {
        return WriteRoutingDecision {
            policy,
            target: WriteRoutingTarget::Direct,
            auto_start_daemon: false,
            reason: "policy-direct".to_string(),
        };
    }

    if daemon_available {
        return WriteRoutingDecision {
            policy,
            target: WriteRoutingTarget::Daemon,
            auto_start_daemon: false,
            reason: "daemon-available".to_string(),
        };
    }

    if daemon_can_start {
        return WriteRoutingDecision {
            policy,
            target: WriteRoutingTarget::Daemon,
            auto_start_daemon: true,
            reason: "daemon-auto-start".to_string(),
        };
    }

    if policy == WriteRoutingPolicy::Prefer {
        return WriteRoutingDecision {
            policy,
            target: WriteRoutingTarget::Direct,
            auto_start_daemon: false,
            reason: "daemon-unavailable-fallback".to_string(),
        };
    }

    WriteRoutingDecision {
        policy,
        target: WriteRoutingTarget::Blocked,
        auto_start_daemon: false,
        reason: "daemon-required-unavailable".to_string(),
    }
}

/// Evaluate the effective write-routing policy for an ingestion run and return
/// an error when the policy blocks direct writes because the required daemon is
/// unavailable.
pub fn enforce_write_route(
    policy_override: Option<WriteRoutingPolicy>,
    config_policy: WriteRoutingPolicy,
    daemon_available: bool,
    daemon_can_start: bool,
) -> Result<WriteRoutingDecision> {
    let policy = policy_override.unwrap_or(config_policy);
    let decision = choose_write_route(policy, daemon_available, daemon_can_start);
    if decision.is_blocked() {
        bail!(
            "write routing policy '{}' blocked operation: {} (daemon unavailable and cannot auto-start)",
            decision.policy,
            decision.reason
        );
    }
    Ok(decision)
}

/// Upstream-compatible stable error classification for a contended palace
/// write. Daemon workers use this value to defer and retry a claimed job.
pub const LOCK_REFUSAL_ERROR_CLASS: &str = "LockHeldByOtherProcess";

#[derive(Debug)]
pub struct WriteLockHeld {
    pub path: PathBuf,
}

impl std::fmt::Display for WriteLockHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "palace write lock is already held: {}",
            self.path.display()
        )
    }
}

impl std::error::Error for WriteLockHeld {}

/// Held OS write lock. Unlocking does not remove the lock files; like the
/// upstream implementation, the files are stable lock targets rather than
/// existence-based semaphore files.
pub struct WriteLockGuard {
    files: Vec<File>,
    paths: Vec<PathBuf>,
}

impl WriteLockGuard {
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn unlock(mut self) -> io::Result<()> {
        let mut first_error = None;
        for file in self.files.drain(..) {
            if let Err(err) = file.unlock() {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
        release_registered_locks(&self.paths);
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for WriteLockGuard {
    fn drop(&mut self) {
        for file in self.files.drain(..) {
            let _ = file.unlock();
        }
        release_registered_locks(&self.paths);
    }
}

fn write_lock_registry() -> &'static Mutex<HashSet<PathBuf>> {
    static REGISTRY: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashSet::new()))
}

fn release_registered_locks(paths: &[PathBuf]) {
    let mut registry = write_lock_registry()
        .lock()
        .expect("write lock registry poisoned");
    for path in paths {
        registry.remove(path);
    }
}

fn absolute_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn normalized_palace_key(path: &Path) -> String {
    // Match platform path-equality semantics: Windows normcase folds case,
    // while POSIX paths differing only by case remain distinct palaces.
    #[cfg(windows)]
    let normalized = path.to_string_lossy().to_lowercase();
    #[cfg(not(windows))]
    let normalized = path.to_string_lossy().into_owned();
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    hex::encode(&hasher.finalize()[..12])
}

fn side_lock_path(palace_dir: &Path) -> Option<PathBuf> {
    let name = palace_dir.file_name()?.to_string_lossy();
    Some(palace_dir.parent()?.join(format!(".{name}.mempalace.lock")))
}

fn reject_symlink_lock(path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("refusing symlinked palace write lock: {}", path.display());
        }
    }
    Ok(())
}

fn open_lock_file(path: &Path, _palace_side: bool) -> Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create lock directory {}", parent.display()))?;
    }
    reject_symlink_lock(path)?;
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if _palace_side { 0o644 } else { 0o600 });
    }
    options
        .open(path)
        .with_context(|| format!("failed to open palace write lock {}", path.display()))
}

fn write_lock_paths(config: &crate::config::MempalaceConfig) -> Vec<PathBuf> {
    let palace_dir = absolute_path(&config.palace_dir());
    let key = normalized_palace_key(&palace_dir);
    let mut paths = Vec::new();
    if let Some(side) = side_lock_path(&palace_dir) {
        paths.push(side);
    }
    paths.push(
        config
            .config_dir
            .join("locks")
            .join(format!("mine_palace_{key}.lock")),
    );
    paths
}

/// Return the non-blocking write-lock paths used for this palace, palace-side
/// lock first. Exposed for focused integration tests and diagnostics.
pub fn write_lock_path(config: &crate::config::MempalaceConfig) -> PathBuf {
    write_lock_paths(config)
        .into_iter()
        .next()
        .unwrap_or_else(|| config.config_dir.join("locks").join("mine_palace.lock"))
}

/// Acquire the non-blocking palace write lock for `config`.
///
/// This mirrors upstream `mine_palace_lock`: concurrent writers are refused
/// immediately instead of waiting. Both the palace-adjacent lock and the
/// config-home per-palace lock are used so separate homes cannot concurrently
/// write the same palace.
pub fn try_acquire_write_lock(
    config: &crate::config::MempalaceConfig,
) -> std::result::Result<WriteLockGuard, WriteLockHeld> {
    let mut files = Vec::new();
    let mut acquired_paths: Vec<PathBuf> = Vec::new();
    let candidates = write_lock_paths(config);
    {
        let mut registry = write_lock_registry()
            .lock()
            .expect("write lock registry poisoned");
        for path in &candidates {
            if acquired_paths.iter().any(|seen| seen == path) {
                continue;
            }
            if registry.contains(path) {
                return Err(WriteLockHeld { path: path.clone() });
            }
        }
        for path in &candidates {
            if acquired_paths.iter().any(|seen| seen == path) {
                continue;
            }
            registry.insert(path.clone());
            acquired_paths.push(path.clone());
        }
    }

    let mut locked_paths: Vec<PathBuf> = Vec::new();
    for (index, path) in candidates.into_iter().enumerate() {
        if locked_paths.iter().any(|seen| seen == &path) {
            continue;
        }
        let file = match open_lock_file(&path, index == 0) {
            Ok(file) => file,
            Err(_) => {
                release_registered_locks(&acquired_paths);
                return Err(WriteLockHeld { path });
            }
        };
        match file.try_lock() {
            Ok(()) => {
                files.push(file);
                locked_paths.push(path);
            }
            Err(_) => {
                release_registered_locks(&acquired_paths);
                return Err(WriteLockHeld { path });
            }
        }
    }
    let acquired_paths = locked_paths;

    let holder = format!(
        "{{\"pid\":{},\"acquired_at\":{}}}\n",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    );
    for file in &files {
        let _ = file.set_len(0);
        let mut writable = file;
        let _ = writable.write_all(holder.as_bytes());
        let _ = file.sync_all();
    }

    Ok(WriteLockGuard {
        files,
        paths: acquired_paths,
    })
}

fn daemon_probe_state_dir(config: &crate::config::MempalaceConfig) -> PathBuf {
    let raw_palace_path = config.resolved_palace_path();
    let palace_path = std::path::absolute(&raw_palace_path).unwrap_or(raw_palace_path);
    crate::daemon::Daemon::new(crate::daemon::DaemonConfig::new(
        &palace_path,
        &config.config_dir,
    ))
    .state_dir()
    .to_path_buf()
}

fn read_daemon_auth(
    config: &crate::config::MempalaceConfig,
) -> Result<(crate::daemon::DaemonEndpoint, String)> {
    let state_dir = daemon_probe_state_dir(config);
    let endpoint = crate::daemon::read_daemon_endpoint(&state_dir)
        .context("daemon endpoint is unavailable")?;
    let token =
        crate::daemon::read_daemon_token(&state_dir).context("daemon auth token is unavailable")?;
    Ok((endpoint, token))
}

/// Fast localhost daemon health probe. This never creates token material or
/// starts a daemon; it only succeeds for the already-running authenticated
/// queue serving this palace.
pub async fn probe_daemon_available(config: &crate::config::MempalaceConfig) -> bool {
    let Ok((endpoint, token)) = read_daemon_auth(config) else {
        return false;
    };
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(1))
        .build()
    {
        Ok(client) => client,
        Err(_) => return false,
    };
    client
        .get(endpoint.url("/health"))
        .bearer_auth(token)
        .send()
        .await
        .map(|response| response.status().is_success())
        .unwrap_or(false)
}

pub fn job_deferred_by_lock(job: &crate::daemon::DaemonJob) -> bool {
    job.error
        .as_ref()
        .and_then(|error| error.get("error_class"))
        .and_then(serde_json::Value::as_str)
        == Some(LOCK_REFUSAL_ERROR_CLASS)
}

async fn fetch_daemon_job(
    client: &reqwest::Client,
    endpoint: &crate::daemon::DaemonEndpoint,
    token: &str,
    job_id: &str,
) -> Result<crate::daemon::DaemonJob> {
    let response = client
        .get(endpoint.url(&format!("/jobs/{job_id}")))
        .bearer_auth(token)
        .send()
        .await
        .context("failed to fetch daemon job")?;
    if !response.status().is_success() {
        bail!("daemon job fetch failed with HTTP {}", response.status());
    }
    let body: serde_json::Value = response
        .json()
        .await
        .context("failed to decode daemon job response")?;
    serde_json::from_value(body["job"].clone()).context("failed to decode daemon job")
}

/// Submit a write job to this palace's authenticated daemon queue. When
/// `wait` is true this follows the job to a terminal state, but stops as soon
/// as the daemon reports upstream's stable lock-deferral classification so the
/// caller can surface the deferral instead of treating it as a failure.
pub async fn submit_daemon_job(
    config: &crate::config::MempalaceConfig,
    kind: &str,
    payload: serde_json::Value,
    dedupe_key: Option<String>,
    wait: bool,
    timeout: std::time::Duration,
) -> Result<crate::daemon::DaemonJob> {
    let (endpoint, token) = read_daemon_auth(config)?;
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .context("failed to build daemon HTTP client")?;
    let mut body = serde_json::json!({
        "kind": kind,
        "payload": payload,
    });
    if let Some(key) = dedupe_key {
        body["dedupe_key"] = serde_json::Value::String(key);
    }

    let response = client
        .post(endpoint.url("/jobs"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .context("failed to submit daemon job")?;
    if !response.status().is_success() {
        bail!(
            "daemon job submission failed with HTTP {}",
            response.status()
        );
    }
    let body: serde_json::Value = response
        .json()
        .await
        .context("failed to decode daemon submission response")?;
    let mut job: crate::daemon::DaemonJob = serde_json::from_value(body["job"].clone())
        .context("failed to decode submitted daemon job")?;
    if !wait {
        return Ok(job);
    }

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if crate::daemon::TERMINAL_JOB_STATES.contains(&job.state.as_str())
            || job_deferred_by_lock(&job)
        {
            return Ok(job);
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("timed out waiting for daemon job {}", job.id);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        job = fetch_daemon_job(&client, &endpoint, &token, &job.id).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_write_routing_policy() {
        assert_eq!(
            parse_write_routing_policy("direct", false).unwrap(),
            WriteRoutingPolicy::Direct
        );
        assert_eq!(
            parse_write_routing_policy("PREFER", false).unwrap(),
            WriteRoutingPolicy::Prefer
        );
        assert_eq!(
            parse_write_routing_policy("require", false).unwrap(),
            WriteRoutingPolicy::Require
        );

        // Legacy boolean tests
        assert_eq!(
            parse_write_routing_policy("true", true).unwrap(),
            WriteRoutingPolicy::Prefer
        );
        assert_eq!(
            parse_write_routing_policy("false", true).unwrap(),
            WriteRoutingPolicy::Direct
        );
        assert_eq!(
            parse_write_routing_policy("1", true).unwrap(),
            WriteRoutingPolicy::Prefer
        );
        assert_eq!(
            parse_write_routing_policy("0", true).unwrap(),
            WriteRoutingPolicy::Direct
        );

        assert!(parse_write_routing_policy("invalid", false).is_err());
    }

    #[test]
    fn test_choose_write_route() {
        // Direct policy
        let d = choose_write_route(WriteRoutingPolicy::Direct, false, false);
        assert_eq!(d.target, WriteRoutingTarget::Direct);
        assert!(!d.use_daemon());

        // Prefer policy with daemon available
        let d = choose_write_route(WriteRoutingPolicy::Prefer, true, false);
        assert_eq!(d.target, WriteRoutingTarget::Daemon);
        assert!(d.use_daemon());

        // Prefer policy with daemon unavailable but startable
        let d = choose_write_route(WriteRoutingPolicy::Prefer, false, true);
        assert_eq!(d.target, WriteRoutingTarget::Daemon);
        assert!(d.auto_start_daemon);

        // Prefer policy with daemon unavailable and unstartable -> fallback to direct
        let d = choose_write_route(WriteRoutingPolicy::Prefer, false, false);
        assert_eq!(d.target, WriteRoutingTarget::Direct);
        assert_eq!(d.reason, "daemon-unavailable-fallback");

        // Require policy with daemon unavailable and unstartable -> blocked (never direct!)
        let d = choose_write_route(WriteRoutingPolicy::Require, false, false);
        assert_eq!(d.target, WriteRoutingTarget::Blocked);
        assert!(d.is_blocked());
        assert_eq!(d.reason, "daemon-required-unavailable");
    }
}
