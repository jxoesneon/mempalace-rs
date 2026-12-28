use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_PALACE_PATH: &str = "~/.mempalace/palace";
pub const DEFAULT_COLLECTION_NAME: &str = "mempalace_drawers";
pub const DEFAULT_EMBEDDING_MODEL: &str = "minilm";
pub const DEFAULT_FASTEMBED_MODEL: &str = "AllMiniLML6V2";
pub const DEFAULT_EMBEDDING_DIMENSIONS: usize = 384;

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
        if let Some(val) = first_env(&["MEMPALACE_WRITE_ROUTING", "MEMPALACE_CLI_WRITE_ROUTING"]) {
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
