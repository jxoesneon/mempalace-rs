use anyhow::{anyhow, Context, Result};
use clap::{ArgGroup, Parser, Subcommand};
use mempalace_rs::backups;
use mempalace_rs::benchmarks::babilong::Babilong;
use mempalace_rs::benchmarks::beam::BeamBenchmark;
use mempalace_rs::benchmarks::judge::MockJudge;
use mempalace_rs::benchmarks::ruler::Ruler;
use mempalace_rs::benchmarks::struct_mem::StructMemEval;
use mempalace_rs::benchmarks::Benchmark;
use mempalace_rs::config::MempalaceConfig;
use mempalace_rs::entity_registry::EntityRegistry;
use mempalace_rs::exporter::{self, ExportFormat};
use mempalace_rs::hallways;
use mempalace_rs::i18n::{self, Locale};
use mempalace_rs::instructions_cli::{self, Instruction, InstructionsCli};
use mempalace_rs::models::{DetectedEntity, EntityType, Wing};
use mempalace_rs::project_scanner;
use mempalace_rs::room_detector_local;
use mempalace_rs::searcher::Searcher;
use mempalace_rs::searcher::{SearchOptions, SearchStrategy};
use mempalace_rs::storage::Storage;
use mempalace_rs::sync::{self, OrphanSyncOptions, SyncMode, SyncOptions};
use mempalace_rs::vector_storage::VectorStorage;
use rusqlite::{Connection, OpenFlags};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::str::FromStr;

const VECTOR_DIMS: usize = 384;

fn default_backup_dir(config: &MempalaceConfig) -> PathBuf {
    config.config_dir.join("backups")
}

fn normalize_wing_name(name: &str) -> String {
    let mut slug = String::new();
    let mut in_invalid_run = false;
    for c in name.to_lowercase().chars() {
        let c = if c == ' ' || c == '-' { '_' } else { c };
        if c.is_alphanumeric() || matches!(c, '_' | '.' | '\'') {
            slug.push(c);
            in_invalid_run = false;
        } else if !in_invalid_run {
            slug.push('_');
            in_invalid_run = true;
        }
    }
    while slug.contains("..") {
        slug = slug.replace("..", ".");
    }
    slug.chars()
        .take(120)
        .collect::<String>()
        .trim_matches(|c| c == '_' || c == '.' || c == '\'')
        .to_string()
}

fn fallback_project_wing(dir: &str) -> String {
    let path = Path::new(dir);
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    canonical
        .file_name()
        .and_then(|name| name.to_str())
        .map(normalize_wing_name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "general".to_string())
}

#[derive(Parser)]
#[command(
    name = "mempalace",
    version = env!("CARGO_PKG_VERSION"),
    about = "MemPalace — High-performance, offline-first AI memory system. No API key required."
)]
struct Cli {
    #[arg(
        short,
        long,
        help = "Path to the palace storage (SQLite .db file or directory containing palace.db)"
    )]
    palace: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = "Detect rooms and entities from your folder structure")]
    Init {
        dir: String,
        #[arg(
            short,
            long,
            help = "Auto-accept detected rooms and entities (non-interactive)"
        )]
        yes: bool,
        #[arg(long, help = "Run project mining automatically after init completes")]
        auto_mine: bool,
        #[arg(
            long,
            help = "Comma-separated language code(s) for CLI locale (e.g. en, es, fr, de, pt-BR, zh-CN, ja, ru, be)"
        )]
        lang: Option<String>,
        #[arg(
            long,
            help = "Explicitly disable LLM-assisted refinement (offline/local only)"
        )]
        no_llm: bool,
    },
    #[command(about = "Mine files into the palace")]
    Mine {
        dir: String,
        #[arg(short, long, help = "Ingest mode: projects (alias: project) or convos")]
        mode: Option<String>,
        #[arg(short, long, help = "Wing to tag with")]
        wing: Option<String>,
        #[arg(long, help = "Disable gitignore filtering")]
        no_gitignore: bool,
        #[arg(
            long,
            help = "Include gitignored and hidden files (and skip default dir exclusions)"
        )]
        include_ignored: bool,
        #[arg(short, long, help = "Override the author metadata")]
        agent: Option<String>,
        #[arg(short, long, help = "Stop mining after N files")]
        limit: Option<usize>,
        #[arg(long, help = "Log to stdout instead of writing to storage")]
        dry_run: bool,
    },
    #[command(about = "Find anything, exact words")]
    Search {
        query: String,
        #[arg(short, long, help = "Filter by wing")]
        wing: Option<String>,
        #[arg(short, long, help = "Filter by room")]
        room: Option<String>,
        #[arg(short = 'n', long, help = "Number of results", default_value_t = 5)]
        results: usize,
        #[arg(
            long,
            help = "Candidate strategy: vector, lexical, or union",
            default_value = "vector"
        )]
        strategy: String,
        #[arg(
            long,
            help = "Only include memories filed on or after this ISO date/datetime"
        )]
        since: Option<String>,
        #[arg(
            long,
            help = "Only include memories filed before this ISO date/datetime"
        )]
        before: Option<String>,
        #[arg(long, help = "Filter by exact stored source-file path")]
        source_file: Option<String>,
        #[arg(
            long,
            help = "Maximum cosine distance (lower is stricter; <= 0 disables)"
        )]
        max_distance: Option<f32>,
    },
    #[command(about = "Rebuild the vector index from SQLite metadata")]
    Repair {
        #[arg(long, help = "Repair mode: rebuild-index (default) or legacy")]
        mode: Option<String>,
        #[arg(
            long,
            help = "Create a zip backup before repairing (default: on)",
            conflicts_with = "no_backup"
        )]
        backup: bool,
        #[arg(long, help = "Skip creating a backup before repairing")]
        no_backup: bool,
        #[arg(long, help = "Directory for pre-repair backups")]
        backup_dir: Option<PathBuf>,
        #[arg(long, help = "Preview repair actions without modifying the palace")]
        dry_run: bool,
    },
    #[command(
        name = "repair-status",
        about = "Compare SQLite drawer counts against the HNSW index (read-only)"
    )]
    RepairStatus {
        #[arg(long, help = "Emit status report as JSON")]
        json: bool,
    },
    #[command(
        name = "integrity-check",
        about = "Run read-only SQLite PRAGMA quick_check on palace databases"
    )]
    IntegrityCheck {
        #[arg(long, help = "Force a fresh check (always executed in this engine)")]
        force: bool,
        #[arg(long, help = "Emit integrity report as JSON")]
        json: bool,
    },
    #[command(
        disable_help_subcommand = true,
        about = "Manage and output system instruction prompts"
    )]
    Instructions {
        #[command(subcommand)]
        action: Option<InstructionsCommands>,
    },
    #[command(about = "Output the canonical shared-brain agent rules block for a system prompt")]
    Rules {
        #[arg(
            long,
            help = "Stable machine label (lowercase), e.g. windows, mac, blade"
        )]
        host: String,
        #[arg(
            long,
            help = "Runtime family (lowercase), e.g. claude, codex, grok, antigravity"
        )]
        harness: String,
        #[arg(long, help = "Example workspace/repo name (lowercase)")]
        project: String,
        #[arg(
            long,
            default_value = "full",
            value_parser = ["full", "light"],
            help = "Tool names in the block: full or light"
        )]
        mcp: String,
        #[arg(
            long,
            default_value = "inline",
            value_parser = ["inline", "skill"],
            help = "Where the logstream rules live: inline or skill"
        )]
        coordination: String,
    },
    #[command(about = "Opt-in release checks and upgrade planning")]
    Update {
        #[command(subcommand)]
        update_command: UpdateCommands,
    },
    #[command(about = "Compress drawers using AAAK Dialect (~30x reduction)")]
    Compress {
        #[arg(short, long)]
        wing: Option<String>,
    },
    #[command(
        alias = "wake-up",
        about = "Show L0 + L1 wake-up context (~600-900 tokens)"
    )]
    Wakeup {
        #[arg(short, long)]
        wing: Option<String>,
    },
    #[command(about = "Split concatenated transcript mega-files into per-session files")]
    Split { dir: String },
    #[command(about = "Show what has been filed")]
    Status,
    #[command(about = "Export palace memories as Markdown tree, JSON, or CSV")]
    Export {
        output: String,
        #[arg(
            short,
            long,
            default_value = "markdown",
            help = "Export format: markdown (default), json, or csv"
        )]
        format: String,
        #[arg(short, long, help = "Filter by wing")]
        wing: Option<String>,
        #[arg(short, long, help = "Filter by room")]
        room: Option<String>,
    },
    #[command(about = "Create, list, restore, or prune palace zip backups")]
    Backup {
        #[command(subcommand)]
        action: BackupCommands,
    },
    #[command(about = "Prune drawers for missing/gitignored files, or merge two palaces")]
    Sync {
        #[arg(help = "Optional project root to scope orphan checking")]
        dir: Option<String>,
        #[arg(short, long, help = "Limit orphan sync to one wing")]
        wing: Option<String>,
        #[arg(long, help = "Additional project root (repeatable)")]
        root: Vec<PathBuf>,
        #[arg(long, help = "Preview only (default)", conflicts_with = "apply")]
        dry_run: bool,
        #[arg(
            long,
            help = "Apply deletions or merges (overrides --dry-run; orphan mode requires --wing or a root)"
        )]
        apply: bool,
        #[arg(long, help = "Emit sync report as JSON")]
        json: bool,
        #[arg(long, help = "Source palace directory for two-palace merge mode")]
        merge_from: Option<PathBuf>,
        #[arg(
            long,
            help = "Destination palace directory for merge mode (defaults to palace_dir)"
        )]
        dest: Option<PathBuf>,
        #[arg(long, help = "One-way merge (source -> dest) in merge mode")]
        one_way: bool,
        #[arg(
            long,
            default_value = "combined",
            help = "Merge comparison mode: content, source, or combined"
        )]
        mode: String,
    },
    #[command(about = "List, compute, or delete within-wing entity hallways")]
    Hallways {
        #[command(subcommand)]
        action: Option<HallwaysCommands>,
    },
    #[command(about = "Propose or prune cross-wing tunnels")]
    Tunnels {
        #[command(subcommand)]
        action: TunnelsCommands,
    },
    #[command(about = "Wing maintenance")]
    Wings {
        #[command(subcommand)]
        action: WingsCommands,
    },
    #[command(about = "Knowledge graph maintenance")]
    Kg {
        #[command(subcommand)]
        action: KgCommands,
    },
    #[command(about = "Propose or apply a closed room set for a wing")]
    Rooms {
        #[command(subcommand)]
        action: RoomsCommands,
    },
    #[command(about = "Score how well organized the palace is")]
    Audit {
        #[arg(long, help = "Emit the full report as JSON")]
        json: bool,
        #[arg(long, help = "Suppress per-step progress lines")]
        quiet: bool,
        #[arg(long, help = "Exit 2 when the overall score is below SCORE")]
        fail_under: Option<u8>,
    },
    #[command(about = "Semantic deduplication. Merges similar memories.")]
    Prune {
        #[arg(short, long, default_value_t = 0.85)]
        threshold: f32,
        #[arg(short, long)]
        dry_run: bool,
        #[arg(short, long)]
        wing: Option<String>,
    },
    #[command(
        name = "write-routing",
        about = "Resolve and test write routing policy"
    )]
    WriteRouting {
        #[arg(short, long, help = "Policy override: direct, prefer, require")]
        policy: Option<String>,
        #[arg(long, help = "Simulate daemon availability")]
        daemon_available: bool,
        #[arg(long, help = "Simulate whether daemon can auto-start")]
        daemon_can_start: bool,
    },
    #[command(name = "mcp-server", about = "Run the MCP server over stdio")]
    McpServer,
    #[command(about = "Manage the authenticated localhost daemon job queue")]
    Daemon {
        #[command(subcommand)]
        daemon_command: DaemonCommands,
    },
    #[command(about = "Run the remote HTTP/TLS MCP server")]
    Serve {
        #[arg(long, default_value = "127.0.0.1", help = "Bind host")]
        host: String,
        #[arg(
            long,
            default_value_t = 8765,
            help = "Bind port (0 selects an ephemeral port)"
        )]
        port: u16,
        #[arg(
            long,
            help = "Bearer token (prefer MEMPALACE_MCP_HTTP_TOKEN or the generated token file)"
        )]
        token: Option<String>,
        #[arg(long, help = "Reject mutating MCP tools with a read-only refusal")]
        read_only: bool,
        #[arg(long, help = "TLS certificate PEM path")]
        tls_cert: Option<PathBuf>,
        #[arg(long, help = "TLS private key PEM path")]
        tls_key: Option<PathBuf>,
        #[arg(
            long,
            help = "Generate/reuse a development self-signed TLS certificate"
        )]
        tls_self_signed: bool,
    },
    #[command(about = "Manage and execute harness hooks")]
    Hook {
        #[command(subcommand)]
        hook_command: HookCommands,
    },

    #[command(about = "Run evaluations and benchmarks")]
    Benchmark {
        #[command(subcommand)]
        bench_type: BenchCommands,
    },
}

#[derive(Subcommand)]
enum UpdateCommands {
    #[command(
        about = "Configure periodic checks",
        group = ArgGroup::new("consent").required(true).args(["enable", "disable"]).multiple(false)
    )]
    Configure {
        #[arg(long, help = "Enable periodic release checks")]
        enable: bool,
        #[arg(long, help = "Disable periodic release checks")]
        disable: bool,
        #[arg(long, default_value_t = 7, help = "Days between release checks")]
        interval_days: i64,
        #[arg(long, value_parser = ["uv-tool", "pipx", "pip"], help = "Installer used for upgrade plans")]
        installer: Option<String>,
    },
    #[command(about = "Explicitly check the latest stable release")]
    Check,
    #[command(about = "Show the exact upgrade plan without applying it")]
    Plan {
        #[arg(long, value_parser = ["uv-tool", "pipx", "pip"], help = "Installer used for upgrade plans")]
        installer: Option<String>,
    },
}

#[derive(Subcommand)]
enum InstructionsCommands {
    #[command(about = "Output init instructions")]
    Init,
    #[command(about = "Output search instructions, or search templates if a query is given")]
    Search { query: Option<String> },
    #[command(about = "Output mine instructions")]
    Mine,
    #[command(about = "Output help instructions")]
    Help,
    #[command(about = "Output status instructions")]
    Status,
    #[command(about = "Output audit instructions")]
    Audit,
    #[command(about = "List saved and built-in instructions")]
    List,
    #[command(about = "Save or update a named instruction template")]
    Save {
        name: String,
        #[arg(long, conflicts_with = "file", help = "Inline instruction text")]
        content: Option<String>,
        #[arg(long, help = "Read instruction text from a file")]
        file: Option<PathBuf>,
        #[arg(long, help = "Optional description")]
        description: Option<String>,
        #[arg(long, value_delimiter = ',', help = "Comma-separated tags")]
        tags: Option<Vec<String>>,
    },
    #[command(
        alias = "render",
        alias = "show",
        about = "Render a saved instruction template (or built-in instruction) by name"
    )]
    Use { name: String },
    #[command(about = "Delete a saved instruction template")]
    Delete { name: String },
}

#[derive(Subcommand)]
enum BackupCommands {
    #[command(about = "Create a timestamped zip backup of the palace directory")]
    Create {
        #[arg(long, help = "Directory to write the backup archive into")]
        output_dir: Option<PathBuf>,
        #[arg(
            long,
            default_value_t = backups::DEFAULT_MAX_BACKUPS,
            help = "Maximum backups to keep (0 disables pruning)"
        )]
        max_backups: usize,
    },
    #[command(about = "List existing backup archives")]
    List {
        #[arg(long, help = "Directory containing backup archives")]
        backup_dir: Option<PathBuf>,
    },
    #[command(about = "Restore a palace directory from a backup zip archive")]
    Restore {
        backup_path: PathBuf,
        #[arg(long, help = "Target palace directory (defaults to config_dir)")]
        target: Option<PathBuf>,
        #[arg(long, help = "Allow restoring into a non-empty directory")]
        force: bool,
    },
    #[command(about = "Delete oldest backup archives beyond the retention limit")]
    Prune {
        #[arg(long, help = "Directory containing backup archives")]
        backup_dir: Option<PathBuf>,
        #[arg(
            long,
            default_value_t = backups::DEFAULT_MAX_BACKUPS,
            help = "Maximum backups to retain"
        )]
        keep: usize,
    },
}

#[derive(Subcommand)]
enum HallwaysCommands {
    #[command(about = "List persisted hallways")]
    List {
        #[arg(short, long, help = "Filter by wing")]
        wing: Option<String>,
        #[arg(long, help = "Emit hallways as JSON")]
        json: bool,
    },
    #[command(about = "Compute and persist entity co-occurrence hallways for a wing")]
    Build {
        #[arg(short, long, help = "Wing to scan")]
        wing: String,
        #[arg(
            long,
            default_value_t = 2,
            help = "Minimum co-occurrence count to create a hallway"
        )]
        min_count: usize,
    },
    #[command(about = "Delete a persisted hallway by id")]
    Delete { id: String },
}

#[derive(Subcommand)]
enum TunnelsCommands {
    #[command(about = "Rank shared entities across wings into a reviewable tunnel plan")]
    Propose {
        #[arg(long, default_value_t = 60, help = "Cap on proposed tunnels")]
        max: usize,
        #[arg(long, help = "Create the saved plan")]
        yes: bool,
    },
    #[command(about = "Remove generic, dangling, or duplicate tunnels")]
    Prune {
        #[arg(long, help = "Apply the prune")]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum WingsCommands {
    #[command(about = "Re-key a machine-level transcript wing into one wing per source project")]
    Split {
        #[arg(long, help = "Wing to split")]
        wing: String,
        #[arg(long, help = "Apply the saved plan")]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum KgCommands {
    #[command(about = "Copy facts from another knowledge graph file")]
    ImportLegacy {
        #[arg(long = "from", help = "Graph file to copy from")]
        source: Option<PathBuf>,
        #[arg(long, help = "Write the copied rows")]
        yes: bool,
    },
    #[command(about = "Map one-off predicates onto a closed vocabulary")]
    Normalize {
        #[arg(long, help = "Comma-separated allowed predicates")]
        vocabulary: Option<String>,
        #[arg(long, help = "Apply <palace>/kg/normalize.json")]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum RoomsCommands {
    #[command(about = "Sample a wing and generate a reviewable closed room set")]
    Propose {
        #[arg(long, help = "Wing to design rooms for")]
        wing: String,
        #[arg(long, default_value_t = 60, help = "Drawers to sample")]
        sample: usize,
        #[arg(long, default_value_t = 0, help = "Sampling seed")]
        seed: u64,
        #[arg(long, default_value_t = 12, help = "Upper bound on proposed rooms")]
        max_rooms: usize,
    },
    #[command(about = "Assign drawers in a wing to their nearest room")]
    Apply {
        #[arg(long, help = "Wing whose room set to apply")]
        wing: String,
        #[arg(long, help = "Minimum similarity to move a drawer")]
        threshold: Option<f64>,
        #[arg(
            long = "from",
            help = "Comma-separated rooms whose drawers may move, or 'all'"
        )]
        from_rooms: Option<String>,
        #[arg(
            long,
            default_value_t = 0,
            help = "Print N example drawers per destination room"
        )]
        show: usize,
        #[arg(long, help = "Write the room changes")]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum HookCommands {
    #[command(about = "Execute hook logic using a JSON payload on stdin")]
    Run {
        #[arg(long, help = "Hook name: session-start, stop, session-end, precompact")]
        hook: String,
        #[arg(
            long,
            help = "Harness: claude-code, codex, cursor, dsh, gemini, generic"
        )]
        harness: String,
    },
}

#[derive(Subcommand)]
enum DaemonCommands {
    #[command(about = "Start the localhost daemon in the background")]
    Start {
        #[arg(
            long,
            default_value_t = 0,
            help = "Loopback port (0 selects an ephemeral port)"
        )]
        port: u16,
    },
    #[command(
        hide = true,
        about = "Run the daemon in the foreground (internal child entrypoint)"
    )]
    Run {
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
    #[command(about = "Stop the running daemon")]
    Stop,
    #[command(about = "Show daemon health and queue counts")]
    Status,
    #[command(about = "List recent daemon jobs")]
    Jobs {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    #[command(about = "Wait for a daemon job to reach a terminal state")]
    Wait {
        job_id: String,
        #[arg(long, default_value_t = 60)]
        timeout_seconds: u64,
    },
}

#[derive(Subcommand)]
pub enum BenchCommands {
    #[command(about = "Run RULER benchmark (Multi-Needle & Aggregation)")]
    Ruler {
        #[arg(short, long, default_value_t = 10)]
        k: usize,
    },
    #[command(about = "Run StructMemEval benchmark")]
    Structmem {
        #[arg(long, help = "Use memory organization hints")]
        hints: bool,
    },
    #[command(about = "Run BABILong ultra-long context benchmark")]
    Babilong {
        #[arg(short, long, default_value_t = 1000000)]
        tokens: usize,
    },
    #[command(about = "Run BEAM memory benchmark")]
    Beam,
}

fn open_storage(config: &MempalaceConfig) -> Result<Storage> {
    Storage::open_for_config(config).map_err(Into::into)
}

fn apply_lang_flag(lang: Option<&str>) -> Option<Locale> {
    let raw = lang?;
    let mut selected = None;
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match Locale::from_code(part) {
            Some(locale) => {
                if selected.is_none() {
                    i18n::set_locale(locale);
                    selected = Some(locale);
                }
            }
            None => {
                eprintln!(
                    "  [WARN] Unsupported locale '{}' ignored (supported: en, es, fr, de, pt-BR, zh-CN, ja, ru, be).",
                    part
                );
            }
        }
    }
    selected
}

async fn handle_init(
    dir: String,
    yes: bool,
    auto_mine: bool,
    lang: Option<String>,
    no_llm: bool,
    config: &MempalaceConfig,
) -> Result<()> {
    let project_path = Path::new(&dir);
    if !project_path.exists() || !project_path.is_dir() {
        return Err(anyhow!(
            "Directory does not exist or is not a directory: {}",
            dir
        ));
    }
    let canonical_dir = project_path
        .canonicalize()
        .with_context(|| format!("Failed to resolve directory: {}", dir))?;

    let active_locale = apply_lang_flag(lang.as_deref());
    if no_llm {
        println!("  Local-only mode enabled (--no-llm); no external LLM calls will be made.");
    }
    if let Some(locale) = active_locale {
        println!("  CLI locale set to: {}", locale.as_str());
    }

    let (rooms, room_source) = room_detector_local::detect_rooms_local(&canonical_dir)?;
    let total_files = room_detector_local::count_files(&canonical_dir);
    let scan = project_scanner::scan_project(&canonical_dir)?;

    let fallback_wing = canonical_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(normalize_wing_name)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "general".to_string());
    let existing_room_cfg = room_detector_local::load_room_config(&canonical_dir)?;
    let wing_name = existing_room_cfg
        .as_ref()
        .and_then(|c| c.wing.clone())
        .or_else(|| scan.projects.first().map(|p| p.name.clone()))
        .unwrap_or(fallback_wing);

    room_detector_local::print_proposed_structure(&wing_name, &rooms, total_files, &room_source);

    let storage = open_storage(config)?;

    if yes {
        let yaml_path = if existing_room_cfg.is_none() {
            let saved = room_detector_local::save_config(&canonical_dir, Some(&wing_name), &rooms)?;
            println!("  ✓ Saved room configuration to {}", saved.display());
            Some(saved)
        } else {
            println!(
                "  ✓ Keeping existing room configuration in {}",
                canonical_dir.display()
            );
            None
        };

        let _ = storage.add_wing(&Wing {
            name: wing_name.clone(),
            r#type: "project".to_string(),
            keywords: vec![],
        });

        let registry_path = config.config_dir.join("entity_registry.json");
        let mut registry = EntityRegistry::new(Some(registry_path.clone()))?;
        let detected = scan.to_detected_entities(50, 50);
        for entity in &detected {
            registry.register_entity(entity);
        }
        if detected.is_empty() {
            registry.register_entity(&DetectedEntity {
                name: wing_name.clone(),
                unique_id: None,
                r#type: EntityType::Project,
                confidence: 1.0,
                signals: vec!["init".to_string()],
                aliases: vec![],
                relationship: None,
            });
        }
        registry.save()?;

        let people: Vec<String> = scan.people.iter().map(|p| p.name.clone()).collect();
        let mut projects: Vec<String> = scan.projects.iter().map(|p| p.name.clone()).collect();
        if projects.is_empty() {
            projects.push(wing_name.clone());
        }
        let wings = vec![wing_name.clone()];
        mempalace_rs::onboarding::bootstrap_files(
            &people,
            &projects,
            &wings,
            Some(config.config_dir.clone()),
        )?;

        println!(
            "  ✓ Initialized {} (wing: {}, rooms: {}, entities: {})",
            canonical_dir.display(),
            wing_name,
            rooms.len(),
            detected.len()
        );
        if yaml_path.is_some() {
            println!(
                "  ✓ Bootstrapped palace files in {}",
                config.config_dir.display()
            );
        }
    } else if std::io::stdin().is_terminal() {
        mempalace_rs::onboarding::run_onboarding()?;
    } else {
        return Err(anyhow!(
            "Non-interactive terminal detected. Re-run with `mempalace init {} --yes` to accept detected rooms and entities automatically.",
            dir
        ));
    }

    if auto_mine {
        let options = mempalace_rs::miner::MineOptions {
            wing_override: Some(wing_name.clone()),
            no_gitignore: false,
            agent: None,
            limit: None,
            dry_run: false,
        };
        mempalace_rs::miner::mine_project(
            canonical_dir.to_str().unwrap_or(&dir),
            &storage,
            config,
            options,
        )
        .await?;
        println!(
            "  ✓ Auto-mined {} into wing {}",
            canonical_dir.display(),
            wing_name
        );
    }

    Ok(())
}

fn handle_repair_status(config: &MempalaceConfig, json: bool) -> Result<()> {
    let db_path = config.vectors_db_path();
    let idx_path = config.vectors_index_path();
    let palace_path = config.palace_db_path();

    let sqlite_exists = db_path.exists();
    let index_exists = idx_path.exists();

    let (sqlite_count, sqlite_error) = if sqlite_exists {
        match Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => {
                match conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get::<_, i64>(0)) {
                    Ok(n) => (Some(n as u64), None),
                    Err(e) => (None, Some(e.to_string())),
                }
            }
            Err(e) => (None, Some(e.to_string())),
        }
    } else {
        (None, None)
    };

    let (index_size, index_capacity, index_error) = if index_exists {
        let opts = usearch::IndexOptions {
            dimensions: VECTOR_DIMS,
            metric: usearch::MetricKind::Cos,
            quantization: usearch::ScalarKind::F32,
            connectivity: 16,
            expansion_add: 128,
            expansion_search: 64,
            ..Default::default()
        };
        match usearch::Index::new(&opts) {
            Ok(idx) => match idx_path.to_str() {
                Some(s) => match idx.load(s) {
                    Ok(()) => (Some(idx.size()), Some(idx.capacity()), None),
                    Err(e) => (None, None, Some(e.to_string())),
                },
                None => (None, None, Some("Non-UTF8 index path".to_string())),
            },
            Err(e) => (None, None, Some(e.to_string())),
        }
    } else {
        (None, None, None)
    };

    let wings_count: Option<u64> = if palace_path.exists() {
        Connection::open_with_flags(&palace_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()
            .and_then(|conn| {
                conn.query_row("SELECT COUNT(*) FROM wings", [], |r| r.get::<_, i64>(0))
                    .ok()
            })
            .map(|n| n as u64)
    } else {
        None
    };

    let status = match (sqlite_count, index_size, &sqlite_error, &index_error) {
        (_, _, Some(_), _) | (_, _, _, Some(_)) => "error",
        (None, None, _, _) => "empty",
        (Some(0), None, _, _) => "healthy",
        (Some(_), None, _, _) => "index_missing",
        (Some(s), Some(i), _, _) if s == i as u64 => "healthy",
        (Some(_), Some(_), _, _) => "mismatch",
        (None, Some(0), _, _) => "healthy",
        (None, Some(_), _, _) => "sqlite_missing",
    };

    let healthy = matches!(status, "healthy" | "empty");

    if json {
        let payload = serde_json::json!({
            "status": status,
            "healthy": healthy,
            "vectors_db": db_path,
            "vectors_db_exists": sqlite_exists,
            "sqlite_memories": sqlite_count,
            "sqlite_error": sqlite_error,
            "vectors_index": idx_path,
            "vectors_index_exists": index_exists,
            "index_size": index_size,
            "index_capacity": index_capacity,
            "index_error": index_error,
            "palace_db": palace_path,
            "wings": wings_count,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("\n  Repair Status (read-only)");
        println!("  {}", "─".repeat(28));
        println!("  Status:          {}", status);
        println!(
            "  SQLite DB:       {} ({})",
            db_path.display(),
            match sqlite_count {
                Some(n) => format!("{n} memories"),
                None if sqlite_error.is_some() => format!("error: {}", sqlite_error.unwrap()),
                None => "missing".to_string(),
            }
        );
        println!(
            "  HNSW Index:      {} ({})",
            idx_path.display(),
            match (index_size, index_capacity) {
                (Some(sz), Some(cap)) => format!("{sz} elements, capacity {cap}"),
                _ if index_error.is_some() => format!("error: {}", index_error.unwrap()),
                _ => "missing".to_string(),
            }
        );
        if let Some(w) = wings_count {
            println!("  Wings (palace):  {}", w);
        }
        if !healthy {
            println!("\n  Run `mempalace repair` to rebuild the vector index from SQLite.");
        }
        println!();
    }

    if !healthy {
        return Err(anyhow!("Repair status check reported '{}'", status));
    }
    Ok(())
}

fn handle_integrity_check(config: &MempalaceConfig, _force: bool, json: bool) -> Result<()> {
    let candidates = vec![
        ("vectors.db", config.vectors_db_path()),
        ("palace.db", config.palace_db_path()),
        ("knowledge.db", config.knowledge_db_path()),
    ];

    let mut checks = Vec::new();
    let mut all_ok = true;

    for (label, path) in candidates {
        if !path.exists() {
            checks.push(serde_json::json!({
                "name": label,
                "path": path,
                "exists": false,
                "ok": true,
                "messages": [],
            }));
            continue;
        }

        let (ok, messages) =
            match Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
                Ok(conn) => match conn.prepare("PRAGMA quick_check;") {
                    Ok(mut stmt) => {
                        let rows = stmt
                            .query_map([], |r| r.get::<_, String>(0))
                            .and_then(|it| it.collect::<rusqlite::Result<Vec<_>>>());
                        match rows {
                            Ok(msgs) => {
                                let ok = msgs.len() == 1 && msgs[0].eq_ignore_ascii_case("ok");
                                (ok, msgs)
                            }
                            Err(e) => (false, vec![format!("PRAGMA quick_check failed: {e}")]),
                        }
                    }
                    Err(e) => (false, vec![format!("PRAGMA quick_check failed: {e}")]),
                },
                Err(e) => (false, vec![format!("Failed to open read-only: {e}")]),
            };

        if !ok {
            all_ok = false;
        }
        checks.push(serde_json::json!({
            "name": label,
            "path": path,
            "exists": true,
            "ok": ok,
            "messages": messages,
        }));
    }

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": all_ok,
                "checks": checks,
            }))?
        );
    } else {
        println!("\n  SQLite Integrity Check (read-only)");
        println!("  {}", "─".repeat(34));
        for check in &checks {
            let name = check["name"].as_str().unwrap_or("db");
            let path = check["path"].as_str().unwrap_or("");
            if !check["exists"].as_bool().unwrap_or(false) {
                println!("  {name}: skipped (not found at {path})");
            } else if check["ok"].as_bool().unwrap_or(false) {
                println!("  {name}: ok ({path})");
            } else {
                println!("  {name}: FAILED ({path})");
                if let Some(msgs) = check["messages"].as_array() {
                    for m in msgs {
                        println!("    - {}", m.as_str().unwrap_or(""));
                    }
                }
            }
        }
        println!();
    }

    if !all_ok {
        return Err(anyhow!(
            "One or more databases failed SQLite integrity-check"
        ));
    }
    Ok(())
}

fn handle_instructions(
    action: Option<InstructionsCommands>,
    config: &MempalaceConfig,
) -> Result<()> {
    let cli = InstructionsCli::new(config);
    match action {
        None => {
            println!("{}", instructions_cli::builtin_summary());
        }
        Some(InstructionsCommands::Init) => {
            println!("{}", cli.resolve("init")?.unwrap_or_default());
        }
        Some(InstructionsCommands::Mine) => {
            println!("{}", cli.resolve("mine")?.unwrap_or_default());
        }
        Some(InstructionsCommands::Help) => {
            println!("{}", cli.resolve("help")?.unwrap_or_default());
        }
        Some(InstructionsCommands::Status) => {
            println!("{}", cli.resolve("status")?.unwrap_or_default());
        }
        Some(InstructionsCommands::Audit) => {
            println!("{}", cli.resolve("audit")?.unwrap_or_default());
        }
        Some(InstructionsCommands::Search { query: None }) => {
            println!("{}", cli.resolve("search")?.unwrap_or_default());
        }
        Some(InstructionsCommands::Search { query: Some(q) }) => {
            let saved = cli.search(&q)?;
            let builtins = InstructionsCli::search_builtins(&q);
            if saved.is_empty() && builtins.is_empty() {
                println!("No instructions matching '{}'.", q);
            } else {
                for inst in saved {
                    println!(
                        "[saved] {}{}\n{}\n",
                        inst.name,
                        inst.description
                            .as_deref()
                            .map(|d| format!(" — {d}"))
                            .unwrap_or_default(),
                        inst.content
                    );
                }
                for (name, text) in builtins {
                    println!("[builtin] {name}\n{text}\n");
                }
            }
        }
        Some(InstructionsCommands::List) => {
            let saved = cli.list()?;
            println!("Built-in instructions:");
            for name in instructions_cli::BUILTIN_INSTRUCTION_NAMES {
                println!("  - {name}");
            }
            println!("\nSaved instruction templates ({}):", saved.len());
            for name in saved {
                println!("  - {name}");
            }
        }
        Some(InstructionsCommands::Save {
            name,
            content,
            file,
            description,
            tags,
        }) => {
            let text = match (content, file) {
                (Some(c), None) => c,
                (None, Some(path)) => std::fs::read_to_string(&path).with_context(|| {
                    format!("Failed to read instruction file {}", path.display())
                })?,
                (None, None) => {
                    return Err(anyhow!(
                        "Provide either --content or --file when saving an instruction"
                    ));
                }
                (Some(_), Some(_)) => {
                    return Err(anyhow!("Provide only one of --content or --file"));
                }
            };
            let mut inst = Instruction::new(name.clone(), text);
            if let Some(desc) = description {
                inst = inst.with_description(desc);
            }
            if let Some(t) = tags {
                inst = inst.with_tags(t);
            }
            cli.save(&inst)?;
            println!(
                "  ✓ Saved instruction '{}'",
                InstructionsCli::sanitize_name(&name)
            );
        }
        Some(InstructionsCommands::Use { name }) => match cli.resolve(&name)? {
            Some(text) => println!("{text}"),
            None => return Err(anyhow!("Instruction '{}' not found", name)),
        },
        Some(InstructionsCommands::Delete { name }) => {
            if cli.delete(&name)? {
                println!("  ✓ Deleted instruction '{}'", name);
            } else {
                return Err(anyhow!("Saved instruction '{}' not found", name));
            }
        }
    }
    Ok(())
}

fn handle_backup(action: BackupCommands, config: &MempalaceConfig) -> Result<()> {
    match action {
        BackupCommands::Create {
            output_dir,
            max_backups,
        } => {
            let dest = output_dir.unwrap_or_else(|| default_backup_dir(config));
            let max = (max_backups > 0).then_some(max_backups);
            let report = backups::create_backup(&config.config_dir, &dest, max)?;
            println!(
                "  ✓ Created backup {} ({} files, {} bytes)",
                report.backup_path.display(),
                report.files,
                report.bytes
            );
            if !report.pruned.is_empty() {
                println!("  Pruned {} older backup(s).", report.pruned.len());
            }
        }
        BackupCommands::List { backup_dir } => {
            let dir = backup_dir.unwrap_or_else(|| default_backup_dir(config));
            let list = backups::list_backups(&dir, backups::DEFAULT_BACKUP_PREFIX)?;
            if list.is_empty() {
                println!("No backups found in {}", dir.display());
            } else {
                for info in list {
                    println!(
                        "{}  {:>10} bytes  {}",
                        info.created_at,
                        info.bytes,
                        info.path.display()
                    );
                }
            }
        }
        BackupCommands::Restore {
            backup_path,
            target,
            force,
        } => {
            let dest = target.unwrap_or_else(|| config.config_dir.clone());
            let report = backups::restore_backup(&backup_path, &dest, force)?;
            println!(
                "  ✓ Restored {} files ({} bytes) to {}",
                report.files,
                report.bytes,
                dest.display()
            );
        }
        BackupCommands::Prune { backup_dir, keep } => {
            let dir = backup_dir.unwrap_or_else(|| default_backup_dir(config));
            let removed = backups::prune_backups(&dir, keep, backups::DEFAULT_BACKUP_PREFIX)?;
            println!(
                "  ✓ Pruned {} backup(s) from {}",
                removed.len(),
                dir.display()
            );
        }
    }
    Ok(())
}

fn daemon_http_config(
    config: &MempalaceConfig,
    port: u16,
) -> mempalace_rs::daemon::DaemonHttpConfig {
    let raw_palace_path = config.resolved_palace_path();
    let palace_path = std::path::absolute(&raw_palace_path).unwrap_or(raw_palace_path);
    let daemon_probe = mempalace_rs::daemon::Daemon::new(mempalace_rs::daemon::DaemonConfig::new(
        &palace_path,
        &config.config_dir,
    ));
    mempalace_rs::daemon::DaemonHttpConfig {
        palace_path,
        state_dir: daemon_probe.state_dir().to_path_buf(),
        port,
        config_dir: Some(config.config_dir.clone()),
    }
}

#[cfg(windows)]
fn clear_inherited_stdio_handles() {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    // Windows CreateProcess can inherit every inheritable handle, not just the
    // three standard handles selected for the child. When `daemon start` itself
    // runs in a shell pipeline, an inherited copy of that pipeline's write end
    // in the long-lived daemon keeps the caller's pipe open forever. The daemon
    // only needs its explicitly selected log/null handles, so make this parent's
    // standard pipe handles non-inheritable immediately before spawning it.
    unsafe {
        for std_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let handle = GetStdHandle(std_handle);
            if !handle.is_null() {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

async fn daemon_health_request(
    endpoint: &mempalace_rs::daemon::DaemonEndpoint,
    token: &str,
) -> Result<serde_json::Value> {
    let client = reqwest::Client::new();
    let url = format!("http://{}:{}/health", endpoint.host, endpoint.port);
    let response = client
        .get(url)
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await?;
    response.error_for_status_ref()?;
    Ok(response.json().await?)
}

async fn handle_daemon_command(
    daemon_command: DaemonCommands,
    config: &MempalaceConfig,
) -> Result<()> {
    use mempalace_rs::daemon;
    match daemon_command {
        DaemonCommands::Run { port } => {
            daemon::run_http_queue_foreground(daemon_http_config(config, port)).await?;
        }
        DaemonCommands::Start { port } => {
            let state_dir = daemon_http_config(config, port).state_dir;
            if let Ok(endpoint) = daemon::read_daemon_endpoint(&state_dir) {
                if let Ok(token) = daemon::read_daemon_token(&state_dir) {
                    if let Ok(health) = daemon_health_request(&endpoint, &token).await {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": true,
                                "already_running": true,
                                "health": health,
                            }))?
                        );
                        return Ok(());
                    }
                }
            }

            std::fs::create_dir_all(&state_dir)?;
            let log_path = state_dir.join("daemon.log");
            let stdout = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)?;
            let stderr = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)?;
            let exe = std::env::current_exe()?;
            let palace = config.resolved_palace_path().to_string_lossy().to_string();
            #[cfg(windows)]
            clear_inherited_stdio_handles();
            let mut command = std::process::Command::new(exe);
            command
                .arg("--palace")
                .arg(palace)
                .arg("daemon")
                .arg("run")
                .arg("--port")
                .arg(port.to_string())
                .stdin(std::process::Stdio::null())
                .stdout(stdout)
                .stderr(stderr);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const DETACHED_PROCESS: u32 = 0x0000_0008;
                const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
                command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
            }
            let mut child = command.spawn().context("spawn daemon child process")?;

            let endpoint_path = daemon::daemon_endpoint_path(&state_dir);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if endpoint_path.exists() {
                    if let Ok(endpoint) = daemon::read_daemon_endpoint(&state_dir) {
                        if endpoint.pid == child.id() {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "ok": true,
                                    "pid": child.id(),
                                    "host": endpoint.host,
                                    "port": endpoint.port,
                                    "state_dir": state_dir,
                                    "log": log_path,
                                }))?
                            );
                            return Ok(());
                        }
                    }
                }
                if let Some(status) = child.try_wait()? {
                    anyhow::bail!(
                        "daemon child exited before publishing its endpoint: {status}; see {}",
                        log_path.display()
                    );
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    anyhow::bail!(
                        "daemon did not publish its endpoint within 10 seconds; see {}",
                        log_path.display()
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        DaemonCommands::Stop => {
            let state_dir = daemon_http_config(config, 0).state_dir;
            let endpoint = daemon::read_daemon_endpoint(&state_dir)
                .context("daemon endpoint not found; is it running?")?;
            let token = daemon::read_daemon_token(&state_dir)?;
            let client = reqwest::Client::new();
            let url = format!("http://{}:{}/shutdown", endpoint.host, endpoint.port);
            let response = client.post(url).bearer_auth(&token).send().await?;
            response.error_for_status_ref()?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"ok": true, "stopping": true, "pid": endpoint.pid})
                )?
            )
        }
        DaemonCommands::Status => {
            let state_dir = daemon_http_config(config, 0).state_dir;
            match daemon::read_daemon_endpoint(&state_dir)
                .ok()
                .zip(daemon::read_daemon_token(&state_dir).ok())
            {
                Some((endpoint, token)) => match daemon_health_request(&endpoint, &token).await {
                    Ok(health) => println!("{}", serde_json::to_string_pretty(&health)?),
                    Err(err) => println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &serde_json::json!({"ok": false, "running": false, "error": err.to_string()})
                        )?
                    ),
                },
                None => println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({"ok": true, "running": false})
                    )?
                ),
            }
        }
        DaemonCommands::Jobs { limit } => {
            let state_dir = daemon_http_config(config, 0).state_dir;
            let endpoint = daemon::read_daemon_endpoint(&state_dir)
                .context("daemon endpoint not found; is it running?")?;
            let token = daemon::read_daemon_token(&state_dir)?;
            let client = reqwest::Client::new();
            let url = format!(
                "http://{}:{}/jobs?limit={}",
                endpoint.host, endpoint.port, limit
            );
            let response = client.get(url).bearer_auth(token).send().await?;
            response.error_for_status_ref()?;
            let body: serde_json::Value = response.json().await?;
            println!("{}", serde_json::to_string_pretty(&body)?);
        }
        DaemonCommands::Wait {
            job_id,
            timeout_seconds,
        } => {
            let state_dir = daemon_http_config(config, 0).state_dir;
            let endpoint = daemon::read_daemon_endpoint(&state_dir)
                .context("daemon endpoint not found; is it running?")?;
            let token = daemon::read_daemon_token(&state_dir)?;
            let job = daemon::wait_for_job(
                &endpoint,
                &token,
                &job_id,
                std::time::Duration::from_secs(timeout_seconds),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&job)?);
        }
    }
    Ok(())
}

async fn run_app(cli: Cli) -> Result<()> {
    if std::env::var("MEMPALACE_TEST_MODE").is_ok() {
        return Ok(());
    }

    if let Commands::Hook {
        hook_command: HookCommands::Run {
            ref hook,
            ref harness,
        },
    } = cli.command
    {
        let config = MempalaceConfig::default();
        let stdin = std::io::stdin();
        let output = mempalace_rs::hooks_cli::execute_hook_stdin(
            hook,
            harness,
            stdin.lock(),
            &config.config_dir,
        )?;
        println!("{}", serde_json::to_string(&output)?);
        return Ok(());
    }

    let mut config = MempalaceConfig::default();
    if let Some(p) = cli.palace {
        config = config.with_palace_path(p);
    }

    match cli.command {
        Commands::Init {
            dir,
            yes,
            auto_mine,
            lang,
            no_llm,
        } => {
            handle_init(dir, yes, auto_mine, lang, no_llm, &config).await?;
        }
        Commands::Mine {
            dir,
            mode,
            wing,
            no_gitignore,
            include_ignored,
            agent,
            limit,
            dry_run,
        } => {
            let storage = open_storage(&config)?;
            let m = mode.unwrap_or_else(|| "projects".to_string());
            match m.to_ascii_lowercase().as_str() {
                "convos" => {
                    let options = mempalace_rs::convo_miner::ConvoMineOptions {
                        wing_override: wing,
                        agent,
                        include_ignored,
                        limit,
                        dry_run,
                        ..Default::default()
                    };
                    mempalace_rs::convo_miner::mine_convos_with_options(
                        &dir, &storage, &config, options,
                    )
                    .await?;
                }
                "project" | "projects" => {
                    let configured_wing = wing
                        .or_else(|| {
                            room_detector_local::load_room_config(Path::new(&dir))
                                .ok()
                                .flatten()
                                .and_then(|room_config| room_config.wing)
                        })
                        .or_else(|| Some(fallback_project_wing(&dir)));
                    let options = mempalace_rs::miner::ProjectMineOptions {
                        wing_override: configured_wing,
                        no_gitignore,
                        include_ignored,
                        agent,
                        limit,
                        dry_run,
                        ..Default::default()
                    };
                    mempalace_rs::miner::mine_project_with_options(
                        &dir, &storage, &config, options,
                    )
                    .await?;
                }
                other => {
                    return Err(anyhow!(
                        "Unknown mine mode '{}'. Supported modes: projects (alias: project), convos.",
                        other
                    ));
                }
            }
            println!("  ✓ Successfully mined {} in {} mode", dir, m);
        }
        Commands::Search {
            query,
            wing,
            room,
            results,
            strategy,
            since,
            before,
            source_file,
            max_distance,
        } => {
            let searcher = Searcher::new(config.clone());
            let strategy = SearchStrategy::from_str(&strategy).map_err(anyhow::Error::msg)?;
            let options = SearchOptions {
                strategy,
                since,
                before,
                source_file,
                max_distance,
                ..SearchOptions::default()
            };
            let result = searcher
                .search_with_options(&query, wing, room, results, options)
                .await?;
            println!("{}", result);
        }
        Commands::Repair {
            mode,
            backup,
            no_backup,
            backup_dir,
            dry_run,
        } => {
            let repair_mode = mode.unwrap_or_else(|| "rebuild-index".to_string());
            match repair_mode.to_ascii_lowercase().as_str() {
                "rebuild-index" | "legacy" => {}
                other => {
                    return Err(anyhow!(
                        "Unsupported repair mode '{}'. Supported modes in this engine: rebuild-index, legacy.",
                        other
                    ));
                }
            }
            let do_backup = backup || !no_backup;
            let bdir = backup_dir.unwrap_or_else(|| default_backup_dir(&config));
            if dry_run {
                let db_path = config.vectors_db_path();
                let count = if db_path.exists() {
                    Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                        .ok()
                        .and_then(|c| {
                            c.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get::<_, i64>(0))
                                .ok()
                        })
                        .unwrap_or(0)
                } else {
                    0
                };
                println!(
                    "  [DRY RUN] Would rebuild {} from {} memories in {} (backup: {}).",
                    config.vectors_index_path().display(),
                    count,
                    db_path.display(),
                    if do_backup {
                        format!("yes -> {}", bdir.display())
                    } else {
                        "no".to_string()
                    }
                );
                return Ok(());
            }
            if do_backup && config.palace_dir().exists() {
                let report = backups::create_backup(
                    config.palace_dir(),
                    &bdir,
                    Some(backups::DEFAULT_MAX_BACKUPS),
                )?;
                println!(
                    "  ✓ Pre-repair backup written to {} ({} files)",
                    report.backup_path.display(),
                    report.files
                );
            }
            let storage = open_storage(&config)?;
            storage.repair(&config).await?;
        }
        Commands::RepairStatus { json } => {
            handle_repair_status(&config, json)?;
        }
        Commands::IntegrityCheck { force, json } => {
            handle_integrity_check(&config, force, json)?;
        }
        Commands::Instructions { action } => {
            handle_instructions(action, &config)?;
        }
        Commands::Rules {
            host,
            harness,
            project,
            mcp,
            coordination,
        } => {
            println!(
                "{}",
                mempalace_rs::rules_cli::render_shared_brain_rules(
                    &host,
                    &harness,
                    &project,
                    &mcp,
                    &coordination,
                )?
            );
        }
        Commands::Update { update_command } => {
            let result = match update_command {
                UpdateCommands::Configure {
                    enable,
                    disable: _,
                    interval_days,
                    installer,
                } => mempalace_rs::update_cli::configure_updates(
                    enable,
                    interval_days,
                    installer.as_deref(),
                    Some(&config.config_dir),
                )?,
                UpdateCommands::Check => {
                    mempalace_rs::update_cli::check_updates(
                        true,
                        Some(&config.config_dir),
                        mempalace_rs::update_cli::INSTALLED_VERSION,
                    )
                    .await?
                }
                UpdateCommands::Plan { installer } => mempalace_rs::update_cli::prepare_upgrade(
                    Some(&config.config_dir),
                    mempalace_rs::update_cli::INSTALLED_VERSION,
                    installer.as_deref(),
                ),
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Commands::Compress { wing } => {
            let storage = open_storage(&config)?;
            storage.compress_drawers(&config, wing).await?;
        }
        Commands::Wakeup { wing } => {
            let result = mempalace_rs::layers::wake_up_context(&config, wing.as_deref())?;
            println!("{}", result);
        }
        Commands::Split { dir } => {
            let path = Path::new(&dir);
            if path.is_file() {
                mempalace_rs::split_mega_files::split_mega_file(
                    path,
                    path.parent().unwrap_or(path),
                    2,
                )?;
                println!("  ✓ Successfully split {}", dir);
            } else if path.is_dir() {
                let mut count = 0;
                for entry in std::fs::read_dir(path)? {
                    let entry = entry?;
                    let p = entry.path();
                    if p.is_file()
                        && mempalace_rs::split_mega_files::split_mega_file(&p, path, 2).is_ok()
                    {
                        count += 1;
                    }
                }
                println!("  ✓ Successfully split {} mega-files in {}", count, dir);
            }
        }
        Commands::Status => {
            let storage = open_storage(&config)?;
            storage.status(&config).await?;
        }
        Commands::Export {
            output,
            format,
            wing,
            room,
        } => {
            let fmt = ExportFormat::from_str(&format)?;
            let db_path = config.vectors_db_path();
            let stats = exporter::export_from_sqlite(
                &db_path,
                &output,
                fmt,
                wing.as_deref(),
                room.as_deref(),
            )?;
            println!(
                "  ✓ Exported {} drawer(s) across {} wing(s) and {} room(s) as {} to {}",
                stats.drawers, stats.wings, stats.rooms, fmt, output
            );
        }
        Commands::Backup { action } => {
            handle_backup(action, &config)?;
        }
        Commands::Sync {
            dir,
            wing,
            root,
            dry_run: _,
            apply,
            json,
            merge_from,
            dest,
            one_way,
            mode,
        } => {
            let is_dry_run = !apply;
            if let Some(src_dir) = merge_from {
                let dst_dir = dest.unwrap_or_else(|| config.palace_dir());
                let sync_mode = SyncMode::from_str(&mode)?;
                let options = SyncOptions {
                    dry_run: is_dry_run,
                    two_way: !one_way,
                    mode: sync_mode,
                };
                let report = sync::sync_palace_dirs(&src_dir, &dst_dir, &options)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "kind": "merge",
                            "dry_run": report.dry_run,
                            "source_total": report.source_total,
                            "dest_total": report.dest_total,
                            "copied_to_dest": report.copied_to_dest,
                            "copied_to_source": report.copied_to_source,
                            "skipped_dest": report.skipped_dest,
                            "skipped_source": report.skipped_source,
                        }))?
                    );
                } else {
                    println!(
                        "  {} Palace merge ({}): source={}, dest={}, to_dest={}, to_source={}",
                        if report.dry_run { "[DRY RUN]" } else { "✓" },
                        if options.two_way {
                            "two-way"
                        } else {
                            "one-way"
                        },
                        report.source_total,
                        report.dest_total,
                        report.copied_to_dest,
                        report.copied_to_source
                    );
                }
            } else {
                let mut roots = root;
                if let Some(d) = dir {
                    roots.push(PathBuf::from(d));
                }
                let db_path = config.vectors_db_path();
                let idx_path = config.vectors_index_path();
                let options = OrphanSyncOptions {
                    wing,
                    roots,
                    dry_run: is_dry_run,
                };
                let report = sync::prune_orphans(&db_path, Some(&idx_path), &options)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "  {} Orphan sync: scanned={}, orphans={}, deleted={}",
                        if report.dry_run { "[DRY RUN]" } else { "✓" },
                        report.scanned,
                        report.orphans.len(),
                        report.deleted
                    );
                    for orphan in &report.orphans {
                        println!(
                            "    [{}] #{} {}/{}: {}",
                            orphan.reason, orphan.id, orphan.wing, orphan.room, orphan.source_file
                        );
                    }
                    if report.dry_run && !report.orphans.is_empty() {
                        println!(
                            "\n  Pass --apply (with --wing or a project root) to delete these drawers."
                        );
                    }
                }
            }
        }
        Commands::Hallways { action } => match action.unwrap_or(HallwaysCommands::List {
            wing: None,
            json: false,
        }) {
            HallwaysCommands::List { wing, json } => {
                let list = hallways::list_hallways(&config, wing.as_deref());
                if json {
                    println!("{}", serde_json::to_string_pretty(&list)?);
                } else if list.is_empty() {
                    println!("No hallways found.");
                } else {
                    for h in list {
                        println!("{}  [{}]  {}", h.id, h.wing, h.label);
                    }
                }
            }
            HallwaysCommands::Build { wing, min_count } => {
                let vs = VectorStorage::open_for_config(&config)?;
                let created = hallways::compute_hallways_for_wing(&config, &wing, &vs, min_count)?;
                println!(
                    "  ✓ Computed {} hallway(s) for wing '{}' (min_count={})",
                    created.len(),
                    wing,
                    min_count
                );
            }
            HallwaysCommands::Delete { id } => {
                if hallways::delete_hallway(&config, &id)? {
                    println!("  ✓ Deleted hallway '{}'", id);
                } else {
                    return Err(anyhow!("Hallway '{}' not found", id));
                }
            }
        },
        Commands::Tunnels { action } => match action {
            TunnelsCommands::Propose { max, yes } => {
                if yes {
                    let plan = mempalace_rs::tunnels::load_tunnel_proposal(&config)?;
                    let created = mempalace_rs::tunnels::apply_tunnel_proposal(&config, &plan)?;
                    println!("  ✓ Created {created} tunnel(s) from the saved proposal");
                } else {
                    let plan = mempalace_rs::tunnels::propose_tunnels(&config, max, None)?;
                    let path = mempalace_rs::tunnels::save_tunnel_proposal(&config, &plan)?;
                    println!(
                        "Tunnel proposal: {} candidate(s), {} selected; saved to {}",
                        plan["candidates"].as_u64().unwrap_or(0),
                        plan["tunnels"].as_array().map(|a| a.len()).unwrap_or(0),
                        path.display()
                    );
                    for row in plan["tunnels"].as_array().into_iter().flatten().take(20) {
                        println!(
                            "  {}  {} ↔ {}  strength={}",
                            row["entity"].as_str().unwrap_or(""),
                            row["wing_a"].as_str().unwrap_or(""),
                            row["wing_b"].as_str().unwrap_or(""),
                            row["strength"].as_u64().unwrap_or(0)
                        );
                    }
                    println!("Run `mempalace tunnels propose --yes` to create this saved plan.");
                }
            }
            TunnelsCommands::Prune { yes } => {
                let report = mempalace_rs::tunnels::prune_tunnels(&config, yes)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                if !yes {
                    println!("[DRY RUN] Pass --yes to remove these tunnels.");
                }
            }
        },
        Commands::Wings { action } => match action {
            WingsCommands::Split { wing, yes } => {
                if yes {
                    let plan = mempalace_rs::maintenance::load_split_plan(&config, &wing)?;
                    let report = mempalace_rs::maintenance::apply_wing_split(&config, &plan)?;
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    let plan = mempalace_rs::maintenance::plan_wing_split(&config, &wing)?;
                    let path = mempalace_rs::maintenance::save_split_plan(&config, &plan)?;
                    println!(
                        "Wing split plan for '{}' saved to {} ({} project(s), {} unresolved drawer(s))",
                        wing,
                        path.display(),
                        plan["projects"].as_object().map(|o| o.len()).unwrap_or(0),
                        plan["unresolved"].as_u64().unwrap_or(0)
                    );
                    for (target, drawers) in mempalace_rs::maintenance::split_plan_targets(&plan) {
                        println!("  {target}: {drawers} drawer(s)");
                    }
                    println!(
                        "Run `mempalace wings split --wing {wing} --yes` to apply this saved plan."
                    );
                }
            }
        },
        Commands::Kg { action } => match action {
            KgCommands::ImportLegacy { source, yes } => {
                let source =
                    source.unwrap_or_else(|| config.config_dir.join("knowledge_graph.sqlite3"));
                let report = mempalace_rs::maintenance::import_legacy_kg(&config, &source, yes)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                if !yes {
                    println!("[DRY RUN] Pass --yes to copy these rows.");
                }
            }
            KgCommands::Normalize { vocabulary, yes } => {
                if yes {
                    let report = mempalace_rs::maintenance::apply_kg_normalize(&config)?;
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    let vocabulary = vocabulary.map(|raw| {
                        raw.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    });
                    let plan = mempalace_rs::maintenance::plan_kg_normalize(&config, vocabulary)?;
                    println!("{}", serde_json::to_string_pretty(&plan)?);
                    println!(
                        "Plan saved to {}; pass --yes to apply it.",
                        config
                            .palace_dir()
                            .join("kg")
                            .join("normalize.json")
                            .display()
                    );
                }
            }
        },
        Commands::Rooms { action } => match action {
            RoomsCommands::Propose {
                wing,
                sample,
                seed,
                max_rooms,
            } => {
                let plan = mempalace_rs::maintenance::propose_rooms(
                    &config, &wing, sample, seed, max_rooms,
                )?;
                println!("{}", serde_json::to_string_pretty(&plan)?);
                println!(
                    "Room set saved to {}; review it, then run `mempalace rooms apply --wing {} --yes`.",
                    config.palace_dir().join("rooms").join(format!("{wing}.json")).display(),
                    wing
                );
            }
            RoomsCommands::Apply {
                wing,
                threshold,
                from_rooms,
                show,
                yes,
            } => {
                let from_rooms = match from_rooms.as_deref() {
                    None => Some(
                        [
                            "general",
                            "technical",
                            "architecture",
                            "planning",
                            "problems",
                        ]
                        .into_iter()
                        .map(str::to_string)
                        .collect::<std::collections::HashSet<_>>(),
                    ),
                    Some("all") => None,
                    Some(raw) => Some(
                        raw.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect::<std::collections::HashSet<_>>(),
                    ),
                };
                let report = mempalace_rs::maintenance::apply_rooms(
                    &config,
                    &wing,
                    threshold.unwrap_or(0.30),
                    from_rooms,
                    yes,
                    show,
                )?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                if !yes {
                    println!("[DRY RUN] Pass --yes to write the room changes.");
                }
            }
        },
        Commands::Audit {
            json,
            quiet,
            fail_under,
        } => {
            if !quiet {
                eprintln!("auditing palace organization…");
            }
            let report = mempalace_rs::palace_audit::audit_palace(&config)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("Palace audit score: {}/100", report.overall_score);
                println!("  wings: {}", report.wing_count);
                println!("  memories: {}", report.memory_count);
                for finding in &report.findings {
                    println!(
                        "  [{}] {}: {}",
                        finding.severity, finding.dimension, finding.message
                    );
                    if let Some(command) = &finding.command {
                        println!("    → {command}");
                    }
                }
            }
            if let Some(minimum) = fail_under {
                if report.overall_score < minimum {
                    eprintln!(
                        "palace audit score {} is below required minimum {}",
                        report.overall_score, minimum
                    );
                    std::process::exit(2);
                }
            }
        }
        Commands::Prune {
            threshold,
            dry_run,
            wing,
        } => {
            let storage = open_storage(&config)?;
            let report = storage
                .prune_memories(&config, threshold, dry_run, wing)
                .await?;
            println!("\n  🧹 Semantic Pruning Complete");
            println!("  {}", "─".repeat(28));
            println!("  Clusters found:      {}", report.clusters_found);
            println!("  Memories merged:     {}", report.merged);
            println!("  Est. tokens saved:   {}", report.tokens_saved_est);
            if dry_run {
                println!("\n  [DRY RUN] No changes were made to the database.");
            }
            println!();
        }
        Commands::Daemon { daemon_command } => {
            handle_daemon_command(daemon_command, &config).await?;
        }
        Commands::Serve {
            host,
            port,
            token,
            read_only,
            tls_cert,
            tls_key,
            tls_self_signed,
        } => {
            let mut serve_config = mempalace_rs::serve::ServeConfig::new(config.clone())
                .with_bind(host, port)
                .read_only(read_only);
            serve_config.token = token;
            serve_config.tls_cert = tls_cert;
            serve_config.tls_key = tls_key;
            serve_config.tls_self_signed = tls_self_signed;
            mempalace_rs::serve::run_serve(serve_config).await?;
        }
        Commands::Hook { .. } => {
            unreachable!("hook commands return before storage initialization")
        }
        Commands::McpServer => {
            let _storage = open_storage(&config)?;
            let _kg = mempalace_rs::knowledge_graph::KnowledgeGraph::new(
                config
                    .knowledge_db_path()
                    .to_str()
                    .unwrap_or("knowledge.db"),
            )?;
            mempalace_rs::mcp_server::run_mcp_server().await?;
        }
        Commands::WriteRouting {
            policy,
            daemon_available,
            daemon_can_start,
        } => {
            use mempalace_rs::write_routing::*;
            let candidates = vec![
                RoutingPolicyCandidate {
                    source: "cli-flag".to_string(),
                    value: policy.unwrap_or_default(),
                    legacy_boolean: false,
                },
                RoutingPolicyCandidate {
                    source: "config".to_string(),
                    value: config.write_routing_policy.to_string(),
                    legacy_boolean: false,
                },
            ];
            let resolved = resolve_write_routing_policy(&candidates, WriteRoutingPolicy::Direct)?;
            let decision = choose_write_route(resolved.policy, daemon_available, daemon_can_start);
            println!("{}", serde_json::to_string_pretty(&decision)?);
        }

        Commands::Benchmark { bench_type } => {
            let temp_dir = tempfile::tempdir()?;
            let db_path = temp_dir.path().join("bench.db");
            let index_path = temp_dir.path().join("bench.index");

            let mut storage = VectorStorage::new(&db_path, &index_path)?;

            let (bench, name): (Box<dyn Benchmark>, String) = match bench_type {
                BenchCommands::Ruler { k } => (Box::new(Ruler::new(k)), "RULER".into()),
                BenchCommands::Structmem { hints } => {
                    (Box::new(StructMemEval::new(hints)), "StructMemEval".into())
                }
                BenchCommands::Babilong { tokens } => {
                    (Box::new(Babilong::new(tokens)), "BABILong".into())
                }
                BenchCommands::Beam => (
                    Box::new(BeamBenchmark::new(Box::new(MockJudge))),
                    "BEAM".into(),
                ),
            };

            println!("\n  🚀 Running Benchmark: {}", name);
            let result = bench.run(&mut storage).await?;

            println!("\n  📊 {} Results", name);
            println!("  {}", "─".repeat(45));
            println!("  Overall Score: {:.3}", result.score);
            println!("  Latency:       {:.1} ms", result.latency_ms);
            if result.tokens_used > 0 {
                println!("  Tokens:        {}", result.tokens_used);
            }
            for (k, v) in &result.metadata {
                println!("  {}: {}", k, v);
            }
            println!();
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    run_app(cli).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() {
        std::env::set_var("MEMPALACE_TEST_MODE", "1");
    }

    #[tokio::test]
    async fn test_main_status() {
        setup();
        let cli = Cli::parse_from(["mempalace", "status"]);
        assert!(run_app(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_main_init() {
        setup();
        let cli = Cli::parse_from([
            "mempalace",
            "init",
            "/tmp",
            "--yes",
            "--auto-mine",
            "--lang",
            "en",
            "--no-llm",
        ]);
        assert!(run_app(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_main_search() {
        setup();
        let cli = Cli::parse_from(["mempalace", "search", "test"]);
        assert!(run_app(cli).await.is_ok());
    }

    #[test]
    fn test_cli_parses_new_aliases_and_subcommands() {
        assert!(Cli::try_parse_from(["mempalace", "wake-up"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "wakeup"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "mine", ".", "--mode", "projects"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "mine", ".", "--mode", "project"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "export", "out", "--format", "json"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "sync", "--dry-run"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "sync", "--apply", "--wing", "w"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "sync", "--dry-run", "--apply"]).is_err());
        assert!(Cli::try_parse_from(["mempalace", "repair-status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "integrity-check", "--force"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "backup", "create"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "backup", "list"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "hallways", "list"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "hallways", "build", "--wing", "w"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "instructions", "search", "foo"]).is_ok());
        assert!(Cli::try_parse_from(["mempalace", "instructions", "use", "foo"]).is_ok());
        assert!(Cli::try_parse_from([
            "mempalace",
            "rules",
            "--host",
            "windows",
            "--harness",
            "claude",
            "--project",
            "mempalace",
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["mempalace", "update", "plan"]).is_ok());
        assert!(Cli::try_parse_from([
            "mempalace",
            "update",
            "configure",
            "--enable",
            "--installer",
            "uv-tool",
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["mempalace", "update", "configure"]).is_err());
        assert!(Cli::try_parse_from(
            ["mempalace", "update", "configure", "--enable", "--disable",]
        )
        .is_err());
    }

    #[test]
    fn test_project_wing_fallback_normalizes_directory_name() {
        assert_eq!(normalize_wing_name("My-Project Name"), "my_project_name");
        assert_eq!(normalize_wing_name("my..app"), "my.app");
        assert_eq!(normalize_wing_name("o'brien"), "o'brien");
        assert_eq!(normalize_wing_name("C++ Tool"), "c__tool");
        assert_eq!(normalize_wing_name("+project"), "project");
        assert_eq!(fallback_project_wing("/"), "general");
    }
}
