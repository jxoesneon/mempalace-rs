//! OpenAI-compatible HTTP embedding provider.
//!
//! This provider is strictly opt-in: constructing it from the environment
//! returns `None` unless the endpoint settings are present, so tests and the
//! offline-first default never perform network I/O.

use crate::embedding::Embedder;
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

/// Resolved connection settings for an OpenAI-compatible embeddings endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiCompatSettings {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub timeout_seconds: u64,
    pub batch_size: usize,
    pub dimensions: usize,
}

/// Join an OpenAI-compatible base URL with the `embeddings` leaf.
/// Accepts a bare host, a `/v1` base, or a full `/v1/embeddings` endpoint.
pub fn resolve_embeddings_url(endpoint: &str) -> String {
    let url = endpoint.trim().trim_end_matches('/');
    if url.ends_with("/embeddings") {
        return url.to_string();
    }
    if url.ends_with("/v1") {
        format!("{url}/embeddings")
    } else {
        format!("{url}/v1/embeddings")
    }
}

/// HTTP embedder for OpenAI-compatible `/v1/embeddings` servers.
pub struct OpenAiCompatEmbedder {
    settings: OpenAiCompatSettings,
    endpoint: String,
    client: reqwest::Client,
}

#[derive(Debug, Deserialize)]
struct EmbeddingResponseRow {
    embedding: Vec<f32>,
    index: usize,
}

impl OpenAiCompatEmbedder {
    /// Build a provider from explicit settings. This validates configuration
    /// only; no request is sent until `embed`/`embed_batch` is called.
    pub fn new(settings: OpenAiCompatSettings) -> Result<Self> {
        if settings.base_url.trim().is_empty() {
            return Err(anyhow!(
                "openai-compat embedder requires a base URL (set MEMPALACE_EMBEDDER_BASE_URL or embedding_api_url)"
            ));
        }
        if settings.model.trim().is_empty() {
            return Err(anyhow!(
                "openai-compat embedder requires a server model id (set MEMPALACE_EMBEDDER_API_MODEL or embedding_api_model)"
            ));
        }
        if settings.batch_size == 0 {
            return Err(anyhow!(
                "openai-compat embedder batch size must be positive"
            ));
        }
        if settings.timeout_seconds == 0 {
            return Err(anyhow!("openai-compat embedder timeout must be positive"));
        }
        if settings.dimensions == 0 {
            return Err(anyhow!(
                "openai-compat embedder dimensions must be positive"
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(settings.timeout_seconds))
            .user_agent(concat!("mempalace-rs/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("failed to build embedding HTTP client")?;
        let endpoint = resolve_embeddings_url(&settings.base_url);
        Ok(Self {
            settings,
            endpoint,
            client,
        })
    }

    /// Resolve the provider from task/upstream environment variables. When no
    /// endpoint is configured this returns `Ok(None)` before touching the
    /// network, preserving deterministic offline behavior.
    pub fn from_env() -> Result<Option<Self>> {
        fn env(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        }
        let base_url =
            env("MEMPALACE_EMBEDDER_BASE_URL").or_else(|| env("MEMPALACE_EMBEDDING_API_URL"));
        let model =
            env("MEMPALACE_EMBEDDER_API_MODEL").or_else(|| env("MEMPALACE_EMBEDDING_API_MODEL"));
        match (&base_url, &model) {
            (None, None) => return Ok(None),
            (None, Some(_)) => {
                return Err(anyhow!(
                    "openai-compat embedder model is set but MEMPALACE_EMBEDDER_BASE_URL/embedding_api_url is missing"
                ));
            }
            (Some(_), None) => {
                return Err(anyhow!(
                    "openai-compat embedder base URL is set but MEMPALACE_EMBEDDER_API_MODEL/embedding_api_model is missing"
                ));
            }
            (Some(_), Some(_)) => {}
        }
        let (Some(base_url), Some(model)) = (base_url, model) else {
            unreachable!();
        };
        let timeout_seconds = env("MEMPALACE_EMBEDDER_TIMEOUT_SECONDS")
            .or_else(|| env("MEMPALACE_EMBEDDING_TIMEOUT_SECONDS"))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(120);
        let batch_size = env("MEMPALACE_EMBEDDER_BATCH_SIZE")
            .or_else(|| env("MEMPALACE_EMBEDDING_BATCH_SIZE"))
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(64);
        let dimensions = env("MEMPALACE_EMBEDDING_DIMENSIONS")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(crate::config::DEFAULT_EMBEDDING_DIMENSIONS);
        Self::new(OpenAiCompatSettings {
            base_url,
            model,
            api_key: env("MEMPALACE_EMBEDDER_API_KEY")
                .or_else(|| env("MEMPALACE_EMBEDDING_API_KEY"))
                .or_else(|| {
                    env("MEMPALACE_EMBEDDER_API_KEY_FILE")
                        .or_else(|| env("MEMPALACE_EMBEDDING_API_KEY_FILE"))
                        .and_then(|path| {
                            std::fs::read_to_string(crate::config::expand_tilde(&path)).ok()
                        })
                        .map(|key| key.trim().to_string())
                        .filter(|key| !key.is_empty())
                }),
            timeout_seconds,
            batch_size,
            dimensions,
        })
        .map(Some)
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn model(&self) -> &str {
        &self.settings.model
    }

    async fn embed_batch_async(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(self.settings.batch_size) {
            let payload = json!({
                "model": self.settings.model,
                "input": batch,
                "encoding_format": "float",
            });
            let mut request = self.client.post(&self.endpoint).json(&payload);
            if let Some(key) = &self.settings.api_key {
                request = request.bearer_auth(key);
            }
            let response = request
                .send()
                .await
                .context("embedding API request failed")?
                .error_for_status()
                .context("embedding API returned an HTTP error")?;
            let body: serde_json::Value = response
                .json()
                .await
                .context("embedding API returned invalid JSON")?;
            let vectors = Self::vectors_from_response(&body, batch.len())?;
            self.validate_dimensions(&vectors)?;
            out.extend(vectors);
        }
        Ok(out)
    }

    /// Validate a batch against the configured palace vector width.
    pub fn validate_dimensions(&self, vectors: &[Vec<f32>]) -> Result<()> {
        if let Some((index, actual)) = vectors.iter().enumerate().find_map(|(index, vector)| {
            (vector.len() != self.settings.dimensions).then_some((index, vector.len()))
        }) {
            return Err(anyhow!(
                "Embedding dimension mismatch: palace expects {} dimensions, but openai-compat model '{}' returned {actual} for batch row {index}. Rebuild the palace index or choose a compatible model.",
                self.settings.dimensions,
                self.settings.model
            ));
        }
        Ok(())
    }

    /// Validate and normalize one OpenAI embeddings response. Rows may arrive
    /// out of order, but their indices must cover exactly `0..expected` so
    /// vectors cannot be silently aligned to the wrong input.
    pub fn vectors_from_response(
        body: &serde_json::Value,
        expected: usize,
    ) -> Result<Vec<Vec<f32>>> {
        let rows_value = body
            .get("data")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("embedding API response has no data array"))?;
        if rows_value.len() != expected {
            return Err(anyhow!(
                "embedding API returned {} embeddings for {expected} inputs",
                rows_value.len()
            ));
        }
        let mut rows = Vec::with_capacity(expected);
        for row in rows_value {
            rows.push(
                serde_json::from_value::<EmbeddingResponseRow>(row.clone())
                    .context("embedding API returned a malformed row")?,
            );
        }
        rows.sort_by_key(|row| row.index);
        if rows.iter().map(|row| row.index).collect::<Vec<_>>() != (0..expected).collect::<Vec<_>>()
        {
            return Err(anyhow!(
                "embedding API returned non-contiguous or duplicate index values"
            ));
        }
        let mut vectors = rows
            .into_iter()
            .map(|row| row.embedding)
            .collect::<Vec<_>>();
        let width = vectors.first().map(|v| v.len()).unwrap_or(0);
        if width == 0 || vectors.iter().any(|v| v.len() != width) {
            return Err(anyhow!("embedding API returned empty or ragged vectors"));
        }
        for vector in &mut vectors {
            crate::embedding::normalize_vector(vector);
        }
        Ok(vectors)
    }
}

fn block_on_embedding<F, T>(future: F) -> Result<T>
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
                    .context("failed to create embedding runtime")?
                    .block_on(future)
            })
            .join()
            .map_err(|_| anyhow!("embedding worker thread panicked"))?
    })
}

impl Embedder for OpenAiCompatEmbedder {
    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let mut vectors = self.embed_batch(&[text.to_string()])?;
        vectors
            .pop()
            .ok_or_else(|| anyhow!("embedding API returned no vector"))
    }

    fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        block_on_embedding(self.embed_batch_async(texts))
    }

    fn model_name(&self) -> String {
        "openai-compat".to_string()
    }

    fn dimensions(&self) -> usize {
        self.settings.dimensions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings() -> OpenAiCompatSettings {
        OpenAiCompatSettings {
            base_url: "http://127.0.0.1:9".into(),
            model: "test-embedding".into(),
            api_key: None,
            timeout_seconds: 1,
            batch_size: 2,
            dimensions: 2,
        }
    }

    #[test]
    fn test_resolve_embeddings_url() {
        assert_eq!(
            resolve_embeddings_url("http://localhost:1234"),
            "http://localhost:1234/v1/embeddings"
        );
        assert_eq!(
            resolve_embeddings_url("http://localhost:1234/v1/"),
            "http://localhost:1234/v1/embeddings"
        );
        assert_eq!(
            resolve_embeddings_url("http://localhost:1234/v1/embeddings"),
            "http://localhost:1234/v1/embeddings"
        );
    }

    #[test]
    fn test_constructor_is_offline_and_validates() {
        assert!(OpenAiCompatEmbedder::new(settings()).is_ok());
        let mut missing = settings();
        missing.base_url.clear();
        assert!(OpenAiCompatEmbedder::new(missing).is_err());
    }

    #[test]
    fn test_vectors_from_response_sorts_and_normalizes() {
        let body = json!({"data":[
            {"index":1,"embedding":[0.0,4.0]},
            {"index":0,"embedding":[3.0,0.0]}
        ]});
        let vectors = OpenAiCompatEmbedder::vectors_from_response(&body, 2).unwrap();
        assert!((vectors[0][0] - 1.0).abs() < 1e-6);
        assert!((vectors[1][1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn test_vectors_from_response_rejects_misalignment() {
        let body = json!({"data":[
            {"index":0,"embedding":[1.0]},
            {"index":0,"embedding":[1.0]}
        ]});
        assert!(OpenAiCompatEmbedder::vectors_from_response(&body, 2).is_err());
    }

    #[test]
    fn test_from_env_unset_is_deterministic_offline_none() {
        std::env::remove_var("MEMPALACE_EMBEDDER_BASE_URL");
        std::env::remove_var("MEMPALACE_EMBEDDING_API_URL");
        std::env::remove_var("MEMPALACE_EMBEDDER_API_MODEL");
        std::env::remove_var("MEMPALACE_EMBEDDING_API_MODEL");
        assert!(OpenAiCompatEmbedder::from_env().unwrap().is_none());
    }

    #[test]
    fn test_response_dimension_contract_is_enforced() {
        let body = json!({"data":[{"index":0,"embedding":[1.0,2.0,3.0]}]});
        let vectors = OpenAiCompatEmbedder::vectors_from_response(&body, 1).unwrap();
        assert_eq!(vectors[0].len(), 3);
        let embedder = OpenAiCompatEmbedder::new(settings()).unwrap();
        assert_eq!(embedder.settings.dimensions, 2);
        let err = embedder.validate_dimensions(&vectors).unwrap_err();
        assert!(err.to_string().contains("dimension mismatch"));
        embedder
            .validate_dimensions(&[vec![1.0, 0.0], vec![0.0, 1.0]])
            .unwrap();
    }
}
