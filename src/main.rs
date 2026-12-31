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
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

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
        #[arg(
            long,
            help = "Use a registered source adapter (currently: media); cannot be combined with --mode"
        )]
        source: Option<String>,
        #[arg(
            long,
            help = "Associate media assets with an existing drawer (--source media only)"
        )]
        related_drawer_id: Option<String>,
    },
    #[command(about = "Inspect or update palace-level operational metadata")]
    Palace {
        #[command(subcommand)]
        palace_command: PalaceCommands,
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
        #[arg(long, help = "Include local media assets using shared cosine ranking")]
        include_media: bool,
        #[arg(
            long,
            value_parser = ["search", "code"],
            default_value = "search",
            help = "Use the multimodal code retrieval prompt shape (default: search)"
        )]
        query_task: String,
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
        #[arg(
            long,
            help = "Preview compressed drawers without rewriting palace bytes"
        )]
        dry_run: bool,
        #[arg(
            long,
            value_name = "PATH",
            help = "Entity replacement configuration JSON"
        )]
        config: Option<PathBuf>,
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
    #[command(about = "Agent coordination events — delegate work, wait for replies (RFC 003)")]
    Logstream {
        #[command(subcommand)]
        logstream_command: LogstreamCommands,
    },
    #[command(about = "Create or run complete agent tasks over the logstream")]
    Task {
        #[command(subcommand)]
        task_command: TaskCommands,
    },
    #[command(about = "Exact artifact exchange for agent handoffs (RFC 003)")]
    Artifact {
        #[command(subcommand)]
        artifact_command: ArtifactCommands,
    },

    #[command(about = "Run evaluations and benchmarks")]
    Benchmark {
        #[command(subcommand)]
        bench_type: BenchCommands,
    },
}

#[derive(Subcommand)]
enum PalaceCommands {
    #[command(
        name = "set-embedder",
        about = "Record the embedding model identity for this palace"
    )]
    SetEmbedder {
        #[arg(
            long,
            help = "Embedder model name (defaults to configured MEMPALACE_EMBEDDER_MODEL)"
        )]
        model: Option<String>,
        #[arg(
            long,
            help = "Overwrite a different recorded embedder identity without re-embedding"
        )]
        force: bool,
    },
}

#[derive(Subcommand)]
enum LogstreamCommands {
    #[command(about = "Append a coordination event")]
    Append {
        #[arg(long = "type", help = "Event type, e.g. task.request")]
        event_type: String,
        #[arg(long)]
        stream: String,
        #[arg(long)]
        room: String,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long)]
        from_agent: String,
        #[arg(long)]
        to_agent: Option<String>,
        #[arg(long)]
        correlation_id: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        base_commit: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long, help = "Read body from file ('-' for stdin)")]
        body_file: Option<String>,
        #[arg(long, help = "Extra fields as a JSON object")]
        metadata: Option<String>,
        #[arg(
            long = "artifact-id",
            help = "Reference an already-stored artifact (repeatable)"
        )]
        artifact_id: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "List events")]
    List {
        #[arg(long)]
        stream: Option<String>,
        #[arg(long)]
        room: Option<String>,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long = "type")]
        event_type: Option<String>,
        #[arg(long)]
        to_agent: Option<String>,
        #[arg(long)]
        from_agent: Option<String>,
        #[arg(long)]
        correlation_id: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        since_event_id: Option<String>,
        #[arg(long)]
        since_created_at: Option<String>,
        #[arg(long)]
        before_event_id: Option<String>,
        #[arg(long, value_parser = ["asc", "desc"], default_value = "asc")]
        order: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Block until a matching event exists (exit 2 on timeout)")]
    Wait {
        #[arg(long)]
        stream: Option<String>,
        #[arg(long)]
        room: Option<String>,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long = "type")]
        event_type: Option<String>,
        #[arg(long)]
        to_agent: Option<String>,
        #[arg(long)]
        from_agent: Option<String>,
        #[arg(long)]
        correlation_id: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        since_event_id: Option<String>,
        #[arg(long)]
        since_created_at: Option<String>,
        #[arg(long, default_value_t = 60000)]
        timeout_ms: u64,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Background watcher: block until interesting events arrive, then wake")]
    Watch {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        stream: Vec<String>,
        #[arg(long)]
        room: Vec<String>,
        #[arg(long)]
        topic: Vec<String>,
        #[arg(long = "type")]
        event_type: Vec<String>,
        #[arg(long)]
        status: Vec<String>,
        #[arg(long)]
        to_agent: Vec<String>,
        #[arg(long)]
        from_agent: Vec<String>,
        #[arg(long)]
        exclude_from_agent: Vec<String>,
        #[arg(long)]
        correlation_id: Vec<String>,
        #[arg(long)]
        since_event_id: Option<String>,
        #[arg(long)]
        state_file: Option<String>,
        #[arg(long)]
        from_start: bool,
        #[arg(long)]
        follow: bool,
        #[arg(long, default_value_t = 0)]
        idle_exit_ms: u64,
        #[arg(long, default_value_t = 300000)]
        poll_timeout_ms: u64,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Acknowledge an event (appends event.ack, never mutates)")]
    Ack {
        event_id: String,
        #[arg(long)]
        from_agent: String,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Pull missing events/artifacts from peer replicas (RFC 004)")]
    Sync {
        #[arg(long, help = "Peer base URL (default: all peers in peers.json)")]
        peer: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum TaskCommands {
    #[command(about = "Create a canonical task.request and print a pasteable handoff")]
    Create {
        #[arg(long)]
        project: String,
        #[arg(long)]
        from_agent: String,
        #[arg(long)]
        to_agent: String,
        #[arg(
            long,
            conflicts_with = "goal_file",
            required_unless_present = "goal_file"
        )]
        goal: Option<String>,
        #[arg(long, help = "Read the task goal from a file ('-' for stdin)")]
        goal_file: Option<String>,
        #[arg(long)]
        branch: String,
        #[arg(long)]
        base_commit: String,
        #[arg(
            long,
            conflicts_with = "done_file",
            required_unless_present = "done_file"
        )]
        done: Option<String>,
        #[arg(long, help = "Read the definition of done from a file ('-' for stdin)")]
        done_file: Option<String>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Run an existing task through a supported headless coding agent")]
    Launch {
        correlation_id: Option<String>,
        #[arg(
            long,
            conflicts_with = "correlation_id",
            help = "Exact task.request event JSON fetched through remote MCP"
        )]
        task_file: Option<String>,
        #[arg(long, value_parser = ["codex", "claude"])]
        runner: String,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ArtifactCommands {
    #[command(about = "Store exact artifact content")]
    Put {
        #[arg(long, help = "patch|file|log|json|note")]
        kind: String,
        #[arg(long)]
        created_by: String,
        #[arg(long)]
        content: Option<String>,
        #[arg(long, help = "Read content from file ('-' for stdin; default stdin)")]
        file: Option<String>,
        #[arg(long, help = "Extra fields as a JSON object")]
        metadata: Option<String>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Fetch exact artifact content (stdout pipes into git apply)")]
    Get {
        artifact_id: String,
        #[arg(long, help = "Write content to this file instead")]
        out: Option<String>,
        #[arg(long, help = "Metadata as JSON (content omitted with --out)")]
        json: bool,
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
    #[command(about = "Internal detached diary checkpoint worker", hide = true)]
    CheckpointWorker { payload_path: String },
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
    #[command(about = "Run the deterministic LongMemEval fixture retrieval benchmark")]
    Longmemeval {
        #[arg(long, default_value = "benchmarks/fixtures/longmemeval_s_smoke.json")]
        path: String,
        #[arg(long, default_value = "raw", help = "Indexing mode: raw or aaak")]
        mode: String,
        #[arg(long, help = "Optional path to write the JSON result")]
        output: Option<String>,
    },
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

    let index_dimensions = if sqlite_exists {
        Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT value FROM palace_meta WHERE key = 'dimensions'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .ok()
            })
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|dimensions| *dimensions > 0)
            .unwrap_or(config.embedding_dimensions)
    } else {
        config.embedding_dimensions
    };

    let (index_size, index_capacity, index_error) = if index_exists {
        let opts = usearch::IndexOptions {
            dimensions: index_dimensions,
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

fn open_logstream(config: &MempalaceConfig) -> Result<mempalace_rs::events::Logstream> {
    mempalace_rs::events::Logstream::for_palace_dir(&config.palace_dir())
}

fn read_stdin_exact() -> Result<String> {
    let mut bytes = Vec::new();
    std::io::stdin().lock().read_to_end(&mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}

fn write_stdout_exact(content: &str) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(content.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

fn read_text_arg(
    inline: Option<&str>,
    file_arg: Option<&str>,
    default: Option<String>,
) -> Result<Option<String>> {
    if inline.is_some() && file_arg.is_some() {
        return Err(anyhow!("pass inline text or a file, not both"));
    }
    if let Some(file) = file_arg {
        if file == "-" {
            return Ok(Some(read_stdin_exact()?));
        }
        let bytes = std::fs::read(Path::new(file))?;
        return Ok(Some(String::from_utf8(bytes)?));
    }
    if let Some(inline) = inline {
        return Ok(Some(inline.to_string()));
    }
    Ok(default)
}

fn parse_metadata_arg(raw: Option<&str>) -> Result<Option<serde_json::Value>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|err| anyhow!("--metadata is not valid JSON: {err}"))?;
    if !value.is_object() {
        return Err(anyhow!("--metadata must be a JSON object"));
    }
    Ok(Some(value))
}

fn print_event_line(event: &serde_json::Value) {
    let target = event
        .get("to_agent")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("*");
    let corr = event
        .get("correlation_id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(|value| format!(" corr={value}"))
        .unwrap_or_default();
    let topic = event
        .get("topic")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(|value| format!(" topic={value}"))
        .unwrap_or_default();
    let status = event
        .get("status")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(|value| format!(" [{value}]"))
        .unwrap_or_default();
    let artifact_count = event
        .get("artifact_ids")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let arts = if artifact_count > 0 {
        format!(" artifacts={artifact_count}")
    } else {
        String::new()
    };
    let mut body = event
        .get("body")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .replace('\n', " ");
    if body.chars().count() > 80 {
        body = format!("{}...", body.chars().take(77).collect::<String>());
    }
    let body = if body.is_empty() {
        String::new()
    } else {
        format!(" :: {body}")
    };
    println!(
        "  {}  {}  {}  {}/{}  {}->{}{}{}{}{}{}",
        event
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
        event
            .get("created_at")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
        event
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
        event
            .get("stream")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
        event
            .get("room")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
        event
            .get("from_agent")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
        target,
        status,
        topic,
        corr,
        arts,
        body
    );
}

fn print_events_result(result: &serde_json::Value, as_json: bool) {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
        );
        return;
    }
    let events = result
        .get("events")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    if result
        .get("timed_out")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        println!("Timed out; no matching events.");
    } else if events.is_empty() {
        println!("No matching events.");
    } else {
        println!("{} event(s):", events.len());
        for event in &events {
            print_event_line(event);
        }
    }
}

fn sanitize_watch_agent_file(agent: &str) -> String {
    let mut out = String::new();
    for ch in agent.chars() {
        if ch == '_' {
            out.push_str("__");
        } else if ch == ':' {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out
}

fn read_watch_cursor(path: &Path) -> (Option<String>, &'static str) {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (None, "absent"),
        Err(_) => return (None, "corrupt"),
    };
    let payload: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(payload) => payload,
        Err(_) => return (None, "corrupt"),
    };
    if !payload.is_object() {
        return (None, "corrupt");
    }
    match payload.get("cursor") {
        Some(serde_json::Value::String(cursor)) if !cursor.is_empty() => {
            (Some(cursor.clone()), "ok")
        }
        Some(_) => (None, "empty"),
        None => (None, "corrupt"),
    }
}

fn write_watch_cursor(
    path: &Path,
    cursor: Option<&str>,
    agent: Option<&str>,
    required: bool,
) -> Result<()> {
    let payload = serde_json::json!({
        "cursor": cursor,
        "updated_at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "agent": agent,
    });
    let result = (|| -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string(&payload)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if required {
        result
    } else {
        Ok(())
    }
}

fn watch_event_matches(
    event: &serde_json::Value,
    streams: &[String],
    rooms: &[String],
    topics: &[String],
    types: &[String],
    statuses: &[String],
    to_agents: &[String],
    from_agents: &[String],
    exclude_from_agents: &[String],
    correlation_ids: &[String],
) -> bool {
    let field = |key: &str| {
        event
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    };
    let matches_any = |values: &[String], actual: &str| {
        values.is_empty() || values.iter().any(|value| value == actual)
    };
    let from = field("from_agent");
    if exclude_from_agents.iter().any(|value| value == from) {
        return false;
    }
    if !matches_any(streams, field("stream"))
        || !matches_any(rooms, field("room"))
        || !matches_any(topics, field("topic"))
        || !matches_any(types, field("type"))
        || !matches_any(statuses, field("status"))
        || !matches_any(from_agents, from)
        || !matches_any(correlation_ids, field("correlation_id"))
    {
        return false;
    }
    if to_agents.is_empty() {
        return true;
    }
    let target = field("to_agent");
    to_agents
        .iter()
        .any(|agent| target == agent || target == "*")
}

async fn handle_logstream_command(
    command: LogstreamCommands,
    config: &MempalaceConfig,
) -> Result<()> {
    use mempalace_rs::events::{EventAppend, EventFilter};

    let ls = open_logstream(config)?;
    match command {
        LogstreamCommands::Append {
            event_type,
            stream,
            room,
            topic,
            from_agent,
            to_agent,
            correlation_id,
            branch,
            base_commit,
            status,
            body,
            body_file,
            metadata,
            artifact_id,
            json,
        } => {
            let body = read_text_arg(body.as_deref(), body_file.as_deref(), Some(String::new()))?
                .unwrap_or_default();
            let event = ls.append_event(EventAppend {
                event_type,
                stream,
                room,
                topic,
                from_agent,
                to_agent,
                correlation_id,
                branch,
                base_commit,
                status,
                body,
                metadata: parse_metadata_arg(metadata.as_deref())?,
                artifact_ids: artifact_id,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&event)?);
            } else {
                println!("Appended:");
                print_event_line(&event);
            }
        }
        LogstreamCommands::List {
            stream,
            room,
            topic,
            event_type,
            to_agent,
            from_agent,
            correlation_id,
            status,
            since_event_id,
            since_created_at,
            before_event_id,
            order,
            limit,
            json,
        } => {
            let filter = EventFilter {
                stream,
                room,
                topic,
                event_type,
                to_agent,
                from_agent,
                correlation_id,
                status,
                since_event_id,
                before_event_id,
                since_created_at,
                order: Some(order),
            };
            let events = ls.list_events(&filter, limit)?;
            let count = events.len();
            let result = serde_json::json!({"events": events, "count": count});
            print_events_result(&result, json);
        }
        LogstreamCommands::Wait {
            stream,
            room,
            topic,
            event_type,
            to_agent,
            from_agent,
            correlation_id,
            status,
            since_event_id,
            since_created_at,
            timeout_ms,
            limit,
            json,
        } => {
            let filter = EventFilter {
                stream,
                room,
                topic,
                event_type,
                to_agent,
                from_agent,
                correlation_id,
                status,
                since_event_id,
                since_created_at,
                ..Default::default()
            };
            let mut result = ls.wait_events(timeout_ms, &filter, limit).await?;
            let count = result
                .get("events")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            result["count"] = serde_json::json!(count);
            let timed_out = result
                .get("timed_out")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            print_events_result(&result, json);
            if timed_out {
                std::process::exit(2);
            }
        }
        LogstreamCommands::Ack {
            event_id,
            from_agent,
            status,
            topic,
            body,
            json,
        } => {
            let event = ls.ack_event(
                &event_id,
                &from_agent,
                status.as_deref(),
                &body.unwrap_or_default(),
                topic.as_deref(),
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&event)?);
            } else {
                println!("Acknowledged:");
                print_event_line(&event);
            }
        }
        LogstreamCommands::Sync { peer, token, json } => {
            let results = if let Some(peer) = peer {
                vec![
                    mempalace_rs::mesh_sync::sync_with_peer(
                        &ls,
                        &peer,
                        token.as_deref().unwrap_or(""),
                    )
                    .await?,
                ]
            } else {
                if mempalace_rs::mesh_sync::load_peers(&config.palace_dir())?.is_empty() {
                    return Err(anyhow!(
                        "no peers configured ({}/peers.json) and no --peer given",
                        config.palace_dir().display()
                    ));
                }
                mempalace_rs::mesh_sync::sync_all(&ls, &config.palace_dir()).await?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                for stats in &results {
                    if let Some(error) = stats.get("error").and_then(serde_json::Value::as_str) {
                        println!(
                            "  {}: ERROR {}",
                            stats
                                .get("peer_name")
                                .and_then(serde_json::Value::as_str)
                                .or_else(|| stats
                                    .get("peer_url")
                                    .and_then(serde_json::Value::as_str))
                                .unwrap_or("?"),
                            error
                        );
                    } else {
                        println!(
                            "  {} ({}): +{} events, +{} artifacts",
                            stats
                                .get("peer_name")
                                .and_then(serde_json::Value::as_str)
                                .or_else(|| stats
                                    .get("peer_url")
                                    .and_then(serde_json::Value::as_str))
                                .unwrap_or("?"),
                            stats
                                .get("peer_replica")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("?"),
                            stats
                                .get("pulled_events")
                                .and_then(serde_json::Value::as_i64)
                                .unwrap_or(0),
                            stats
                                .get("pulled_artifacts")
                                .and_then(serde_json::Value::as_i64)
                                .unwrap_or(0),
                        );
                    }
                }
            }
            if results.iter().any(|stats| stats.get("error").is_some()) {
                std::process::exit(1);
            }
        }
        LogstreamCommands::Watch {
            agent,
            stream,
            room,
            topic,
            event_type,
            status,
            to_agent,
            from_agent,
            exclude_from_agent,
            correlation_id,
            since_event_id,
            state_file,
            from_start,
            follow,
            idle_exit_ms,
            poll_timeout_ms,
            limit,
            json,
        } => {
            if poll_timeout_ms == 0 {
                return Err(anyhow!(
                    "--poll-timeout-ms must be a positive number of milliseconds"
                ));
            }
            if limit == 0 {
                return Err(anyhow!("--limit must be a positive integer"));
            }
            let mut to_agents = to_agent;
            let mut excludes = exclude_from_agent;
            if let Some(agent_name) = &agent {
                if !to_agents.contains(agent_name) {
                    to_agents.push(agent_name.clone());
                }
                if !excludes.contains(agent_name) {
                    excludes.push(agent_name.clone());
                }
            }
            let state_path = match state_file.as_deref() {
                Some("") => None,
                Some(path) => Some(PathBuf::from(path)),
                None => agent.as_ref().map(|agent_name| {
                    config
                        .config_dir
                        .join("watch")
                        .join(format!("{}.json", sanitize_watch_agent_file(agent_name)))
                }),
            };
            let (stored_cursor, state_condition) = state_path
                .as_deref()
                .map(read_watch_cursor)
                .unwrap_or((None, "absent"));
            let recovery_failed = state_condition == "corrupt";
            let mut cursor = since_event_id.clone().or(stored_cursor);
            let mut skipped_from = None;
            if cursor.is_none() && !from_start && state_condition == "absent" {
                cursor = ls.latest_event_id()?;
                skipped_from = cursor.clone();
            }
            if let Some(cursor_value) = cursor.clone() {
                let validation = EventFilter {
                    since_event_id: Some(cursor_value.clone()),
                    ..Default::default()
                };
                if let Err(err) = ls.list_events(&validation, 1) {
                    if since_event_id.is_some() {
                        return Err(anyhow!("{err}. Nothing was written to the state file."));
                    }
                    eprintln!(
                        "Stored cursor {cursor_value} no longer exists in this log; replaying from the start rather than refusing to run."
                    );
                    cursor = None;
                }
            }
            if let Some(path) = &state_path {
                if state_condition == "absent" {
                    write_watch_cursor(path, cursor.as_deref(), agent.as_deref(), true).map_err(|err| {
                        anyhow!(
                            "could not write the initial checkpoint to {}: {err}. Refusing to start: without it a restart would skip every event that arrives before then.",
                            path.display()
                        )
                    })?;
                }
            }
            if !json {
                eprintln!(
                    "Watching {} from {}; Ctrl-C to stop.",
                    agent.clone().unwrap_or_else(|| "everything".into()),
                    cursor.clone().unwrap_or_else(|| "now".into())
                );
            }
            if let Some(skipped) = skipped_from {
                eprintln!(
                    "Starting at the tip ({skipped}); earlier events are not replayed. Use --from-start to replay them, or sweep with `mempalace logstream list`."
                );
            }
            if recovery_failed {
                eprintln!(
                    "State file {} is unreadable; replaying from the start rather than skipping to the tip, so nothing since the last good checkpoint is lost.",
                    state_path.as_ref().map(|path| path.display().to_string()).unwrap_or_default()
                );
            }
            let mut last_activity = std::time::Instant::now();
            let mut matched_any = false;
            loop {
                let remaining_timeout = if idle_exit_ms > 0 {
                    let elapsed = last_activity.elapsed().as_millis() as u64;
                    if elapsed >= idle_exit_ms {
                        0
                    } else {
                        poll_timeout_ms.min(idle_exit_ms - elapsed)
                    }
                } else {
                    poll_timeout_ms
                };
                let filter = EventFilter {
                    since_event_id: cursor.clone(),
                    order: Some("asc".into()),
                    ..Default::default()
                };
                let result = ls.wait_events(remaining_timeout, &filter, limit).await?;
                let events = result
                    .get("events")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if let Some(latest) = events
                    .last()
                    .and_then(|event| event.get("id"))
                    .and_then(serde_json::Value::as_str)
                {
                    cursor = Some(latest.to_string());
                }
                let matched = events
                    .iter()
                    .filter(|event| {
                        watch_event_matches(
                            event,
                            &stream,
                            &room,
                            &topic,
                            &event_type,
                            &status,
                            &to_agents,
                            &from_agent,
                            &excludes,
                            &correlation_id,
                        )
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if !matched.is_empty() {
                    matched_any = true;
                    last_activity = std::time::Instant::now();
                    let matched_count = matched.len();
                    let payload = serde_json::json!({
                        "events": matched.clone(),
                        "count": matched_count,
                        "cursor": cursor.clone(),
                        "timed_out": false,
                    });
                    if json {
                        if follow {
                            println!("{}", serde_json::to_string(&payload)?);
                        } else {
                            println!("{}", serde_json::to_string_pretty(&payload)?);
                        }
                    } else {
                        println!("{} event(s):", matched.len());
                        for event in &matched {
                            print_event_line(event);
                        }
                    }
                    if let Some(path) = &state_path {
                        write_watch_cursor(path, cursor.as_deref(), agent.as_deref(), false)?;
                    }
                    if !follow {
                        return Ok(());
                    }
                    continue;
                }
                if let Some(path) = &state_path {
                    write_watch_cursor(path, cursor.as_deref(), agent.as_deref(), false)?;
                }
                if idle_exit_ms > 0 && last_activity.elapsed().as_millis() as u64 >= idle_exit_ms {
                    let payload = serde_json::json!({"events": [], "count": 0, "cursor": cursor.clone(), "timed_out": true});
                    if json {
                        println!("{}", serde_json::to_string_pretty(&payload)?);
                    } else {
                        println!("Idle timeout; no matching events.");
                    }
                    std::process::exit(if matched_any { 0 } else { 2 });
                }
            }
        }
    }
    Ok(())
}

fn validate_task_request(task: &serde_json::Value, source: &str) -> Result<()> {
    if !task.is_object()
        || task.get("type").and_then(serde_json::Value::as_str) != Some("task.request")
    {
        return Err(anyhow!(
            "{source} must contain one task.request event object"
        ));
    }
    for field in ["correlation_id", "to_agent", "branch", "base_commit"] {
        if task.get(field).is_none() {
            return Err(anyhow!("{source} is missing required field(s): {field}"));
        }
    }
    for field in ["correlation_id", "branch"] {
        if task
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .is_empty()
        {
            return Err(anyhow!("task {field} must not be empty"));
        }
    }
    let base = task
        .get("base_commit")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if !(7..=64).contains(&base.len()) || !base.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(anyhow!("task base commit must be a hexadecimal Git object id (at least 7 characters), not a branch or tag"));
    }
    Ok(())
}

fn validate_task_workspace(workspace: &Path, task: &serde_json::Value) -> Result<()> {
    let git = |arguments: &[&str]| -> Result<String> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(workspace)
            .args(arguments)
            .output()?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(anyhow!(
                "workspace Git validation failed: {}",
                if detail.is_empty() {
                    "git command failed".into()
                } else {
                    detail
                }
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let branch = git(&["branch", "--show-current"])?;
    let expected_branch = task
        .get("branch")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if branch != expected_branch {
        return Err(anyhow!(
            "workspace branch is {branch:?}; task requires {expected_branch:?}"
        ));
    }
    let base = task
        .get("base_commit")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let expected_commit = git(&["rev-parse", "--verify", &format!("{base}^{{commit}}")])
        .map_err(|_| anyhow!("task base commit {base:?} does not resolve in the workspace"))?;
    let head = git(&["rev-parse", "HEAD"])?;
    if head != expected_commit {
        return Err(anyhow!(
            "workspace base commit is {head}; task requires {expected_commit}"
        ));
    }
    if !git(&["status", "--porcelain"])?.is_empty() {
        return Err(anyhow!(
            "workspace has uncommitted changes; controlled launch requires a clean checkout"
        ));
    }
    Ok(())
}

async fn handle_task_command(command: TaskCommands, config: &MempalaceConfig) -> Result<()> {
    match command {
        TaskCommands::Create {
            project,
            from_agent,
            to_agent,
            goal,
            goal_file,
            branch,
            base_commit,
            done,
            done_file,
            json,
        } => {
            let goal =
                read_text_arg(goal.as_deref(), goal_file.as_deref(), None)?.unwrap_or_default();
            let done =
                read_text_arg(done.as_deref(), done_file.as_deref(), None)?.unwrap_or_default();
            let ls = open_logstream(config)?;
            let result = ls.create_task(
                &project,
                &from_agent,
                &to_agent,
                &goal,
                &branch,
                &base_commit,
                &done,
            )?;
            let event = result.get("task").cloned().unwrap_or_default();
            let handoff = result
                .get("handoff")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({"task": event, "handoff": handoff})
                    )?
                );
            } else {
                println!(
                    "Task created: {}",
                    event
                        .get("correlation_id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                );
                println!(
                    "Event: {}",
                    event
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                );
                println!("To: {to_agent}");
                println!("\nReady to paste:");
                println!("{handoff}");
            }
        }
        TaskCommands::Launch {
            correlation_id,
            task_file,
            runner,
            workspace,
            agent,
            json: _,
        } => {
            let task = if let Some(task_file) = task_file {
                serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&task_file)?)?
            } else {
                let correlation_id = correlation_id
                    .ok_or_else(|| anyhow!("task correlation id or --task-file is required"))?;
                let ls = open_logstream(config)?;
                let events = ls.list_events(
                    &mempalace_rs::events::EventFilter {
                        event_type: Some("task.request".into()),
                        correlation_id: Some(correlation_id.clone()),
                        ..Default::default()
                    },
                    2,
                )?;
                if events.is_empty() {
                    return Err(anyhow!("task {correlation_id:?} not found"));
                }
                if events.len() > 1 {
                    return Err(anyhow!(
                        "task {correlation_id:?} has multiple requests; refusing to guess"
                    ));
                }
                events[0].clone()
            };
            validate_task_request(&task, "task request")?;
            let correlation_id = task
                .get("correlation_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let addressed_agent = task
                .get("to_agent")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if let Some(agent_name) = &agent {
                if !addressed_agent.is_empty()
                    && addressed_agent != "*"
                    && addressed_agent != agent_name
                {
                    return Err(anyhow!(
                        "task is addressed to {addressed_agent:?}, not {agent_name:?}"
                    ));
                }
            }
            let agent_name = agent.clone().unwrap_or_else(|| addressed_agent.to_string());
            if agent_name.is_empty() || agent_name == "*" {
                return Err(anyhow!(
                    "broadcast tasks require --agent for a concrete worker identity"
                ));
            }
            let expected_suffix = if runner == "codex" {
                "-codex"
            } else {
                "-claude"
            };
            for suffix in ["-codex", "-claude"] {
                if agent_name.ends_with(suffix) && suffix != expected_suffix {
                    return Err(anyhow!(
                        "runner {runner} does not match addressed identity {agent_name:?}"
                    ));
                }
            }
            let workspace_path = PathBuf::from(&workspace)
                .canonicalize()
                .map_err(|_| anyhow!("workspace is not a directory: {workspace}"))?;
            if !workspace_path.is_dir() {
                return Err(anyhow!("workspace is not a directory: {workspace}"));
            }
            validate_task_workspace(&workspace_path, &task)?;
            let prompt = mempalace_rs::events::task_handoff(&correlation_id, &agent_name);
            println!("Launching {correlation_id} with {runner} as {agent_name}");
            let status = if runner == "codex" {
                std::process::Command::new("codex")
                    .arg("exec")
                    .arg("--cd")
                    .arg(&workspace_path)
                    .arg(prompt)
                    .status()?
            } else {
                std::process::Command::new("claude")
                    .arg("--print")
                    .arg(prompt)
                    .current_dir(&workspace_path)
                    .status()?
            };
            if let Some(code) = status.code() {
                if code != 0 {
                    std::process::exit(code);
                }
            }
        }
    }
    Ok(())
}

fn handle_artifact_command(command: ArtifactCommands, config: &MempalaceConfig) -> Result<()> {
    let ls = open_logstream(config)?;
    match command {
        ArtifactCommands::Put {
            kind,
            created_by,
            content,
            file,
            metadata,
            json,
        } => {
            let content = match read_text_arg(content.as_deref(), file.as_deref(), None)? {
                Some(content) => content,
                None => read_stdin_exact()?,
            };
            let artifact = ls.put_artifact(
                &kind,
                &content,
                &created_by,
                parse_metadata_arg(metadata.as_deref())?.as_ref(),
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&artifact)?);
            } else {
                println!(
                    "Stored {}  kind={}",
                    artifact
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default(),
                    artifact
                        .get("kind")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                );
                println!(
                    "  sha256={}",
                    artifact
                        .get("sha256")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                );
                println!(
                    "  size={} bytes",
                    artifact
                        .get("size_bytes")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or_default()
                );
            }
            if let Some(warnings) = artifact
                .get("warnings")
                .and_then(serde_json::Value::as_array)
            {
                for warning in warnings {
                    eprintln!("Warning: {}", warning.as_str().unwrap_or_default());
                }
            }
        }
        ArtifactCommands::Get {
            artifact_id,
            out,
            json,
        } => {
            let mut artifact = ls
                .get_artifact(&artifact_id)?
                .ok_or_else(|| anyhow!("artifact {artifact_id:?} not found"))?;
            let content = artifact
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            if let Some(out) = &out {
                std::fs::write(out, content.as_bytes())?;
                artifact["content_written_to"] = serde_json::json!(out);
                if let Some(object) = artifact.as_object_mut() {
                    object.remove("content");
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&artifact)?);
            } else if let Some(out) = out {
                println!(
                    "Wrote {} bytes to {}",
                    artifact
                        .get("size_bytes")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or_default(),
                    out
                );
                println!(
                    "  sha256={}",
                    artifact
                        .get("sha256")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                );
            } else {
                write_stdout_exact(&content)?;
            }
        }
    }
    Ok(())
}

async fn run_app(cli: Cli) -> Result<()> {
    if std::env::var("MEMPALACE_TEST_MODE").is_ok() {
        return Ok(());
    }

    if let Commands::Hook { ref hook_command } = cli.command {
        let config = MempalaceConfig::default();
        match hook_command {
            HookCommands::Run { hook, harness } => {
                let output =
                    mempalace_rs::hook_automation::run_hook_from_stdin(hook, harness, &config)?;
                println!("{}", serde_json::to_string(&output)?);
            }
            HookCommands::CheckpointWorker { payload_path } => {
                mempalace_rs::hook_automation::process_diary_checkpoint_file(
                    std::path::Path::new(payload_path),
                    &config,
                )
                .await?;
            }
        }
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
            source,
            related_drawer_id,
        } => {
            if source.is_some() && mode.is_some() {
                return Err(anyhow!("--source cannot be combined with --mode"));
            }
            if let Some(source_name) = source {
                if source_name != "media" {
                    return Err(anyhow!(
                        "Unknown source adapter '{}'. Available adapters: media",
                        source_name
                    ));
                }
                if agent.is_some() || limit.is_some() || no_gitignore || include_ignored {
                    return Err(anyhow!(
                        "--agent, --limit, --no-gitignore, and --include-ignored are not supported with --source media"
                    ));
                }
                if let Some(drawer_id) = related_drawer_id.as_deref() {
                    let drawer_id_num = drawer_id.parse::<i64>().map_err(|_| {
                        anyhow!(
                            "related drawer '{}' does not exist in this palace",
                            drawer_id
                        )
                    })?;
                    let conn = Connection::open_with_flags(
                        config.vectors_db_path(),
                        OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )
                    .map_err(|_| {
                        anyhow!(
                            "related drawer '{}' does not exist in this palace",
                            drawer_id
                        )
                    })?;
                    let exists = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM memories WHERE id = ?1)",
                            rusqlite::params![drawer_id_num],
                            |row| row.get::<_, i64>(0),
                        )
                        .unwrap_or(0)
                        != 0;
                    if !exists {
                        return Err(anyhow!(
                            "related drawer '{}' does not exist in this palace; index the drawer first or omit --related-drawer-id",
                            drawer_id
                        ));
                    }
                }
                if dry_run {
                    let assets = mempalace_rs::media_ingest::discover_media_assets(
                        &dir,
                        wing.as_deref(),
                        related_drawer_id.as_deref(),
                    )?;
                    println!(
                        "  Source adapter 'media': {} media asset(s) would be written.",
                        assets.len()
                    );
                    return Ok(());
                }
                let media_index = mempalace_rs::media_ingest::MediaIndex::open_for_config(&config)?;
                let media_embedder =
                    mempalace_rs::media_ingest::production_media_embedder(&config)?;
                let report = mempalace_rs::media_ingest::ingest_media_source(
                    &dir,
                    &media_index,
                    media_embedder
                        .as_ref()
                        .map(|embedder| embedder as &dyn mempalace_rs::media::MediaEmbedder),
                    wing.as_deref(),
                    related_drawer_id.as_deref(),
                    mempalace_rs::media_ingest::MediaIngestionMode::MetadataOnlyDegraded,
                )?;
                if report.degraded > 0 && report.stored == 0 {
                    println!(
                        "  Source adapter 'media': {} media asset(s) written in metadata-only degraded mode ({} native failure(s)).",
                        report.degraded,
                        report.failures.len()
                    );
                } else {
                    println!(
                        "  Source adapter 'media': {} media asset(s) written ({} native, {} metadata-only degraded).",
                        report.stored + report.degraded,
                        report.stored,
                        report.degraded
                    );
                }
                return Ok(());
            }
            if related_drawer_id.is_some() {
                return Err(anyhow!(
                    "--related-drawer-id is supported only with --source media"
                ));
            }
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
        Commands::Palace { palace_command } => match palace_command {
            PalaceCommands::SetEmbedder { model, force } => {
                let (old, new) = mempalace_rs::embedder::set_palace_embedder_identity(
                    &config,
                    model.as_deref(),
                    force,
                )?;
                let changed_model = old
                    .as_ref()
                    .is_some_and(|old| old.model_name != new.model_name);
                match old {
                    Some(old) => println!(
                        "Palace embedder updated: '{}' (dim={}) -> '{}' (dim={})",
                        old.model_name, old.dimensions, new.model_name, new.dimensions
                    ),
                    None => println!(
                        "Palace embedder recorded: '{}' (dim={})",
                        new.model_name, new.dimensions
                    ),
                }
                if changed_model {
                    println!(
                        "Warning: existing vectors were not re-embedded. Configure the matching active embedder, then run `mempalace repair rebuild-index` before vector search."
                    );
                }
                if new.dimensions == 0 {
                    println!(
                        "Warning: dimensions unknown for a non-configured model; vector storage will refuse to open until the matching provider is configured or the palace is re-embedded."
                    );
                }
            }
        },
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
            include_media,
            query_task,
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
            if include_media {
                let mut text_options = options.clone();
                text_options.strategy = SearchStrategy::Vector;
                let text_results = searcher
                    .search_memories_with_options(
                        &query,
                        wing.clone(),
                        room.clone(),
                        results,
                        text_options,
                    )
                    .await?;
                let media_embedder =
                    mempalace_rs::media_ingest::production_media_embedder(&config)?;
                let media_index =
                    mempalace_rs::media_ingest::MediaIndex::open_for_config(&config).ok();
                let merged = mempalace_rs::media_search::search_with_media(
                    mempalace_rs::media_search::MediaSearchRequest {
                        query: &query,
                        text_results,
                        index: media_index.as_ref(),
                        embedder: media_embedder
                            .as_ref()
                            .map(|embedder| embedder as &dyn mempalace_rs::media::MediaEmbedder),
                        wing: wing.as_deref(),
                        room: room.as_deref(),
                        n_results: results,
                        include_media,
                        query_task: &query_task,
                        options,
                    },
                )?;
                println!(
                    "{}",
                    mempalace_rs::media_search::format_media_search_results(&merged)
                );
            } else {
                let result = searcher
                    .search_with_options(&query, wing, room, results, options)
                    .await?;
                println!("{}", result);
            }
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
        Commands::Compress {
            wing,
            dry_run,
            config: entity_config,
        } => {
            mempalace_rs::compress::compress_drawers(
                &config,
                mempalace_rs::compress::CompressOptions {
                    wing,
                    dry_run,
                    config_path: entity_config,
                },
            )?;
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
        Commands::Logstream { logstream_command } => {
            handle_logstream_command(logstream_command, &config).await?;
        }
        Commands::Task { task_command } => {
            handle_task_command(task_command, &config).await?;
        }
        Commands::Artifact { artifact_command } => {
            handle_artifact_command(artifact_command, &config)?;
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
            if let BenchCommands::Longmemeval { path, mode, output } = &bench_type {
                let result =
                    mempalace_rs::benchmark::run_longmemeval(Path::new(path), mode).await?;
                let json = serde_json::to_string_pretty(&result)?;
                if let Some(output) = output {
                    std::fs::write(output, format!("{json}\n"))?;
                }
                println!("{json}");
                return Ok(());
            }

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
                BenchCommands::Longmemeval { .. } => {
                    unreachable!("longmemeval returns before synthetic benchmark dispatch")
                }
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
