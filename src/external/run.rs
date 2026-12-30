//! Run an external command and turn "couldn't start" and "exited non-zero"
//! into one error type.
//!
//! Every tool bork shells out to (tmux, git, gh, rex, linear, lsof, ps)
//! goes through [`status`] or [`stdout`], usually via the tool's own thin
//! wrapper (`git_stdout`, `gh_graphql`, tmux's `tmux_run`, `rex`), which
//! maps [`RunError`] to that tool's error. Build the `Command` with the
//! tool's builder (`git_command()`, `gh_command()`) so its hardening applies.
//!
//! Commands that stream (a long-lived child read line by line) or exec
//! don't fit and keep spawning themselves.

use std::fmt;
use std::io::{self, PipeReader, Read, Write};
use std::os::fd::AsRawFd;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Why an external command gave no result.
#[derive(Debug)]
pub enum RunError {
    /// The program couldn't be started (not installed, not executable).
    Spawn { program: String, source: io::Error },
    /// It ran and exited non-zero. `stderr` is trimmed. `stdout` is as
    /// printed, for tools that answer and still fail (`gh api graphql` prints
    /// the response body when it holds GraphQL errors). Both are empty when
    /// nothing was captured ([`status`]).
    Failed {
        program: String,
        stdout: String,
        stderr: String,
    },
}

impl RunError {
    /// Whether the program isn't installed, which optional tools treat as
    /// "nothing to do" rather than a failure.
    pub fn is_not_installed(&self) -> bool {
        matches!(self, RunError::Spawn { source, .. } if source.kind() == io::ErrorKind::NotFound)
    }

    /// What the command printed on stderr, trimmed. Empty for a spawn
    /// failure.
    pub fn stderr(&self) -> &str {
        match self {
            RunError::Spawn { .. } => "",
            RunError::Failed { stderr, .. } => stderr,
        }
    }

    /// The first line of stderr. `None` when the command couldn't start or
    /// printed nothing.
    pub fn first_stderr_line(&self) -> Option<&str> {
        self.stderr()
            .lines()
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    }

    /// The error on one line, for the one-row status bar: the first line of
    /// stderr when there is one.
    pub fn one_line(&self) -> String {
        match self.first_stderr_line() {
            Some(line) => line.to_string(),
            None => self.to_string(),
        }
    }

    /// The error as a message that says what was being done: `failure`
    /// ("tmux kill-session failed for 'x'") followed by stderr when there is
    /// some. A program that couldn't start is named instead.
    ///
    /// Use when mapping to a tool's own error type, so every tool words a
    /// failure the same way.
    pub fn describe(&self, failure: &str) -> String {
        match self {
            RunError::Spawn { .. } => self.to_string(),
            RunError::Failed { stderr, .. } if stderr.is_empty() => failure.to_string(),
            RunError::Failed { stderr, .. } => format!("{failure}: {stderr}"),
        }
    }

    /// [`describe`](Self::describe) as an `anyhow` error, for callers
    /// without an error type of their own.
    pub fn into_anyhow(self, failure: &str) -> anyhow::Error {
        anyhow::anyhow!(self.describe(failure))
    }
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::Spawn { program, source } => write!(f, "failed to run {program}: {source}"),
            RunError::Failed {
                program, stderr, ..
            } if stderr.is_empty() => {
                write!(f, "{program} failed")
            }
            RunError::Failed { stderr, .. } => f.write_str(stderr),
        }
    }
}

impl std::error::Error for RunError {}

/// Run `command` to completion with the stdio the caller set, and succeed
/// when it exits 0.
///
/// Use for commands run for their effect: ones that own the terminal (`tmux
/// attach`) or whose output nobody reads. One that prints progress for the
/// user goes through [`shown_status`]. Nothing is captured, so the error
/// carries no stderr; use [`stdout`] when the message matters.
pub fn status(command: &mut Command) -> Result<(), RunError> {
    let status = command.status();
    check_status(command, status)
}

/// Like [`status`], for a command whose output is shown to the user (`git
/// pull`): it runs through [`shown`].
pub fn shown_status(command: &mut Command) -> Result<(), RunError> {
    let status = shown(command);
    check_status(command, status)
}

/// How long to wait for the rest of the output once a command has exited.
/// Something it left running can hold its output open for good.
const LEFTOVER_OUTPUT_WAIT: Duration = Duration::from_secs(1);

/// Run `command` with its output shown to the user, and return how it
/// exited. It replaces the stdout and stderr set on `command`.
///
/// When bork's own output goes to a pipe (`bork worktree ... | head -1`),
/// the command gets one that bork reads and passes on. Inheriting bork's
/// would kill it halfway once the reader goes away.
pub fn shown(command: &mut Command) -> io::Result<ExitStatus> {
    let out = pipe_id(&io::stdout());
    let err = pipe_id(&io::stderr());
    let (done_tx, done_rx) = mpsc::channel::<()>();

    command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    if out.is_some() {
        let (reader, writer) = io::pipe()?;
        // One pipe for `2>&1`, so the lines keep their order.
        if err == out {
            command.stderr(writer.try_clone()?);
        }
        command.stdout(writer);
        relay(reader, io::stdout(), done_tx.clone());
    }
    if err.is_some() && err != out {
        let (reader, writer) = io::pipe()?;
        command.stderr(writer);
        relay(reader, io::stderr(), done_tx.clone());
    }
    drop(done_tx);

    let child = command.spawn();
    // `command` still holds the write ends, which would keep the relays open.
    command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    let status = child?.wait()?;
    // Nothing is ever sent: this returns when every relay has ended.
    let _ = done_rx.recv_timeout(LEFTOVER_OUTPUT_WAIT);
    Ok(status)
}

/// Copy `from` to `to` until it ends, and keep reading when `to` is closed.
fn relay(mut from: PipeReader, mut to: impl Write + Send + 'static, done: mpsc::Sender<()>) {
    thread::spawn(move || {
        let _done = done;
        let mut buffer = [0; 8192];
        loop {
            match from.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let _ = to.write_all(&buffer[..read]).and_then(|()| to.flush());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
}

/// Which pipe or socket `stream` is, or `None` when it's something whose
/// reader can't go away (a terminal, a file).
fn pipe_id(stream: &impl AsRawFd) -> Option<(libc::dev_t, libc::ino_t)> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstat` fills `stat` when it returns 0, and only then is it read.
    let stat = unsafe {
        if libc::fstat(stream.as_raw_fd(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    let kind = stat.st_mode & libc::S_IFMT;
    (kind == libc::S_IFIFO || kind == libc::S_IFSOCK).then_some((stat.st_dev, stat.st_ino))
}

fn check_status(command: &Command, status: io::Result<ExitStatus>) -> Result<(), RunError> {
    let status = status.map_err(|source| spawn_error(command, source))?;
    if status.success() {
        return Ok(());
    }
    Err(RunError::Failed {
        program: program(command),
        stdout: String::new(),
        stderr: String::new(),
    })
}

/// Run `command`, capturing its output, and return stdout (lossily decoded,
/// untrimmed) when it exits 0. A non-zero exit carries the trimmed stderr.
///
/// Use whenever the output or the error message is needed. Also the way to
/// run a command quietly: nothing reaches the terminal.
pub fn stdout(command: &mut Command) -> Result<String, RunError> {
    let bytes = stdout_bytes(command)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Like [`stdout`], but returns the bytes as printed. Use when the output
/// is parsed and invalid UTF-8 must fail rather than be replaced.
pub fn stdout_bytes(command: &mut Command) -> Result<Vec<u8>, RunError> {
    let output = command
        .output()
        .map_err(|source| spawn_error(command, source))?;
    check(command, output)
}

/// The result of a `command` that was spawned by hand and has finished, as
/// [`stdout_bytes`] would give it. For the few callers that need the child
/// itself while it runs.
pub fn check(command: &Command, output: Output) -> Result<Vec<u8>, RunError> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(RunError::Failed {
        program: program(command),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

fn spawn_error(command: &Command, source: io::Error) -> RunError {
    RunError::Spawn {
        program: program(command),
        source,
    }
}

fn program(command: &Command) -> String {
    command.get_program().to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn stdout_returns_the_output_untrimmed() {
        assert_eq!(stdout(&mut sh("printf ' a\\nb\\n'")).unwrap(), " a\nb\n");
    }

    #[test]
    fn stdout_bytes_keeps_invalid_utf8_that_stdout_replaces() {
        assert_eq!(stdout_bytes(&mut sh("printf 'a\\377'")).unwrap(), b"a\xFF");
        assert_eq!(stdout(&mut sh("printf 'a\\377'")).unwrap(), "a\u{FFFD}");
    }

    #[test]
    fn a_non_zero_exit_carries_the_trimmed_stderr() {
        let error = stdout(&mut sh(
            "echo ignored; echo ' first '; echo second >&2; exit 3",
        ))
        .unwrap_err();
        assert!(
            matches!(&error, RunError::Failed { stdout, .. } if stdout == "ignored\n first \n")
        );
        assert_eq!(error.stderr(), "second");

        let error = stdout(&mut sh("printf 'fatal: one\\n  two\\n' >&2; exit 1")).unwrap_err();
        assert_eq!(error.stderr(), "fatal: one\n  two");
        assert_eq!(error.first_stderr_line(), Some("fatal: one"));
        assert_eq!(error.to_string(), "fatal: one\n  two");
        assert!(!error.is_not_installed());
    }

    #[test]
    fn a_silent_failure_names_the_program() {
        let error = stdout(&mut sh("exit 1")).unwrap_err();
        assert_eq!(error.first_stderr_line(), None);
        assert_eq!(error.to_string(), "sh failed");
    }

    #[test]
    fn describe_says_what_failed_and_adds_stderr_when_there_is_some() {
        let silent = stdout(&mut sh("exit 1")).unwrap_err();
        assert_eq!(silent.describe("sync failed"), "sync failed");

        let loud = stdout(&mut sh("echo ' no remote ' >&2; exit 1")).unwrap_err();
        assert_eq!(loud.describe("sync failed"), "sync failed: no remote");

        let missing = stdout(&mut Command::new("bork-no-such-program")).unwrap_err();
        assert!(
            missing
                .describe("sync failed")
                .starts_with("failed to run bork-no-such-program: "),
            "{missing}"
        );
    }

    #[test]
    fn a_missing_program_is_a_spawn_error() {
        for error in [
            stdout(&mut Command::new("bork-no-such-program")).unwrap_err(),
            status(&mut Command::new("bork-no-such-program")).unwrap_err(),
        ] {
            assert!(error.is_not_installed());
            assert_eq!(error.stderr(), "");
            assert!(
                error
                    .to_string()
                    .starts_with("failed to run bork-no-such-program: "),
                "{error}"
            );
        }
    }

    #[test]
    fn status_reports_the_exit_without_capturing() {
        assert!(status(sh("exit 0").stderr(Stdio::null())).is_ok());
        let error = status(sh("echo nope >&2; exit 1").stderr(Stdio::null())).unwrap_err();
        assert_eq!(error.stderr(), "");
        assert_eq!(error.to_string(), "sh failed");
    }
}
