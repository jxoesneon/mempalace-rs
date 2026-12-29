//! Producer-based retention classification, ported from upstream
//! `mempalace.retention` v3.13.0. Preserved memories are user-authored or
//! conversational memory and must not be silently replaced by index rebuilds;
//! index memories are reproducible projections owned by their producer.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionClass {
    Preserved,
    Index,
}

pub const PRESERVED_PRODUCERS: &[&str] = &["convo", "sweep", "diary", "diary_write", "manual"];
pub const INDEX_PRODUCERS: &[&str] = &["project", "format"];

pub fn producer_class(ingest_mode: Option<&str>) -> RetentionClass {
    match ingest_mode.unwrap_or("manual") {
        mode if PRESERVED_PRODUCERS.contains(&mode) => RetentionClass::Preserved,
        mode if INDEX_PRODUCERS.contains(&mode) => RetentionClass::Index,
        _ => RetentionClass::Preserved,
    }
}

pub fn is_preserved(ingest_mode: Option<&str>) -> bool {
    producer_class(ingest_mode) == RetentionClass::Preserved
}
