use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_PALACE_PATH: &str = "~/.mempalace/palace";
pub const DEFAULT_COLLECTION_NAME: &str = "mempalace_drawers";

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
    pub topic_wings: Vec<String>,
    pub hall_keywords: HashMap<String, Vec<String>>,
    pub people_map: HashMap<String, String>,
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

fn default_write_routing_policy() -> crate::write_routing::WriteRoutingPolicy {
    crate::write_routing::WriteRoutingPolicy::Direct
}

fn default_chunk_size() -> usize {
    800
}

fn default_chunk_overlap() -> usize {
    100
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

/// Returns the default MemPalace configuration directory.
///
/// Precedence:
/// 1. `MEMPALACE_CONFIG_DIR` (if set and non-empty, with `~` expansion)
/// 2. `$XDG_CONFIG_HOME/mempalace` (if `XDG_CONFIG_HOME` is set and non-empty,
///    used when it already exists or when legacy `~/.mempalace` does not exist)
/// 3. `~/.mempalace` (legacy default)
pub fn default_config_dir() -> PathBuf {
    let home = home_dir();
    let legacy_dir = PathBuf::from(&home).join(".mempalace");

    if let Ok(val) = std::env::var("MEMPALACE_CONFIG_DIR") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(expand_tilde(trimmed));
        }
    }

    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            let xdg_dir = PathBuf::from(expand_tilde(trimmed)).join("mempalace");
            if xdg_dir.exists() || !legacy_dir.exists() {
                return xdg_dir;
            }
        }
    }

    legacy_dir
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
        let config_dir = default_config_dir();
        let palace_path = default_palace_path_for(&config_dir, &home);

        let mut config = Self {
            config_dir,
            palace_path,
            collection_name: DEFAULT_COLLECTION_NAME.to_string(),
            topic_wings: default_topic_wings(),
            hall_keywords: default_hall_keywords(),
            people_map: HashMap::new(),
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

impl MempalaceConfig {
    pub fn new(config_dir: Option<PathBuf>) -> Self {
        let home = home_dir();
        let dir = config_dir.unwrap_or_else(default_config_dir);
        let palace_path = default_palace_path_for(&dir, &home);

        let mut config = Self {
            config_dir: dir,
            palace_path,
            collection_name: DEFAULT_COLLECTION_NAME.to_string(),
            topic_wings: default_topic_wings(),
            hall_keywords: default_hall_keywords(),
            people_map: HashMap::new(),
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
        if let Ok(val) =
            std::env::var("MEMPALACE_PALACE_PATH").or_else(|_| std::env::var("MEMPAL_PALACE_PATH"))
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let expanded = expand_tilde(trimmed);
                let path = PathBuf::from(&expanded);
                if let Ok(canonical) = path.canonicalize() {
                    if canonical.is_dir() || canonical.is_file() {
                        self.palace_path = canonical.to_string_lossy().into_owned();
                    }
                } else {
                    // Preserve nonexistent palace paths (new dir or new .db file) so
                    // explicit env overrides never silently fall back to ~/.mempalace.
                    self.palace_path = expanded;
                }
            }
        }
        // Phase 4: allow overriding emotions file path via env var
        if let Ok(val) = std::env::var("MEMPALACE_EMOTIONS_PATH") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let path = PathBuf::from(expand_tilde(trimmed));
                if let Ok(canonical) = path.canonicalize() {
                    if canonical.is_file() {
                        self.emotions_path = Some(canonical);
                    }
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
