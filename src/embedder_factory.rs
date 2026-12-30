use anyhow::Result;
use fastembed::{EmbeddingModel, ModelTrait, TextEmbedding, TextInitOptions};
use lazy_static::lazy_static;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

lazy_static! {
    static ref GLOBAL_EMBEDDER: Mutex<Option<(String, Arc<Mutex<TextEmbedding>>)>> =
        Mutex::new(None);
}

pub struct EmbedderFactory;

impl EmbedderFactory {
    /// Returns a cloned Arc to the global singleton TextEmbedding engine.
    /// Thread-safe and initialized exactly once per process.
    pub fn get_embedder() -> Result<Arc<Mutex<TextEmbedding>>> {
        let requested_model = configured_fastembed_model()?;
        Self::get_embedder_for_model(&requested_model)
    }

    /// Returns the singleton fastembed engine for an explicit model.
    ///
    /// The process-wide singleton still refuses live model swaps: ONNX model
    /// sessions are expensive and vector identity must not change underneath
    /// an already-open palace. Output-width adaptation (notably EmbeddingGemma
    /// MRL truncation) is handled by `embedder::LocalFastEmbedder`, so this
    /// factory validates only the fastembed model name here.
    pub fn get_embedder_for_model(requested_model: &str) -> Result<Arc<Mutex<TextEmbedding>>> {
        let (model, _) = parse_fastembed_model(requested_model)?;
        let cache_key = format!("{model:?}");
        let mut guard = GLOBAL_EMBEDDER.lock().unwrap();

        if let Some((active_model, emb)) = &*guard {
            if active_model != &cache_key {
                return Err(anyhow::anyhow!(
                    "Embedder model mismatch: process initialized '{active_model}', requested '{requested_model}'. Restart the process after changing MEMPALACE_EMBEDDER_MODEL."
                ));
            }
            return Ok(emb.clone());
        }

        let cache_dir = std::env::var("MEMPALACE_MODELS_DIR")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .or_else(|| {
                // Shared cache populated by the `download-model` binary,
                // reusable across every application on the machine.
                let shared = PathBuf::from(crate::config::home_dir()).join(".fastembed_cache");
                Some(shared).filter(|p| p.exists())
            })
            .or_else(|| {
                // Legacy location: a `models` directory next to the executable.
                std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(|p| p.join("models")))
                    .filter(|p| p.exists())
            });

        let mut init_opts = TextInitOptions::new(model).with_show_download_progress(false);

        if let Some(cache) = cache_dir {
            init_opts = init_opts.with_cache_dir(cache);
        }
        if let Some(threads) = configured_embedding_threads() {
            init_opts = init_opts.with_intra_threads(threads);
        }

        let emb = match TextEmbedding::try_new(init_opts) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("[WARN] mempalace: failed to initialise fastembed embedder: {e}");
                return Err(anyhow::anyhow!("Failed to initialise fastembed: {e}"));
            }
        };

        let arc_emb = Arc::new(Mutex::new(emb));
        *guard = Some((cache_key, arc_emb.clone()));
        Ok(arc_emb)
    }
}

/// Parse a fastembed model name and return the concrete model and output
/// dimension. Names are case-insensitive because fastembed uses variant names.
pub fn parse_fastembed_model(name: &str) -> Result<(EmbeddingModel, usize)> {
    let normalized = match name.trim().to_ascii_lowercase().as_str() {
        "" | "minilm" => "AllMiniLML6V2".to_string(),
        "embeddinggemma" => "EmbeddingGemma300M".to_string(),
        other => other.to_string(),
    };
    if matches!(normalized.as_str(), "openai" | "openai-compat") {
        return Err(anyhow::anyhow!(
            "openai-compat is an HTTP embedding provider, not a fastembed model; use embedder_openai::OpenAiCompatEmbedder"
        ));
    }
    let model: EmbeddingModel = normalized.parse().map_err(|e: String| {
        anyhow::anyhow!(
            "Unknown embedding model '{name}'. Use a fastembed EmbeddingModel variant, 'minilm', 'embeddinggemma', or 'openai-compat': {e}"
        )
    })?;
    let dimensions = <EmbeddingModel as ModelTrait>::get_model_info(&model)
        .map(|info| info.dim)
        .ok_or_else(|| anyhow::anyhow!("No fastembed dimension metadata for '{name}'"))?;
    Ok((model, dimensions))
}

fn configured_fastembed_model() -> Result<String> {
    if let Ok(value) = std::env::var("MEMPALACE_EMBEDDER_MODEL")
        .or_else(|_| std::env::var("MEMPALACE_EMBEDDING_MODEL"))
    {
        if !value.trim().is_empty() {
            return Ok(value.trim().to_string());
        }
    }
    Ok(crate::config::MempalaceConfig::default().fastembed_model_name())
}

fn configured_embedding_threads() -> Option<usize> {
    std::env::var("MEMPALACE_EMBEDDING_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|threads| *threads > 0)
        .or_else(|| {
            let threads = crate::config::MempalaceConfig::default().embedding_threads;
            (threads > 0).then_some(threads)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_aliases_and_fastembed_names() {
        let (model, dims) = parse_fastembed_model("minilm").unwrap();
        assert!(matches!(model, EmbeddingModel::AllMiniLML6V2));
        assert_eq!(dims, 384);

        let (model, dims) = parse_fastembed_model("AllMiniLML6V2").unwrap();
        assert!(matches!(model, EmbeddingModel::AllMiniLML6V2));
        assert_eq!(dims, 384);

        let (model, dims) = parse_fastembed_model("embeddinggemma").unwrap();
        assert!(matches!(model, EmbeddingModel::EmbeddingGemma300M));
        assert_eq!(dims, 768);
    }

    #[test]
    fn parse_rejects_http_provider_and_unknown_names_clearly() {
        let err = parse_fastembed_model("openai-compat").unwrap_err();
        assert!(err.to_string().contains("HTTP embedding provider"));
        let err = parse_fastembed_model("minilm-l6").unwrap_err();
        assert!(err.to_string().contains("Unknown embedding model"));
    }
}
