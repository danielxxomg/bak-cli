//! Synchronous CLI composition root for `bak` v2.

use std::io::{self, Write};
use std::process::ExitCode;

/// Runs the CLI scaffold and returns a stable process exit code.
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args, &mut io::stdout(), &mut io::stderr()) {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(io::stderr(), "error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String], out: &mut impl Write, err: &mut impl Write) -> io::Result<ExitCode> {
    let mcp_enabled = cfg!(feature = "mcp");
    match args {
        [] => {
            writeln!(
                out,
                "bak {} (v2 scaffold, mcp={mcp_enabled})",
                bak_core::VERSION
            )?;
            writeln!(out, "use `bak --help` for usage")?;
            Ok(ExitCode::SUCCESS)
        }
        [flag] if flag == "--version" || flag == "-V" || flag == "version" => {
            writeln!(out, "bak {}", bak_core::VERSION)?;
            Ok(ExitCode::SUCCESS)
        }
        [flag] if flag == "--help" || flag == "-h" => {
            writeln!(
                out,
                "bak {} — cross-OS AI agent config history & encrypted bundles",
                bak_core::VERSION
            )?;
            writeln!(out, "usage: bak [version | --version | --help]")?;
            Ok(ExitCode::SUCCESS)
        }
        [flag, ..] => {
            writeln!(err, "error: unknown command '{flag}' (run `bak --help`)")?;
            Ok(ExitCode::from(2))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::run;
    use std::process::ExitCode;

    #[test]
    fn version_flag_prints_package_version() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&["--version".to_owned()], &mut out, &mut err).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(String::from_utf8(out).unwrap().contains(bak_core::VERSION));
        assert_eq!(err, [] as [u8; 0]);
    }

    #[test]
    fn unknown_command_exits_with_usage_code() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&["nope".to_owned()], &mut out, &mut err).unwrap();
        assert_eq!(code, ExitCode::from(2));
        assert_eq!(out, [] as [u8; 0]);
        assert!(String::from_utf8(err).unwrap().contains("unknown command"));
    }

    #[test]
    fn all_library_crates_share_workspace_version() {
        assert_eq!(bak_core::VERSION, bak_cas::VERSION);
        assert_eq!(bak_core::VERSION, bak_os::VERSION);
        #[cfg(feature = "mcp")]
        assert_eq!(bak_core::VERSION, bak_mcp::VERSION);
    }
}
