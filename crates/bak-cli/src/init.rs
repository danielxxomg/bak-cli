//! Non-destructive, idempotent `bak init` onboarding wizard.
//!
//! Never writes to any agent configuration file or legacy `~/.config/bak/`.
//! Store initialization and native scheduler installation run only when
//! explicit consent (`--yes`, or interactive confirmation outside `--dry-run`
//! and `--json`) is given.

use std::io::{self, BufRead, Write};

use bak_core::{ProfileSlug, ScheduleInterval, ScheduleStatus, Scheduler};

use crate::app::{AppContext, SchedulerMeta};
use crate::ops::{HookAgent, build_hook_snippet, hook_snippet_outcome_to_wire};
use crate::wire::{CliError, CommandOutput, ErrorCode, HookSnippetWire, InitData};

const MCP_SNIPPET: &str = r#"{"mcpServers":{"bak":{"command":"bak","args":["mcp"]}}}"#;

/// Plain delivery-agnostic input for `bak init`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "plain DTO mirrors init CLI mode flags"
)]
#[derive(Debug, Clone)]
pub(crate) struct InitInput {
    /// Preview-only mode (never mutates store or scheduler).
    pub(crate) dry_run: bool,
    /// Explicit non-interactive consent to initialize store and install scheduler.
    pub(crate) yes: bool,
    /// Suppress interactive prompting (e.g. `--json`).
    pub(crate) json: bool,
    /// Requested snapshot cadence.
    pub(crate) interval: ScheduleInterval,
    /// Cadence in seconds matching `interval`.
    pub(crate) interval_seconds: u64,
    /// Scheduler profile slug.
    pub(crate) slug: String,
    /// Whether stdin/stdout are interactive TTYs.
    pub(crate) interactive_tty: bool,
}

/// Runs `bak init`, injecting `scheduler` and `exe_path` so unit tests stay fully isolated.
///
/// # Errors
///
/// Returns [`CliError`] on invalid profile slug, unreadable config, store creation failure,
/// or scheduler installation error when consent was granted.
pub(crate) fn run_init<S: Scheduler>(
    ctx: &AppContext,
    input: &InitInput,
    scheduler: &S,
    exe_path: Option<&str>,
    now_unix: i64,
) -> Result<CommandOutput<InitData>, CliError> {
    let slug = ProfileSlug::parse(&input.slug)
        .map_err(|err| CliError::validation(format!("init slug: {err}")))?;
    let config = ctx.load_config_readonly()?;
    let detected_agents = crate::collect::detect_tracked_agents(&ctx.paths, &ctx.env_overrides);
    let mut warnings = Vec::new();
    if let Some(warning) = AppContext::credential_warning_at(&config, now_unix) {
        warnings.push(warning);
    }
    if ctx.paths.v1_legacy_config_hint.exists() {
        warnings.push("legacy bak v1 config detected; left untouched".to_owned());
    }

    let hook_snippets = collect_hook_snippets(&detected_agents);
    let sched_status = scheduler.status(&slug).unwrap_or(ScheduleStatus::Unknown);
    let already_installed = matches!(sched_status, ScheduleStatus::Installed { .. });
    let status_unknown = matches!(sched_status, ScheduleStatus::Unknown);

    let consent = if input.dry_run {
        false
    } else if input.yes {
        true
    } else if input.json || !input.interactive_tty {
        false
    } else {
        prompt_confirm(&slug, input.interval_seconds)
    };

    let mut store_ready = ctx.paths.store_dir.exists();
    let mut did_mutate = false;
    if consent && !store_ready {
        let _ = ctx.ensure_store()?;
        store_ready = true;
        did_mutate = true;
    }

    let scheduler_action = if already_installed {
        if matches!(
            sched_status,
            ScheduleStatus::Installed { enabled: false, .. }
        ) {
            warnings.push(
                "scheduler is installed but disabled; run `bak schedule install` to activate it"
                    .to_owned(),
            );
        }
        "already-installed"
    } else if consent {
        if status_unknown {
            return Err(CliError::new(
                ErrorCode::IoError,
                "init: scheduler status is unknown; refusing to overwrite existing schedule",
                false,
                Some(
                    "run `bak schedule status` to inspect the scheduler before retrying `bak init --yes`"
                        .to_owned(),
                ),
            ));
        }
        let exe = exe_path.ok_or_else(|| {
            CliError::env_missing(
                "init: resolve current executable failed",
                Some("invoke `bak` from a stable installed path and retry".to_owned()),
            )
        })?;
        let _ = ctx.ensure_store()?;
        store_ready = true;
        scheduler
            .install(&slug, input.interval, exe)
            .map_err(|err| CliError::from(bak_core::CoreError::Scheduler(err)))?;
        let _ = ctx.write_scheduler_meta(&SchedulerMeta {
            interval_seconds: Some(input.interval_seconds),
            last_run_unix: None,
        });
        did_mutate = true;
        "installed"
    } else {
        if status_unknown {
            warnings.push(
                "scheduler status is unknown; inspect with `bak schedule status` before running `bak init --yes`"
                    .to_owned(),
            );
        }
        if input.dry_run {
            warnings.push("dry-run only: pass --yes to initialize store and scheduler".to_owned());
        } else if input.json && !input.yes {
            warnings.push("json read-only preview: pass --yes to install scheduler".to_owned());
        }
        "skipped"
    };

    Ok(CommandOutput::with_warnings(
        InitData {
            dry_run: input.dry_run || !did_mutate,
            detected_agents,
            store_ready,
            scheduler_action,
            hook_snippets,
            mcp_snippet: MCP_SNIPPET.to_owned(),
            warnings: warnings.clone(),
        },
        warnings,
    ))
}

fn collect_hook_snippets(detected_agents: &[String]) -> Vec<HookSnippetWire> {
    let mut snippets = Vec::new();
    for (id, agent) in [
        ("claude", HookAgent::Claude),
        ("opencode", HookAgent::Opencode),
        ("codex", HookAgent::Codex),
        ("gemini", HookAgent::Gemini),
    ] {
        if detected_agents.is_empty() || detected_agents.iter().any(|a| a == id) {
            snippets.push(hook_snippet_outcome_to_wire(build_hook_snippet(agent)));
        }
    }
    snippets
}

fn prompt_confirm(slug: &ProfileSlug, interval_seconds: u64) -> bool {
    let mut stderr = io::stderr().lock();
    let _ = write!(
        stderr,
        "Initialize bak store and install scheduler '{}' ({}s)? [y/N]: ",
        slug.as_str(),
        interval_seconds
    );
    let _ = stderr.flush();
    drop(stderr);
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use bak_os::test_util::FakeScheduler;
    use bak_os::{EnvPaths, OsFs};
    use tempfile::TempDir;

    use super::*;

    fn test_ctx(temp: &TempDir) -> AppContext {
        let root = temp.path();
        let home_dir = root.join("home");
        let config_root = root.join("config");
        let data_root = root.join("data");
        let state_root = root.join("state");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        AppContext {
            paths: EnvPaths {
                platform: bak_core::OsPlatform::Linux,
                config_file: config_root.join("bak/v2/config.toml"),
                store_dir: data_root.join("bak/v2/store"),
                state_dir: state_root.join("bak/v2"),
                v1_legacy_config_hint: config_root.join("bak/config.json"),
                home_dir,
                config_root,
                data_root,
                state_root,
            },
            env_overrides: Vec::new(),
            fs: OsFs::new(),
        }
    }

    #[test]
    fn init_dry_run_and_json_without_yes_never_mutate_disk_or_scheduler() {
        let temp = TempDir::new().unwrap();
        let ctx = test_ctx(&temp);
        let claude_dir = ctx.paths.home_dir.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let agent_cfg = claude_dir.join("settings.json");
        fs::write(&agent_cfg, r#"{"theme":"dark"}"#).unwrap();

        let fake = FakeScheduler::new();
        let out = run_init(
            &ctx,
            &InitInput {
                dry_run: false,
                yes: false,
                json: true,
                interval: ScheduleInterval::Minutes(15),
                interval_seconds: 900,
                slug: "default".to_owned(),
                interactive_tty: false,
            },
            &fake,
            Some("/usr/local/bin/bak"),
            1_766_664_000,
        )
        .unwrap();

        assert!(out.data.dry_run);
        assert!(!out.data.store_ready);
        assert_eq!(out.data.scheduler_action, "skipped");
        assert!(!ctx.paths.store_dir.exists());
        assert!(
            fake.calls()
                .iter()
                .all(|c| { matches!(c, bak_os::test_util::SchedulerCall::Status { .. }) })
        );
        assert_eq!(out.data.detected_agents, vec!["claude".to_owned()]);
        assert!(out.data.hook_snippets.iter().any(|s| s.agent == "claude"));
        assert!(out.data.mcp_snippet.contains("\"mcp\""));
        assert_eq!(
            fs::read_to_string(&agent_cfg).unwrap(),
            r#"{"theme":"dark"}"#
        );
    }

    #[test]
    fn init_yes_initializes_store_installs_scheduler_and_stays_idempotent() {
        let temp = TempDir::new().unwrap();
        let ctx = test_ctx(&temp);
        let fake = FakeScheduler::new();
        let input = InitInput {
            dry_run: false,
            yes: true,
            json: true,
            interval: ScheduleInterval::Minutes(15),
            interval_seconds: 900,
            slug: "default".to_owned(),
            interactive_tty: false,
        };

        let first = run_init(
            &ctx,
            &input,
            &fake,
            Some("/usr/local/bin/bak"),
            1_766_664_000,
        )
        .unwrap();
        assert!(!first.data.dry_run);
        assert!(first.data.store_ready);
        assert_eq!(first.data.scheduler_action, "installed");
        assert!(ctx.paths.store_dir.exists());
        assert_eq!(
            ctx.read_scheduler_meta().unwrap().interval_seconds,
            Some(900)
        );

        let second = run_init(
            &ctx,
            &input,
            &fake,
            Some("/usr/local/bin/bak"),
            1_766_664_001,
        )
        .unwrap();
        assert_eq!(second.data.scheduler_action, "already-installed");
        assert!(second.data.dry_run);
    }

    #[test]
    fn init_should_handle_unknown_status_missing_store_and_readonly_installed() {
        let temp = TempDir::new().unwrap();
        let ctx = test_ctx(&temp);
        let slug = ProfileSlug::parse("default").unwrap();

        // T07: unknown status blocks consented install without overwriting scheduler.
        let unknown_fake = FakeScheduler::new();
        unknown_fake.set_status(ScheduleStatus::Unknown);
        let err = run_init(
            &ctx,
            &InitInput {
                dry_run: false,
                yes: true,
                json: true,
                interval: ScheduleInterval::Minutes(15),
                interval_seconds: 900,
                slug: slug.as_str().to_owned(),
                interactive_tty: false,
            },
            &unknown_fake,
            Some("/usr/local/bin/bak"),
            1_766_664_000,
        )
        .unwrap_err();
        assert!(err.message.contains("unknown"));

        // T09: read-only --json with already-installed disabled scheduler reports dry_run=true + warning.
        let temp2 = TempDir::new().unwrap();
        let ctx2 = test_ctx(&temp2);
        let installed_fake = FakeScheduler::new();
        installed_fake.set_status(ScheduleStatus::Installed {
            enabled: false,
            interval: Some(ScheduleInterval::Minutes(15)),
        });
        let ro = run_init(
            &ctx2,
            &InitInput {
                dry_run: false,
                yes: false,
                json: true,
                interval: ScheduleInterval::Minutes(15),
                interval_seconds: 900,
                slug: slug.as_str().to_owned(),
                interactive_tty: false,
            },
            &installed_fake,
            Some("/usr/local/bin/bak"),
            1_766_664_000,
        )
        .unwrap();
        assert!(ro.data.dry_run);
        assert_eq!(ro.data.scheduler_action, "already-installed");
        assert!(!ro.data.store_ready);
        assert!(ro.warnings.iter().any(|w| w.contains("disabled")));

        // T08: --yes ensures missing store even when scheduler is already installed.
        let yes = run_init(
            &ctx2,
            &InitInput {
                dry_run: false,
                yes: true,
                json: true,
                interval: ScheduleInterval::Minutes(15),
                interval_seconds: 900,
                slug: slug.as_str().to_owned(),
                interactive_tty: false,
            },
            &installed_fake,
            Some("/usr/local/bin/bak"),
            1_766_664_001,
        )
        .unwrap();
        assert!(!yes.data.dry_run);
        assert!(yes.data.store_ready);
        assert_eq!(yes.data.scheduler_action, "already-installed");
    }

    #[test]
    fn init_should_reject_invalid_slug() {
        let temp = TempDir::new().unwrap();
        let ctx = test_ctx(&temp);
        let fake = FakeScheduler::new();
        let err = run_init(
            &ctx,
            &InitInput {
                dry_run: true,
                yes: false,
                json: true,
                interval: ScheduleInterval::Minutes(15),
                interval_seconds: 900,
                slug: "../bad".to_owned(),
                interactive_tty: false,
            },
            &fake,
            Some("/usr/local/bin/bak"),
            1_766_664_000,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), std::process::ExitCode::from(2));
    }
}
