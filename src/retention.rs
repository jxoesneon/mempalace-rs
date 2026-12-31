//! Producer-based retention classification, ported from upstream
//! `mempalace.retention` v3.13.0. Preserved memories are user-authored or
//! conversational memory and must not be silently replaced by index rebuilds;
//! index memories are reproducible projections owned by their producer.

use serde_json::{Map, Value};

pub const REWRITTEN_KEY: &str = "rewritten_at";
pub const PRESERVE: &str = "preserve";
pub const INDEX_CURRENT: &str = "index_current";

pub const PRESERVED_PRODUCERS: &[&str] = &["convo", "sweep", "diary", "diary_write", "manual"];
pub const INDEX_PRODUCERS: &[&str] = &["project", "format"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionClass {
    Preserved,
    Index,
    Unknown,
}

/// Compatibility classifier for callers that already know the producer mode.
pub fn producer_class(ingest_mode: Option<&str>) -> RetentionClass {
    match ingest_mode.unwrap_or("manual") {
        "convo" | "convos" | "sweep" | "diary" | "diary_write" | "manual" => {
            RetentionClass::Preserved
        }
        "project" | "projects" | "format" | "extract" => RetentionClass::Index,
        _ => RetentionClass::Unknown,
    }
}

/// Name the producer that filed a drawer, from the metadata producers write.
///
/// This follows upstream v3.13.0. The Rust project miner historically stamped
/// `ingest_mode="projects"`, so that spelling is accepted as a project row in
/// addition to upstream's provenance keys.
pub fn drawer_producer(meta: Option<&Map<String, Value>>) -> Option<&'static str> {
    let meta = meta?;
    match meta.get("ingest_mode").and_then(Value::as_str) {
        Some("convos") => return Some("convo"),
        Some("registry") => return Some("convo_registry"),
        Some("sweep") => return Some("sweep"),
        Some("extract") => return Some("format"),
        Some("projects") | Some("project") => return Some("project"),
        Some(_) => return Some("other"),
        None => {}
    }
    if meta.get("source_session").and_then(Value::as_str) == Some("daily_diary") {
        return Some("diary");
    }
    if meta.get("type").and_then(Value::as_str) == Some("diary_entry") {
        return Some("diary_write");
    }
    if meta.get("adapter_name").is_some() {
        return Some("adapter");
    }
    if meta.get("normalize_version").is_some() || meta.get("chunk_total").is_some() {
        return Some("project");
    }
    if meta.get("id_recipe").is_some() {
        return Some("manual");
    }
    if meta.get("source_mtime").is_some() {
        return Some("project");
    }
    None
}

/// Upstream retention class: `preserve`, `index_current`, or unknown.
pub fn retention_class(meta: Option<&Map<String, Value>>) -> Option<&'static str> {
    let producer = drawer_producer(meta)?;
    if PRESERVED_PRODUCERS.contains(&producer) {
        Some(PRESERVE)
    } else if INDEX_PRODUCERS.contains(&producer) {
        Some(INDEX_CURRENT)
    } else {
        None
    }
}

pub fn retention_class_enum(meta: Option<&Map<String, Value>>) -> RetentionClass {
    match retention_class(meta) {
        Some(PRESERVE) => RetentionClass::Preserved,
        Some(INDEX_CURRENT) => RetentionClass::Index,
        _ => RetentionClass::Unknown,
    }
}

/// Whether a metadata object belongs to memory the palace must keep.
pub fn is_preserved_metadata(meta: Option<&Map<String, Value>>) -> bool {
    retention_class(meta) == Some(PRESERVE)
}

/// Parse stored metadata JSON and return its retention class, or `unknown`.
pub fn retention_class_metadata_json(metadata_json: Option<&str>) -> &'static str {
    let Some(raw) = metadata_json else {
        return "unknown";
    };
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return "unknown";
    };
    retention_class(value.as_object()).unwrap_or("unknown")
}

/// Parse a stored `metadata_json` column and apply preserved-retention semantics.
pub fn is_preserved_metadata_json(metadata_json: Option<&str>) -> bool {
    let Some(raw) = metadata_json else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    is_preserved_metadata(value.as_object())
}

/// Whether `owner`'s re-file may replace or remove this drawer.
pub fn owns(owner: &str, meta: Option<&Map<String, Value>>) -> bool {
    let Some(producer) = drawer_producer(meta) else {
        return false;
    };
    match owner {
        "project" => producer == "project",
        "format" => producer == "format",
        "convo" => matches!(producer, "convo" | "convo_registry"),
        "diary" => producer == "diary",
        _ => false,
    }
}

/// Whether some miner's re-file may replace or remove this drawer.
pub fn is_mined(meta: Option<&Map<String, Value>>) -> bool {
    ["project", "format", "convo", "diary"]
        .iter()
        .any(|owner| owns(owner, meta))
}

/// Compatibility wrapper for the initial Rust port's ingest-mode-only API.
pub fn is_preserved(ingest_mode: Option<&str>) -> bool {
    producer_class(ingest_mode) == RetentionClass::Preserved
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn classifies_upstream_producers() {
        let convo = meta(json!({"ingest_mode":"convos"}));
        assert_eq!(drawer_producer(Some(&convo)), Some("convo"));
        assert_eq!(retention_class(Some(&convo)), Some(PRESERVE));

        let format = meta(json!({"ingest_mode":"extract"}));
        assert_eq!(drawer_producer(Some(&format)), Some("format"));
        assert_eq!(retention_class(Some(&format)), Some(INDEX_CURRENT));

        let manual = meta(json!({"id_recipe":"v3"}));
        assert_eq!(drawer_producer(Some(&manual)), Some("manual"));
        assert!(is_preserved_metadata(Some(&manual)));

        let project = meta(json!({"source_mtime": 12.0}));
        assert_eq!(drawer_producer(Some(&project)), Some("project"));
        assert_eq!(retention_class(Some(&project)), Some(INDEX_CURRENT));

        let unknown = meta(json!({"added_by":"miner"}));
        assert_eq!(drawer_producer(Some(&unknown)), None);
        assert_eq!(retention_class(Some(&unknown)), None);
    }

    #[test]
    fn ownership_is_producer_scoped() {
        let convo = meta(json!({"ingest_mode":"convos"}));
        assert!(owns("convo", Some(&convo)));
        assert!(!owns("project", Some(&convo)));
        assert!(is_mined(Some(&convo)));

        let project = meta(json!({"ingest_mode":"projects"}));
        assert!(owns("project", Some(&project)));
        assert!(!owns("convo", Some(&project)));
    }

    #[test]
    fn parses_preserved_metadata_json() {
        assert!(is_preserved_metadata_json(Some(
            r#"{"ingest_mode":"convos"}"#
        )));
        assert!(!is_preserved_metadata_json(Some(
            r#"{"ingest_mode":"extract"}"#
        )));
        assert!(!is_preserved_metadata_json(Some("not json")));
        assert!(!is_preserved_metadata_json(None));
    }
}
