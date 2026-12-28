//! Qdrant REST vector backend (feature-gated, opt-in).
//!
//! The implementation uses Qdrant's upstream-consistent cosine collection
//! semantics and REST API. Constructing the backend performs no network I/O;
//! the collection is checked or created lazily on the first vector operation.

use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

use crate::vector_backend::{sort_hits, validate_vector, VectorBackend, VectorHit};

const DEFAULT_COLLECTION: &str = "mempalace_vectors";

#[derive(Debug)]
struct HttpStatusError {
    status: reqwest::StatusCode,
    body: String,
}

impl fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Qdrant HTTP {}: {}", self.status, self.body)
    }
}

impl std::error::Error for HttpStatusError {}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<HttpStatusError>()
            .is_some_and(|http| http.status == reqwest::StatusCode::NOT_FOUND)
    })
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn slug(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        DEFAULT_COLLECTION.into()
    } else {
        out.chars().take(64).collect()
    }
}

fn qdrant_score_to_distance(score: f64) -> f32 {
    (1.0 - score.clamp(-1.0, 1.0)) as f32
}

fn json_id_to_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
}

fn block_on_qdrant<F, T>(future: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>> + Send,
    T: Send,
{
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("failed to create qdrant runtime")?
                    .block_on(future)
            })
            .join()
            .map_err(|_| anyhow!("qdrant worker thread panicked"))?
    })
}

/// Opt-in Qdrant vector backend.
pub struct QdrantBackend {
    base_url: String,
    collection: String,
    dimensions: usize,
    api_key: Option<String>,
    client: reqwest::Client,
    collection_ready: Mutex<bool>,
}

impl QdrantBackend {
    /// Build a backend from explicit settings without network I/O.
    pub fn new(
        base_url: impl Into<String>,
        collection: impl Into<String>,
        dimensions: usize,
        api_key: Option<String>,
        timeout_seconds: u64,
    ) -> Result<Self> {
        if dimensions == 0 {
            return Err(anyhow!("qdrant dimensions must be positive"));
        }
        let base_url = base_url.into().trim().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(anyhow!("qdrant URL must not be empty"));
        }
        let collection = slug(collection.into().trim());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_seconds.max(1)))
            .user_agent(concat!("mempalace-rs/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("failed to build qdrant HTTP client")?;
        Ok(Self {
            base_url,
            collection,
            dimensions,
            api_key,
            client,
            collection_ready: Mutex::new(false),
        })
    }

    /// Resolve from upstream-compatible environment variables.
    ///
    /// Returns `Ok(None)` when `MEMPALACE_QDRANT_URL` is absent, allowing
    /// conformance tests and offline installations to skip without network I/O.
    pub fn from_env(dimensions: usize) -> Result<Option<Self>> {
        let Some(url) = env_non_empty("MEMPALACE_QDRANT_URL") else {
            return Ok(None);
        };
        let collection = env_non_empty("MEMPALACE_QDRANT_COLLECTION")
            .or_else(|| {
                env_non_empty("MEMPALACE_QDRANT_NAMESPACE")
                    .map(|namespace| format!("mempalace_{namespace}_vectors"))
            })
            .unwrap_or_else(|| DEFAULT_COLLECTION.into());
        let timeout_seconds = env_non_empty("MEMPALACE_QDRANT_TIMEOUT")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(10);
        Self::new(
            url,
            collection,
            dimensions,
            env_non_empty("MEMPALACE_QDRANT_API_KEY"),
            timeout_seconds,
        )
        .map(Some)
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let url = format!("{}{}", self.base_url, path_and_query);
        let mut request = self.client.request(method, url);
        if let Some(api_key) = &self.api_key {
            request = request.header("api-key", api_key);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.context("qdrant request failed")?;
        let status = response.status();
        let text = response
            .text()
            .await
            .context("failed to read qdrant response body")?;
        if !status.is_success() {
            return Err(HttpStatusError { status, body: text }.into());
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).context("qdrant returned invalid JSON")
    }

    async fn ensure_collection_async(&self) -> Result<()> {
        let encoded = &self.collection;
        match self
            .request(
                reqwest::Method::GET,
                &format!("/collections/{encoded}"),
                None,
            )
            .await
        {
            Ok(info) => {
                let configured = info
                    .pointer("/result/config/params/vectors/size")
                    .and_then(Value::as_u64);
                if let Some(configured) = configured {
                    if configured as usize != self.dimensions {
                        return Err(anyhow!(
                            "qdrant collection '{}' dimension mismatch: collection has {}, backend expects {}",
                            self.collection,
                            configured,
                            self.dimensions
                        ));
                    }
                }
                Ok(())
            }
            Err(error) if is_not_found(&error) => {
                self.request(
                    reqwest::Method::PUT,
                    &format!("/collections/{encoded}"),
                    Some(json!({
                        "vectors": {
                            "size": self.dimensions,
                            "distance": "Cosine"
                        }
                    })),
                )
                .await?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn ensure_collection(&self) -> Result<()> {
        if *self.collection_ready.lock().expect("qdrant mutex poisoned") {
            return Ok(());
        }
        block_on_qdrant(self.ensure_collection_async())?;
        *self.collection_ready.lock().expect("qdrant mutex poisoned") = true;
        Ok(())
    }

    async fn upsert_async(&self, key: u64, vector: &[f32]) -> Result<()> {
        self.request(
            reqwest::Method::PUT,
            &format!("/collections/{}/points?wait=true", self.collection),
            Some(json!({
                "points": [{
                    "id": key,
                    "vector": vector,
                }]
            })),
        )
        .await?;
        Ok(())
    }

    async fn query_async(
        &self,
        query: &[f32],
        limit: usize,
        allowed_keys: Option<&[u64]>,
    ) -> Result<Vec<VectorHit>> {
        let mut body = json!({
            "query": query,
            "limit": limit,
            "with_payload": false,
            "with_vector": false,
        });
        if let Some(keys) = allowed_keys {
            body["filter"] = json!({
                "must": [{ "has_id": keys }]
            });
        }
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/collections/{}/points/query", self.collection),
                Some(body),
            )
            .await?;
        let result = response.get("result").unwrap_or(&Value::Null);
        let points = result
            .get("points")
            .and_then(Value::as_array)
            .or_else(|| result.as_array())
            .cloned()
            .unwrap_or_default();
        let mut hits = Vec::with_capacity(points.len());
        for point in points {
            let Some(key) = point.get("id").and_then(json_id_to_u64) else {
                continue;
            };
            let distance = point
                .get("score")
                .and_then(Value::as_f64)
                .map(qdrant_score_to_distance)
                .unwrap_or(1.0);
            hits.push(VectorHit { key, distance });
        }
        sort_hits(&mut hits);
        hits.truncate(limit);
        Ok(hits)
    }

    async fn delete_async(&self, key: u64) -> Result<()> {
        self.request(
            reqwest::Method::POST,
            &format!("/collections/{}/points/delete?wait=true", self.collection),
            Some(json!({ "points": [key] })),
        )
        .await?;
        Ok(())
    }
}

impl VectorBackend for QdrantBackend {
    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn len(&self) -> Result<usize> {
        self.ensure_collection()?;
        block_on_qdrant(async {
            let info = self
                .request(
                    reqwest::Method::GET,
                    &format!("/collections/{}", self.collection),
                    None,
                )
                .await?;
            info.pointer("/result/points_count")
                .and_then(Value::as_u64)
                .map(|count| count as usize)
                .ok_or_else(|| anyhow!("qdrant collection info omitted points_count"))
        })
    }

    fn contains(&self, key: u64) -> Result<bool> {
        self.ensure_collection()?;
        block_on_qdrant(async {
            match self
                .request(
                    reqwest::Method::GET,
                    &format!("/collections/{}/points/{key}", self.collection),
                    None,
                )
                .await
            {
                Ok(_) => Ok(true),
                Err(error) if is_not_found(&error) => Ok(false),
                Err(error) => Err(error),
            }
        })
    }

    fn add(&self, key: u64, vector: &[f32]) -> Result<()> {
        validate_vector(self.dimensions, vector)?;
        self.ensure_collection()?;
        block_on_qdrant(self.upsert_async(key, vector))
    }

    fn search(&self, query: &[f32], limit: usize) -> Result<Vec<VectorHit>> {
        validate_vector(self.dimensions, query)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.ensure_collection()?;
        block_on_qdrant(self.query_async(query, limit, None))
    }

    fn filtered_search(
        &self,
        query: &[f32],
        limit: usize,
        allowed_keys: &[u64],
    ) -> Result<Vec<VectorHit>> {
        validate_vector(self.dimensions, query)?;
        if limit == 0 || allowed_keys.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_collection()?;
        block_on_qdrant(self.query_async(query, limit, Some(allowed_keys)))
    }

    fn delete(&self, key: u64) -> Result<()> {
        self.ensure_collection()?;
        block_on_qdrant(self.delete_async(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_environment_skips_without_network() {
        // This test is meaningful when the variable is absent; when a developer
        // has a live service configured it simply verifies construction remains lazy.
        let backend = QdrantBackend::from_env(8).unwrap();
        if let Some(backend) = backend {
            assert_eq!(backend.dimensions(), 8);
        }
    }

    #[test]
    fn explicit_constructor_is_lazy_and_validates() {
        let backend =
            QdrantBackend::new("http://127.0.0.1:6333", "unit test collection", 8, None, 1)
                .unwrap();
        assert_eq!(backend.collection, "unit_test_collection");
        assert!(backend.add(1, &[1.0, 0.0]).is_err());
    }
}
