//! `clap` v4 command-line definitions matching the frozen `bak` v2 contract.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Cross-OS AI coding agent config history and encrypted portable bundles.
#[derive(Debug, Parser)]
#[command(
    name = "bak",
    version,
    about = "Cross-OS AI coding agent config history and encrypted bundles",
    propagate_version = false,
    disable_help_subcommand = false
)]
pub(crate) struct Cli {
    /// Top-level command to execute (`None` prints help and exits `0`).
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

/// Top-level `bak` commands (10 verbs + 3 groups + `version`).
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Print the `bak` version string.
    Version,
    /// Show repository health, drift count, scheduler heartbeat, and credential posture.
    Status(StatusArgs),
    /// Capture an exact local snapshot into the content-addressed store.
    Snap(SnapArgs),
    /// List bounded snapshot history (newest first).
    List(ListArgs),
    /// Show a bounded unified diff (default: latest snapshot to live).
    Diff(DiffArgs),
    /// Preview or apply a two-phase atomic restore.
    Restore(RestoreArgs),
    /// Shorthand targeting the latest `pre-restore` safety snapshot.
    Undo(UndoArgs),
    /// Export a snapshot to an `age`-encrypted bundle (or clean plain directory).
    Export(ExportArgs),
    /// Decrypt, verify, preview, or apply an encrypted portable bundle.
    Import(ImportArgs),
    /// Run read-only health, permission, legacy-v1, exclusion, and symlink checks.
    Doctor(DoctorArgs),
    /// Non-destructive onboarding wizard (detect agents, print snippets, optionally install scheduler).
    Init(InitArgs),
    /// Start the optional stdio Model Context Protocol (MCP) server.
    #[cfg(feature = "mcp")]
    Mcp(McpArgs),
    /// Launch the optional interactive terminal UI.
    #[cfg(feature = "ui")]
    Ui,
    /// Manage the native OS background snapshot scheduler.
    Schedule {
        /// Scheduler subcommand.
        #[command(subcommand)]
        command: ScheduleCommand,
    },
    /// Handle ultra-fast synchronous agent pre-edit/post-edit hooks.
    Hook {
        /// Hook subcommand.
        #[command(subcommand)]
        command: HookCommand,
    },
    /// Inspect or update allowlisted `bak/v2/config.toml` settings.
    Config {
        /// Configuration subcommand.
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

/// Arguments for `bak status`.
#[derive(Debug, Args)]
pub(crate) struct StatusArgs {
    /// Emit `wire/v1` JSON envelope on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Snapshot trigger reason accepted by `bak snap --reason`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum ReasonArg {
    /// Explicit user-triggered checkpoint.
    #[default]
    Manual,
    /// Background scheduler snapshot.
    Scheduled,
    /// Synchronous agent hook checkpoint.
    Hook,
    /// Safety checkpoint taken prior to restore.
    PreRestore,
    /// Safety checkpoint taken prior to export.
    PreExport,
}

/// Arguments for `bak snap`.
#[derive(Debug, Args)]
pub(crate) struct SnapArgs {
    /// Optional human-readable snapshot label (1..=128 chars).
    #[arg(long)]
    pub(crate) label: Option<String>,
    /// Trigger reason recorded in the snapshot manifest.
    #[arg(long, value_enum, default_value_t = ReasonArg::Manual)]
    pub(crate) reason: ReasonArg,
    /// Skip writing a new snapshot when tracked content matches the latest manifest.
    #[arg(long)]
    pub(crate) if_changed: bool,
    /// Emit `wire/v1` JSON envelope on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `bak list`.
#[derive(Debug, Args)]
pub(crate) struct ListArgs {
    /// Maximum number of snapshots to return (`1..=200`).
    #[arg(long, default_value_t = 20)]
    pub(crate) limit: u32,
    /// Opaque pagination cursor from a previous `bak list` response.
    #[arg(long)]
    pub(crate) cursor: Option<String>,
    /// Optional agent identifier filter (e.g. `claude`, `opencode`).
    #[arg(long)]
    pub(crate) agent: Option<String>,
    /// Emit `wire/v1` JSON envelope on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `bak diff`.
#[derive(Debug, Args)]
pub(crate) struct DiffArgs {
    /// Baseline snapshot ID or `live` (defaults to the latest snapshot).
    pub(crate) from: Option<String>,
    /// Target snapshot ID or `live` (defaults to `live`).
    pub(crate) to: Option<String>,
    /// Filter diff output to a single canonical relative path.
    #[arg(long)]
    pub(crate) path: Option<String>,
    /// Emit file statistics only without unified diff hunks.
    #[arg(long)]
    pub(crate) stat: bool,
    /// Maximum unified diff lines per file (`1..=200`).
    #[arg(long, default_value_t = 200)]
    pub(crate) max_lines: u32,
    /// Reveal credential-flagged file diffs (interactive TTY only; exit 4 otherwise).
    #[arg(long)]
    pub(crate) show_secrets: bool,
    /// Emit `wire/v1` JSON envelope on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `bak restore`.
#[derive(Debug, Args)]
pub(crate) struct RestoreArgs {
    /// Target snapshot ID (defaults to the latest snapshot).
    pub(crate) snapshot_id: Option<String>,
    /// Restrict restore to one or more canonical relative paths.
    #[arg(long = "path")]
    pub(crate) paths: Vec<String>,
    /// Force read-only preview mode even if a confirmation token is supplied.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// One-time confirmation token minted by `bak restore --dry-run`.
    #[arg(long)]
    pub(crate) confirm_token: Option<String>,
    /// Emit `wire/v1` JSON envelope on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `bak undo`.
#[derive(Debug, Args)]
pub(crate) struct UndoArgs {
    /// Force read-only preview mode even if a confirmation token is supplied.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// One-time confirmation token minted by `bak undo --dry-run`.
    #[arg(long)]
    pub(crate) confirm_token: Option<String>,
    /// Emit `wire/v1` JSON envelope on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `bak export`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flags mirror frozen export contract"
)]
#[derive(Debug, Args)]
pub(crate) struct ExportArgs {
    /// Output bundle file path (or directory path when `--plain-dir` is set).
    #[arg(long, required_unless_present = "to", conflicts_with = "to")]
    pub(crate) out: Option<PathBuf>,
    /// Destination directory for an immutable timestamped `age`-encrypted bundle and `.sha256` sidecar.
    #[arg(long, conflicts_with_all = ["out", "plain_dir"])]
    pub(crate) to: Option<PathBuf>,
    /// Hybrid post-quantum `age` public recipient (`age1pq1...`).
    #[arg(long, conflicts_with_all = ["passphrase_stdin", "passphrase_prompt"])]
    pub(crate) recipient: Option<String>,
    /// Read encryption passphrase from stdin (never passed on argv).
    #[arg(long, conflicts_with_all = ["recipient", "passphrase_prompt"])]
    pub(crate) passphrase_stdin: bool,
    /// Prompt interactively for the encryption passphrase without echo (twice to confirm).
    #[arg(long, conflicts_with_all = ["recipient", "passphrase_stdin", "plain_dir"])]
    pub(crate) passphrase_prompt: bool,
    /// Export unencrypted files into a directory (allowed only when credentials are OFF and scan finds zero secrets).
    #[arg(long)]
    pub(crate) plain_dir: bool,
    /// Explicitly include Tier-1 credential files in an `age`-encrypted export.
    #[arg(long)]
    pub(crate) include_credentials: bool,
    /// Secondary explicit confirmation required alongside `--include-credentials`.
    #[arg(long)]
    pub(crate) confirm_credentials: bool,
    /// Validate policy and report planned export metadata without writing output.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Emit `wire/v1` JSON envelope on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `bak import`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flags mirror frozen import contract"
)]
#[derive(Debug, Args)]
pub(crate) struct ImportArgs {
    /// Path to the `age`-encrypted `bak` bundle file.
    pub(crate) path: PathBuf,
    /// Path to an `age` private identity file.
    #[arg(long, conflicts_with_all = ["passphrase_stdin", "passphrase_prompt"])]
    pub(crate) identity: Option<PathBuf>,
    /// Read decryption passphrase from stdin (never passed on argv).
    #[arg(long, conflicts_with_all = ["identity", "passphrase_prompt"])]
    pub(crate) passphrase_stdin: bool,
    /// Prompt interactively for the decryption passphrase without echo.
    #[arg(long, conflicts_with_all = ["identity", "passphrase_stdin"])]
    pub(crate) passphrase_prompt: bool,
    /// Explicitly allow importing credential-flagged entries from the bundle.
    #[arg(long)]
    pub(crate) include_credentials: bool,
    /// Restrict import to one or more agent harness slugs (repeatable).
    #[arg(long = "agent")]
    pub(crate) agents: Vec<String>,
    /// Decrypt, verify, and emit a preview token without modifying live files.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// One-time confirmation token minted by `bak import --dry-run`.
    #[arg(long)]
    pub(crate) confirm_token: Option<String>,
    /// Emit `wire/v1` JSON envelope on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `bak doctor`.
#[derive(Debug, Args)]
pub(crate) struct DoctorArgs {
    /// Emit `wire/v1` JSON envelope on stdout.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `bak init`.
#[derive(Debug, Args)]
pub(crate) struct InitArgs {
    /// Preview only; never create store or install scheduler.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Explicitly consent to initializing the store and installing the native scheduler.
    #[arg(long)]
    pub(crate) yes: bool,
    /// Snapshot cadence for the native scheduler.
    #[arg(long, value_enum, default_value_t = IntervalArg::M15)]
    pub(crate) interval: IntervalArg,
    /// Validated scheduler profile slug (`^[a-z0-9][a-z0-9_-]{0,31}$`).
    #[arg(long, default_value = "default")]
    pub(crate) slug: String,
    /// Emit `wire/v1` JSON envelope on stdout (read-only unless `--yes` is also passed).
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `bak mcp`.
#[cfg(feature = "mcp")]
#[derive(Debug, Args)]
pub(crate) struct McpArgs {
    /// Enable the destructive `bak_restore` MCP tool (still requires preview `confirm_token`).
    #[arg(long)]
    pub(crate) allow_restore: bool,
}

/// Supported cadence values for `bak schedule install --interval`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum IntervalArg {
    /// Every 5 minutes.
    #[value(name = "5m")]
    M5,
    /// Every 15 minutes.
    #[default]
    #[value(name = "15m")]
    M15,
    /// Every 30 minutes.
    #[value(name = "30m")]
    M30,
    /// Once per hour.
    #[value(name = "1h")]
    H1,
}

/// Subcommands under `bak schedule`.
#[derive(Debug, Subcommand)]
pub(crate) enum ScheduleCommand {
    /// Install or update the native OS background snapshot timer.
    Install {
        /// Snapshot cadence.
        #[arg(long, value_enum, default_value_t = IntervalArg::M15)]
        interval: IntervalArg,
        /// Validated profile slug (`^[a-z0-9][a-z0-9_-]{0,31}$`).
        #[arg(long, default_value = "default")]
        profile: String,
        /// Emit `wire/v1` JSON envelope on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Remove the managed native OS background snapshot timer.
    Remove {
        /// Validated profile slug.
        #[arg(long, default_value = "default")]
        profile: String,
        /// Emit `wire/v1` JSON envelope on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Inspect the managed native OS background snapshot timer.
    Status {
        /// Validated profile slug.
        #[arg(long, default_value = "default")]
        profile: String,
        /// Emit `wire/v1` JSON envelope on stdout.
        #[arg(long)]
        json: bool,
    },
}

/// Agent identifiers accepted by `bak hook`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum HookAgentArg {
    /// Claude Code hook schema.
    Claude,
    /// `OpenCode` hook shim schema.
    Opencode,
    /// Codex CLI hook schema.
    Codex,
    /// Gemini CLI hook schema.
    Gemini,
}

/// Subcommands under `bak hook`.
#[derive(Debug, Subcommand)]
pub(crate) enum HookCommand {
    /// Fast-path synchronous pre-edit checkpoint hook reading harness JSON on stdin.
    PreEdit(HookEventArgs),
    /// Fast-path synchronous post-edit checkpoint hook reading harness JSON on stdin.
    PostEdit(HookEventArgs),
    /// Print clean hook configuration snippets for supported agents.
    Install {
        /// Limit snippet output to a single agent.
        #[arg(long, value_enum)]
        agent: Option<HookAgentArg>,
        /// Emit `wire/v1` JSON envelope on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Report hook integration settings and active debounce windows.
    Status {
        /// Emit `wire/v1` JSON envelope on stdout.
        #[arg(long)]
        json: bool,
    },
}

/// Shared flags for `bak hook pre-edit` and `bak hook post-edit`.
#[derive(Debug, Args)]
pub(crate) struct HookEventArgs {
    /// Harness invoking the hook.
    #[arg(long, value_enum)]
    pub(crate) agent: Option<HookAgentArg>,
    /// Exit `2` with `{"decision":"block",...}` if snapshotting a watched config fails.
    #[arg(long)]
    pub(crate) fail_closed: bool,
    /// Emit `wire/v1` JSON envelope on non-allow/error output when applicable.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Subcommands under `bak config`.
#[derive(Debug, Subcommand)]
pub(crate) enum ConfigCommand {
    /// Display all allowlisted settings (strictly read-only).
    Show {
        /// Emit `wire/v1` JSON envelope on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Read a single allowlisted setting (strictly read-only).
    Get {
        /// Setting key (`include_credentials`, `debounce_seconds`, `volatile_debounce_seconds`, `symlink_policy`).
        key: String,
        /// Emit `wire/v1` JSON envelope on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Update a single allowlisted setting in `bak/v2/config.toml`.
    Set {
        /// Setting key.
        key: String,
        /// New setting value.
        value: String,
        /// Emit `wire/v1` JSON envelope on stdout.
        #[arg(long)]
        json: bool,
    },
}
