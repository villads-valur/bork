//! tmux takes a moment to draw a session popup, longer on a busy machine.
//! Keys pressed in that moment still reach the board, which must not show
//! them, act on them or die from them.
//!
//! Runs the real board in a tmux server of its own, with a `tmux` in front
//! on the `PATH` that holds the popup back until the keys are in.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

struct Board {
    dir: TempDir,
}

impl Board {
    fn start() -> Self {
        // Not the default temp dir: tmux's socket path has a short limit.
        let dir = tempfile::Builder::new()
            .prefix("bork")
            .tempdir_in("/tmp")
            .unwrap();
        let board = Self { dir };
        for name in ["home", "xdg", "bin", "p/.bork", "p/main"] {
            fs::create_dir_all(board.path(name)).unwrap();
        }
        fs::write(board.path("p/.bork/config.toml"), "project_name = \"p\"\n").unwrap();

        // The pause lets keys tmux has accepted reach the board's tty.
        let real_path = std::env::var("PATH").unwrap();
        let tmux = board.path("bin/tmux");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = display-popup ]; then\n\
             touch '{root}/opening'\n\
             until [ -e '{root}/keys-sent' ]; do sleep 0.05; done\n\
             sleep 0.5\n\
             exit 0\n\
             fi\n\
             exec \"$(PATH='{real_path}' command -v tmux)\" \"$@\"\n",
            root = board.dir.path().display()
        );
        fs::write(&tmux, script).unwrap();
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).unwrap();

        let created = board
            .sandboxed(env!("CARGO_BIN_EXE_bork"))
            .args(["issue", "create", "Fix login"])
            .output()
            .unwrap();
        assert!(created.status.success(), "{created:?}");

        // Enter opens a popup only for a session that is already running.
        board.tmux(&["new-session", "-d", "-s", "p-p-1", "sleep 120"]);
        let bork = env!("CARGO_BIN_EXE_bork");
        board.tmux(&[
            "new-session",
            "-d",
            "-s",
            "board",
            "-x",
            "120",
            "-y",
            "30",
            bork,
        ]);
        board
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn sandboxed(&self, program: &str) -> Command {
        let path = std::env::var("PATH").unwrap();
        let mut command = Command::new(program);
        command
            .current_dir(self.path("p"))
            .env("PATH", format!("{}:{path}", self.path("bin").display()))
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("xdg"))
            .env("SHELL", "/bin/sh")
            .env_remove("TMUX")
            .env_remove("BORK_ISSUE_ID");
        command
    }

    /// Always with this board's own socket, never the user's server.
    fn tmux_output(&self, args: &[&str]) -> Output {
        self.sandboxed("tmux")
            .arg("-S")
            .arg(self.path("socket"))
            .args(["-f", "/dev/null"])
            .args(args)
            .output()
            .unwrap()
    }

    fn tmux(&self, args: &[&str]) -> String {
        let output = self.tmux_output(args);
        assert!(output.status.success(), "tmux {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn press(&self, keys: &[&str]) {
        let mut args = vec!["send-keys", "-t", "=board:"];
        args.extend(keys);
        self.tmux(&args);
    }

    fn screen(&self) -> String {
        self.tmux(&["capture-pane", "-p", "-t", "=board:"])
    }

    fn wait_for(&self, what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(
                Instant::now() < deadline,
                "no {what}, the board shows:\n{}",
                self.screen()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        let _ = self.tmux_output(&["kill-server"]);
    }
}

#[test]
fn keys_pressed_while_a_popup_opens_do_nothing() {
    // `/` would open the search, which takes every key after it.
    press_while_a_popup_opens(&["C-p", "/"]);
}

#[test]
fn ctrl_c_while_a_popup_opens_leaves_the_board_running() {
    press_while_a_popup_opens(&["C-c"]);
}

/// Checks that the board stays on screen behind the popup, and that it takes
/// keys as usual once the popup is gone.
fn press_while_a_popup_opens(keys: &[&str]) {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipping: tmux is not installed");
        return;
    }
    let board = Board::start();
    // `▶` marks a card whose session the board has seen running. Before
    // that, Enter would launch one.
    board.wait_for("running session", || board.screen().contains('▶'));
    board.press(&["Enter"]);
    board.wait_for("popup", || board.path("opening").exists());

    board.press(keys);
    let behind_popup = board.screen();
    fs::write(board.path("keys-sent"), "").unwrap();

    assert!(behind_popup.contains("Fix login"), "{behind_popup}");
    assert!(!behind_popup.contains("^P"), "{behind_popup}");
    // Pressed until the dialog opens, as the first ones may come too early.
    board.wait_for("dialog", || {
        board.press(&["n"]);
        board.screen().contains("New Issue")
    });
}
