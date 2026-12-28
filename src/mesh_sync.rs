//! Pull-based anti-entropy sync for the coordination logstream (RFC 004 step 0).
//!
//! Ported from upstream `mempalace/logsync.py` and the HTTPS bearer half of
//! `mempalace/transport.py` at MemPalace/mempalace develop v3.13.0. Peers are
//! configured in `<palace>/peers.json`; upstream's MeshGuard push/stream half
//! is explicitly not landed yet, so this module implements the shipping pull
//! half only.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};

use crate::events::{Logstream, MAX_ORIGIN_SEQ};

pub const PEERS_FILENAME: &str = "peers.json";
const PULL_BATCH: usize = 500;
const MAX_BATCHES_PER_ORIGIN: usize = 200;

fn http_timeout() -> Duration {
    std::env::var("MEMPALACE_SYNC_HTTP_TIMEOUT")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|seconds| *seconds > 0.0)
        .map(Duration::from_secs_f64)
        .unwrap_or_else(|| Duration::from_secs(30))
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(http_timeout())
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

#[derive(Debug, Clone)]
pub struct MeshPeer {
    pub name: Option<String>,
    pub url: String,
    pub token: Option<String>,
    pub token_file: Option<PathBuf>,
    pub extra: Map<String, Value>,
}

pub fn load_peers(palace_path: &Path) -> Result<Vec<MeshPeer>> {
    let path = palace_path.join(PEERS_FILENAME);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let data: Value = serde_json::from_str(&raw)
        .map_err(|err| anyhow!("{} is malformed: {err}", path.display()))?;
    let peers = data
        .get("peers")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("{} is malformed: 'peers' must be a list", path.display()))?;
    let mut out = Vec::new();
    for peer in peers {
        let object = peer
            .as_object()
            .ok_or_else(|| anyhow!("{}: every peer must be an object", path.display()))?;
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.trim().is_empty())
            .ok_or_else(|| anyhow!("{}: every peer needs at least a 'url'", path.display()))?
            .trim()
            .to_string();
        let token = object
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_string);
        let token_file = object
            .get("token_file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token_file| !token_file.is_empty())
            .map(|token_file| palace_path.join(crate::config::expand_tilde(token_file)));
        if token.is_some() && token_file.is_some() {
            return Err(anyhow!(
                "{}: peer {url:?} sets both 'token' and 'token_file'",
                path.display()
            ));
        }
        let mut extra = object.clone();
        extra.remove("name");
        extra.remove("url");
        extra.remove("token");
        extra.remove("token_file");
        out.push(MeshPeer {
            name: object
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string),
            url,
            token,
            token_file,
            extra,
        });
    }
    Ok(out)
}

pub fn peer_token(peer: &MeshPeer) -> Result<String> {
    if let Some(path) = &peer.token_file {
        let token = fs::read_to_string(path)
            .with_context(|| format!("read token_file {}", path.display()))?;
        let token = token
            .trim_end_matches(|ch| ch == '\r' || ch == '\n')
            .to_string();
        if token.trim().is_empty() {
            return Err(anyhow!("token_file {} is empty", path.display()));
        }
        return Ok(token);
    }
    Ok(peer.token.clone().unwrap_or_default())
}

async fn peer_get(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    path: &str,
    params: &[(&str, String)],
) -> Result<Value> {
    let url = format!("{}{}", base_url.trim_end_matches('/'), path);
    let mut request = client.get(&url).query(params);
    if !token.is_empty() {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|err| anyhow!("{url}: {err}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("{url}: HTTP {status}"));
    }
    response
        .json::<Value>()
        .await
        .map_err(|err| anyhow!("{url}: invalid JSON response: {err}"))
}

fn sequence(value: Option<&Value>, what: &str, url: &str) -> Result<i64> {
    let seq = value
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow!("{url}: {what} is not a sequence number"))?;
    if !(0..=MAX_ORIGIN_SEQ).contains(&seq) {
        return Err(anyhow!("{url}: {what} is {seq}, not a sequence number"));
    }
    Ok(seq)
}

/// One anti-entropy round against one peer. Artifacts are fetched before the
/// events that reference them; every apply is idempotent, so crashing mid-round
/// only causes the next round to re-pull the tail.
pub async fn sync_with_peer(ls: &Logstream, url: &str, token: &str) -> Result<Value> {
    let client = client()?;
    let remote = peer_get(&client, url, token, "/sync/version_vector", &[]).await?;
    if !remote.is_object() {
        return Err(anyhow!(
            "{url}: /sync/version_vector did not answer with an object"
        ));
    }
    let remote_vector_value = remote
        .get("version_vector")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("{url}: version_vector is not an object"))?;
    let mut remote_vector = HashMap::new();
    for (origin, top) in remote_vector_value {
        if origin.is_empty() {
            return Err(anyhow!("{url}: version_vector names an empty origin"));
        }
        remote_vector.insert(
            origin.clone(),
            sequence(Some(top), &format!("version_vector[{origin:?}]"), url)?,
        );
    }
    let remote_replica = remote
        .get("replica_id")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let local_vector = ls.version_vector()?;
    let mut pulled_events = 0_i64;
    let mut pulled_artifacts = 0_i64;
    let mut per_origin = Map::new();

    for (origin, remote_top) in remote_vector {
        if origin == ls.replica_id() {
            continue;
        }
        let mut after = local_vector.get(&origin).copied().unwrap_or(0);
        let mut origin_pulled = 0_i64;
        let mut batches = 0usize;
        while after < remote_top && batches < MAX_BATCHES_PER_ORIGIN {
            batches += 1;
            let page = peer_get(
                &client,
                url,
                token,
                "/sync/ops",
                &[
                    ("origin", origin.clone()),
                    ("after", after.to_string()),
                    ("limit", PULL_BATCH.to_string()),
                ],
            )
            .await?;
            let batch = page
                .get("events")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("{url}: /sync/ops events is not a list"))?;
            if batch.is_empty() {
                break;
            }
            for event in batch {
                if !event.is_object() {
                    return Err(anyhow!(
                        "{url}: /sync/ops served an event that is not an object"
                    ));
                }
                let seq = event
                    .get("origin_seq")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                if seq <= after {
                    return Err(anyhow!(
                        "{url}: /sync/ops for {origin:?} after {after} served origin_seq {seq}"
                    ));
                }
                let empty = Vec::new();
                let artifact_ids = event
                    .get("artifact_ids")
                    .and_then(Value::as_array)
                    .unwrap_or(&empty);
                for artifact_id in artifact_ids {
                    let artifact_id = artifact_id.as_str().ok_or_else(|| {
                        anyhow!(
                            "{url}: event {:?} names a non-string artifact",
                            event.get("id")
                        )
                    })?;
                    if artifact_id.is_empty() {
                        return Err(anyhow!(
                            "{url}: event {:?} names an empty artifact id",
                            event.get("id")
                        ));
                    }
                    if ls.has_artifact(artifact_id)? {
                        continue;
                    }
                    let answer = peer_get(
                        &client,
                        url,
                        token,
                        "/sync/artifact",
                        &[("id", artifact_id.to_string())],
                    )
                    .await?;
                    let artifact = answer.get("artifact").cloned().ok_or_else(|| {
                        anyhow!(
                            "{url}: peer served event {:?} but not its artifact {artifact_id:?}",
                            event.get("id")
                        )
                    })?;
                    if ls.apply_remote_artifact(&artifact)? {
                        pulled_artifacts += 1;
                    }
                }
                if ls.apply_remote_event(event, Some(&origin))? {
                    pulled_events += 1;
                    origin_pulled += 1;
                }
                after = seq;
            }
        }
        if origin_pulled > 0 {
            per_origin.insert(origin, json!(origin_pulled));
        }
    }

    Ok(json!({
        "peer_url": url,
        "peer_replica": remote_replica,
        "pulled_events": pulled_events,
        "pulled_artifacts": pulled_artifacts,
        "per_origin": Value::Object(per_origin),
        "remote_version_vector": remote.get("version_vector").cloned().unwrap_or_else(|| json!({})),
        "remote_profile": remote.get("profile").cloned().unwrap_or(Value::Null),
        "remote_profiles": remote.get("profiles").cloned().unwrap_or_else(|| json!({})),
    }))
}

/// One round against every configured peer. Per-peer errors are reported in
/// the result list rather than raised, so one dead peer cannot block the rest.
pub async fn sync_all(ls: &Logstream, palace_path: &Path) -> Result<Vec<Value>> {
    let peers = load_peers(palace_path)?;
    let mut results = Vec::new();
    for peer in peers {
        let name = peer.name.clone().unwrap_or_else(|| peer.url.clone());
        match peer_token(&peer) {
            Ok(token) => match sync_with_peer(ls, &peer.url, &token).await {
                Ok(mut stats) => {
                    stats["peer_name"] = json!(name);
                    results.push(stats);
                }
                Err(err) => results.push(json!({
                    "peer_name": name,
                    "peer_url": peer.url,
                    "error": err.to_string(),
                })),
            },
            Err(err) => results.push(json!({
                "peer_name": name,
                "peer_url": peer.url,
                "error": err.to_string(),
            })),
        }
    }
    Ok(results)
}

/// Process-local mesh estate observed by the serve sync loop (RFC 004 A.1).
/// Values are whole-entry replacements so readers never observe a half-updated
/// peer record.
#[derive(Debug, Default)]
pub struct MeshEstate {
    peers: std::sync::Mutex<HashMap<String, Value>>,
    profiles: std::sync::Mutex<HashMap<String, Value>>,
}

fn utc_now_z() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

impl MeshEstate {
    fn merge_profiles_into(profiles: &mut HashMap<String, Value>, incoming: Option<&Value>) {
        let Some(object) = incoming.and_then(Value::as_object) else {
            return;
        };
        for (origin, profile) in object {
            if origin.is_empty() || !profile.is_object() {
                continue;
            }
            let replace = match profiles.get(origin) {
                Some(prior) => {
                    prior
                        .get("advertised_at")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        < profile
                            .get("advertised_at")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                }
                None => true,
            };
            if replace {
                profiles.insert(origin.clone(), profile.clone());
            }
        }
    }

    /// Fold one peer round outcome into the estate. `stats` is the shape
    /// returned by [`sync_with_peer`], plus the caller's `peer_name`.
    pub fn record_peer_sync(&self, stats: &Value) {
        let name = stats
            .get("peer_name")
            .and_then(Value::as_str)
            .or_else(|| stats.get("peer_url").and_then(Value::as_str))
            .unwrap_or("?")
            .to_string();
        let now = utc_now_z();
        let mut peers = self.peers.lock().unwrap_or_else(|err| err.into_inner());
        let prior = peers.get(&name).cloned().unwrap_or_else(|| json!({}));
        let entry = if let Some(error) = stats.get("error").and_then(Value::as_str) {
            json!({
                "url": stats.get("peer_url").cloned().unwrap_or_else(|| prior.get("url").cloned().unwrap_or(Value::Null)),
                "replica_id": prior.get("replica_id").cloned().unwrap_or(Value::Null),
                "reachable": false,
                "last_error": error,
                "last_error_at": now,
                "last_success_at": prior.get("last_success_at").cloned().unwrap_or(Value::Null),
                "remote_version_vector": prior.get("remote_version_vector").cloned().unwrap_or(Value::Null),
                "profile": prior.get("profile").cloned().unwrap_or(Value::Null),
            })
        } else {
            let entry = json!({
                "url": stats.get("peer_url").cloned().unwrap_or(Value::Null),
                "replica_id": stats.get("peer_replica").cloned().unwrap_or(Value::Null),
                "reachable": true,
                "last_error": Value::Null,
                "last_error_at": prior.get("last_error_at").cloned().unwrap_or(Value::Null),
                "last_success_at": now,
                "last_pulled_events": stats.get("pulled_events").cloned().unwrap_or_else(|| json!(0)),
                "last_pulled_artifacts": stats.get("pulled_artifacts").cloned().unwrap_or_else(|| json!(0)),
                "remote_version_vector": stats.get("remote_version_vector").cloned().unwrap_or_else(|| json!({})),
                "profile": stats.get("remote_profile").cloned().unwrap_or_else(|| prior.get("profile").cloned().unwrap_or(Value::Null)),
            });
            drop(peers);
            let mut profiles = self.profiles.lock().unwrap_or_else(|err| err.into_inner());
            Self::merge_profiles_into(&mut profiles, stats.get("remote_profiles"));
            if let (Some(replica), Some(profile)) = (
                stats.get("peer_replica").and_then(Value::as_str),
                stats.get("remote_profile"),
            ) {
                let mut one = Map::new();
                one.insert(replica.to_string(), profile.clone());
                Self::merge_profiles_into(&mut profiles, Some(&Value::Object(one)));
            }
            drop(profiles);
            peers = self.peers.lock().unwrap_or_else(|err| err.into_inner());
            entry
        };
        peers.insert(name, entry);
    }

    pub fn peer_state(&self, name: &str) -> Option<Value> {
        self.peers
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(name)
            .cloned()
    }

    pub fn in_process(&self) -> bool {
        !self
            .peers
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_empty()
    }

    pub fn profiles_snapshot(&self, self_replica: &str, self_profile: &Value) -> Value {
        let mut profiles = self
            .profiles
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        profiles.insert(self_replica.to_string(), self_profile.clone());
        json!(profiles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_file_requires_objects_with_urls() {
        let temp = tempfile::tempdir().unwrap();
        assert!(load_peers(temp.path()).unwrap().is_empty());
        fs::write(
            temp.path().join(PEERS_FILENAME),
            r#"{"peers":[{"name":"b","url":"http://127.0.0.1:1"}]}"#,
        )
        .unwrap();
        let peers = load_peers(temp.path()).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].name.as_deref(), Some("b"));
    }
}
