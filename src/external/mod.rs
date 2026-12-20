pub mod agent;
pub mod agent_hook;
pub mod browser;
pub mod curl;
pub mod git;
pub mod github;
pub mod hooks;
pub mod linear;
pub mod mux;
pub mod ports;
pub mod process;
pub mod rex;
pub mod rex_config;
pub mod run;
pub mod tmux;
pub mod tuicr;

use std::path::Path;
use std::process::{Command, Stdio};

use run::RunError;

/// Prevent an external command from ever blocking a poller thread on a tty
/// credential prompt. Closes stdin and disables git's terminal/askpass
/// prompting so a missing credential fails fast instead of hanging forever.
pub fn harden_command(command: &mut Command) {
    command
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "");
}

/// A `git` command that can never hang on a credential prompt. Prefer
/// [`git_stdout`]; build the command yourself only when it has to stream
/// its output to the user or needs extra environment.
pub fn git_command() -> Command {
    let mut command = Command::new("git");
    harden_command(&mut command);
    command
}

/// Run `git <args>` in `dir` and return its stdout without the trailing
/// newline. The error carries git's stderr.
///
/// The one way to run a git command and read its result or check that it
/// worked: `.ok()` when a failure just means "unknown", `.is_ok()` for a
/// yes/no, or keep the error for its message.
pub fn git_stdout(dir: &Path, args: &[&str]) -> Result<String, RunError> {
    let mut stdout = run::stdout(git_command().arg("-C").arg(dir).args(args))?;
    stdout.truncate(stdout.trim_end().len());
    Ok(stdout)
}

/// A `gh` command that can never hang on a credential prompt. Run it
/// through [`run::stdout`]; GraphQL queries go through
/// `github::gh_graphql`.
pub fn gh_command() -> Command {
    let mut command = Command::new("gh");
    harden_command(&mut command);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_stdout_runs_in_the_given_dir_and_drops_the_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        git_stdout(dir.path(), &["init", "-q", "-b", "trunk"]).unwrap();

        assert_eq!(
            git_stdout(dir.path(), &["symbolic-ref", "--short", "HEAD"]).unwrap(),
            "trunk"
        );
    }

    #[test]
    fn git_stdout_keeps_leading_whitespace() {
        // `git status --short` marks an unstaged change with a leading space.
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| git_stdout(dir.path(), args).unwrap();
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("file"), "one").unwrap();
        git(&["add", "file"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "one",
        ]);
        std::fs::write(dir.path().join("file"), "two").unwrap();

        assert_eq!(git(&["status", "--short"]), " M file");
    }

    #[test]
    fn git_stdout_fails_with_gits_own_message() {
        let dir = tempfile::tempdir().unwrap();
        let error = git_stdout(dir.path(), &["rev-parse", "HEAD"]).unwrap_err();
        assert!(
            error.to_string().contains("not a git repository"),
            "{error}"
        );
    }
}
