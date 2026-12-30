//! `bork ... | head -1` closes bork's output while it still works. Only the
//! text may be lost: the command has to finish what it started.
//!
//! These run the real binary, since a unit test can't close its own stdout.

use std::fs;
use std::io::{pipe, BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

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
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();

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
    let setup_done = sandbox.path("setup-done");
    let teardown_done = sandbox.path("teardown-done");
    sandbox.config(&format!(
        "setup_script = \"echo one; echo two >&2; touch {}\"\n\
         teardown_script = \"echo one; echo two >&2; touch {}\"",
        setup_done.display(),
        teardown_done.display(),
    ));

    assert!(sandbox
        .bork_unread(&["issue", "create", "Fix it", "--agent", "claude"])
        .success());
    assert!(sandbox.bork_unread(&["worktree", "p-1", "fix"]).success());
    assert!(setup_done.exists());
    assert_eq!(sandbox.issue("p-1")["worktree"], "p-1-fix");
    assert_eq!(sandbox.issue("p-1")["setup_ran"], true);

    assert!(sandbox.bork_unread(&["issue", "archive", "p-1"]).success());
    assert!(teardown_done.exists());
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
fn a_slow_reader_still_gets_the_end_of_the_output() {
    let sandbox = Sandbox::new();
    // More than one pipe holds and less than two, so the script itself ends
    // while nothing is read yet.
    sandbox.config("setup_script = \"yes line | head -n 16000; echo last-line\"");

    let mut child = sandbox
        .bork(&["worktree", "p-1", "fix", "--title", "Fix it"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut output = child.stdout.take().unwrap();
    // Not until it exits: where pipes hold less, it can't before it's read.
    let give_up = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < give_up {
        thread::sleep(Duration::from_millis(10));
    }
    let mut text = String::new();
    output.read_to_string(&mut text).unwrap();

    assert!(child.wait().unwrap().success());
    assert_eq!(text.lines().filter(|line| *line == "line").count(), 16000);
    let tail: Vec<&str> = text.lines().rev().take(4).collect();
    assert!(text.contains("\nlast-line\n"), "ends with {tail:?}");
}

/// A setup script can start a dev server that keeps logging.
#[test]
fn a_background_job_can_still_print_after_bork_exits() {
    let sandbox = Sandbox::new();
    let release = sandbox.path("release");
    let done = sandbox.path("done");
    sandbox.config(&format!(
        "setup_script = \"(while [ ! -e {} ]; do sleep 0.05; done; echo late; touch {}) &\"",
        release.display(),
        done.display(),
    ));

    let mut child = sandbox
        .bork(&["worktree", "p-1", "fix", "--title", "Fix it"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut output = child.stdout.take().unwrap();
    assert!(child.wait().unwrap().success());
    fs::write(&release, "").unwrap();
    let mut text = String::new();
    output.read_to_string(&mut text).unwrap();

    assert!(text.ends_with("late\n"), "{text}");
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
    let tail = &lines[lines.len().saturating_sub(4)..];
    assert!(
        tail[0].starts_with("Created worktree: p-1-fix/"),
        "{lines:?}"
    );
    assert_eq!(tail[1..], ["one", "two", "three"]);
}
