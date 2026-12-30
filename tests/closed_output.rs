//! `bork ... | head -1` closes bork's output while it still works. Only the
//! text may be lost: the command has to finish what it started.
//!
//! These run the real binary, since a unit test can't close its own stdout.

use std::fs;
use std::io::{pipe, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use serde_json::Value;
use tempfile::TempDir;

/// A project with a one-commit `main/`, cut off from the user's config, tmux
/// server and agents.
struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        // Not the default temp dir: tmux's socket path has a short limit.
        let dir = tempfile::Builder::new()
            .prefix("bork")
            .tempdir_in("/tmp")
            .unwrap();
        let sandbox = Self { dir };
        for name in ["home", "xdg", "bin", "p/.bork", "p/main"] {
            fs::create_dir_all(sandbox.path(name)).unwrap();
        }
        let agent = sandbox.path("bin/claude");
        fs::write(&agent, "#!/bin/sh\nsleep 30\n").unwrap();
        assert!(run(Command::new("chmod").arg("+x").arg(&agent)).success());

        let main = sandbox.path("p/main");
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@example.com"],
            &["commit", "-q", "--allow-empty", "-m", "first"],
        ] {
            assert!(run(Command::new("git").args(args).current_dir(&main)).success());
        }
        sandbox
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn config(&self, extra: &str) {
        let config = format!("project_name = \"p\"\n{extra}\n");
        fs::write(self.path("p/.bork/config.toml"), config).unwrap();
    }

    fn bork(&self, args: &[&str]) -> Command {
        let path = std::env::var("PATH").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_bork"));
        command
            .args(args)
            .current_dir(self.path("p"))
            .stdin(Stdio::null())
            .env("PATH", format!("{}:{path}", self.path("bin").display()))
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("xdg"))
            .env("TMUX_TMPDIR", self.dir.path())
            .env("SHELL", "/bin/sh")
            .env_remove("TMUX")
            .env_remove("BORK_ISSUE_ID");
        command
    }

    /// Run bork with stdout and stderr on a pipe nobody reads any more.
    fn bork_unread(&self, args: &[&str]) -> ExitStatus {
        let (reader, writer) = pipe().unwrap();
        drop(reader);
        run(self
            .bork(args)
            .stdout(writer.try_clone().unwrap())
            .stderr(writer))
    }

    fn issue(&self, id: &str) -> Value {
        let state = fs::read_to_string(self.path("p/.bork/state.json")).unwrap();
        let state: Value = serde_json::from_str(&state).unwrap();
        let issues = state["issues"].as_array().unwrap();
        issues.iter().find(|i| i["id"] == id).unwrap().clone()
    }
}

impl Drop for Sandbox {
    /// Kill the sandbox's own tmux server, named by its socket.
    fn drop(&mut self) {
        let Ok(entries) = fs::read_dir(self.dir.path()) else {
            return;
        };
        for entry in entries.flatten() {
            let socket = entry.path().join("default");
            if entry.file_name().to_string_lossy().starts_with("tmux-") && socket.exists() {
                let _ = Command::new("tmux")
                    .arg("-S")
                    .arg(socket)
                    .arg("kill-server")
                    .status();
            }
        }
    }
}

fn run(command: &mut Command) -> ExitStatus {
    command.status().unwrap()
}

fn tmux_is_installed() -> bool {
    Command::new("tmux")
        .arg("-V")
        .stdout(Stdio::null())
        .status()
        .is_ok()
}

#[test]
fn issue_start_still_creates_the_worktree_and_launches_the_agent() {
    if !tmux_is_installed() {
        eprintln!("skipping: tmux is not installed");
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.config("");

    let status = sandbox.bork_unread(&[
        "issue",
        "start",
        "Fix it",
        "--agent",
        "claude",
        "--worktree",
    ]);

    assert!(status.success(), "{status}");
    let issue = sandbox.issue("p-1");
    assert_eq!(issue["worktree"], "p-1-fix-it");
    assert_eq!(issue["column"], "InProgress");
    assert!(issue["sessions"]["Claude"].is_string(), "{issue}");
    assert!(sandbox.path("p/p-1-fix-it/.git").exists());
}

/// The scripts are bork's children: a pipe they inherit would kill them.
#[test]
fn setup_and_teardown_scripts_run_to_the_end() {
    let sandbox = Sandbox::new();
    let marker = |name: &str| sandbox.path(name).display().to_string();
    sandbox.config(&format!(
        "setup_script = \"echo one; echo two >&2; touch {}\"\n\
         teardown_script = \"echo one; echo two >&2; touch {}\"",
        marker("setup-done"),
        marker("teardown-done"),
    ));
    let exists = |name: &str| Path::new(&marker(name)).exists();

    assert!(sandbox
        .bork_unread(&["issue", "create", "Fix it", "--agent", "claude"])
        .success());
    assert!(sandbox.bork_unread(&["worktree", "p-1", "fix"]).success());
    assert!(exists("setup-done"));
    assert_eq!(sandbox.issue("p-1")["worktree"], "p-1-fix");
    assert_eq!(sandbox.issue("p-1")["setup_ran"], true);

    assert!(sandbox.bork_unread(&["issue", "archive", "p-1"]).success());
    assert!(exists("teardown-done"));
    assert!(!sandbox.path("p/p-1-fix").exists());
    assert_eq!(sandbox.issue("p-1")["column"], "Done");
}

/// `| head -1` goes away while the setup script is still printing.
#[test]
fn a_reader_that_leaves_halfway_doesnt_stop_the_setup_script() {
    let sandbox = Sandbox::new();
    let release = sandbox.path("release");
    let done = sandbox.path("done");
    sandbox.config(&format!(
        "setup_script = \"echo from-setup; while [ ! -e {} ]; do sleep 0.05; done; echo a; echo b; touch {}\"",
        release.display(),
        done.display(),
    ));

    let mut child = sandbox
        .bork(&["worktree", "p-1", "fix", "--title", "Fix it"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(lines.any(|line| line.unwrap() == "from-setup"));
    drop(lines);
    fs::write(&release, "").unwrap();

    assert!(child.wait().unwrap().success());
    assert!(done.exists());
}

#[test]
fn output_that_is_read_arrives_whole_and_in_order() {
    let sandbox = Sandbox::new();
    sandbox.config("setup_script = \"echo one; echo two >&2; echo three\"");
    let (reader, writer) = pipe().unwrap();

    let mut command = sandbox.bork(&["worktree", "p-1", "fix", "--title", "Fix it"]);
    command.stdout(writer.try_clone().unwrap()).stderr(writer);
    let mut child = command.spawn().unwrap();
    drop(command);
    let lines: Vec<String> = BufReader::new(reader).lines().map(Result::unwrap).collect();

    assert!(child.wait().unwrap().success());
    let tail: Vec<&str> = lines
        .iter()
        .rev()
        .take(4)
        .rev()
        .map(String::as_str)
        .collect();
    assert!(
        tail[0].starts_with("Created worktree: p-1-fix/"),
        "{lines:?}"
    );
    assert_eq!(tail[1..], ["one", "two", "three"]);
}
