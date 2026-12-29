//! Optional vector-backend implementations.

pub mod sqlite_exact;

#[cfg(feature = "qdrant")]
pub mod qdrant;

#[cfg(feature = "pgvector")]
pub mod pgvector;
