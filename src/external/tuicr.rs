use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::error::AppError;
use crate::external::{mux, process, run};

pub fn check_available() -> bool {
    run::stdout(tuicr_command().arg("--help")).is_ok()
}

fn tuicr_command() -> Command {
    let mut command = Command::new("tuicr");
    crate::external::harden_command(&mut command);
    command
}

const TUICR_WINDOW: &str = "tuicr";
const MODE_OPTION: &str = "@bork-tuicr-mode";
const PANE_SETTLE: Duration = Duration::from_secs(5);
const PANE_SETTLE_POLL: Duration = Duration::from_millis(100);

/// Show tuicr in `session`, reusing its tuicr window when there is one.
pub fn open_in_session(session: &str, cwd: &Path, pr: Option<u32>) -> Result<(), AppError> {
    let Some(window) = mux::window_ids(session, TUICR_WINDOW)?.into_iter().next() else {
        mux::create_window(session, TUICR_WINDOW, cwd)?;
        start_tuicr(&format!("{session}:{TUICR_WINDOW}"), pr)?;
        return mux::select_window(session, TUICR_WINDOW);
    };

    resume_tuicr(&format!("{session}:{window}"), cwd, pr)?;
    mux::select_window(session, &window)
}

/// tuicr is started only at a shell prompt, and restarted when it reviews
/// something else. Any other program in the window is left alone rather than
/// typed into.
fn resume_tuicr(target: &str, cwd: &Path, pr: Option<u32>) -> Result<(), AppError> {
    let wanted = mode(pr);
    match settled_pane_command(target).as_deref() {
        Some("tuicr") if mux::window_option(target, MODE_OPTION) == Some(wanted) => Ok(()),
        Some("tuicr") => {
            mux::respawn_pane(target, cwd)?;
            start_tuicr(target, pr)
        }
        Some(command) if process::is_shell(command) => start_tuicr(target, pr),
        _ => Ok(()),
    }
}

/// The pane's command once it is a shell or tuicr. A pane whose shell is
/// still starting reports something else for a moment (`tmux`, its start
/// command, a profile helper), so another program only counts as one when it
/// is still there after `PANE_SETTLE`.
fn settled_pane_command(target: &str) -> Option<String> {
    settled_command(PANE_SETTLE, || mux::pane_current_command(target))
}

fn settled_command(
    settle: Duration,
    mut current_command: impl FnMut() -> Option<String>,
) -> Option<String> {
    let deadline = Instant::now() + settle;
    loop {
        let command = current_command()?;
        let settled = command == "tuicr" || process::is_shell(&command);
        if settled || Instant::now() >= deadline {
            return Some(command);
        }
        std::thread::sleep(PANE_SETTLE_POLL);
    }
}

/// Create a fresh agent-less session whose first window runs tuicr.
/// Used when there is no agent session for the issue but the user wants to review.
pub fn launch_review_session(session: &str, cwd: &Path, pr: Option<u32>) -> Result<(), AppError> {
    mux::create_named_session(session, cwd, TUICR_WINDOW)?;
    start_tuicr(session, pr)
}

fn start_tuicr(target: &str, pr: Option<u32>) -> Result<(), AppError> {
    mux::set_window_option(target, MODE_OPTION, &mode(pr))?;
    mux::send_keys(target, &tuicr_cmd(pr))
}

fn mode(pr: Option<u32>) -> String {
    match pr {
        Some(number) => format!("pr:{number}"),
        None => "local".to_string(),
    }
}

/// Falls back to the local review when tuicr can't load the PR.
fn tuicr_cmd(pr: Option<u32>) -> String {
    match pr {
        Some(number) => format!("tuicr pr {number} || tuicr"),
        None => "tuicr".to_string(),
    }
}

pub fn open_stack(session: &str, cwd: &Path, numbers: &[u32], alive: bool) -> Result<(), AppError> {
    if !alive {
        mux::create_session(session, cwd)?;
    }
    mux::create_command_window(session, "stack-review", cwd, &stack_command(numbers))
}

fn stack_command(numbers: &[u32]) -> String {
    let numbers = numbers
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let script = format!(
        "set -- {numbers}; while [ \"$#\" -gt 0 ]; do tuicr pr \"$1\" || {{ printf 'Review failed. Enter to return to the terminal: '; read -r answer; break; }}; shift; [ \"$#\" -gt 0 ] || break; printf 'Next: PR #%s. Enter to continue, q to stop: ' \"$1\"; read -r answer || break; [ \"$answer\" != q ] || break; done"
    );
    format!("sh -c '{}'", script.replace('\'', "'\\''"))
}

/// Unposted tuicr comments, keyed by what they review.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftComments {
    /// Local reviews, keyed by the reviewed checkout path.
    pub by_worktree: HashMap<PathBuf, u32>,
    /// PR reviews, keyed by the PR's GitHub URL.
    pub by_pr_url: HashMap<String, u32>,
}

/// Counts drafts across every persisted tuicr session. Only sessions tuicr
/// reports as having comments are read.
pub fn poll_drafts() -> Option<DraftComments> {
    let stdout = run::stdout(tuicr_command().args(["review", "list", "--all"])).ok()?;
    let sessions: Vec<Value> = serde_json::from_str(&stdout).ok()?;

    let mut drafts = DraftComments::default();
    for session in &sessions {
        if session.get("comment_count").and_then(Value::as_u64) == Some(0) {
            continue;
        }
        let Some(path) = session.get("path").and_then(Value::as_str) else {
            continue;
        };
        let Some(session) = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            continue;
        };
        let count = draft_count(&session);
        if count == 0 {
            continue;
        }
        match review_target(&session) {
            Some(ReviewTarget::PrUrl(url)) => *drafts.by_pr_url.entry(url).or_default() += count,
            Some(ReviewTarget::Worktree(path)) => {
                *drafts.by_worktree.entry(path).or_default() += count
            }
            None => {}
        }
    }
    Some(drafts)
}

#[derive(Debug, PartialEq)]
enum ReviewTarget {
    PrUrl(String),
    Worktree(PathBuf),
}

/// The GitHub PR or local checkout a session reviews.
fn review_target(session: &Value) -> Option<ReviewTarget> {
    let Some(key) = session.get("pr_session_key").filter(|key| !key.is_null()) else {
        let repo_path = session.get("repo_path")?.as_str()?.trim_end_matches('/');
        return Some(ReviewTarget::Worktree(PathBuf::from(repo_path)));
    };
    let repository = key.get("repository")?;
    if repository.get("kind").and_then(Value::as_str) != Some("git_hub") {
        return None;
    }
    let field = |name: &str| repository.get(name).and_then(Value::as_str);
    Some(ReviewTarget::PrUrl(format!(
        "https://{}/{}/{}/pull/{}",
        field("host")?,
        field("owner")?,
        field("name")?,
        key.get("number")?.as_u64()?
    )))
}

/// Drafts across the three places tuicr stores comments: per file, per line,
/// and for the whole review.
fn draft_count(session: &Value) -> u32 {
    let files = session
        .get("files")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|files| files.values());
    let mut lists: Vec<&Value> = Vec::new();
    for file in files {
        lists.extend(file.get("file_comments"));
        lists.extend(
            file.get("line_comments")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|lines| lines.values()),
        );
    }
    lists.extend(session.get("review_comments"));
    lists
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter(|comment| is_draft(comment))
        .count() as u32
}

/// Comments written but not yet posted. Older sessions have no lifecycle field,
/// and everything in them is local.
fn is_draft(comment: &Value) -> bool {
    comment
        .get("lifecycle_state")
        .and_then(Value::as_str)
        .is_none_or(|state| state == "local_draft")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external::tmux;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    fn run_stack(input: &str, fail: bool) -> String {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("tuicr");
        std::fs::write(
            &stub,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$REVIEW_LOG\"\n[ \"$FAIL_REVIEW\" != yes ]\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = dir.path().join("reviews");
        let mut child = Command::new("/bin/sh")
            .args(["-c", &stack_command(&[18, 4, 72])])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .env("REVIEW_LOG", &log)
            .env("FAIL_REVIEW", if fail { "yes" } else { "no" })
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        std::fs::read_to_string(log).unwrap()
    }

    fn session(pr_session_key: Value) -> Value {
        serde_json::json!({
            "repo_path": "/work/bork-1/",
            "pr_session_key": pr_session_key,
            "files": {
                "src/a.rs": {
                    "file_comments": [{"lifecycle_state": "local_draft"}],
                    "line_comments": {
                        "3": [{"lifecycle_state": "local_draft"}],
                        "9": [{"lifecycle_state": "posted"}, {}]
                    }
                }
            },
            "review_comments": [{"lifecycle_state": "local_draft"}]
        })
    }

    fn pr_key(kind: &str) -> Value {
        serde_json::json!({
            "repository": {"kind": kind, "host": "github.com", "owner": "acme", "name": "bork"},
            "number": 12
        })
    }

    #[test]
    fn draft_count_skips_posted_comments_and_keeps_old_unmarked_ones() {
        assert_eq!(draft_count(&session(Value::Null)), 4);
    }

    #[test]
    fn local_sessions_target_their_checkout() {
        assert_eq!(
            review_target(&session(Value::Null)),
            Some(ReviewTarget::Worktree(PathBuf::from("/work/bork-1")))
        );
    }

    #[test]
    fn pr_sessions_target_the_github_pr_url() {
        assert_eq!(
            review_target(&session(pr_key("git_hub"))),
            Some(ReviewTarget::PrUrl(
                "https://github.com/acme/bork/pull/12".into()
            ))
        );
        assert_eq!(review_target(&session(pr_key("git_lab"))), None);
    }

    #[test]
    fn stack_review_preserves_order_and_waits_between_prs() {
        assert_eq!(run_stack("\n\n", false), "pr 18\npr 4\npr 72\n");
    }

    #[test]
    fn stack_review_can_stop_and_does_not_skip_failed_reviews() {
        assert_eq!(run_stack("q\n", false), "pr 18\n");
        assert_eq!(run_stack("\n\n", true), "pr 18\n");
    }

    /// A pane that reports `commands` one probe at a time, then keeps
    /// reporting the last one.
    fn pane_reporting(commands: &[&str]) -> impl FnMut() -> Option<String> {
        let mut commands: Vec<String> = commands.iter().rev().map(|c| c.to_string()).collect();
        move || {
            if commands.len() > 1 {
                commands.pop()
            } else {
                commands.last().cloned()
            }
        }
    }

    #[test]
    fn a_pane_whose_shell_is_still_starting_settles_on_the_shell() {
        let pane = pane_reporting(&["tmux", "PATH='/tmp/bin:/usr/bin'", "zsh"]);

        assert_eq!(
            settled_command(Duration::from_secs(60), pane).as_deref(),
            Some("zsh")
        );
    }

    #[test]
    fn a_pane_running_tuicr_or_a_shell_settles_at_once() {
        let mut probes = 0;
        let command = settled_command(Duration::from_secs(60), || {
            probes += 1;
            Some("tuicr".to_string())
        });

        assert_eq!(command.as_deref(), Some("tuicr"));
        assert_eq!(probes, 1);
    }

    #[test]
    fn another_program_is_reported_once_the_settle_time_is_up() {
        let pane = pane_reporting(&["cat"]);

        assert_eq!(
            settled_command(Duration::from_millis(150), pane).as_deref(),
            Some("cat")
        );
    }

    #[test]
    fn a_pane_that_is_gone_is_not_waited_for() {
        let mut probes = 0;
        let command = settled_command(Duration::from_secs(60), || {
            probes += 1;
            None
        });

        assert_eq!(command, None);
        assert_eq!(probes, 1);
    }

    /// Not `bork-tuicr-…`: tmux matches `-t` by prefix, so the update tests'
    /// `kill-session -t bork-tui` would kill such a session whenever it is
    /// the only one that starts with `bork-tui`.
    fn session_name(label: &str) -> String {
        format!("review-test-{label}-{}", std::process::id())
    }

    fn tuicr_windows(session: &str) -> usize {
        tmux::window_names(session)
            .iter()
            .filter(|name| *name == "tuicr")
            .count()
    }

    #[test]
    fn reopening_a_review_reuses_the_tuicr_window() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }

        let session = session_name("reopen");
        let cwd = std::env::temp_dir();
        tmux::create_session(&session, &cwd).unwrap();

        let first = open_in_session(&session, &cwd, None);
        let second = open_in_session(&session, &cwd, None);
        let windows = tuicr_windows(&session);
        let _ = tmux::kill_session(&session);

        first.unwrap();
        second.unwrap();
        assert_eq!(windows, 1);
    }

    /// A session whose new windows run a plain `/bin/sh` with a fake `tuicr`
    /// on `PATH`. The fake is compiled rather than scripted because macOS
    /// reports a script by its interpreter's name; it logs each launch's
    /// arguments and every line typed into it, and stays in the foreground
    /// as `tuicr`, like the real one.
    ///
    /// Run as `slow-shell`, the same binary is a shell that is still
    /// starting: it waits for `release_slow_shells` and a little longer,
    /// then becomes `/bin/sh`.
    struct FakeTuicrSession {
        name: String,
        log: PathBuf,
        release: PathBuf,
        _dir: tempfile::TempDir,
    }

    const FAKE_TUICR: &str = r#"
use std::io::{BufRead, Write};
use std::os::unix::process::CommandExt;
use std::time::Duration;
fn main() {
    let mut args = std::env::args();
    let program = args.next().unwrap();
    let log = std::env::var("FAKE_TUICR_LOG").unwrap();
    if program.ends_with("slow-shell") {
        let release = std::env::var("FAKE_SHELL_RELEASE").unwrap();
        while !std::path::Path::new(&release).exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(300));
        panic!("{}", std::process::Command::new("/bin/sh").exec());
    }
    let record = |line: String| {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&log).unwrap();
        writeln!(file, "{line}").unwrap();
    };
    record(format!("launch {}", args.collect::<Vec<_>>().join(" ")));
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        record(format!("input {line}"));
    }
    std::thread::sleep(Duration::from_secs(600));
}
"#;

    fn fake_tuicr_bin() -> &'static Path {
        static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        BIN.get_or_init(|| {
            let bin = tmux::test_scratch_dir().join("fake-tuicr");
            std::fs::create_dir_all(&bin).unwrap();
            let source = bin.join("fake_tuicr.rs");
            std::fs::write(&source, FAKE_TUICR).unwrap();
            let compiled = Command::new("rustc")
                .arg("-o")
                .arg(bin.join("tuicr"))
                .arg(&source)
                .status()
                .unwrap();
            assert!(compiled.success());
            std::fs::copy(bin.join("tuicr"), bin.join("slow-shell")).unwrap();
            bin
        })
    }

    const SYNC_MARKER: &str = "sync-";

    impl FakeTuicrSession {
        fn start(label: &str) -> Self {
            Self::start_with_shell(label, "/bin/sh")
        }

        /// New windows hold off their shell until `release_slow_shells`.
        fn start_with_slow_shells(label: &str) -> Self {
            Self::start_with_shell(label, "slow-shell")
        }

        fn start_with_shell(label: &str, shell: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("launches");
            let release = dir.path().join("release-slow-shells");
            let name = session_name(label);
            tmux::create_session(&name, dir.path()).unwrap();
            let default_command = format!(
                "PATH='{}:/usr/bin:/bin' FAKE_TUICR_LOG='{}' FAKE_SHELL_RELEASE='{}' exec {shell}",
                fake_tuicr_bin().display(),
                log.display(),
                release.display()
            );
            tmux::set_options(&name, &[("default-command", &default_command)]);
            Self {
                name,
                log,
                release,
                _dir: dir,
            }
        }

        fn cwd(&self) -> &Path {
            self._dir.path()
        }

        fn tuicr_window(&self) -> String {
            format!("{}:{TUICR_WINDOW}", self.name)
        }

        fn logged(&self, kind: &str) -> Vec<String> {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.strip_prefix(kind)?.strip_prefix(' '))
                .map(str::to_string)
                .collect()
        }

        /// The arguments of each tuicr launch, in order.
        fn launches(&self) -> Vec<String> {
            self.logged("launch")
        }

        /// The lines typed into a running tuicr, in order.
        fn typed_into_tuicr(&self) -> Vec<String> {
            self.logged("input")
                .into_iter()
                .filter(|line| !line.starts_with(SYNC_MARKER))
                .collect()
        }

        fn wait_for_launches(&self, count: usize) {
            wait_until(
                || {
                    format!(
                        "{count} tuicr launch(es), saw {:?} with the pane running {:?} and showing {:?}",
                        self.launches(),
                        tmux::pane_current_command(&self.tuicr_window()),
                        tmux::capture_pane(&self.tuicr_window()).trim_end()
                    )
                },
                || self.launches().len() >= count,
            );
        }

        /// Waits until the tuicr in the window has read everything typed
        /// before this call. Input reaches it in order, and a restarted tuicr
        /// logs its launch first, so `launches` and `typed_into_tuicr` are
        /// final for everything done so far.
        fn sync(&self) {
            let marker = format!("{SYNC_MARKER}{}", self.logged("input").len());
            tmux::send_keys(&self.tuicr_window(), &marker).unwrap();
            wait_until(
                || format!("tuicr to read {marker}, it read {:?}", self.logged("input")),
                || self.logged("input").contains(&marker),
            );
        }

        fn release_slow_shells(&self) {
            std::fs::write(&self.release, "").unwrap();
        }
    }

    impl Drop for FakeTuicrSession {
        fn drop(&mut self) {
            let _ = tmux::kill_session(&self.name);
        }
    }

    const WAIT_TIMEOUT: Duration = Duration::from_secs(20);

    /// Polls until `condition` holds. Panics after `WAIT_TIMEOUT`, naming
    /// what it waited for, so a wait that never comes true fails right here
    /// rather than in a later assertion.
    fn wait_until(waiting_for: impl Fn() -> String, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "timed out after {WAIT_TIMEOUT:?} waiting for {}",
                waiting_for()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_pane_command(target: &str, command: &str) {
        wait_until(
            || {
                format!(
                    "the pane to run {command}, it runs {:?}",
                    tmux::pane_current_command(target)
                )
            },
            || tmux::pane_current_command(target).as_deref() == Some(command),
        );
    }

    #[test]
    fn reopening_a_running_review_does_not_restart_tuicr() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = FakeTuicrSession::start("running");

        open_in_session(&session.name, session.cwd(), None).unwrap();
        session.wait_for_launches(1);
        open_in_session(&session.name, session.cwd(), None).unwrap();
        session.sync();

        assert_eq!(session.launches(), [""]);
        assert_eq!(session.typed_into_tuicr(), Vec::<String>::new());
    }

    #[test]
    fn reopening_a_review_in_the_other_mode_restarts_tuicr() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = FakeTuicrSession::start("mode");

        open_in_session(&session.name, session.cwd(), None).unwrap();
        session.wait_for_launches(1);
        open_in_session(&session.name, session.cwd(), Some(12)).unwrap();
        session.wait_for_launches(2);

        assert_eq!(session.launches(), ["", "pr 12"]);
        assert_eq!(tuicr_windows(&session.name), 1);
    }

    #[test]
    fn reopening_a_review_restarts_tuicr_only_for_a_different_pr() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = FakeTuicrSession::start("switch");

        open_in_session(&session.name, session.cwd(), Some(12)).unwrap();
        session.wait_for_launches(1);
        open_in_session(&session.name, session.cwd(), Some(12)).unwrap();
        session.sync();
        assert_eq!(session.launches(), ["pr 12"]);
        assert_eq!(session.typed_into_tuicr(), Vec::<String>::new());

        open_in_session(&session.name, session.cwd(), Some(13)).unwrap();
        session.wait_for_launches(2);

        assert_eq!(session.launches(), ["pr 12", "pr 13"]);
        assert_eq!(tuicr_windows(&session.name), 1);
    }

    #[test]
    fn a_program_running_in_the_tuicr_window_is_not_typed_into() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = FakeTuicrSession::start("foreign");
        tmux::create_window(&session.name, "tuicr", session.cwd()).unwrap();
        let target = session.tuicr_window();
        tmux::send_keys(&target, "cat").unwrap();
        wait_for_pane_command(&target, "cat");

        open_in_session(&session.name, session.cwd(), None).unwrap();
        // cat repeats its input in order, so once it has repeated this line
        // the pane shows everything typed before it.
        tmux::send_keys(&target, "after-open").unwrap();
        wait_until(
            || {
                format!(
                    "cat to repeat after-open, the pane shows {:?}",
                    tmux::capture_pane(&target)
                )
            },
            || tmux::capture_pane(&target).matches("after-open").count() == 2,
        );

        assert_eq!(tmux::pane_current_command(&target).as_deref(), Some("cat"));
        assert!(!tmux::capture_pane(&target).contains("tuicr"));
        assert_eq!(
            tmux::active_window_name(&session.name).as_deref(),
            Some("tuicr")
        );
    }

    #[test]
    fn a_tuicr_window_whose_shell_is_still_starting_gets_tuicr() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = FakeTuicrSession::start_with_slow_shells("starting");
        tmux::create_window(&session.name, "tuicr", session.cwd()).unwrap();
        let target = session.tuicr_window();
        wait_for_pane_command(&target, "slow-shell");

        session.release_slow_shells();
        open_in_session(&session.name, session.cwd(), None).unwrap();
        session.wait_for_launches(1);

        assert_eq!(session.launches(), [""]);
    }

    #[test]
    fn a_session_left_with_two_tuicr_windows_still_opens() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = FakeTuicrSession::start("duplicates");
        tmux::create_window(&session.name, "tuicr", session.cwd()).unwrap();
        tmux::create_window(&session.name, "tuicr", session.cwd()).unwrap();

        open_in_session(&session.name, session.cwd(), None).unwrap();
        session.wait_for_launches(1);

        assert_eq!(session.launches(), [""]);
        assert_eq!(
            tmux::active_window_name(&session.name).as_deref(),
            Some("tuicr")
        );
    }

    #[test]
    fn opening_a_review_in_a_review_session_reuses_its_tuicr_window() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }

        let session = session_name("review-session");
        let cwd = std::env::temp_dir();

        let launched = launch_review_session(&session, &cwd, None);
        let opened = open_in_session(&session, &cwd, None);
        let windows = tmux::window_names(&session);
        let _ = tmux::kill_session(&session);

        launched.unwrap();
        opened.unwrap();
        assert_eq!(windows, ["tuicr"]);
    }

    #[test]
    fn opening_a_review_in_an_existing_session_focuses_tuicr() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }

        let session = session_name("focus");
        let cwd = std::env::temp_dir();
        tmux::create_session(&session, &cwd).unwrap();
        tmux::create_window(&session, "terminal", &cwd).unwrap();

        let opened = open_in_session(&session, &cwd, None);
        let active = tmux::active_window_name(&session);
        let _ = tmux::kill_session(&session);

        opened.unwrap();
        assert_eq!(active.as_deref(), Some("tuicr"));
    }
}
