//! # MemPalace-rs
//!
//! A high-performance, local, offline-first AI memory system built in Rust.
//! It enables users to give their AI "memory" by mining local projects and
//! conversations into a structured palace and knowledge graph.

#![recursion_limit = "1024"]

extern crate self as mempalace_rs;

pub mod artifacts;
pub mod backends;
pub mod backups;
pub mod benchmark;
pub mod benchmarks;
pub mod closet_llm;
pub mod collision_scan;
pub mod compress;
pub mod config;
pub mod convo_miner;
pub mod convo_scanner;
pub mod corpus_origin;
pub mod daemon;
mod daemon_queue;
pub mod dedup;
pub mod dialect;
pub mod diary;
pub mod diary_ingest;
pub mod dynamics;
pub mod embedder;
pub mod embedder_factory;
pub mod embedder_openai;
pub mod embedding;
pub mod entity_detector;
pub mod entity_registry;
pub mod events;
pub mod exporter;
pub mod extractor;
pub mod fact_checker;
pub mod format_miner;
pub mod general_extractor;
pub mod hallways;
pub mod hlc;
pub mod hook_automation;
pub mod hooks_cli;
pub mod i18n;
pub mod instructions_cli;
pub mod knowledge_graph;
pub mod layers;
pub mod llm_client;
pub mod llm_refine;
pub mod maintenance;
pub mod mcp_server;
pub mod media;
pub mod media_ingest;
pub mod media_search;
pub mod mesh_sync;
pub mod migrate;
pub mod miner;
pub mod models;
pub mod normalize;
pub mod onboarding;
pub mod palace_audit;
pub mod palace_graph;
pub mod project_config;
pub mod project_scanner;
pub mod query_sanitizer;
pub mod retention;
pub mod revisions;
pub mod room_detector_local;
pub mod rules_cli;
pub mod searcher;
mod secret_file;
pub mod serve;
pub mod service;
pub mod shared;
pub mod sources;
pub mod spellcheck;
mod tool_capabilities;
pub mod tunnels;
pub use spellcheck::{should_skip, SpellChecker};
pub mod split_mega_files;
pub mod storage;
pub mod sweeper;
pub mod sync;
pub mod update_cli;
pub mod vector_backend;
pub mod vector_storage;
mod webui;
pub use vector_backend::{VectorBackend, VectorBackendKind, VectorHit};
pub use vector_storage::{MemoryRecord, TemporalRange, VectorStorage};
pub mod wal;
pub mod write_routing;
