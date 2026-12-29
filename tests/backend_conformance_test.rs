//! Shared vector-backend conformance assertions.
//!
//! The usearch and sqlite_exact arms are fully local and deterministic. The
//! qdrant and pgvector arms compile only with their features and skip cleanly
//! unless their service environment is explicitly configured.

use mempalace_rs::backends::sqlite_exact::SqliteExactBackend;
use mempalace_rs::vector_backend::{build_usearch_index, VectorBackend, VectorBackendKind};

const DIMS: usize = 8;

fn vector(values: &[f32]) -> Vec<f32> {
    let mut out = vec![0.0; DIMS];
    out[..values.len()].copy_from_slice(values);
    out
}

fn keys(hits: &[mempalace_rs::vector_backend::VectorHit]) -> Vec<u64> {
    hits.iter().map(|hit| hit.key).collect()
}

/// Identical add/search/filter/delete assertions for every backend.
fn assert_vector_backend_conformance(backend: Box<dyn VectorBackend>, label: &str) {
    assert_eq!(backend.dimensions(), DIMS, "{label}: dimensions");
    assert!(backend.is_empty().unwrap(), "{label}: starts empty");

    let query = vector(&[1.0]);
    let rows = [
        (11_u64, vector(&[1.0])),
        (7_u64, vector(&[0.9, 0.1])),
        (23_u64, vector(&[0.0, 1.0])),
        (42_u64, vector(&[-1.0])),
    ];

    // Insertion order intentionally differs from key order.
    for (key, value) in [&rows[2], &rows[0], &rows[3], &rows[1]] {
        backend.add(*key, value).unwrap();
    }
    assert_eq!(backend.len().unwrap(), 4, "{label}: len after add");
    for (key, _) in &rows {
        assert!(backend.contains(*key).unwrap(), "{label}: contains {key}");
    }

    let hits = backend.search(&query, 4).unwrap();
    assert_eq!(
        keys(&hits),
        vec![11, 7, 23, 42],
        "{label}: unfiltered nearest-first ordering"
    );
    assert!(
        hits[0].distance <= 0.0001,
        "{label}: exact hit distance, got {}",
        hits[0].distance
    );
    assert!(
        hits.iter().all(|hit| (0.0..=2.0).contains(&hit.distance)),
        "{label}: cosine distances are in range"
    );

    let limited = backend.search(&query, 2).unwrap();
    assert_eq!(keys(&limited), vec![11, 7], "{label}: limit is honored");
    assert!(
        backend.search(&query, 0).unwrap().is_empty(),
        "{label}: zero limit is empty"
    );

    let filtered = backend.filtered_search(&query, 4, &[3, 42, 23]).unwrap();
    assert_eq!(
        keys(&filtered),
        vec![23, 42],
        "{label}: filtered search restricts and orders candidates"
    );
    assert!(
        backend
            .filtered_search(&query, 4, &[999])
            .unwrap()
            .is_empty(),
        "{label}: unknown filtered key is empty"
    );
    assert!(
        backend.filtered_search(&query, 4, &[]).unwrap().is_empty(),
        "{label}: empty filter is empty"
    );

    backend.delete(7).unwrap();
    assert!(!backend.contains(7).unwrap(), "{label}: delete removes key");
    assert_eq!(backend.len().unwrap(), 3, "{label}: len after delete");
    let after_delete = backend.search(&query, 4).unwrap();
    assert_eq!(
        keys(&after_delete),
        vec![11, 23, 42],
        "{label}: deleted key is absent from search"
    );

    // Deletion is idempotent across the contract.
    backend.delete(7).unwrap();
    assert_eq!(
        backend.len().unwrap(),
        3,
        "{label}: repeated delete is a no-op"
    );

    assert!(
        backend.add(100, &[1.0, 0.0]).is_err(),
        "{label}: short vector is rejected"
    );
    assert!(
        backend.search(&[f32::NAN; DIMS], 1).is_err(),
        "{label}: non-finite query is rejected"
    );
}

#[test]
fn usearch_backend_conformance() {
    let backend = Box::new(build_usearch_index(DIMS).unwrap());
    assert_vector_backend_conformance(backend, "usearch");
}

#[test]
fn sqlite_exact_backend_conformance() {
    let backend = Box::new(SqliteExactBackend::in_memory(DIMS).unwrap());
    assert_vector_backend_conformance(backend, "sqlite_exact");
}

#[cfg(feature = "qdrant")]
#[test]
fn qdrant_backend_conformance_or_skip() {
    let Some(backend) = mempalace_rs::backends::qdrant::QdrantBackend::from_env(DIMS).unwrap()
    else {
        eprintln!("skipping qdrant conformance: MEMPALACE_QDRANT_URL is not set");
        return;
    };
    assert_vector_backend_conformance(Box::new(backend), "qdrant");
}

#[cfg(feature = "pgvector")]
#[test]
fn pgvector_backend_conformance_or_skip() {
    let Some(backend) = mempalace_rs::backends::pgvector::PgVectorBackend::from_env(DIMS).unwrap()
    else {
        eprintln!(
            "skipping pgvector conformance: MEMPALACE_PGVECTOR_DSN/MEMPALACE_PGVECTOR_LIVE_URL is not set"
        );
        return;
    };
    assert_vector_backend_conformance(Box::new(backend), "pgvector");
}

#[test]
fn config_file_and_env_select_vector_backend() {
    let vector_key = "MEMPALACE_VECTOR_BACKEND";
    let legacy_key = "MEMPALACE_BACKEND";
    let old_vector = std::env::var(vector_key).ok();
    let old_legacy = std::env::var(legacy_key).ok();
    std::env::remove_var(vector_key);
    std::env::remove_var(legacy_key);

    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.json"),
        r#"{"vector_backend":"sqlite_exact"}"#,
    )
    .unwrap();
    let config = mempalace_rs::config::MempalaceConfig::new(Some(temp.path().to_path_buf()));
    assert_eq!(
        config.vector_backend_kind().unwrap(),
        VectorBackendKind::SqliteExact
    );

    std::env::set_var(vector_key, "qdrant");
    let config = mempalace_rs::config::MempalaceConfig::new(Some(temp.path().to_path_buf()));
    assert_eq!(
        config.vector_backend_kind().unwrap(),
        VectorBackendKind::Qdrant
    );

    match old_vector {
        Some(value) => std::env::set_var(vector_key, value),
        None => std::env::remove_var(vector_key),
    }
    match old_legacy {
        Some(value) => std::env::set_var(legacy_key, value),
        None => std::env::remove_var(legacy_key),
    }
}

#[test]
fn backend_kind_names_and_aliases() {
    assert_eq!(
        "usearch".parse::<VectorBackendKind>().unwrap(),
        VectorBackendKind::Usearch
    );
    assert_eq!(
        "sqlite-exact".parse::<VectorBackendKind>().unwrap(),
        VectorBackendKind::SqliteExact
    );
    assert_eq!(
        "qdrant".parse::<VectorBackendKind>().unwrap(),
        VectorBackendKind::Qdrant
    );
    assert_eq!(
        "pgvector".parse::<VectorBackendKind>().unwrap(),
        VectorBackendKind::Pgvector
    );
    assert!("not-a-backend".parse::<VectorBackendKind>().is_err());
}
