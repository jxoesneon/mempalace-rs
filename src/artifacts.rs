//! Exact coordination artifact validation and hashing (RFC 003/RFC 004).
//!
//! Schema semantics ported from upstream `mempalace/logstream.py` at
//! MemPalace/mempalace develop v3.13.0.

use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const DEFAULT_MAX_ARTIFACT_BYTES: usize = 4 * 1024 * 1024;
pub const ARTIFACT_KINDS: [&str; 5] = ["patch", "file", "log", "json", "note"];

pub fn validate_kind(kind: &str) -> Result<()> {
    if ARTIFACT_KINDS.contains(&kind) {
        Ok(())
    } else {
        Err(anyhow!(
            "kind={kind:?} is not one of: file, json, log, note, patch"
        ))
    }
}

pub fn validate_content(content: &str, max_bytes: usize) -> Result<()> {
    if content.is_empty() {
        return Err(anyhow!("content must be a non-empty string"));
    }
    if content.contains('\0') {
        return Err(anyhow!("content contains null bytes"));
    }
    let size = content.as_bytes().len();
    if size > max_bytes {
        return Err(anyhow!(
            "content is {size} bytes; maximum is {max_bytes} bytes"
        ));
    }
    Ok(())
}

pub fn sha256_hex(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}

pub fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .as_bytes()
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// Advisory checks for patch artifacts. Content is never mutated: verbatim
/// storage is the contract, and warnings merely tell the producer when a
/// diff is unlikely to apply cleanly.
pub fn patch_content_warnings(kind: &str, content: &str) -> Vec<String> {
    if kind != "patch" {
        return Vec::new();
    }
    let mut warnings = Vec::new();
    if !content.ends_with('\n') {
        warnings.push(
            "patch content does not end with a trailing newline; git apply will reject the final hunk as corrupt — store the diff byte-exactly including its trailing newline".to_string(),
        );
    }
    if content.contains('\r') {
        warnings.push(
            "patch content contains carriage returns (CRLF line endings); git apply often rejects CRLF diffs — generate the diff with LF endings".to_string(),
        );
    }
    warnings
}

pub fn artifact_record(
    id: &str,
    kind: &str,
    digest: &str,
    size_bytes: usize,
    created_by: &str,
    created_at: &str,
    origin_replica: &str,
    warnings: Vec<String>,
) -> Value {
    let mut record = Map::new();
    record.insert("id".into(), json!(id));
    record.insert("kind".into(), json!(kind));
    record.insert("sha256".into(), json!(digest));
    record.insert("size_bytes".into(), json!(size_bytes));
    record.insert("created_by".into(), json!(created_by));
    record.insert("created_at".into(), json!(created_at));
    record.insert("origin_replica".into(), json!(origin_replica));
    if !warnings.is_empty() {
        record.insert("warnings".into(), json!(warnings));
    }
    Value::Object(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_exact_content_rules() {
        assert!(validate_content("x", 4).is_ok());
        assert!(validate_content("", 4).is_err());
        assert!(validate_content("ab\0", 4).is_err());
        assert!(validate_content("abcde", 4).is_err());
    }

    #[test]
    fn sha_is_lowercase_hex() {
        let digest = sha256_hex("abc");
        assert!(valid_sha256_hex(&digest));
        assert!(!valid_sha256_hex(&digest.to_uppercase()));
    }
}
