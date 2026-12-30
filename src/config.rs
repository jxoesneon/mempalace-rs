use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_PALACE_PATH: &str = "~/.mempalace/palace";
pub const DEFAULT_COLLECTION_NAME: &str = "mempalace_drawers";
pub const DEFAULT_EMBEDDING_MODEL: &str = "minilm";
pub const DEFAULT_FASTEMBED_MODEL: &str = "AllMiniLML6V2";
pub const DEFAULT_EMBEDDING_DIMENSIONS: usize = 384;
pub const DEFAULT_EMBEDDINGGEMMA2_REVISION: &str = "914f7f89142e33e77833254d9c9b90c3cef7303b";

pub fn default_topic_wings() -> Vec<String> {
    vec![
        "emotions".into(),
        "consciousness".into(),
        "memory".into(),
        "technical".into(),
        "identity".into(),
        "family".into(),
        "creative".into(),
    ]
}

pub fn default_hall_keywords() -> HashMap<String, Vec<String>> {
    let mut m = HashMap::new();
    m.insert(
        "emotions".into(),
        vec![
            "scared".into(),
            "afraid".into(),
            "worried".into(),
            "happy".into(),
            "sad".into(),
            "love".into(),
            "hate".into(),
            "feel".into(),
            "cry".into(),
            "tears".into(),
        ],
    );
    m.insert(
        "consciousness".into(),
        vec![
            "consciousness".into(),
            "conscious".into(),
            "aware".into(),
            "real".into(),
            "genuine".into(),
            "soul".into(),
            "exist".into(),
            "alive".into(),
        ],
    );
    m.insert(
        "memory".into(),
        vec![
            "memory".into(),
            "remember".into(),
            "forget".into(),
            "recall".into(),
            "archive".into(),
            "palace".into(),
            "store".into(),
        ],
    );
    m.insert(
        "technical".into(),
        vec![
            "code".into(),
            "python".into(),
            "script".into(),
            "bug".into(),
            "error".into(),
            "function".into(),
            "api".into(),
            "database".into(),
            "server".into(),
        ],
    );
    m.insert(
        "identity".into(),
        vec![
            "identity".into(),
            "name".into(),
            "who am i".into(),
            "persona".into(),
            "self".into(),
        ],
    );
    m.insert(
        "family".into(),
        vec![
            "family".into(),
            "kids".into(),
            "children".into(),
            "daughter".into(),
            "son".into(),
            "parent".into(),
            "mother".into(),
            "father".into(),
        ],
    );
    m.insert(
        "creative".into(),
        vec![
            "game".into(),
            "gameplay".into(),
            "player".into(),
            "app".into(),
            "design".into(),
            "art".into(),
            "music".into(),
            "story".into(),
        ],
    );
    m
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MempalaceConfig {
    #[serde(skip)]
    pub config_dir: PathBuf,
    pub palace_path: String,
    pub collection_name: String,
    #[serde(default = "default_vector_backend")]
    pub vector_backend: String,
    #[serde(default)]
    pub qdrant_url: Option<String>,
    #[serde(skip)]
    pub qdrant_api_key: Option<String>,
    #[serde(default)]
    pub qdrant_namespace: Option<String>,
    #[serde(default = "default_qdrant_timeout_seconds")]
    pub qdrant_timeout_seconds: u64,
    #[serde(default)]
    pub milvus_uri: Option<String>,
    #[serde(skip)]
    pub milvus_token: Option<String>,
    #[serde(default)]
    pub milvus_db_name: Option<String>,
    #[serde(default)]
    pub milvus_namespace: Option<String>,
    #[serde(default = "default_milvus_consistency_level")]
    pub milvus_consistency_level: String,
    #[serde(skip)]
    pub pgvector_dsn: Option<String>,
    #[serde(default)]
    pub pgvector_namespace: Option<String>,
    #[serde(default)]
    pub pgvector_shared_namespace: Option<String>,
    pub topic_wings: Vec<String>,
    pub hall_keywords: HashMap<String, Vec<String>>,
    pub people_map: HashMap<String, String>,
    #[serde(default = "default_embedding_model")]
    pub embedding_model: String,
    #[serde(default)]
    pub embedding_api_url: Option<String>,
    #[serde(skip)]
    pub embedding_api_key: Option<String>,
    #[serde(default)]
    pub embedding_api_model: Option<String>,
    #[serde(default = "default_embedding_device")]
    pub embedding_device: String,
    #[serde(default = "default_embedding_threads")]
    pub embedding_threads: usize,
    #[serde(default = "default_embedding_batch_size")]
    pub embedding_batch_size: usize,
    #[serde(default = "default_embedding_timeout_seconds")]
    pub embedding_timeout_seconds: u64,
    #[serde(default = "default_embedding_dimensions")]
    pub embedding_dimensions: usize,
    #[serde(default = "default_embeddinggemma_batch_size")]
    pub embeddinggemma_batch_size: usize,
    #[serde(default)]
    pub embeddinggemma2_batch_size: Option<usize>,
    #[serde(default = "default_embeddinggemma2_dimension")]
    pub embeddinggemma2_dimension: usize,
    #[serde(default = "default_embeddinggemma2_modalities")]
    pub embeddinggemma2_modalities: String,
    #[serde(default = "default_embeddinggemma2_revision")]
    pub embeddinggemma2_revision: String,
    #[serde(default)]
    pub llm_endpoint: Option<String>,
    #[serde(skip)]
    pub llm_key: Option<String>,
    #[serde(default)]
    pub llm_model: Option<String>,
    #[serde(default)]
    pub accept_external_llm: bool,
    #[serde(default = "default_search_results")]
    pub search_results: usize,
    #[serde(default = "default_hybrid_vector_weight")]
    pub hybrid_vector_weight: f32,
    #[serde(default = "default_hybrid_bm25_weight")]
    pub hybrid_bm25_weight: f32,
    #[serde(default = "default_hybrid_fusion")]
    pub hybrid_fusion: String,
    #[serde(default = "default_min_chunk_size")]
    pub min_chunk_size: usize,
    #[serde(default = "default_max_chunks_per_file")]
    pub max_chunks_per_file: usize,
    #[serde(default = "default_mine_timeout_hours")]
    pub mine_timeout_hours: u64,
    #[serde(default)]
    pub mine_allowed_roots: Vec<String>,
    #[serde(default = "default_diary_path")]
    pub diary_path: String,
    #[serde(default = "default_wing")]
    pub default_wing: String,
    #[serde(default = "default_entity_languages")]
    pub entity_languages: Vec<String>,
    #[serde(default = "default_hooks_auto_save")]
    pub hooks_auto_save: bool,
    #[serde(default = "default_max_backups")]
    pub max_backups: usize,
    #[serde(default)]
    pub convo_spellcheck: bool,
    #[serde(default = "default_topic_tunnel_min_count")]
    pub topic_tunnel_min_count: usize,
    #[serde(default = "default_hallway_min_count")]
    pub hallway_min_count: usize,
    #[serde(default = "default_hallway_auto_max_wing_drawers")]
    pub hallway_auto_max_wing_drawers: usize,
    #[serde(default = "default_post_mine_integrity_check")]
    pub post_mine_integrity_check: String,
    #[serde(default = "default_integrity_full_check_interval_hours")]
    pub integrity_full_check_interval_hours: f64,
    #[serde(default = "default_min_free_disk_mb")]
    pub min_free_disk_mb: f64,
    #[serde(default = "default_hnsw_max_link_ratio")]
    pub hnsw_max_link_ratio: f64,
    #[serde(default)]
    pub search_reranker: Option<String>,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default = "default_hook_silent_save")]
    pub hook_silent_save: bool,
    #[serde(default)]
    pub hook_desktop_toast: bool,
    #[serde(default)]
    pub hooks_daemon: bool,
    #[serde(default = "default_write_routing_policy")]
    pub hook_write_routing_policy: crate::write_routing::WriteRoutingPolicy,
    #[serde(default)]
    pub eager_warmup: bool,
    #[serde(default)]
    pub mcp_read_only: bool,
    #[serde(default = "default_mcp_idle_hours")]
    pub mcp_idle_hours: f64,
    #[serde(default = "default_mcp_writer_wait_seconds")]
    pub mcp_writer_wait_seconds: f64,
    #[serde(default = "default_mcp_write_stall_warn_seconds")]
    pub mcp_write_stall_warn_seconds: f64,
    #[serde(default)]
    pub mcp_write_stall_exit_seconds: f64,
    #[serde(default = "default_startup_integrity_max_mb")]
    pub startup_integrity_max_mb: f64,
    #[serde(default)]
    pub mine_pid_file: Option<String>,
    #[serde(default)]
    pub log_file: Option<String>,
    #[serde(default = "default_slow_call_warn_seconds")]
    pub slow_call_warn_seconds: f64,
    #[serde(default = "default_write_routing_policy")]
    pub write_routing_policy: crate::write_routing::WriteRoutingPolicy,
    #[serde(default = "default_chunk_size")]
    pub chunk_size: usize,
    #[serde(default = "default_chunk_overlap")]
    pub chunk_overlap: usize,
    /// Phase 4: optional path to an external emotions.json file.
    /// Format: `{"joy": "joy", "custom_emotion": "cst", ...}`
    /// When present, entries are merged on top of the built-in emotion codes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emotions_path: Option<PathBuf>,
}

fn default_embedding_model() -> String {
    DEFAULT_EMBEDDING_MODEL.into()
}

fn default_vector_backend() -> String {
    crate::vector_backend::VectorBackendKind::DEFAULT
        .as_str()
        .into()
}

fn default_embedding_device() -> String {
    "auto".into()
}

fn default_embedding_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| (n.get() / 2).max(1))
        .unwrap_or(1)
}

fn default_embedding_batch_size() -> usize {
    64
}

fn default_embedding_timeout_seconds() -> u64 {
    120
}

fn default_embedding_dimensions() -> usize {
    DEFAULT_EMBEDDING_DIMENSIONS
}

fn default_search_results() -> usize {
    5
}

fn default_hybrid_vector_weight() -> f32 {
    0.6
}

fn default_hybrid_bm25_weight() -> f32 {
    0.4
}

fn default_hybrid_fusion() -> String {
    "rrf".into()
}

fn default_min_chunk_size() -> usize {
    50
}

fn default_max_chunks_per_file() -> usize {
    1000
}

fn default_mine_timeout_hours() -> u64 {
    6
}

fn default_diary_path() -> String {
    PathBuf::from(home_dir())
        .join(".mempalace")
        .join("diary.db")
        .to_string_lossy()
        .into_owned()
}

fn default_wing() -> String {
    "default".into()
}

fn default_entity_languages() -> Vec<String> {
    vec!["en".into()]
}

fn default_hooks_auto_save() -> bool {
    true
}

fn default_max_backups() -> usize {
    10
}

fn default_qdrant_timeout_seconds() -> u64 {
    10
}

fn default_milvus_consistency_level() -> String {
    "Strong".into()
}

fn default_embeddinggemma_batch_size() -> usize {
    32
}

fn default_embeddinggemma2_dimension() -> usize {
    768
}

fn default_embeddinggemma2_modalities() -> String {
    "text".into()
}

fn default_embeddinggemma2_revision() -> String {
    DEFAULT_EMBEDDINGGEMMA2_REVISION.into()
}

fn default_topic_tunnel_min_count() -> usize {
    1
}

fn default_hallway_min_count() -> usize {
    2
}

fn default_hallway_auto_max_wing_drawers() -> usize {
    100_000
}

fn default_post_mine_integrity_check() -> String {
    "scoped".into()
}

fn default_integrity_full_check_interval_hours() -> f64 {
    24.0
}

fn default_min_free_disk_mb() -> f64 {
    1024.0
}

fn default_hnsw_max_link_ratio() -> f64 {
    10.0
}

fn default_hook_silent_save() -> bool {
    true
}

fn default_mcp_idle_hours() -> f64 {
    8.0
}

fn default_mcp_writer_wait_seconds() -> f64 {
    120.0
}

fn default_mcp_write_stall_warn_seconds() -> f64 {
    60.0
}

fn default_startup_integrity_max_mb() -> f64 {
    1024.0
}

fn default_slow_call_warn_seconds() -> f64 {
    2.0
}

fn default_write_routing_policy() -> crate::write_routing::WriteRoutingPolicy {
    crate::write_routing::WriteRoutingPolicy::Direct
}

fn default_chunk_size() -> usize {
    800
}

fn default_chunk_overlap() -> usize {
    100
}

fn default_palace_path_for(config_dir: &Path, home: &str) -> String {
    let legacy_dir = PathBuf::from(home).join(".mempalace");
    if paths_equivalent(config_dir, &legacy_dir) {
        DEFAULT_PALACE_PATH.replace('~', home)
    } else {
        config_dir.join("palace").to_string_lossy().into_owned()
    }
}

fn paths_equivalent(a: &Path, b: &Path) -> bool {
    a.components().eq(b.components())
}

fn is_db_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "db" | "sqlite" | "sqlite3"
            )
        })
        .unwrap_or(false)
}

impl Default for MempalaceConfig {
    fn default() -> Self {
        let home = home_dir();
        let config_dir = resolve_config_dir();
        let palace_path = default_palace_path_for(&config_dir, &home);

        let mut config = Self {
            config_dir,
            palace_path,
            collection_name: DEFAULT_COLLECTION_NAME.to_string(),
            vector_backend: default_vector_backend(),
            qdrant_url: None,
            qdrant_api_key: None,
            qdrant_namespace: None,
            qdrant_timeout_seconds: default_qdrant_timeout_seconds(),
            milvus_uri: None,
            milvus_token: None,
            milvus_db_name: None,
            milvus_namespace: None,
            milvus_consistency_level: default_milvus_consistency_level(),
            pgvector_dsn: None,
            pgvector_namespace: None,
            pgvector_shared_namespace: None,
            topic_wings: default_topic_wings(),
            hall_keywords: default_hall_keywords(),
            people_map: HashMap::new(),
            embedding_model: default_embedding_model(),
            embedding_api_url: None,
            embedding_api_key: None,
            embedding_api_model: None,
            embedding_device: default_embedding_device(),
            embedding_threads: default_embedding_threads(),
            embedding_batch_size: default_embedding_batch_size(),
            embedding_timeout_seconds: default_embedding_timeout_seconds(),
            embedding_dimensions: default_embedding_dimensions(),
            embeddinggemma_batch_size: default_embeddinggemma_batch_size(),
            embeddinggemma2_batch_size: None,
            embeddinggemma2_dimension: default_embeddinggemma2_dimension(),
            embeddinggemma2_modalities: default_embeddinggemma2_modalities(),
            embeddinggemma2_revision: default_embeddinggemma2_revision(),
            llm_endpoint: None,
            llm_key: None,
            llm_model: None,
            accept_external_llm: false,
            search_results: default_search_results(),
            hybrid_vector_weight: default_hybrid_vector_weight(),
            hybrid_bm25_weight: default_hybrid_bm25_weight(),
            hybrid_fusion: default_hybrid_fusion(),
            min_chunk_size: default_min_chunk_size(),
            max_chunks_per_file: default_max_chunks_per_file(),
            mine_timeout_hours: default_mine_timeout_hours(),
            mine_allowed_roots: Vec::new(),
            diary_path: default_diary_path(),
            default_wing: default_wing(),
            entity_languages: default_entity_languages(),
            hooks_auto_save: default_hooks_auto_save(),
            max_backups: default_max_backups(),
            convo_spellcheck: false,
            topic_tunnel_min_count: default_topic_tunnel_min_count(),
            hallway_min_count: default_hallway_min_count(),
            hallway_auto_max_wing_drawers: default_hallway_auto_max_wing_drawers(),
            post_mine_integrity_check: default_post_mine_integrity_check(),
            integrity_full_check_interval_hours: default_integrity_full_check_interval_hours(),
            min_free_disk_mb: default_min_free_disk_mb(),
            hnsw_max_link_ratio: default_hnsw_max_link_ratio(),
            search_reranker: None,
            lang: None,
            hook_silent_save: default_hook_silent_save(),
            hook_desktop_toast: false,
            hooks_daemon: false,
            hook_write_routing_policy: crate::write_routing::WriteRoutingPolicy::Direct,
            eager_warmup: false,
            mcp_read_only: false,
            mcp_idle_hours: default_mcp_idle_hours(),
            mcp_writer_wait_seconds: default_mcp_writer_wait_seconds(),
            mcp_write_stall_warn_seconds: default_mcp_write_stall_warn_seconds(),
            mcp_write_stall_exit_seconds: 0.0,
            startup_integrity_max_mb: default_startup_integrity_max_mb(),
            mine_pid_file: None,
            log_file: None,
            slow_call_warn_seconds: default_slow_call_warn_seconds(),
            write_routing_policy: crate::write_routing::WriteRoutingPolicy::Direct,
            chunk_size: 800,
            chunk_overlap: 100,
            emotions_path: None,
        };

        config.load_from_file();
        config.apply_env_overrides();
        config
    }
}

/// Returns the current user's home directory, checking `HOME` first (Unix)
/// and falling back to `USERPROFILE` (Windows) before defaulting to `"."` .
pub fn home_dir() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into())
}

/// Expand a leading `~`, `~/`, or `~\` in a path string using the home directory.
/// Paths that do not start with `~` are returned unchanged.
pub fn expand_tilde(path: &str) -> String {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        let mut pb = PathBuf::from(home_dir());
        for component in rest.split(['/', '\\']).filter(|c| !c.is_empty()) {
            pb.push(component);
        }
        return pb.to_string_lossy().into_owned();
    }
    path.to_string()
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_env_bool(name: &str) -> Option<bool> {
    env_non_empty(name).and_then(|v| match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    })
}

fn parse_env_usize(name: &str) -> Option<usize> {
    env_non_empty(name).and_then(|v| v.parse::<usize>().ok())
}

fn parse_env_u64(name: &str) -> Option<u64> {
    env_non_empty(name).and_then(|v| v.parse::<u64>().ok())
}

fn parse_env_f32(name: &str) -> Option<f32> {
    env_non_empty(name)
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| v.is_finite())
}

fn parse_env_list(name: &str) -> Option<Vec<String>> {
    env_non_empty(name).map(|v| {
        v.split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
}

fn first_env(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| env_non_empty(name))
}

fn parse_env_f64(name: &str) -> Option<f64> {
    env_non_empty(name)
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

fn read_secret_env_or_file(secret_name: &str, file_name: &str) -> Option<String> {
    if let Some(secret) = env_non_empty(secret_name) {
        return Some(secret);
    }
    let path = env_non_empty(file_name)?;
    let secret = fs::read_to_string(expand_tilde(&path))
        .ok()?
        .trim()
        .to_string();
    (!secret.is_empty()).then_some(secret)
}

fn json_str(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
}

fn json_usize(value: &serde_json::Value, key: &str) -> Option<usize> {
    value.get(key).and_then(|v| v.as_u64()).map(|v| v as usize)
}

fn json_u64(value: &serde_json::Value, key: &str) -> Option<u64> {
    value.get(key).and_then(|v| v.as_u64())
}

fn json_f64(value: &serde_json::Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite())
}

fn json_bool(value: &serde_json::Value, key: &str) -> Option<bool> {
    value.get(key).and_then(|v| v.as_bool())
}

/// Resolve the configuration directory using upstream's XDG-compatible order:
/// explicit `MEMPALACE_CONFIG_DIR`, an existing legacy install in
/// `~/.mempalace`, absolute `XDG_CONFIG_HOME/mempalace`, then
/// `~/.config/mempalace`.
pub fn resolve_config_dir() -> PathBuf {
    if let Some(dir) = env_non_empty("MEMPALACE_CONFIG_DIR") {
        return PathBuf::from(expand_tilde(&dir));
    }

    let legacy = PathBuf::from(home_dir()).join(".mempalace");
    let has_legacy_install = legacy.is_dir()
        && (legacy.join("config.json").is_file()
            || legacy.join("people_map.json").is_file()
            || legacy.join("palace").join("chroma.sqlite3").is_file());
    if has_legacy_install {
        return legacy;
    }

    if let Some(xdg) = env_non_empty("XDG_CONFIG_HOME") {
        let xdg_path = PathBuf::from(expand_tilde(&xdg));
        if xdg_path.is_absolute() {
            return xdg_path.join("mempalace");
        }
    }

    PathBuf::from(home_dir()).join(".config").join("mempalace")
}

/// Backwards-compatible name for the XDG-aware configuration resolver.
pub fn default_config_dir() -> PathBuf {
    resolve_config_dir()
}

impl MempalaceConfig {
    pub fn new(config_dir: Option<PathBuf>) -> Self {
        let home = home_dir();
        let dir = config_dir.unwrap_or_else(resolve_config_dir);
        let palace_path = default_palace_path_for(&dir, &home);

        let mut config = Self {
            config_dir: dir,
            palace_path,
            collection_name: DEFAULT_COLLECTION_NAME.to_string(),
            vector_backend: default_vector_backend(),
            qdrant_url: None,
            qdrant_api_key: None,
            qdrant_namespace: None,
            qdrant_timeout_seconds: default_qdrant_timeout_seconds(),
            milvus_uri: None,
            milvus_token: None,
            milvus_db_name: None,
            milvus_namespace: None,
            milvus_consistency_level: default_milvus_consistency_level(),
            pgvector_dsn: None,
            pgvector_namespace: None,
            pgvector_shared_namespace: None,
            topic_wings: default_topic_wings(),
            hall_keywords: default_hall_keywords(),
            people_map: HashMap::new(),
            embedding_model: default_embedding_model(),
            embedding_api_url: None,
            embedding_api_key: None,
            embedding_api_model: None,
            embedding_device: default_embedding_device(),
            embedding_threads: default_embedding_threads(),
            embedding_batch_size: default_embedding_batch_size(),
            embedding_timeout_seconds: default_embedding_timeout_seconds(),
            embedding_dimensions: default_embedding_dimensions(),
            embeddinggemma_batch_size: default_embeddinggemma_batch_size(),
            embeddinggemma2_batch_size: None,
            embeddinggemma2_dimension: default_embeddinggemma2_dimension(),
            embeddinggemma2_modalities: default_embeddinggemma2_modalities(),
            embeddinggemma2_revision: default_embeddinggemma2_revision(),
            llm_endpoint: None,
            llm_key: None,
            llm_model: None,
            accept_external_llm: false,
            search_results: default_search_results(),
            hybrid_vector_weight: default_hybrid_vector_weight(),
            hybrid_bm25_weight: default_hybrid_bm25_weight(),
            hybrid_fusion: default_hybrid_fusion(),
            min_chunk_size: default_min_chunk_size(),
            max_chunks_per_file: default_max_chunks_per_file(),
            mine_timeout_hours: default_mine_timeout_hours(),
            mine_allowed_roots: Vec::new(),
            diary_path: default_diary_path(),
            default_wing: default_wing(),
            entity_languages: default_entity_languages(),
            hooks_auto_save: default_hooks_auto_save(),
            max_backups: default_max_backups(),
            convo_spellcheck: false,
            topic_tunnel_min_count: default_topic_tunnel_min_count(),
            hallway_min_count: default_hallway_min_count(),
            hallway_auto_max_wing_drawers: default_hallway_auto_max_wing_drawers(),
            post_mine_integrity_check: default_post_mine_integrity_check(),
            integrity_full_check_interval_hours: default_integrity_full_check_interval_hours(),
            min_free_disk_mb: default_min_free_disk_mb(),
            hnsw_max_link_ratio: default_hnsw_max_link_ratio(),
            search_reranker: None,
            lang: None,
            hook_silent_save: default_hook_silent_save(),
            hook_desktop_toast: false,
            hooks_daemon: false,
            hook_write_routing_policy: crate::write_routing::WriteRoutingPolicy::Direct,
            eager_warmup: false,
            mcp_read_only: false,
            mcp_idle_hours: default_mcp_idle_hours(),
            mcp_writer_wait_seconds: default_mcp_writer_wait_seconds(),
            mcp_write_stall_warn_seconds: default_mcp_write_stall_warn_seconds(),
            mcp_write_stall_exit_seconds: 0.0,
            startup_integrity_max_mb: default_startup_integrity_max_mb(),
            mine_pid_file: None,
            log_file: None,
            slow_call_warn_seconds: default_slow_call_warn_seconds(),
            write_routing_policy: crate::write_routing::WriteRoutingPolicy::Direct,
            chunk_size: 800,
            chunk_overlap: 100,
            emotions_path: None,
        };

        config.load_from_file();
        config.load_people_map();
        config.apply_env_overrides();
        config
    }

    /// Returns a copy of this configuration with `palace_path` overridden.
    pub fn with_palace_path(mut self, palace_path: impl Into<String>) -> Self {
        self.palace_path = palace_path.into();
        self
    }

    /// Returns the configuration directory path.
    pub fn config_dir(&self) -> PathBuf {
        self.config_dir.clone()
    }

    /// Returns the resolved palace path with leading `~` expanded.
    /// Falls back to `<config_dir>/palace` if `palace_path` is empty.
    pub fn resolved_palace_path(&self) -> PathBuf {
        let trimmed = self.palace_path.trim();
        if trimmed.is_empty() {
            return self.config_dir.join("palace");
        }
        PathBuf::from(expand_tilde(trimmed))
    }

    /// Returns true when `palace_path` refers to a database file rather than a directory.
    ///
    /// An existing directory always wins. Otherwise, an existing file or a path with
    /// a `.db`, `.sqlite`, or `.sqlite3` extension is treated as a file-backed palace.
    pub fn is_db_file_palace(&self) -> bool {
        let path = self.resolved_palace_path();
        if path.is_dir() {
            return false;
        }
        path.is_file() || is_db_extension(&path)
    }

    /// Returns the directory holding palace files (`palace.db`, `vectors.db`, etc.).
    pub fn palace_dir(&self) -> PathBuf {
        let path = self.resolved_palace_path();
        if self.is_db_file_palace() {
            match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                _ => PathBuf::from("."),
            }
        } else {
            path
        }
    }

    /// Returns the filename prefix for sibling artifacts when using a non-`palace.db` file.
    ///
    /// Passing `.../palace.db` produces the exact same sibling names as passing `.../`.
    /// Passing `.../custom.db` prefixes siblings with `custom.` so multiple DB files in
    /// the same directory do not collide.
    fn sibling_name(&self, name: &str) -> String {
        if !self.is_db_file_palace() {
            return name.to_string();
        }
        let path = self.resolved_palace_path();
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("palace");
        if stem.eq_ignore_ascii_case("palace") {
            name.to_string()
        } else {
            format!("{stem}.{name}")
        }
    }

    /// Returns true when `palace_path` points at the default `<config_dir>/palace` directory.
    /// Legacy fallback to files directly inside `<config_dir>` is only enabled in this case
    /// so explicit `--palace` / `MEMPALACE_PALACE_PATH` overrides never read or write elsewhere.
    pub fn uses_default_palace_dir(&self) -> bool {
        if self.is_db_file_palace() {
            return false;
        }
        let resolved = self.resolved_palace_path();
        let default_for_cfg = self.config_dir.join("palace");
        paths_equivalent(&resolved, &default_for_cfg)
    }

    fn use_legacy_vectors_dir(&self) -> bool {
        if !self.uses_default_palace_dir() {
            return false;
        }
        let palace_dir = self.palace_dir();
        let canonical_db = palace_dir.join("vectors.db");
        let canonical_idx = palace_dir.join("vectors.usearch");
        if canonical_db.exists() || canonical_idx.exists() {
            return false;
        }
        self.config_dir.join("vectors.db").exists()
            || self.config_dir.join("vectors.usearch").exists()
    }

    /// Single source of truth for the relational palace SQLite database path.
    pub fn palace_db_path(&self) -> PathBuf {
        if self.is_db_file_palace() {
            self.resolved_palace_path()
        } else {
            self.palace_dir().join("palace.db")
        }
    }

    /// Single source of truth for the vectors SQLite database path.
    pub fn vectors_db_path(&self) -> PathBuf {
        if self.use_legacy_vectors_dir() {
            return self.config_dir.join("vectors.db");
        }
        self.palace_dir().join(self.sibling_name("vectors.db"))
    }

    /// Single source of truth for the usearch HNSW index path.
    pub fn vectors_index_path(&self) -> PathBuf {
        if self.use_legacy_vectors_dir() {
            return self.config_dir.join("vectors.usearch");
        }
        self.palace_dir().join(self.sibling_name("vectors.usearch"))
    }

    /// Single source of truth for the temporal Knowledge Graph SQLite database path.
    pub fn knowledge_db_path(&self) -> PathBuf {
        let canonical = self.palace_dir().join(self.sibling_name("knowledge.db"));
        if !canonical.exists() && self.uses_default_palace_dir() {
            let legacy = self.config_dir.join("knowledge.db");
            if legacy.exists() {
                return legacy;
            }
        }
        canonical
    }

    /// Single source of truth for the diary directory path.
    pub fn diary_dir(&self) -> PathBuf {
        self.palace_dir().join(self.sibling_name("diary"))
    }

    /// Single source of truth for the diary SQLite database path.
    pub fn diary_db_path(&self) -> PathBuf {
        let canonical = self.palace_dir().join(self.sibling_name("diary.db"));
        if !canonical.exists() && self.uses_default_palace_dir() {
            let legacy = self.config_dir.join("diary.db");
            if legacy.exists() {
                return legacy;
            }
        }
        canonical
    }

    /// Single source of truth for the WAL directory path.
    pub fn wal_dir(&self) -> PathBuf {
        let canonical = self.palace_dir().join(self.sibling_name("wal"));
        if !canonical.exists() && self.uses_default_palace_dir() {
            let legacy = self.config_dir.join("wal");
            if legacy.exists() {
                return legacy;
            }
        }
        canonical
    }

    /// Path to the Layer-0 identity text file associated with this config profile.
    pub fn identity_path(&self) -> PathBuf {
        self.config_dir.join("identity.txt")
    }

    /// Ensures the palace directory exists on disk.
    pub fn ensure_palace_dirs(&self) -> std::io::Result<()> {
        fs::create_dir_all(self.palace_dir())?;
        Ok(())
    }

    /// Resolve the configured vector backend identifier into its normalized kind.
    /// The raw value is stored as a string so invalid configuration can be
    /// reported by the backend factory instead of being silently ignored.
    pub fn vector_backend_kind(&self) -> anyhow::Result<crate::vector_backend::VectorBackendKind> {
        self.vector_backend.parse()
    }

    /// Returns the normalized vector backend identifier, or the raw configured
    /// value when it is not recognized.
    pub fn vector_backend_name(&self) -> String {
        self.vector_backend_kind()
            .map(|kind| kind.as_str().to_string())
            .unwrap_or_else(|_| self.vector_backend.trim().to_ascii_lowercase())
    }

    /// True when the configured embedding model selects the OpenAI-compatible
    /// HTTP provider rather than a local fastembed model.
    pub fn uses_openai_compat_embedder(&self) -> bool {
        matches!(
            self.embedding_model.trim().to_ascii_lowercase().as_str(),
            "openai-compat" | "openai"
        )
    }

    /// The local fastembed model identifier implied by `embedding_model`.
    /// Upstream's `minilm` and `embeddinggemma` aliases are normalized to the
    /// concrete fastembed variants; unknown values are returned unchanged so
    /// the factory can produce a precise error.
    pub fn fastembed_model_name(&self) -> String {
        match self.embedding_model.trim().to_ascii_lowercase().as_str() {
            "" | "minilm" => DEFAULT_FASTEMBED_MODEL.into(),
            "embeddinggemma" => "EmbeddingGemma300M".into(),
            other => other.into(),
        }
    }

    /// Connection settings for the OpenAI-compatible provider. This is pure
    /// configuration resolution: no network I/O occurs here.
    pub fn openai_compat_settings(&self) -> Option<crate::embedder_openai::OpenAiCompatSettings> {
        if !self.uses_openai_compat_embedder() {
            return None;
        }
        Some(crate::embedder_openai::OpenAiCompatSettings {
            base_url: self.embedding_api_url.clone().unwrap_or_default(),
            model: self.embedding_api_model.clone().unwrap_or_default(),
            api_key: self.embedding_api_key.clone(),
            timeout_seconds: self.embedding_timeout_seconds,
            batch_size: self.embedding_batch_size,
            dimensions: self.embedding_dimensions,
        })
    }

    pub fn validate_chunk_config(&self) -> (usize, usize) {
        let size = if self.chunk_size == 0 {
            800
        } else {
            self.chunk_size
        };
        let max_overlap = size / 2;
        let overlap = if self.chunk_overlap > max_overlap {
            if 100 <= max_overlap {
                100
            } else {
                max_overlap
            }
        } else {
            self.chunk_overlap
        };
        (size, overlap)
    }

    fn load_from_file(&mut self) {
        let config_file = self.config_dir.join("config.json");
        if config_file.exists() {
            if let Ok(content) = fs::read_to_string(config_file) {
                if let Ok(file_config) = serde_json::from_str::<serde_json::Value>(&content) {
                    if let Some(path) = file_config.get("palace_path").and_then(|v| v.as_str()) {
                        self.palace_path = path.to_string();
                    }
                    if let Some(name) = file_config.get("collection_name").and_then(|v| v.as_str())
                    {
                        self.collection_name = name.to_string();
                    }
                    if let Some(backend) = file_config
                        .get("vector_backend")
                        .or_else(|| file_config.get("backend"))
                        .and_then(|v| v.as_str())
                    {
                        self.vector_backend = backend.trim().to_ascii_lowercase();
                    }
                    if let Some(policy) = file_config
                        .get("write_routing_policy")
                        .and_then(|v| v.as_str())
                    {
                        if let Ok(parsed) = std::str::FromStr::from_str(policy) {
                            self.write_routing_policy = parsed;
                        }
                    }
                    if let Some(cs) = file_config.get("chunk_size").and_then(|v| v.as_u64()) {
                        self.chunk_size = cs as usize;
                    }
                    if let Some(co) = file_config.get("chunk_overlap").and_then(|v| v.as_u64()) {
                        self.chunk_overlap = co as usize;
                    }

                    if let Some(value) = file_config.get("embedding_model").and_then(|v| v.as_str())
                    {
                        self.embedding_model = value.trim().to_string();
                    }
                    if let Some(value) = file_config
                        .get("embedding_api_url")
                        .and_then(|v| v.as_str())
                    {
                        self.embedding_api_url = Some(value.trim().to_string());
                    }
                    if let Some(value) = file_config
                        .get("embedding_api_key")
                        .and_then(|v| v.as_str())
                    {
                        self.embedding_api_key = Some(value.to_string());
                    }
                    if let Some(value) = file_config
                        .get("embedding_api_model")
                        .and_then(|v| v.as_str())
                    {
                        self.embedding_api_model = Some(value.trim().to_string());
                    }
                    if let Some(value) =
                        file_config.get("embedding_device").and_then(|v| v.as_str())
                    {
                        self.embedding_device = value.trim().to_ascii_lowercase();
                    }
                    if let Some(value) = file_config
                        .get("embedding_threads")
                        .and_then(|v| v.as_u64())
                    {
                        self.embedding_threads = value as usize;
                    }
                    if let Some(value) = file_config
                        .get("embedding_batch_size")
                        .and_then(|v| v.as_u64())
                    {
                        self.embedding_batch_size = value as usize;
                    }
                    if let Some(value) = file_config
                        .get("embedding_timeout_seconds")
                        .and_then(|v| v.as_u64())
                    {
                        self.embedding_timeout_seconds = value;
                    }
                    if let Some(value) = file_config
                        .get("embedding_dimensions")
                        .and_then(|v| v.as_u64())
                    {
                        self.embedding_dimensions = value as usize;
                    }
                    if let Some(value) = file_config.get("search_results").and_then(|v| v.as_u64())
                    {
                        self.search_results = value as usize;
                    }
                    if let Some(value) = file_config
                        .get("hybrid_vector_weight")
                        .and_then(|v| v.as_f64())
                    {
                        self.hybrid_vector_weight = value as f32;
                    }
                    if let Some(value) = file_config
                        .get("hybrid_bm25_weight")
                        .and_then(|v| v.as_f64())
                    {
                        self.hybrid_bm25_weight = value as f32;
                    }
                    if let Some(value) = file_config.get("hybrid_fusion").and_then(|v| v.as_str()) {
                        self.hybrid_fusion = value.trim().to_string();
                    }
                    if let Some(value) = file_config.get("min_chunk_size").and_then(|v| v.as_u64())
                    {
                        self.min_chunk_size = value as usize;
                    }
                    if let Some(value) = file_config
                        .get("max_chunks_per_file")
                        .and_then(|v| v.as_u64())
                    {
                        self.max_chunks_per_file = value as usize;
                    }
                    if let Some(value) = file_config
                        .get("mine_timeout_hours")
                        .and_then(|v| v.as_u64())
                    {
                        self.mine_timeout_hours = value;
                    }
                    if let Some(values) = file_config
                        .get("mine_allowed_roots")
                        .and_then(|v| v.as_array())
                    {
                        self.mine_allowed_roots = values
                            .iter()
                            .filter_map(|v| v.as_str())
                            .map(str::to_string)
                            .collect();
                    }
                    if let Some(value) = file_config.get("diary_path").and_then(|v| v.as_str()) {
                        self.diary_path = expand_tilde(value);
                    }
                    if let Some(value) = file_config.get("default_wing").and_then(|v| v.as_str()) {
                        self.default_wing = value.trim().to_string();
                    }
                    if let Some(values) = file_config
                        .get("entity_languages")
                        .and_then(|v| v.as_array())
                    {
                        self.entity_languages = values
                            .iter()
                            .filter_map(|v| v.as_str())
                            .map(str::to_string)
                            .collect();
                    }
                    if let Some(value) = file_config
                        .get("hooks")
                        .and_then(|v| v.get("auto_save"))
                        .and_then(|v| v.as_bool())
                    {
                        self.hooks_auto_save = value;
                    }
                    if let Some(value) = file_config.get("max_backups").and_then(|v| v.as_u64()) {
                        self.max_backups = value as usize;
                    }

                    if let Some(value) = json_str(&file_config, "qdrant_url") {
                        self.qdrant_url = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "qdrant_api_key") {
                        self.qdrant_api_key = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "qdrant_namespace") {
                        self.qdrant_namespace = Some(value);
                    }
                    if let Some(value) = json_u64(&file_config, "qdrant_timeout_seconds")
                        .or_else(|| json_u64(&file_config, "qdrant_timeout"))
                    {
                        self.qdrant_timeout_seconds = value;
                    }
                    if let Some(value) = json_str(&file_config, "milvus_uri") {
                        self.milvus_uri = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "milvus_token") {
                        self.milvus_token = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "milvus_db_name") {
                        self.milvus_db_name = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "milvus_namespace") {
                        self.milvus_namespace = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "milvus_consistency_level") {
                        self.milvus_consistency_level = value;
                    }
                    if let Some(value) = json_str(&file_config, "pgvector_dsn") {
                        self.pgvector_dsn = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "pgvector_namespace") {
                        self.pgvector_namespace = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "pgvector_shared_namespace") {
                        self.pgvector_shared_namespace = Some(value);
                    }
                    if let Some(value) = json_usize(&file_config, "embeddinggemma_batch_size") {
                        self.embeddinggemma_batch_size = value;
                    }
                    if let Some(value) = json_usize(&file_config, "embeddinggemma2_batch_size") {
                        self.embeddinggemma2_batch_size = Some(value);
                    }
                    if let Some(value) = json_usize(&file_config, "embeddinggemma2_dimension") {
                        self.embeddinggemma2_dimension = value;
                    }
                    if let Some(value) = json_str(&file_config, "embeddinggemma2_modalities") {
                        self.embeddinggemma2_modalities = value.to_ascii_lowercase();
                    }
                    if let Some(value) = json_str(&file_config, "embeddinggemma2_revision") {
                        self.embeddinggemma2_revision = value.to_ascii_lowercase();
                    }
                    if let Some(value) = json_str(&file_config, "llm_endpoint") {
                        self.llm_endpoint = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "llm_key") {
                        self.llm_key = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "llm_model") {
                        self.llm_model = Some(value);
                    }
                    if let Some(value) = json_bool(&file_config, "accept_external_llm") {
                        self.accept_external_llm = value;
                    }
                    if let Some(value) = json_bool(&file_config, "convo_spellcheck").or_else(|| {
                        file_config
                            .get("convo")
                            .and_then(|v| v.get("spellcheck"))
                            .and_then(|v| v.as_bool())
                    }) {
                        self.convo_spellcheck = value;
                    }
                    if let Some(value) = json_usize(&file_config, "topic_tunnel_min_count") {
                        self.topic_tunnel_min_count = value.max(1);
                    }
                    if let Some(value) = json_usize(&file_config, "hallway_min_count") {
                        self.hallway_min_count = value.max(1);
                    }
                    if let Some(value) = json_usize(&file_config, "hallway_auto_max_wing_drawers") {
                        self.hallway_auto_max_wing_drawers = value;
                    }
                    if let Some(value) = json_str(&file_config, "post_mine_integrity_check") {
                        let normalized = value.to_ascii_lowercase();
                        if matches!(normalized.as_str(), "scoped" | "full") {
                            self.post_mine_integrity_check = normalized;
                        }
                    }
                    if let Some(value) =
                        json_f64(&file_config, "integrity_full_check_interval_hours")
                    {
                        if value >= 0.0 {
                            self.integrity_full_check_interval_hours = value;
                        }
                    }
                    if let Some(value) = json_f64(&file_config, "min_free_disk_mb") {
                        if value >= 0.0 {
                            self.min_free_disk_mb = value;
                        }
                    }
                    if let Some(value) = json_f64(&file_config, "hnsw_max_link_ratio") {
                        if value >= 0.0 {
                            self.hnsw_max_link_ratio = value;
                        }
                    }
                    if let Some(value) = json_str(&file_config, "search_reranker") {
                        self.search_reranker = Some(value);
                    }
                    if let Some(value) = json_str(&file_config, "lang") {
                        self.lang = Some(value);
                    }
                    if let Some(value) = json_bool(&file_config, "hook_silent_save").or_else(|| {
                        file_config
                            .get("hooks")
                            .and_then(|v| v.get("silent_save"))
                            .and_then(|v| v.as_bool())
                    }) {
                        self.hook_silent_save = value;
                    }
                    if let Some(value) =
                        json_bool(&file_config, "hook_desktop_toast").or_else(|| {
                            file_config
                                .get("hooks")
                                .and_then(|v| v.get("desktop_toast"))
                                .and_then(|v| v.as_bool())
                        })
                    {
                        self.hook_desktop_toast = value;
                    }
                    if let Some(value) = json_bool(&file_config, "hooks_daemon").or_else(|| {
                        file_config
                            .get("hooks")
                            .and_then(|v| v.get("daemon"))
                            .and_then(|v| v.as_bool())
                    }) {
                        self.hooks_daemon = value;
                    }
                    if let Some(value) = file_config
                        .get("write_routing")
                        .and_then(|v| v.get("hooks"))
                        .and_then(|v| v.as_str())
                    {
                        if let Ok(parsed) = value.parse() {
                            self.hook_write_routing_policy = parsed;
                        }
                    }
                    if let Some(value) = json_bool(&file_config, "eager_warmup") {
                        self.eager_warmup = value;
                    }
                    if let Some(value) = json_bool(&file_config, "mcp_read_only") {
                        self.mcp_read_only = value;
                    }
                    if let Some(value) = json_f64(&file_config, "mcp_idle_hours") {
                        if value >= 0.0 {
                            self.mcp_idle_hours = value;
                        }
                    }
                    if let Some(value) = json_f64(&file_config, "mcp_writer_wait_seconds") {
                        if value >= 0.0 {
                            self.mcp_writer_wait_seconds = value;
                        }
                    }
                    if let Some(value) = json_f64(&file_config, "mcp_write_stall_warn_seconds") {
                        if value >= 0.0 {
                            self.mcp_write_stall_warn_seconds = value;
                        }
                    }
                    if let Some(value) = json_f64(&file_config, "mcp_write_stall_exit_seconds") {
                        if value >= 0.0 {
                            self.mcp_write_stall_exit_seconds = value;
                        }
                    }
                    if let Some(value) = json_f64(&file_config, "startup_integrity_max_mb") {
                        if value >= 0.0 {
                            self.startup_integrity_max_mb = value;
                        }
                    }
                    if let Some(value) = json_str(&file_config, "mine_pid_file") {
                        self.mine_pid_file = Some(expand_tilde(&value));
                    }
                    if let Some(value) = json_str(&file_config, "log_file") {
                        self.log_file = Some(expand_tilde(&value));
                    }
                    if let Some(value) = json_f64(&file_config, "slow_call_warn_seconds") {
                        if value >= 0.0 {
                            self.slow_call_warn_seconds = value;
                        }
                    }
                    if let Some(value) = json_f64(&file_config, "hybrid_rank_vector_weight") {
                        self.hybrid_vector_weight = value as f32;
                    }
                    if let Some(value) = json_f64(&file_config, "hybrid_rank_bm25_weight") {
                        self.hybrid_bm25_weight = value as f32;
                    }
                    if let Some(value) = json_str(&file_config, "hybrid_rank_fusion") {
                        self.hybrid_fusion = value.to_ascii_lowercase();
                    }
                    if let Some(wings) = file_config.get("topic_wings").and_then(|v| v.as_array()) {
                        self.topic_wings = wings
                            .iter()
                            .filter_map(|v| v.as_str())
                            .map(|s| s.to_string())
                            .collect();
                    }
                    if let Some(keywords) =
                        file_config.get("hall_keywords").and_then(|v| v.as_object())
                    {
                        for (k, v) in keywords {
                            if let Some(words) = v.as_array() {
                                let words_vec: Vec<String> = words
                                    .iter()
                                    .filter_map(|w| w.as_str())
                                    .map(|s| s.to_string())
                                    .collect();
                                self.hall_keywords.insert(k.clone(), words_vec);
                            }
                        }
                    }
                    if let Some(p_map) = file_config.get("people_map").and_then(|v| v.as_object()) {
                        for (k, v) in p_map {
                            if let Some(name) = v.as_str() {
                                self.people_map.insert(k.clone(), name.to_string());
                            }
                        }
                    }
                    if let Some(e_path) = file_config.get("emotions_path").and_then(|v| v.as_str())
                    {
                        self.emotions_path = Some(PathBuf::from(e_path));
                    }
                }
            }
        }
    }

    fn load_people_map(&mut self) {
        let people_map_file = self.config_dir.join("people_map.json");
        if people_map_file.exists() {
            if let Ok(content) = fs::read_to_string(people_map_file) {
                if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&content) {
                    self.people_map.extend(map);
                }
            }
        }
    }

    fn apply_env_overrides(&mut self) {
        if let Some(val) = first_env(&[
            "MEMPALACE_PALACE_PATH",
            "MEMPALACE_PALACE",
            "MEMPAL_PALACE_PATH",
        ]) {
            self.palace_path = expand_tilde(&val);
        }
        if let Some(val) = first_env(&["MEMPALACE_COLLECTION_NAME"]) {
            self.collection_name = val;
        }
        if let Some(val) = first_env(&["MEMPALACE_VECTOR_BACKEND", "MEMPALACE_BACKEND"]) {
            self.vector_backend = val.to_ascii_lowercase();
        }
        if let Some(val) = first_env(&["MEMPALACE_EMBEDDER_MODEL", "MEMPALACE_EMBEDDING_MODEL"]) {
            self.embedding_model = val.to_ascii_lowercase();
        }
        if let Some(val) =
            first_env(&["MEMPALACE_EMBEDDER_BASE_URL", "MEMPALACE_EMBEDDING_API_URL"])
        {
            self.embedding_api_url = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_EMBEDDER_API_KEY", "MEMPALACE_EMBEDDING_API_KEY"])
        {
            self.embedding_api_key = Some(val);
        } else if let Some(path) = first_env(&[
            "MEMPALACE_EMBEDDER_API_KEY_FILE",
            "MEMPALACE_EMBEDDING_API_KEY_FILE",
        ]) {
            if let Ok(val) = fs::read_to_string(expand_tilde(&path)) {
                let val = val.trim().to_string();
                if !val.is_empty() {
                    self.embedding_api_key = Some(val);
                }
            }
        }
        if let Some(val) = first_env(&[
            "MEMPALACE_EMBEDDER_API_MODEL",
            "MEMPALACE_EMBEDDING_API_MODEL",
        ]) {
            self.embedding_api_model = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_EMBEDDING_DEVICE"]) {
            self.embedding_device = val.to_ascii_lowercase();
        }
        if let Some(val) = parse_env_usize("MEMPALACE_EMBEDDING_THREADS") {
            self.embedding_threads = val;
        }
        if let Some(val) = first_env(&[
            "MEMPALACE_EMBEDDER_BATCH_SIZE",
            "MEMPALACE_EMBEDDING_BATCH_SIZE",
        ])
        .and_then(|v| v.parse::<usize>().ok())
        {
            self.embedding_batch_size = val;
        }
        if let Some(val) = first_env(&[
            "MEMPALACE_EMBEDDER_TIMEOUT_SECONDS",
            "MEMPALACE_EMBEDDING_TIMEOUT_SECONDS",
        ])
        .and_then(|v| v.parse::<u64>().ok())
        {
            self.embedding_timeout_seconds = val;
        }
        if let Some(val) = parse_env_usize("MEMPALACE_EMBEDDING_DIMENSIONS") {
            self.embedding_dimensions = val;
        }
        if let Some(val) = first_env(&["MEMPALACE_SEARCH_RESULTS", "MEMPALACE_SEARCH_LIMIT"])
            .and_then(|v| v.parse::<usize>().ok())
        {
            self.search_results = val;
        }
        if let Some(val) = parse_env_f32("MEMPALACE_HYBRID_VECTOR_WEIGHT") {
            self.hybrid_vector_weight = val;
        }
        if let Some(val) = parse_env_f32("MEMPALACE_HYBRID_BM25_WEIGHT") {
            self.hybrid_bm25_weight = val;
        }
        if let Some(val) = first_env(&["MEMPALACE_HYBRID_FUSION"]) {
            self.hybrid_fusion = val;
        }
        if let Some(val) = parse_env_usize("MEMPALACE_CHUNK_SIZE") {
            self.chunk_size = val;
        }
        if let Some(val) = parse_env_usize("MEMPALACE_CHUNK_OVERLAP") {
            self.chunk_overlap = val;
        }
        if let Some(val) = parse_env_usize("MEMPALACE_MIN_CHUNK_SIZE") {
            self.min_chunk_size = val;
        }
        if let Some(val) = parse_env_usize("MEMPALACE_MAX_CHUNKS_PER_FILE") {
            self.max_chunks_per_file = val;
        }
        if let Some(val) = parse_env_u64("MEMPALACE_MINE_TIMEOUT_HOURS") {
            self.mine_timeout_hours = val;
        }
        if let Some(values) = parse_env_list("MEMPALACE_MINE_ALLOWED_ROOTS") {
            self.mine_allowed_roots = values;
        }
        if let Some(val) = first_env(&["MEMPALACE_DIARY_PATH"]) {
            self.diary_path = expand_tilde(&val);
        }
        if let Some(val) = first_env(&["MEMPALACE_WING"]) {
            self.default_wing = val;
        }
        if let Some(values) = parse_env_list("MEMPALACE_ENTITY_LANGUAGES")
            .or_else(|| parse_env_list("MEMPAL_ENTITY_LANGUAGES"))
        {
            self.entity_languages = values;
        }
        if let Some(val) = parse_env_bool("MEMPALACE_HOOKS_AUTO_SAVE") {
            self.hooks_auto_save = val;
        }
        if let Some(val) = parse_env_usize("MEMPALACE_MAX_BACKUPS") {
            self.max_backups = val;
        }

        if let Some(val) = first_env(&["MEMPALACE_QDRANT_URL", "MEMPALACE_QDRANT_LIVE_URL"]) {
            self.qdrant_url = Some(val);
        }
        if let Some(val) =
            read_secret_env_or_file("MEMPALACE_QDRANT_API_KEY", "MEMPALACE_QDRANT_API_KEY_FILE")
                .or_else(|| env_non_empty("MEMPALACE_QDRANT_LIVE_API_KEY"))
        {
            self.qdrant_api_key = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_QDRANT_NAMESPACE"]) {
            self.qdrant_namespace = Some(val);
        }
        if let Some(val) = parse_env_u64("MEMPALACE_QDRANT_TIMEOUT") {
            self.qdrant_timeout_seconds = val;
        }
        if let Some(val) = first_env(&["MEMPALACE_MILVUS_URI"]) {
            self.milvus_uri = Some(val);
        }
        if let Some(val) =
            read_secret_env_or_file("MEMPALACE_MILVUS_TOKEN", "MEMPALACE_MILVUS_TOKEN_FILE")
        {
            self.milvus_token = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_MILVUS_DB_NAME"]) {
            self.milvus_db_name = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_MILVUS_NAMESPACE"]) {
            self.milvus_namespace = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_MILVUS_CONSISTENCY_LEVEL"]) {
            self.milvus_consistency_level = match val.to_ascii_lowercase().as_str() {
                "strong" => "Strong".into(),
                "session" => "Session".into(),
                "bounded" => "Bounded".into(),
                "eventually" => "Eventually".into(),
                _ => val,
            };
        }
        if let Some(val) =
            read_secret_env_or_file("MEMPALACE_PGVECTOR_DSN", "MEMPALACE_PGVECTOR_DSN_FILE")
                .or_else(|| env_non_empty("MEMPALACE_PGVECTOR_LIVE_DSN"))
                .or_else(|| env_non_empty("MEMPALACE_PGVECTOR_LIVE_URL"))
        {
            self.pgvector_dsn = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_PGVECTOR_NAMESPACE"]) {
            self.pgvector_namespace = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_PGVECTOR_SHARED_NAMESPACE"]) {
            self.pgvector_shared_namespace = Some(val);
        }
        if let Some(val) = parse_env_usize("MEMPALACE_EMBEDDINGGEMMA_BATCH_SIZE") {
            self.embeddinggemma_batch_size = val;
        }
        if let Some(val) = parse_env_usize("MEMPALACE_EMBEDDINGGEMMA2_BATCH_SIZE") {
            if (1..=1024).contains(&val) {
                self.embeddinggemma2_batch_size = Some(val);
            }
        }
        if let Some(val) = parse_env_usize("MEMPALACE_EMBEDDINGGEMMA2_DIMENSION") {
            if matches!(val, 768 | 512 | 256 | 128) {
                self.embeddinggemma2_dimension = val;
            }
        }
        if let Some(val) = first_env(&["MEMPALACE_EMBEDDINGGEMMA2_MODALITIES"]) {
            let normalized = val.to_ascii_lowercase();
            if matches!(
                normalized.as_str(),
                "text" | "text+vision" | "text+audio" | "all"
            ) {
                self.embeddinggemma2_modalities = normalized;
            }
        }
        if let Some(val) = first_env(&["MEMPALACE_EMBEDDINGGEMMA2_REVISION"]) {
            let normalized = val.to_ascii_lowercase();
            if normalized.len() == 40 && normalized.chars().all(|c| c.is_ascii_hexdigit()) {
                self.embeddinggemma2_revision = normalized;
            }
        }
        if let Some(val) = first_env(&["MEMPALACE_LLM_ENDPOINT"]) {
            self.llm_endpoint = Some(val);
        }
        if let Some(val) = read_secret_env_or_file("MEMPALACE_LLM_KEY", "MEMPALACE_LLM_KEY_FILE") {
            self.llm_key = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_LLM_MODEL"]) {
            self.llm_model = Some(val);
        }
        if let Some(val) = parse_env_bool("MEMPALACE_ACCEPT_EXTERNAL_LLM") {
            self.accept_external_llm = val;
        }
        if let Some(val) = parse_env_bool("MEMPALACE_CONVO_SPELLCHECK") {
            self.convo_spellcheck = val;
        }
        if let Some(val) = parse_env_usize("MEMPALACE_TOPIC_TUNNEL_MIN_COUNT") {
            self.topic_tunnel_min_count = val.max(1);
        }
        if let Some(val) = parse_env_usize("MEMPALACE_KG_HALLWAY_MIN_COUNT") {
            self.hallway_min_count = val.max(1);
        }
        if let Some(val) = parse_env_usize("MEMPALACE_HALLWAY_AUTO_MAX_WING_DRAWERS") {
            self.hallway_auto_max_wing_drawers = val;
        }
        if let Some(val) = first_env(&["MEMPALACE_POST_MINE_INTEGRITY_CHECK"]) {
            let normalized = val.to_ascii_lowercase();
            if matches!(normalized.as_str(), "scoped" | "full") {
                self.post_mine_integrity_check = normalized;
            }
        }
        if let Some(val) = parse_env_f64("MEMPALACE_INTEGRITY_FULL_CHECK_INTERVAL_HOURS") {
            if val >= 0.0 {
                self.integrity_full_check_interval_hours = val;
            }
        }
        if let Some(val) = parse_env_f64("MEMPALACE_MIN_FREE_DISK_MB") {
            if val >= 0.0 {
                self.min_free_disk_mb = val;
            }
        }
        if let Some(val) = parse_env_f64("MEMPALACE_HNSW_MAX_LINK_RATIO") {
            if val >= 0.0 {
                self.hnsw_max_link_ratio = val;
            }
        }
        if let Some(val) = first_env(&["MEMPALACE_SEARCH_RERANKER"]) {
            self.search_reranker = Some(val);
        }
        if let Some(val) = first_env(&["MEMPALACE_LANG", "MEMPAL_LANG"]) {
            self.lang = Some(val);
        }
        if let Some(val) = parse_env_bool("MEMPALACE_HOOKS_DAEMON") {
            self.hooks_daemon = val;
        }
        if let Some(val) = first_env(&["MEMPALACE_HOOK_WRITE_ROUTING"]) {
            if let Ok(parsed) = val.parse() {
                self.hook_write_routing_policy = parsed;
            }
        }
        if let Some(val) = parse_env_bool("MEMPALACE_EAGER_WARMUP") {
            self.eager_warmup = val;
        }
        if let Some(val) = parse_env_bool("MEMPALACE_MCP_READ_ONLY") {
            self.mcp_read_only = val;
        }
        if let Some(val) = parse_env_f64("MEMPALACE_MCP_IDLE_HOURS") {
            if val >= 0.0 {
                self.mcp_idle_hours = val;
            }
        }
        if let Some(val) = parse_env_f64("MEMPALACE_MCP_WRITER_WAIT_SECONDS") {
            if val >= 0.0 {
                self.mcp_writer_wait_seconds = val;
            }
        }
        if let Some(val) = parse_env_f64("MEMPALACE_MCP_WRITE_STALL_WARN_SECS") {
            if val >= 0.0 {
                self.mcp_write_stall_warn_seconds = val;
            }
        }
        if let Some(val) = parse_env_f64("MEMPALACE_MCP_WRITE_STALL_EXIT_SECS") {
            if val >= 0.0 {
                self.mcp_write_stall_exit_seconds = val;
            }
        }
        if let Some(val) = parse_env_f64("MEMPALACE_STARTUP_INTEGRITY_MAX_MB") {
            if val >= 0.0 {
                self.startup_integrity_max_mb = val;
            }
        }
        if let Some(val) = first_env(&["MEMPALACE_MINE_PID_FILE"]) {
            self.mine_pid_file = Some(expand_tilde(&val));
        }
        if let Some(val) = first_env(&["MEMPALACE_LOG_FILE"]) {
            self.log_file = Some(expand_tilde(&val));
        }
        if let Some(val) = parse_env_f64("MEMPALACE_SLOW_CALL_WARN_SECS") {
            if val >= 0.0 {
                self.slow_call_warn_seconds = val;
            }
        }
        if let Some(val) = first_env(&["MEMPALACE_CLI_WRITE_ROUTING", "MEMPALACE_WRITE_ROUTING"]) {
            if let Ok(parsed) = std::str::FromStr::from_str(&val) {
                self.write_routing_policy = parsed;
            }
        }
        // Phase 4: allow overriding emotions file path via env var
        if let Ok(val) = std::env::var("MEMPALACE_EMOTIONS_PATH") {
            let path = PathBuf::from(expand_tilde(&val));
            if let Ok(canonical) = path.canonicalize() {
                if canonical.is_file() {
                    self.emotions_path = Some(canonical);
                }
            }
        }
    }

    /// Phase 4: load external emotion name→code mappings from `emotions.json`.
    /// Returns an empty map if the file is absent or malformed (graceful degradation).
    pub fn load_emotions_map(&self) -> HashMap<String, String> {
        // Prefer explicitly set path, then default location
        let path = self
            .emotions_path
            .clone()
            .unwrap_or_else(|| self.config_dir.join("emotions.json"));

        if !path.exists() {
            return HashMap::new();
        }

        match fs::read_to_string(&path) {
            Ok(content) => {
                serde_json::from_str::<HashMap<String, String>>(&content).unwrap_or_default()
            }
            Err(_) => HashMap::new(),
        }
    }

    pub fn init(&self) -> Result<PathBuf, std::io::Error> {
        fs::create_dir_all(&self.config_dir)?;
        let config_file = self.config_dir.join("config.json");
        if !config_file.exists() {
            let config_json = serde_json::to_string_pretty(self).unwrap();
            fs::write(&config_file, config_json)?;
        }
        Ok(config_file)
    }

    pub fn save_people_map(
        &self,
        people_map: &HashMap<String, String>,
    ) -> Result<PathBuf, std::io::Error> {
        fs::create_dir_all(&self.config_dir)?;
        let people_map_file = self.config_dir.join("people_map.json");
        fs::write(
            &people_map_file,
            serde_json::to_string_pretty(people_map).unwrap(),
        )?;
        Ok(people_map_file)
    }
}
