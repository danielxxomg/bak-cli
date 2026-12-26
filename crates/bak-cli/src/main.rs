//! Synchronous CLI composition root for `bak` v2.
//!
//! `tokio` and `rmcp` are never initialized outside `bak mcp`. All tracing
//! output writes strictly to `stderr` so `--json` envelopes and MCP stdio stay clean.

mod app;
mod cli;
mod collect;
mod format;
#[cfg(feature = "mcp")]
mod mcp_adapter;
mod ops;
mod wire;

use std::io::{self, Write};
use std::process::ExitCode;

use clap::{CommandFactory, Parser};
use serde::Serialize;

use crate::app::AppContext;
use crate::cli::{Cli, Command, ConfigCommand, HookCommand, ScheduleCommand};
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

    match command {
        Command::Version => {
            let _ = writeln!(io::stdout().lock(), "bak {}", bak_core::VERSION);
            ExitCode::SUCCESS
        }
        Command::Status(args) => finish("status", args.json, ops::run_status(&ctx), |out, data| {
            format::write_status(out, data)
        }),
        Command::Snap(args) => finish(
            "snap",
            args.json,
            ops::run_snap(&ctx, &args),
            |out, data| format::write_snap(out, data),
        ),
        Command::List(args) => finish(
            "list",
            args.json,
            ops::run_list(&ctx, &args),
            |out, data| format::write_list(out, data),
        ),
        Command::Diff(args) => finish(
            "diff",
            args.json,
            ops::run_diff(&ctx, &args, false),
            |out, data| format::write_diff(out, data),
        ),
        Command::Restore(args) => finish(
            "restore",
            args.json,
            ops::run_restore(&ctx, &args),
            |out, data| format::write_restore(out, data),
        ),
        Command::Undo(args) => finish(
            "undo",
            args.json,
            ops::run_undo(&ctx, &args),
            |out, data| format::write_restore(out, data),
        ),
        Command::Export(args) => finish(
            "export",
            args.json,
            ops::run_export(&ctx, &args),
            |out, data| format::write_export(out, data),
        ),
        Command::Import(args) => finish(
            "import",
            args.json,
            ops::run_import(&ctx, &args),
            |out, data| format::write_restore(out, data),
        ),
        Command::Doctor(args) => finish(
            "doctor",
            args.json,
            Ok(ops::run_doctor(&ctx)),
            |out, data| format::write_doctor(out, data),
        ),
        #[cfg(feature = "mcp")]
        Command::Mcp(args) => match mcp_adapter::run_mcp(ctx, args.allow_restore) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                let _ = writeln!(io::stderr().lock(), "error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Schedule { command } => {
            let json = match &command {
                ScheduleCommand::Install { json, .. }
                | ScheduleCommand::Remove { json, .. }
                | ScheduleCommand::Status { json, .. } => *json,
            };
            finish(
                "schedule",
                json,
                ops::run_schedule(&ctx, &command),
                |out, data| format::write_schedule(out, data),
            )
        }
        Command::Hook { command } => match command {
            HookCommand::PreEdit(args) | HookCommand::PostEdit(args) => {
                let (decision, code) = ops::run_hook_event(&ctx, &args);
                let _ = write_json_line(&decision);
                ExitCode::from(code)
            }
            HookCommand::Install { json, .. } | HookCommand::Status { json } => finish(
                "hook",
                json,
                ops::run_hook_info(&ctx, &command),
                |out, data| format::write_hook_info(out, data),
            ),
        },
        Command::Config { command } => {
            let json = match &command {
                ConfigCommand::Show { json }
                | ConfigCommand::Get { json, .. }
                | ConfigCommand::Set { json, .. } => *json,
            };
            finish(
                "config",
                json,
                ops::run_config(&ctx, &command),
                |out, data| format::write_config(out, data),
            )
        }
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
        Some("schedule") => "schedule",
        Some("hook") => "hook",
        Some("config") => "config",
        _ => "status",
    }
}
