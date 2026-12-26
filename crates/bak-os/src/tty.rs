//! Echo-free interactive terminal passphrase prompting with RAII mode restoration.
//!
//! Prompts are written strictly to `stderr` so `stdout` (including `--json`
//! envelopes and MCP stdio) remains unpolluted. On Unix, echo suppression uses
//! safe `rustix::termios` calls with zero `unsafe`. On Windows, it uses scoped
//! Win32 console-mode calls (`GetStdHandle`, `GetConsoleMode`, `SetConsoleMode`)
//! guarded by an RAII [`Drop`] implementation so terminal echo is restored even
//! during panic unwind.

use std::fmt;
use std::io::{self, BufRead, IsTerminal, Read, Write};

use zeroize::Zeroizing;

/// Maximum passphrase length accepted by interactive prompts and stdin reads.
pub const MAX_PASSPHRASE_BYTES: usize = 4096;

/// Typed errors returned while prompting for or validating a passphrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtyError {
    /// Standard input is not attached to an interactive terminal.
    NotATerminal,
    /// The entered passphrase was empty after stripping trailing line endings.
    EmptyPassphrase,
    /// The entered passphrase exceeded the configured byte limit.
    TooLong {
        /// Maximum permitted passphrase length in bytes.
        max_bytes: usize,
    },
    /// Confirmation input did not match the initial passphrase.
    Mismatch,
    /// Underlying terminal or stream I/O failure without leaking secret bytes.
    Io {
        /// Redacted operation context.
        context: String,
    },
}

impl fmt::Display for TtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotATerminal => f.write_str(
                "read passphrase: stdin is not an interactive terminal; use --passphrase-stdin",
            ),
            Self::EmptyPassphrase => f.write_str("read passphrase: passphrase must not be empty"),
            Self::TooLong { max_bytes } => {
                write!(
                    f,
                    "read passphrase: passphrase exceeds {max_bytes}-byte limit"
                )
            }
            Self::Mismatch => f.write_str("read passphrase: passphrases do not match"),
            Self::Io { context } => write!(f, "read passphrase failed: {context}"),
        }
    }
}

impl std::error::Error for TtyError {}

#[cfg(unix)]
mod platform {
    use std::io;

    use rustix::io::Errno;
    use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};

    use super::TtyError;

    pub(super) struct EchoGuard {
        original: Termios,
        restore_needed: bool,
    }

    impl EchoGuard {
        pub(super) fn suppress(stdin: &io::Stdin) -> Result<Self, TtyError> {
            let original = tcgetattr(stdin).map_err(|err| {
                if err == Errno::NOTTY {
                    TtyError::NotATerminal
                } else {
                    TtyError::Io {
                        context: format!("read terminal mode ({:?})", io::Error::from(err).kind()),
                    }
                }
            })?;
            let mut hidden = original.clone();
            let restore_needed = hidden.local_modes.contains(LocalModes::ECHO);
            if restore_needed {
                hidden.local_modes.remove(LocalModes::ECHO);
                tcsetattr(stdin, OptionalActions::Now, &hidden).map_err(|err| TtyError::Io {
                    context: format!("disable terminal echo ({:?})", io::Error::from(err).kind()),
                })?;
            }
            Ok(Self {
                original,
                restore_needed,
            })
        }
    }

    impl Drop for EchoGuard {
        fn drop(&mut self) {
            if self.restore_needed {
                let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.original);
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::io;

    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
        SetConsoleMode,
    };

    use super::TtyError;

    pub(super) struct EchoGuard {
        handle: HANDLE,
        original_mode: CONSOLE_MODE,
        restore_needed: bool,
    }

    impl EchoGuard {
        pub(super) fn suppress(_stdin: &io::Stdin) -> Result<Self, TtyError> {
            // SAFETY: `GetStdHandle` returns the process-owned standard input handle;
            // ownership is not transferred and the handle must not be closed by the caller.
            #[expect(
                unsafe_code,
                reason = "querying Win32 stdin console handle requires GetStdHandle"
            )]
            let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return Err(TtyError::NotATerminal);
            }

            let mut original_mode: CONSOLE_MODE = 0;
            // SAFETY: `handle` is non-null and not INVALID_HANDLE_VALUE, and
            // `original_mode` is a valid writable stack `CONSOLE_MODE`.
            #[expect(
                unsafe_code,
                reason = "reading Win32 console mode requires GetConsoleMode"
            )]
            let got = unsafe { GetConsoleMode(handle, &raw mut original_mode) };
            if got == 0 {
                return Err(TtyError::NotATerminal);
            }

            let restore_needed = (original_mode & ENABLE_ECHO_INPUT) != 0;
            if restore_needed {
                let hidden_mode = original_mode & !ENABLE_ECHO_INPUT;
                // SAFETY: `handle` was verified as a console input handle by
                // `GetConsoleMode`, and `hidden_mode` clears only `ENABLE_ECHO_INPUT`.
                #[expect(
                    unsafe_code,
                    reason = "disabling Win32 console echo requires SetConsoleMode"
                )]
                let set = unsafe { SetConsoleMode(handle, hidden_mode) };
                if set == 0 {
                    return Err(TtyError::Io {
                        context: format!(
                            "disable console echo ({:?})",
                            io::Error::last_os_error().kind()
                        ),
                    });
                }
            }

            Ok(Self {
                handle,
                original_mode,
                restore_needed,
            })
        }
    }

    impl Drop for EchoGuard {
        fn drop(&mut self) {
            if self.restore_needed {
                // SAFETY: `self.handle` is the borrowed process stdin console handle
                // validated in `suppress`, and `self.original_mode` is its saved mode.
                #[expect(
                    unsafe_code,
                    reason = "restoring Win32 console echo in Drop requires SetConsoleMode"
                )]
                unsafe {
                    let _ = SetConsoleMode(self.handle, self.original_mode);
                }
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use std::io;

    use super::TtyError;

    pub(super) struct EchoGuard;

    impl EchoGuard {
        pub(super) fn suppress(_stdin: &io::Stdin) -> Result<Self, TtyError> {
            Err(TtyError::NotATerminal)
        }
    }
}

/// Reads a single passphrase line from `reader`, writing `prompt` to `writer`.
///
/// Strips one trailing `\n` or `\r\n` in place without copying the buffer.
///
/// # Errors
///
/// Returns [`TtyError`] on I/O failure, empty input, or length exceeding `max_bytes`.
pub fn read_passphrase_from<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>, TtyError> {
    writer
        .write_all(prompt.as_bytes())
        .and_then(|()| writer.flush())
        .map_err(|err| TtyError::Io {
            context: format!("write prompt ({:?})", err.kind()),
        })?;

    // Reserve up to max_bytes + CRLF + sentinel byte so bounded reads avoid reallocation.
    let prealloc = max_bytes.saturating_add(3).min(MAX_PASSPHRASE_BYTES + 3);
    let cap = (max_bytes as u64).saturating_add(3);
    let mut buf = Zeroizing::new(Vec::with_capacity(prealloc));
    let mut bounded = reader.take(cap);
    bounded
        .read_until(b'\n', &mut buf)
        .map_err(|err| TtyError::Io {
            context: format!("read input ({:?})", err.kind()),
        })?;

    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    if buf.len() > max_bytes {
        return Err(TtyError::TooLong { max_bytes });
    }
    if buf.is_empty() {
        return Err(TtyError::EmptyPassphrase);
    }
    Ok(buf)
}

/// Prompts twice using `reader`/`writer` and verifies both passphrases match.
///
/// # Errors
///
/// Returns [`TtyError::EmptyPassphrase`], [`TtyError::TooLong`],
/// [`TtyError::Mismatch`], or [`TtyError::Io`] on failure.
pub fn confirm_passphrase_from<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    first_prompt: &str,
    confirm_prompt: &str,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>, TtyError> {
    let first = read_passphrase_from(reader, writer, first_prompt, max_bytes)?;
    let second = read_passphrase_from(reader, writer, confirm_prompt, max_bytes)?;
    if !constant_time_eq(&first, &second) {
        return Err(TtyError::Mismatch);
    }
    Ok(first)
}

/// Prompts interactively on `stderr` and reads one passphrase from `stdin` without echo.
///
/// # Errors
///
/// Returns [`TtyError::NotATerminal`] when `stdin` is not a TTY, or another
/// [`TtyError`] on invalid input or terminal I/O failure.
pub fn prompt_passphrase(prompt: &str) -> Result<Zeroizing<Vec<u8>>, TtyError> {
    with_hidden_stdin(|reader, writer| {
        read_hidden_line(reader, writer, prompt, MAX_PASSPHRASE_BYTES)
    })
}

/// Prompts interactively twice on `stderr` without echo and verifies both entries match.
///
/// # Errors
///
/// Returns [`TtyError::NotATerminal`] when `stdin` is not a TTY,
/// [`TtyError::Mismatch`] if the entries differ, or another [`TtyError`] on error.
pub fn confirm_passphrase(
    first_prompt: &str,
    confirm_prompt: &str,
) -> Result<Zeroizing<Vec<u8>>, TtyError> {
    with_hidden_stdin(|reader, writer| {
        let first = read_hidden_line(reader, writer, first_prompt, MAX_PASSPHRASE_BYTES)?;
        let second = read_hidden_line(reader, writer, confirm_prompt, MAX_PASSPHRASE_BYTES)?;
        if !constant_time_eq(&first, &second) {
            return Err(TtyError::Mismatch);
        }
        Ok(first)
    })
}

fn with_hidden_stdin(
    op: impl FnOnce(
        &mut io::StdinLock<'_>,
        &mut io::StderrLock<'_>,
    ) -> Result<Zeroizing<Vec<u8>>, TtyError>,
) -> Result<Zeroizing<Vec<u8>>, TtyError> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(TtyError::NotATerminal);
    }
    let _guard = platform::EchoGuard::suppress(&stdin)?;
    let mut locked_in = stdin.lock();
    let mut locked_err = io::stderr().lock();
    op(&mut locked_in, &mut locked_err)
}

fn read_hidden_line<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>, TtyError> {
    let result = read_passphrase_from(reader, writer, prompt, max_bytes);
    let _ = writer.write_all(b"\n");
    let _ = writer.flush();
    result
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use zeroize::Zeroize;

    use super::*;

    #[test]
    fn read_passphrase_from_should_strip_lf_and_write_prompt() {
        let mut input = Cursor::new(b"correct horse battery staple\n".to_vec());
        let mut out = Vec::new();
        let secret = read_passphrase_from(&mut input, &mut out, "Enter passphrase: ", 128)
            .expect("valid LF passphrase should succeed");
        assert_eq!(secret.as_slice(), b"correct horse battery staple");
        assert_eq!(out, b"Enter passphrase: ");
    }

    #[test]
    fn read_passphrase_from_should_strip_crlf() {
        let mut input = Cursor::new(b"win-passphrase\r\n".to_vec());
        let mut out = Vec::new();
        let secret = read_passphrase_from(&mut input, &mut out, "Pass: ", 128)
            .expect("valid CRLF passphrase should succeed");
        assert_eq!(secret.as_slice(), b"win-passphrase");
    }

    #[test]
    fn read_passphrase_from_should_preserve_spaces_and_bare_cr() {
        let mut input = Cursor::new(b" keep space\r\n".to_vec());
        let mut out = Vec::new();
        let secret = read_passphrase_from(&mut input, &mut out, "> ", 128)
            .expect("passphrase with spaces should succeed");
        assert_eq!(secret.as_slice(), b" keep space");

        let mut bare_cr = Cursor::new(b"abc\r".to_vec());
        let secret_cr = read_passphrase_from(&mut bare_cr, &mut out, "> ", 128)
            .expect("bare CR should not be stripped");
        assert_eq!(secret_cr.as_slice(), b"abc\r");
    }

    #[test]
    fn read_passphrase_from_should_reject_empty_and_newline_only() {
        for raw in [b"".as_slice(), b"\n".as_slice(), b"\r\n".as_slice()] {
            let mut input = Cursor::new(raw.to_vec());
            let mut out = Vec::new();
            let err = read_passphrase_from(&mut input, &mut out, "Pass: ", 64).unwrap_err();
            assert_eq!(err, TtyError::EmptyPassphrase);
        }
    }

    #[test]
    fn read_passphrase_from_should_enforce_max_bytes_with_crlf() {
        let mut exact = Cursor::new(b"123456\r\n".to_vec());
        let mut out = Vec::new();
        let secret = read_passphrase_from(&mut exact, &mut out, "Pass: ", 6)
            .expect("exact max_bytes followed by CRLF should succeed");
        assert_eq!(secret.as_slice(), b"123456");

        let mut over = Cursor::new(b"1234567\n".to_vec());
        let err = read_passphrase_from(&mut over, &mut out, "Pass: ", 6).unwrap_err();
        assert_eq!(err, TtyError::TooLong { max_bytes: 6 });

        let mut unbounded = Cursor::new(vec![b'x'; 32]);
        let err_unbounded =
            read_passphrase_from(&mut unbounded, &mut out, "Pass: ", 6).unwrap_err();
        assert_eq!(err_unbounded, TtyError::TooLong { max_bytes: 6 });
    }

    #[test]
    fn read_passphrase_from_should_return_zeroizable_buffer() {
        let mut input = Cursor::new(b"ephemeral-secret\n".to_vec());
        let mut out = Vec::new();
        let mut secret = read_passphrase_from(&mut input, &mut out, "Pass: ", 64)
            .expect("valid passphrase should succeed");
        assert_eq!(secret.as_slice(), b"ephemeral-secret");
        secret.zeroize();
        assert!(secret.is_empty());
    }

    #[test]
    fn confirm_passphrase_from_should_accept_matching_entries() {
        let mut input = Cursor::new(b"same-secret\nsame-secret\r\n".to_vec());
        let mut out = Vec::new();
        let secret = confirm_passphrase_from(&mut input, &mut out, "First: ", "Again: ", 64)
            .expect("matching passphrases should succeed");
        assert_eq!(secret.as_slice(), b"same-secret");
        assert_eq!(out, b"First: Again: ");
    }

    #[test]
    fn confirm_passphrase_from_should_reject_mismatch_and_empty_first() {
        let mut mismatch = Cursor::new(b"alpha\nbeta\n".to_vec());
        let mut out = Vec::new();
        let err =
            confirm_passphrase_from(&mut mismatch, &mut out, "First: ", "Again: ", 64).unwrap_err();
        assert_eq!(err, TtyError::Mismatch);

        let mut empty_first = Cursor::new(b"\nbeta\n".to_vec());
        let mut out_first = Vec::new();
        let err_first =
            confirm_passphrase_from(&mut empty_first, &mut out_first, "First: ", "Again: ", 64)
                .unwrap_err();
        assert_eq!(err_first, TtyError::EmptyPassphrase);
        assert_eq!(out_first, b"First: ");
    }

    #[test]
    fn tty_errors_should_start_lowercase_and_hint_passphrase_stdin() {
        let samples = [
            TtyError::NotATerminal,
            TtyError::EmptyPassphrase,
            TtyError::TooLong { max_bytes: 4096 },
            TtyError::Mismatch,
            TtyError::Io {
                context: "test".to_owned(),
            },
        ];
        for err in samples {
            let msg = err.to_string();
            assert!(
                msg.chars().next().is_some_and(|c| c.is_ascii_lowercase()),
                "tty error must start lowercase: {msg}"
            );
        }
        assert!(
            TtyError::NotATerminal
                .to_string()
                .contains("--passphrase-stdin")
        );
    }
}
