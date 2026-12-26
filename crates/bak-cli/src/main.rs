//! Synchronous CLI composition root for `bak` v2.
//!
//! `tokio` and `rmcp` are never initialized outside `bak mcp`. All tracing
//! output writes strictly to `stderr` so `--json` envelopes and MCP stdio stay clean.

mod app;
mod cli;
mod collect;
mod doctor_checks;
mod format;
mod init;
#[cfg(feature = "mcp")]
mod mcp_adapter;
mod ops;
#[cfg(feature = "ui")]
mod tui;
mod wire;

use std::io::{self, Write};
use std::process::ExitCode;

use bak_cas::AgeCipher;
use bak_core::{ScheduleInterval, SnapshotReason};
use clap::{CommandFactory, Parser};
use serde::Serialize;

use crate::app::AppContext;
use crate::cli::{
    Cli, Command, ConfigCommand, HookAgentArg, HookCommand, IntervalArg, ReasonArg, ScheduleCommand,
};
use crate::ops::{
    ConfigAction, ConfigInput, DiffInput, DiffTargetInput, ExportInput, HookAgent, HookEventInput,
    HookInfoInput, ImportInput, ListInput, RestoreConfirmInput, RestorePreviewInput,
    ScheduleAction, ScheduleInput, SnapInput, UndoInput,
};
use crate::wire::{CliError, CommandOutput, Envelope, ErrorBody, ErrorCode};

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().collect();
    let is_hook_fast = raw_args.get(1).is_some_and(|arg| arg == "hook")
        && raw_args
            .get(2)
            .is_some_and(|sub| sub == "pre-edit" || sub == "post-edit");

    if !is_hook_fast || std::env::var_os("RUST_LOG").is_some() {
        init_tracing();
    }

    let cli = match Cli::try_parse_from(&raw_args) {
        Ok(parsed) => parsed,
        Err(err) => {
            let code = err.exit_code();
            if code == 0 {
                let _ = write!(io::stdout().lock(), "{err}");
                return ExitCode::SUCCESS;
            }
            if raw_args.iter().any(|arg| arg == "--json") {
                let cmd = infer_json_command(&raw_args);
                let detail = err
                    .to_string()
                    .lines()
                    .next()
                    .unwrap_or("invalid command-line arguments")
                    .trim_start_matches("error: ")
                    .to_owned();
                let body = ErrorBody {
                    code: ErrorCode::ValidationError,
                    message: detail,
                    retryable: false,
                    hint: Some("run `bak --help` for usage".to_owned()),
                };
                let _ = write_json_line(&Envelope::err(cmd, body, Vec::new()));
            } else {
                let _ = write!(io::stderr().lock(), "{err}");
            }
            return ExitCode::from(2);
        }
    };

    dispatch(cli)
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(filter)
        .with_target(false)
        .without_time()
        .try_init();
}

#[expect(
    clippy::too_many_lines,
    reason = "top-level CLI subcommand dispatch table"
)]
fn dispatch(cli: Cli) -> ExitCode {
    let Some(command) = cli.command else {
        let mut out = io::stdout().lock();
        let _ = Cli::command().write_help(&mut out);
        let _ = writeln!(out);
        return ExitCode::SUCCESS;
    };

    let ctx = match AppContext::from_process() {
        Ok(ctx) => ctx,
        Err(err) => return emit_error("status", false, &err),
    };
    let now_unix = AppContext::now_unix();

    match command {
        Command::Version => {
            let _ = writeln!(io::stdout().lock(), "bak {}", bak_core::VERSION);
            ExitCode::SUCCESS
        }
        Command::Status(args) => finish(
            "status",
            args.json,
            ops::use_case_status(&ctx, now_unix)
                .map(|out| out.into_command_output(ops::status_outcome_to_wire)),
            |out, data| format::write_status(out, data),
        ),
        Command::Snap(args) => {
            let input = SnapInput {
                label: args.label,
                reason: map_reason(args.reason),
                if_changed: args.if_changed,
            };
            finish(
                "snap",
                args.json,
                ops::use_case_snap(&ctx, &input, now_unix)
                    .map(|out| out.into_command_output(ops::snap_outcome_to_wire)),
                |out, data| format::write_snap(out, data),
            )
        }
        Command::List(args) => {
            let input = ListInput {
                limit: args.limit,
                cursor: args.cursor,
                agent: args.agent,
            };
            finish(
                "list",
                args.json,
                ops::use_case_list(&ctx, &input)
                    .map(|out| out.into_command_output(ops::list_outcome_to_wire)),
                |out, data| format::write_list(out, data),
            )
        }
        Command::Diff(args) => {
            use std::io::IsTerminal as _;
            let interactive_tty = !args.json && io::stdout().is_terminal();
            let input = DiffInput {
                from: args.from.as_deref().map(|raw| {
                    if raw == "live" {
                        DiffTargetInput::Live
                    } else {
                        DiffTargetInput::Snapshot(raw.to_owned())
                    }
                }),
                to: match args.to.as_deref() {
                    None | Some("live") => DiffTargetInput::Live,
                    Some(raw) => DiffTargetInput::Snapshot(raw.to_owned()),
                },
                path: args.path,
                stat_only: args.stat,
                max_lines: args.max_lines,
                show_secrets: args.show_secrets,
                interactive_tty,
            };
            finish(
                "diff",
                args.json,
                ops::use_case_diff(&ctx, &input)
                    .map(|out| out.into_command_output(ops::diff_outcome_to_wire)),
                |out, data| format::write_diff(out, data),
            )
        }
        Command::Restore(args) => {
            let res = if args.dry_run || args.confirm_token.is_none() {
                ops::use_case_restore_dry_run(
                    &ctx,
                    &RestorePreviewInput {
                        snapshot_id: args.snapshot_id,
                        paths: args.paths,
                    },
                    now_unix,
                )
            } else {
                ops::use_case_restore_confirm(
                    &ctx,
                    &RestoreConfirmInput {
                        snapshot_id: args.snapshot_id,
                        paths: args.paths,
                        confirm_token: args.confirm_token.unwrap_or_default(),
                    },
                    now_unix,
                )
            };
            finish(
                "restore",
                args.json,
                res.map(|out| out.into_command_output(ops::restore_outcome_to_wire)),
                |out, data| format::write_restore(out, data),
            )
        }
        Command::Undo(args) => {
            let input = UndoInput {
                dry_run: args.dry_run,
                confirm_token: args.confirm_token,
            };
            finish(
                "undo",
                args.json,
                ops::use_case_undo(&ctx, &input, now_unix)
                    .map(|out| out.into_command_output(ops::restore_outcome_to_wire)),
                |out, data| format::write_restore(out, data),
            )
        }
        Command::Export(args) => {
            let cipher = AgeCipher::new();
            let input = ExportInput {
                out: args.out,
                to: args.to,
                recipient: args.recipient,
                passphrase_stdin: args.passphrase_stdin,
                passphrase_prompt: args.passphrase_prompt,
                plain_dir: args.plain_dir,
                include_credentials: args.include_credentials,
                confirm_credentials: args.confirm_credentials,
                dry_run: args.dry_run,
            };
            finish(
                "export",
                args.json,
                ops::use_case_export(&ctx, &input, &cipher, now_unix)
                    .map(|out| out.into_command_output(ops::export_outcome_to_wire)),
                |out, data| format::write_export(out, data),
            )
        }
        Command::Import(args) => {
            let cipher = AgeCipher::new();
            let input = ImportInput {
                path: args.path,
                identity: args.identity,
                passphrase_stdin: args.passphrase_stdin,
                passphrase_prompt: args.passphrase_prompt,
                include_credentials: args.include_credentials,
                dry_run: args.dry_run,
                confirm_token: args.confirm_token,
                agents: args.agents,
            };
            finish(
                "import",
                args.json,
                ops::use_case_import(&ctx, &input, &cipher, AppContext::now_unix)
                    .map(|out| out.into_command_output(ops::import_outcome_to_wire)),
                |out, data| format::write_import(out, data),
            )
        }
        Command::Doctor(args) => finish(
            "doctor",
            args.json,
            Ok(ops::use_case_doctor(&ctx, now_unix)
                .into_command_output(ops::doctor_outcome_to_wire)),
            |out, data| format::write_doctor(out, data),
        ),
        Command::Init(args) => {
            use std::io::IsTerminal as _;
            let (interval, interval_seconds) = map_interval(args.interval);
            let exe = std::env::current_exe().ok();
            let exe_str = exe.as_deref().and_then(|p| p.to_str());
            let scheduler = bak_os::NativeScheduler::for_paths(&ctx.paths);
            let interactive_tty = !args.json
                && !args.dry_run
                && io::stdin().is_terminal()
                && io::stderr().is_terminal();
            let input = init::InitInput {
                dry_run: args.dry_run,
                yes: args.yes,
                json: args.json,
                interval,
                interval_seconds,
                slug: args.slug,
                interactive_tty,
            };
            finish(
                "init",
                args.json,
                init::run_init(&ctx, &input, &scheduler, exe_str, now_unix),
                |out, data| format::write_init(out, data),
            )
        }
        #[cfg(feature = "mcp")]
        Command::Mcp(args) => match mcp_adapter::run_mcp(ctx, args.allow_restore) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                let _ = writeln!(io::stderr().lock(), "error: {err}");
                ExitCode::FAILURE
            }
        },
        #[cfg(feature = "ui")]
        Command::Ui => match tui::run_tui(&ctx) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => emit_error("ui", false, &err),
        },
        Command::Schedule { command } => {
            let (json, action) = match command {
                ScheduleCommand::Install {
                    interval,
                    profile,
                    json,
                } => {
                    let (sched_interval, interval_seconds) = map_interval(interval);
                    (
                        json,
                        ScheduleAction::Install {
                            interval: sched_interval,
                            interval_seconds,
                            profile,
                        },
                    )
                }
                ScheduleCommand::Remove { profile, json } => {
                    (json, ScheduleAction::Remove { profile })
                }
                ScheduleCommand::Status { profile, json } => {
                    (json, ScheduleAction::Status { profile })
                }
            };
            finish(
                "schedule",
                json,
                ops::use_case_schedule(&ctx, &ScheduleInput { action })
                    .map(|out| out.into_command_output(ops::schedule_outcome_to_wire)),
                |out, data| format::write_schedule(out, data),
            )
        }
        Command::Hook { command } => match command {
            HookCommand::PreEdit(args) | HookCommand::PostEdit(args) => {
                let (decision, code) = ops::use_case_hook_event(
                    &ctx,
                    &HookEventInput {
                        agent: args.agent.map(map_hook_agent),
                        fail_closed: args.fail_closed,
                    },
                    now_unix,
                );
                let _ = write_json_line(&ops::hook_decision_to_wire(decision.0, decision.1));
                ExitCode::from(code)
            }
            HookCommand::Install { agent, json } => finish(
                "hook",
                json,
                ops::use_case_hook_info(
                    &ctx,
                    &HookInfoInput::Install {
                        agent: agent.map(map_hook_agent),
                    },
                )
                .map(|out| out.into_command_output(ops::hook_info_outcome_to_wire)),
                |out, data| format::write_hook_info(out, data),
            ),
            HookCommand::Status { json } => finish(
                "hook",
                json,
                ops::use_case_hook_info(&ctx, &HookInfoInput::Status)
                    .map(|out| out.into_command_output(ops::hook_info_outcome_to_wire)),
                |out, data| format::write_hook_info(out, data),
            ),
        },
        Command::Config { command } => {
            let (json, action) = match command {
                ConfigCommand::Show { json } => (json, ConfigAction::Show),
                ConfigCommand::Get { key, json } => (json, ConfigAction::Get { key }),
                ConfigCommand::Set { key, value, json } => (json, ConfigAction::Set { key, value }),
            };
            finish(
                "config",
                json,
                ops::use_case_config(&ctx, &ConfigInput { action }, now_unix)
                    .map(|out| out.into_command_output(ops::config_outcome_to_wire)),
                |out, data| format::write_config(out, data),
            )
        }
    }
}

const fn map_reason(arg: ReasonArg) -> SnapshotReason {
    match arg {
        ReasonArg::Manual => SnapshotReason::Manual,
        ReasonArg::Scheduled => SnapshotReason::Scheduled,
        ReasonArg::Hook => SnapshotReason::Hook,
        ReasonArg::PreRestore => SnapshotReason::PreRestore,
        ReasonArg::PreExport => SnapshotReason::PreExport,
    }
}

const fn map_interval(arg: IntervalArg) -> (ScheduleInterval, u64) {
    match arg {
        IntervalArg::M5 => (ScheduleInterval::Minutes(5), 300),
        IntervalArg::M15 => (ScheduleInterval::Minutes(15), 900),
        IntervalArg::M30 => (ScheduleInterval::Minutes(30), 1800),
        IntervalArg::H1 => (ScheduleInterval::Hourly, 3600),
    }
}

const fn map_hook_agent(arg: HookAgentArg) -> HookAgent {
    match arg {
        HookAgentArg::Claude => HookAgent::Claude,
        HookAgentArg::Opencode => HookAgent::Opencode,
        HookAgentArg::Codex => HookAgent::Codex,
        HookAgentArg::Gemini => HookAgent::Gemini,
    }
}

fn finish<T, F>(
    command: &'static str,
    json: bool,
    result: Result<CommandOutput<T>, CliError>,
    write_human: F,
) -> ExitCode
where
    T: Serialize,
    F: FnOnce(&mut dyn Write, &T) -> io::Result<()>,
{
    match result {
        Ok(output) => {
            if json {
                let env = Envelope::ok(command, output.data, output.warnings);
                if write_json_line(&env).is_err() {
                    return ExitCode::FAILURE;
                }
            } else {
                let mut err = io::stderr().lock();
                let _ = format::write_warnings(&mut err, &output.warnings);
                drop(err);
                let mut out = io::stdout().lock();
                if write_human(&mut out, &output.data).is_err() {
                    return ExitCode::FAILURE;
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => emit_error(command, json, &err),
    }
}

fn emit_error(command: &'static str, json: bool, err: &CliError) -> ExitCode {
    if json {
        let env = Envelope::err(command, err.to_body(), Vec::new());
        let _ = write_json_line(&env);
    } else {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "error: {}", err.message);
        if let Some(ref hint) = err.hint {
            let _ = writeln!(stderr, "hint: {hint}");
        }
    }
    err.exit_code()
}

fn write_json_line<T: Serialize>(value: &T) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let encoded = serde_json::to_string(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    writeln!(out, "{encoded}")?;
    out.flush()
}

fn infer_json_command(raw_args: &[String]) -> &'static str {
    match raw_args.get(1).map(String::as_str) {
        Some("snap") => "snap",
        Some("list") => "list",
        Some("diff") => "diff",
        Some("restore") => "restore",
        Some("undo") => "undo",
        Some("export") => "export",
        Some("import") => "import",
        Some("doctor") => "doctor",
        Some("init") => "init",
        Some("schedule") => "schedule",
        Some("hook") => "hook",
        Some("config") => "config",
        _ => "status",
    }
}
