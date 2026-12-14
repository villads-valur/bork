mod agent_config;
mod app;
mod attention;
mod backup;
mod clock;
mod cloud;
mod config;
mod dialog_state;
mod error;
mod external;
mod github_poll;
mod global_config;
mod handler;
mod init;
mod input;
mod issue_plan;
mod lock;
mod ops;
mod paths;
mod prune;
mod review_import;
mod rex_sync;
mod stack;
#[cfg(test)]
mod test_support;
mod text;
mod toml_lite;
mod types;
mod ui;
mod undo;
mod update;
mod worktree;

/// Serializes tests that point the process-global
/// config dir somewhere, either through `with_test_config_home` or by setting
/// `XDG_CONFIG_HOME`. One lock per module would not exclude the other
/// module's tests, so the assertions would flake.
#[cfg(test)]
pub(crate) static XDG_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use crossterm::{
    event::{
        self, Event, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen, SetTitle,
    },
};
use ratatui::{backend::CrosstermBackend, Terminal};

use app::{App, InputMode, Project, ProjectId};
use global_config::ReloadResult;
use handler::{ActionResult, PostAction};
use input::map_key_to_action;
use types::{parse_agent_kind, AgentKind, AgentMode, AgentStatusInfo, Column, IssueKind};

use external::git::{GitPollResult, GitPoller, GitStatusPool, PollClass};
use external::linear::LinearPollResult;
use external::ports::PortPollResult;
use types::{GithubStack, PrStatus};

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct PrPollResult {
    started: bool,
    authored_ready: bool,
    reviews_ready: bool,
    stack_errors: HashMap<u32, String>,
    gh_missing: bool,
    stacks_unsupported: bool,
    prs: HashMap<String, PrStatus>,
    prs_by_number: HashMap<u32, PrStatus>,
    stacks: Option<Vec<GithubStack>>,
    #[serde(skip)]
    refreshed_stacks: Vec<u32>,
    user_prs: Vec<PrStatus>,
    review_requested_prs: Vec<PrStatus>,
    review_stacks: Option<HashMap<u32, Option<u32>>>,
    changes_requested_prs: Vec<u32>,
    github_user: Option<String>,
    loading_more: bool,
    error: Option<String>,
}

/// Kitty keyboard protocol flags we negotiate so Ghostty/kitty/foot/WezTerm/recent
/// Alacritty report Shift+Enter (and other modified keys) as distinct events instead
/// of collapsing them to plain Enter. Terminals without support silently ignore them.
const KITTY_KEYBOARD_FLAGS: KeyboardEnhancementFlags =
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;

const TICK_RATE: Duration = Duration::from_millis(50);
const AGENT_STATUS_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Base git poll cadence. Hot (in-progress) worktrees refresh every cycle;
/// cold worktrees refresh on a slower multiple (see `git::PollClass`).
const GIT_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Global cap on concurrent `git status` subprocesses, shared across the
/// focused project and every swimlane worker. Bounds subprocess load when many
/// projects are open; per-worktree index locking makes parallel status safe.
const GIT_STATUS_CONCURRENCY: usize = 4;
// `lsof -iTCP` scans every process and routinely takes 100ms+ on macOS, so the
// port poll runs at a slower cadence than the other pollers.
const PORT_POLL_INTERVAL: Duration = Duration::from_secs(10);
const LINEAR_POLL_INTERVAL: Duration = Duration::from_secs(45);
const TUICR_POLL_INTERVAL: Duration = Duration::from_secs(10);
const PR_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// PR polling for projects that are neither focused nor a swimlane. Only
/// feeds the sidebar's needs-you dot, so it can run slower.
const BACKGROUND_PR_POLL_INTERVAL: Duration = Duration::from_secs(180);
const BACKGROUND_BRANCH_POLL_INTERVAL: Duration = Duration::from_secs(60);
const STATE_POLL_TICKS: usize = 40; // 40 * 50ms = 2s
/// Minimum interval between auto-prune checks (and thus toasts) for the same
/// project. Keeps the tick loop from counting worktrees constantly and the
/// message from re-flashing once the threshold is hit.
const PRUNE_PROMPT_MIN_GAP: Duration = Duration::from_secs(300);

/// Sleep while polling is suspended (e.g. a tmux popup owns the terminal).
/// Keeps workers from spawning subprocesses nobody will consume.
fn wait_while_suspended(suspended: &AtomicBool) {
    while suspended.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(200));
    }
}

const SAVE_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Merges and saves under the state lock, so a CLI write can't land in
/// between and be overwritten.
fn flush_project_state(project: &mut Project) -> anyhow::Result<()> {
    let project_root = project.config.project_root.clone();
    config::with_state_lock(&project_root, || merge_and_save(project))
}

/// `Ok(false)` while another bork command holds the state lock, so the event
/// loop never waits behind it.
fn try_flush_project_state(project: &mut Project) -> anyhow::Result<bool> {
    let project_root = project.config.project_root.clone();
    let saved = config::try_with_state_lock(&project_root, || merge_and_save(project))?;
    Ok(saved.is_some())
}

fn merge_and_save(project: &mut Project) -> anyhow::Result<()> {
    project.merge_external_state_if_changed();
    config::save_state(&project.to_state(), &project.config.project_root)?;
    project.state_dirty = false;
    project.update_base_snapshot();
    Ok(())
}

/// Returns whether the status bar changed.
fn flush_dirty_projects(app: &mut App, now: Instant) -> bool {
    let mut failure = None;
    let mut recovered = false;
    for project in &mut app.projects {
        if !project.state_dirty || project.save_retry_at.is_some_and(|at| now < at) {
            continue;
        }
        match try_flush_project_state(project) {
            Ok(true) => recovered |= project.save_retry_at.take().is_some(),
            Ok(false) => {}
            Err(error) => {
                project.save_retry_at = Some(now + SAVE_RETRY_INTERVAL);
                failure = Some(save_failure(project, &error));
            }
        }
    }
    if let Some(failure) = failure {
        let shown_for = SAVE_RETRY_INTERVAL + Duration::from_secs(1);
        app.show_message_for(
            format!("{failure}, retrying"),
            app::MessageKind::Error,
            shown_for,
        );
        return true;
    }
    if recovered {
        app.set_message("Board saved");
    }
    recovered
}

fn save_failure(project: &Project, error: &anyhow::Error) -> String {
    format!(
        "Couldn't save the {} board: {error:#}",
        project.display_name()
    )
}

fn flush_before_exit(app: &mut App) -> anyhow::Result<()> {
    let failures: Vec<String> = app
        .projects
        .iter_mut()
        .filter(|project| project.state_dirty)
        .filter_map(|project| {
            let error = flush_project_state(project).err()?;
            Some(save_failure(project, &error))
        })
        .collect();
    if failures.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "{}. Changes since the last save are lost.",
        failures.join("; ")
    )
}

/// Single shared `tmux list-sessions` poller. Tmux sessions are server-global,
/// so one worker serves every project/swimlane instead of N identical polls.
fn spawn_tmux_session_worker(
    suspended: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<()>,
) -> mpsc::Receiver<HashSet<String>> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || loop {
        wait_while_suspended(&suspended);
        let sessions = external::mux::list_sessions();
        if tx.send(sessions).is_err() {
            break;
        }
        if !sleep_with_wake(&wake_rx, external::mux::session_poll_interval()) {
            break;
        }
    });

    rx
}

/// Per-project poller for the agent status files in `.bork/agent-status/`.
fn spawn_agent_status_worker(
    status_dir: PathBuf,
    suspended: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<()>,
) -> mpsc::Receiver<HashMap<String, AgentStatusInfo>> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let mut cache = AgentStatusCache::default();
        loop {
            wait_while_suspended(&suspended);
            let mut agent_statuses = cache.read(&status_dir);
            external::mux::overlay_native_statuses(&mut agent_statuses);
            if tx.send(agent_statuses).is_err() {
                break;
            }
            if !sleep_with_wake(&wake_rx, AGENT_STATUS_POLL_INTERVAL) {
                break;
            }
        }
    });

    rx
}

fn spawn_port_poll_worker(
    sessions: Arc<Mutex<HashSet<String>>>,
    suspended: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) -> mpsc::Receiver<PortPollResult> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        wait_while_suspended(&suspended);
        let sessions = sessions.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let ports = external::ports::poll_listening_ports(&sessions);
        if tx.send(PortPollResult { ports }).is_err() {
            break;
        }
        thread::sleep(PORT_POLL_INTERVAL);
    });

    rx
}

fn spawn_tuicr_draft_worker(
    suspended: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) -> mpsc::Receiver<external::tuicr::DraftComments> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        wait_while_suspended(&suspended);
        if let Some(drafts) = external::tuicr::poll_drafts() {
            if tx.send(drafts).is_err() {
                break;
            }
        }
        thread::sleep(TUICR_POLL_INTERVAL);
    });

    rx
}

/// A cached agent status file: its last-seen (mtime, size) and parsed contents.
/// Directory mtime is deliberately not used as a key because rewriting an
/// existing status file in place leaves the directory mtime unchanged.
#[derive(Clone)]
struct CachedStatus {
    mtime: Option<SystemTime>,
    size: u64,
    info: AgentStatusInfo,
}

/// Per-file cache for `read_agent_statuses`. Each poller thread owns one so the
/// unchanged JSON files it sees every tick are not reread or reparsed. Keyed on
/// the full file path, so a single cache can serve many project directories.
#[derive(Default)]
struct AgentStatusCache {
    files: HashMap<PathBuf, CachedStatus>,
}

impl AgentStatusCache {
    fn read(&mut self, status_dir: &Path) -> HashMap<String, AgentStatusInfo> {
        let mut statuses = HashMap::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let entries = match std::fs::read_dir(status_dir) {
            Ok(e) => e,
            Err(_) => {
                // Directory gone/unreadable: drop any cached entries under it so
                // stale statuses do not linger.
                self.files
                    .retain(|path, _| path.parent() != Some(status_dir));
                return statuses;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Some(session_name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            seen.insert(path.clone());

            let meta = entry.metadata().ok();
            let mtime = meta.as_ref().and_then(|m| m.modified().ok());
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);

            if let Some(cached) = self.files.get(&path) {
                if cached.mtime == mtime && cached.size == size {
                    statuses.insert(session_name.to_string(), cached.info.clone());
                    continue;
                }
            }

            let Ok(contents) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(info) = serde_json::from_str::<AgentStatusInfo>(&contents) {
                self.files.insert(
                    path.clone(),
                    CachedStatus {
                        mtime,
                        size,
                        info: info.clone(),
                    },
                );
                statuses.insert(session_name.to_string(), info);
            }
        }
        // Drop cache entries for files that were removed from this directory.
        self.files
            .retain(|path, _| path.parent() != Some(status_dir) || seen.contains(path));
        statuses
    }
}

fn spawn_git_status_worker(
    project_root: PathBuf,
    classes: Arc<Mutex<HashMap<String, PollClass>>>,
    pool: GitStatusPool,
    suspended: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<()>,
) -> mpsc::Receiver<GitPollResult> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let mut poller = GitPoller::new(project_root, pool);
        // The first cycle refreshes everything; later cycles honor the adaptive
        // cadence unless a wake forces a full refresh.
        let mut force_all = true;
        loop {
            wait_while_suspended(&suspended);
            let snapshot = classes.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let classify = |name: &str| snapshot.get(name).copied().unwrap_or(PollClass::Cold);
            let result = poller.poll(&classify, force_all);
            if tx.send(result).is_err() {
                break;
            }
            match sleep_until_wake(&wake_rx, GIT_POLL_INTERVAL) {
                WakeReason::Disconnected => break,
                WakeReason::Woken => force_all = true,
                WakeReason::Timeout => force_all = false,
            }
        }
    });

    rx
}

/// Sleep until `interval` elapses or `wake_rx` signals.
/// Returns `false` if the wake channel disconnected (caller should exit).
fn sleep_with_wake(wake_rx: &mpsc::Receiver<()>, interval: Duration) -> bool {
    !matches!(
        sleep_until_wake(wake_rx, interval),
        WakeReason::Disconnected
    )
}

/// Why a `sleep_until_wake` call returned.
enum WakeReason {
    /// The wake channel signaled (a user action wants an immediate refresh).
    Woken,
    /// The sleep interval elapsed with no wake.
    Timeout,
    /// The wake channel disconnected; the caller should exit.
    Disconnected,
}

/// Sleep until `interval` elapses or `wake_rx` signals, reporting which
/// happened so callers can distinguish a forced refresh from a routine poll.
fn sleep_until_wake(wake_rx: &mpsc::Receiver<()>, interval: Duration) -> WakeReason {
    match wake_rx.recv_timeout(interval) {
        Ok(()) => {
            // Drain queued wakes so mashing a refresh key triggers one
            // poll round, not N back-to-back rounds.
            while wake_rx.try_recv().is_ok() {}
            WakeReason::Woken
        }
        Err(mpsc::RecvTimeoutError::Timeout) => WakeReason::Timeout,
        Err(mpsc::RecvTimeoutError::Disconnected) => WakeReason::Disconnected,
    }
}

fn spawn_linear_worker(
    suspended: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<()>,
) -> mpsc::Receiver<LinearPollResult> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || loop {
        wait_while_suspended(&suspended);
        let result = match external::linear::fetch_poll() {
            Ok((issues, projects)) => LinearPollResult {
                issues,
                projects,
                error: None,
            },
            Err(e) => LinearPollResult {
                issues: Vec::new(),
                projects: Vec::new(),
                error: Some(e.to_string()),
            },
        };
        if tx.send(result).is_err() {
            break;
        }
        if !sleep_with_wake(&wake_rx, LINEAR_POLL_INTERVAL) {
            break;
        }
    });

    rx
}

/// Daily backup of every opted-in project. Sends the recorded status right
/// away, checks `STARTUP_DELAY` after startup and then hourly whether a
/// backup is due, and runs one when it is (or when woken by "back up now").
/// `backup::run` holds the backup flock, so a concurrent `bork backup`
/// serializes with it.
fn spawn_backup_worker(
    suspended: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<()>,
) -> mpsc::Receiver<backup::schedule::Report> {
    use backup::schedule::{self, Report};

    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        // An unreadable registry or project config is an error, not "off".
        let enabled = || {
            global_config::try_list_projects()
                .map_err(|err| format!("{err:#}"))
                .and_then(|projects| {
                    schedule::any_enabled(projects.iter().map(|entry| {
                        backup::config::project_enabled(&global_config::normalize_path(&entry.path))
                    }))
                })
        };

        if backup::full_backup_file().is_some() {
            let record = backup::full_backup_record();
            let report =
                schedule::startup_report(schedule::blocked(true, enabled()), record.as_ref());
            if tx.send(report).is_err() {
                return;
            }
        }

        // A failed attempt `backup::run` couldn't record (e.g. an unusable
        // backup.lock) still needs the hourly retry.
        let mut last_attempt_failed = false;
        let mut wait = schedule::STARTUP_DELAY;
        loop {
            let manual = match sleep_until_wake(&wake_rx, wait) {
                WakeReason::Disconnected => break,
                WakeReason::Woken => true,
                WakeReason::Timeout => false,
            };
            wait = schedule::CHECK_INTERVAL;
            wait_while_suspended(&suspended);

            let mut status_warning = None;
            let check = schedule::decide(
                schedule::blocked(backup::full_backup_file().is_some(), enabled()),
                manual,
                || {
                    let last = backup::full_backup_record();
                    schedule::retry_or_due(
                        last.as_ref(),
                        backup::is_due(app::unix_now()),
                        last_attempt_failed,
                    )
                },
                || {
                    backup::run(&backup::Selection::All)
                        .map(|outcome| {
                            outcome.map(|o| {
                                status_warning = o.status_warning;
                                o.written
                            })
                        })
                        .map_err(|err| format!("{err:#}"))
                },
            );
            last_attempt_failed = matches!(check, schedule::Check::Ran(Err(_)));
            let record = backup::full_backup_record();
            let indicator = schedule::indicator(&check, record.as_ref());
            let report = Report {
                status_warning,
                ..Report::new(indicator, manual.then_some(check), record.as_ref())
            };
            if tx.send(report).is_err() {
                break;
            }
        }
    });

    rx
}

fn spawn_pr_poll_worker(
    main_worktree: PathBuf,
    targets: Arc<Mutex<github_poll::Targets>>,
    suspended: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<github_poll::Wake>,
    interval: Duration,
) -> mpsc::Receiver<PrPollResult> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let remote =
            external::git_stdout(&main_worktree, &["config", "--get", "remote.origin.url"])
                .unwrap_or_default();
        let cache_path = main_worktree
            .parent()
            .unwrap_or(&main_worktree)
            .join(".bork/github-cache.json");
        let mut cache = github_poll::Cache::load(&cache_path, &remote);
        cache.result.gh_missing = !agent_config::command_exists("gh");
        if tx.send(cache.result.clone()).is_err() {
            return;
        }
        let mut force = false;
        loop {
            wait_while_suspended(&suspended);
            let cycle_started = std::time::Instant::now();
            if agent_config::command_exists("gh") {
                cache.result.gh_missing = false;
                let snapshot = targets
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                let disconnected = std::cell::Cell::new(false);
                github_poll::poll(
                    &mut cache,
                    &snapshot,
                    app::unix_now(),
                    force,
                    |request| {
                        if disconnected.get() {
                            let mut response = github_poll::Response::default();
                            response.cancelled = true;
                            response
                        } else {
                            github_poll::fetch(&main_worktree, request)
                        }
                    },
                    |cache, started| {
                        if disconnected.get() {
                            return;
                        }
                        let result = if started {
                            PrPollResult {
                                started: true,
                                ..Default::default()
                            }
                        } else {
                            cache.snapshot(&snapshot)
                        };
                        if tx.send(result).is_err() {
                            disconnected.set(true);
                            return;
                        }
                        if !started {
                            cache.save(&cache_path);
                        }
                    },
                );
                if disconnected.get() {
                    return;
                }
            } else {
                cache.result.gh_missing = true;
                let _ = tx.send(cache.result.clone());
            }
            force = false;
            let wait = interval
                .saturating_sub(cycle_started.elapsed())
                .max(Duration::from_secs(1));
            match wake_rx.recv_timeout(wait) {
                Ok(wake) => {
                    force = matches!(wake, github_poll::Wake::Refresh);
                    while let Ok(wake) = wake_rx.try_recv() {
                        force |= matches!(wake, github_poll::Wake::Refresh);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    rx
}

/// Quickstart block shown before Options on the top-level `bork --help`.
/// Aimed at AI agents driving bork from the CLI: where to start, plus the
/// --agent / --mode knobs. The agent list is derived from the provider
/// registry (`AgentKind::ALL`, first entry is the default) so it can't drift.
fn agents_start_here() -> String {
    let agents = external::agent::display_names_csv().replacen(", ", " (default), ", 1);
    format!(
        "\
Start here (for AI agents):
  bork issue list                List the kanban board (use --json to parse)
  bork issue create \"<title>\"    Add an issue to the board
  bork issue start \"<title>\"     Create issue + worktree + agent in one step
                                 (--no-worktree to skip it, --base <branch> to
                                  pick the worktree's base; defaults to main)
  bork worktree <id> <slug>      Create the git worktree for an issue
                                 (--base <branch> to pick its base branch)
  bork issue archive <id>        Kill session + teardown + remove worktree
                                 (--force to discard uncommitted changes)
  bork integration attach-pr <pr>
                                 Link a PR you opened to your issue (run it
                                 right after creating the PR)

  Agentic issues each run one coding agent. Pick which and how with:
    --agent   {agents}     # must be on your PATH
    --mode    plan (read-only), build, yolo          # yolo: claude/codex only
    --kind    agentic (default), todo, orchestrator  # todo: no agent;
                                                     # orchestrator: plans,
                                                     # spawns + monitors issues
                                                     # from the project root

  Defaults + allowlist live in ~/.config/bork/config.toml
  (default_agent, default_mode, agents = [...], orchestrator_prompt);
  per-project override in .bork/config.toml."
    )
}

/// One-line pointer shown before Options on every subcommand `--help`, so the
/// quickstart is discoverable at any level without repeating the full block.
const AGENTS_POINTER: &str =
    "Agents: run 'bork --help' for the AI-agent quickstart (--agent / --mode).";

/// Build a help template that injects `agents_block` between the usage line and
/// the auto-generated argument/command listing. clap only substitutes its own
/// tags (`{all-args}`, `{usage}`, ...), so the agents text is interpolated here
/// rather than left as a placeholder. Mirrors Harbor's "Start here" layout:
/// the block sits up top, before Commands and Options.
fn help_template_with_agents(agents_block: &str) -> String {
    format!(
        "{{about-with-newline}}\n\
         {{usage-heading}} {{usage}}\n\n\
         {agents_block}\n\n\
         {{all-args}}{{after-help}}"
    )
}

/// Apply the agents help template to a command and, recursively, to all of its
/// subcommands. The root gets the full quickstart; every nested command gets
/// the one-line pointer.
fn apply_agents_help(cmd: clap::Command, agents_block: &str) -> clap::Command {
    cmd.help_template(help_template_with_agents(agents_block))
        .mut_subcommands(|sub| apply_agents_help(sub, AGENTS_POINTER))
}

#[derive(Parser)]
#[command(
    name = "bork",
    about = "Terminal kanban board for orchestrating coding sessions across git worktrees",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize a new bork project from a git repository
    Init {
        /// Git repository (owner/repo, HTTPS URL, or SSH URL)
        repo: String,

        /// Container directory name (defaults to repo name)
        directory: Option<String>,

        /// Agent kind
        #[arg(long, default_value = "opencode", value_parser = parse_agent_kind)]
        agent: AgentKind,
    },

    /// Install agent status hooks (OpenCode/Pi plugins + Claude Code/Codex hooks) and the Rex Ctrl+q binding
    Install,

    /// Remove agent status hooks
    Uninstall,

    /// Create a git worktree and register it with bork
    Worktree {
        /// Issue ID (e.g. bork-14)
        issue_id: String,

        /// Branch slug (e.g. add-search -> branch bork-14/add-search)
        slug: Option<String>,

        /// Create the issue if it doesn't exist (with this title)
        #[arg(long)]
        title: Option<String>,

        /// Branch to base the new worktree on (defaults to main/master)
        #[arg(long)]
        base: Option<String>,
    },

    /// Manage registered bork projects
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },

    /// Manage issues on the board
    Issue {
        #[command(subcommand)]
        command: IssueCommand,
    },

    /// Manage integrations (Linear, GitHub PRs)
    Integration {
        #[command(subcommand)]
        command: IntegrationCommand,
    },

    /// Get or set project configuration
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },

    /// Cursor cloud agents (experimental, macOS only)
    Cloud {
        #[command(subcommand)]
        command: CloudCommand,
    },

    /// Update bork to the latest version (git pull + cargo build)
    Update {
        /// Only check whether a new version is available; don't pull or build.
        /// Refreshes the update cache so a running TUI picks up the result
        /// within seconds.
        #[arg(long)]
        check: bool,
    },

    /// Write boards, container docs and issue plans of opted-in projects to one backup file
    #[command(args_conflicts_with_subcommands = true)]
    Backup {
        #[command(subcommand)]
        command: Option<BackupCommand>,

        /// Write a separate file with only this project (name, label or path)
        #[arg(long)]
        project: Option<String>,

        /// Print the backup file path and its contents without writing anything
        #[arg(long)]
        dry_run: bool,
    },

    /// Restore projects, boards and plans from a `bork backup` file
    Import {
        /// Path to a backup file written by `bork backup` (any name). Defaults
        /// to this Mac's backup file in the configured backup path.
        file: Option<PathBuf>,

        /// Only restore this project (name or label in the backup)
        #[arg(long)]
        project: Option<String>,

        /// Restore each project to <root>/<name> instead of its recorded path
        #[arg(long)]
        root: Option<PathBuf>,

        /// Restore over existing directories and the global config. Never
        /// deletes main/ or worktrees, only overwrites the restored files.
        #[arg(long)]
        force: bool,

        /// Print what would be cloned, written and registered without changing anything
        #[arg(long)]
        dry_run: bool,
    },

    /// Prune stale worktrees from the project on disk.
    Prune {
        /// Print what would be removed without touching anything
        #[arg(long)]
        dry_run: bool,

        /// Skip the interactive prompt and remove all default-Remove candidates
        #[arg(long)]
        yes: bool,

        /// Force-include extra worktree directory names in the removal set
        #[arg(long)]
        include: Vec<String>,

        /// Skip these worktree directory names
        #[arg(long)]
        exclude: Vec<String>,

        /// Remove worktrees even when their issue plan can't be saved (dirty
        /// worktrees are still skipped)
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum BackupCommand {
    /// Show backup settings, opted-in projects and the last result per file
    Status,
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// List all registered projects
    List {
        /// Print the registry as JSON: name, path and (when renamed) label
        #[arg(long)]
        json: bool,
    },

    /// Register a project (defaults to current directory)
    Add {
        /// Path to project container (must have .bork/ directory)
        path: Option<String>,
    },

    /// Unregister a project (defaults to current directory)
    Remove {
        /// Path to project container
        path: Option<String>,
    },
}

#[derive(Subcommand)]
enum CloudCommand {
    /// Store a Cursor API key in the macOS keychain and check it with Cursor
    Login,

    /// Remove the Cursor API key from the keychain
    Logout,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Show all resolved config values (global + project merged)
    List,

    /// Print the resolved value of a single key
    Get {
        /// Config key (e.g. auto_import_reviews)
        key: String,
    },

    /// Set a config key in the project (or global with --global)
    Set {
        /// Config key (e.g. auto_import_reviews)
        key: String,

        /// Value to set (e.g. true, false, "text")
        value: String,

        /// Write to the global config (~/.config/bork/config.toml)
        #[arg(long)]
        global: bool,
    },
}

#[derive(Subcommand)]
enum IssueCommand {
    /// List all issues
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Filter by column
        #[arg(long, value_enum, ignore_case = true)]
        column: Option<Column>,

        /// Show only issues linked to this issue id (its connected component)
        #[arg(long)]
        linked: Option<String>,

        /// List deleted issues that can still be restored
        #[arg(long, conflicts_with_all = ["column", "linked"])]
        deleted: bool,
    },

    /// Create a new issue
    Create {
        /// Issue title
        title: String,

        /// Column to place in
        #[arg(long, value_enum, ignore_case = true)]
        column: Option<Column>,

        /// Agent kind (opencode, claude, codex, pi)
        #[arg(long, value_parser = parse_agent_kind)]
        agent: Option<AgentKind>,

        /// Agent mode. Defaults to the configured default_mode,
        /// else yolo (claude/codex) or build.
        #[arg(long, value_enum, ignore_case = true)]
        mode: Option<AgentMode>,

        /// Prompt text for the agent
        #[arg(long)]
        prompt: Option<String>,

        /// Model passed to the agent's --model flag (e.g. sonnet). Not supported by opencode.
        #[arg(long)]
        model: Option<String>,

        /// Issue kind
        #[arg(long, value_enum, ignore_case = true)]
        kind: Option<IssueKind>,
    },

    /// Create an issue, create a worktree, and start its agent session
    Start {
        /// Issue title
        title: String,

        /// Prompt text for the agent
        #[arg(long)]
        prompt: Option<String>,

        /// Agent kind (opencode, claude, codex)
        #[arg(long, value_parser = parse_agent_kind)]
        agent: Option<AgentKind>,

        /// Agent mode. Defaults to the configured default_mode,
        /// else yolo (claude/codex) or build.
        #[arg(long, value_enum, ignore_case = true)]
        mode: Option<AgentMode>,

        /// Model passed to the agent's --model flag (e.g. sonnet). Not supported by opencode.
        #[arg(long)]
        model: Option<String>,

        /// Branch/worktree slug. Defaults to a slug generated from the title.
        #[arg(long)]
        slug: Option<String>,

        /// Skip creating a git worktree before launching the agent
        #[arg(long)]
        no_worktree: bool,

        /// Branch to base the new worktree on (defaults to main/master)
        #[arg(long)]
        base: Option<String>,

        /// Project name or path to start the issue in. Defaults to current project.
        #[arg(long)]
        project: Option<String>,

        /// Tie the new issue to an existing issue id (symmetric link). Defaults
        /// to the spawning issue when run from inside an agent session.
        #[arg(long)]
        link: Option<String>,

        /// Linear ticket to link before the agent starts (e.g. VIL-123)
        #[arg(long)]
        linear: Option<String>,
    },

    /// Update an existing issue
    Update {
        /// Issue ID (e.g. bork-1)
        id: String,

        /// New title
        #[arg(long)]
        title: Option<String>,

        /// Move to column
        #[arg(long, value_enum, ignore_case = true)]
        column: Option<Column>,

        /// Change agent kind (opencode, claude, codex, pi)
        #[arg(long, value_parser = parse_agent_kind)]
        agent: Option<AgentKind>,

        /// Change agent mode
        #[arg(long, value_enum, ignore_case = true)]
        mode: Option<AgentMode>,

        /// Update prompt text (empty string clears it)
        #[arg(long)]
        prompt: Option<String>,

        /// Change the model for the next launch (empty string clears it)
        #[arg(long)]
        model: Option<String>,

        /// Change issue kind
        #[arg(long, value_enum, ignore_case = true)]
        kind: Option<IssueKind>,

        /// Attach an existing agent session id so the next launch resumes it
        /// (stored under the issue's agent, or --agent when passed)
        #[arg(long)]
        session: Option<String>,
    },

    /// Archive an issue: kill its session, run teardown, remove its worktree
    Archive {
        /// Issue ID (e.g. bork-1)
        id: String,

        /// Proceed past a failing teardown script and discard uncommitted changes
        #[arg(long)]
        force: bool,
    },

    /// Run an issue's agent in this terminal: setup script, then the agent
    /// (bork types this into the issue's tmux pane)
    Launch {
        /// Issue ID (e.g. bork-1)
        id: String,
    },

    /// Delete an issue. It stays restorable for `keep_deleted_days` (30 by
    /// default); see `restore` and `purge`
    Delete {
        /// Issue ID (e.g. bork-1)
        id: String,
    },

    /// Put a deleted issue back with its id, fields, sessions and links
    Restore {
        /// Issue ID (e.g. bork-1)
        id: String,
    },

    /// Permanently remove deleted issues and their saved plans
    Purge {
        /// Deleted issue ID (e.g. bork-1)
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<String>,

        /// Purge every deleted issue
        #[arg(long)]
        all: bool,
    },

    /// Forget an issue's stored agent session so the next launch starts fresh
    ResetSession {
        /// Issue ID (e.g. bork-1)
        id: String,

        /// Agent whose session to forget (defaults to the issue's agent)
        #[arg(long, value_parser = parse_agent_kind)]
        agent: Option<AgentKind>,
    },

    /// Show issue details
    Show {
        /// Issue ID (e.g. bork-1)
        id: String,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Move issues to a column
    Move {
        /// Issue IDs followed by the target column, unless --to is used
        args: Vec<String>,

        /// Move all issues linked to this issue id (its connected component)
        #[arg(long)]
        linked: Option<String>,

        /// Target column
        #[arg(long, value_enum, ignore_case = true)]
        to: Option<Column>,
    },
}

#[derive(Subcommand)]
enum IntegrationCommand {
    /// Link a Linear ticket to an issue
    AttachLinear {
        /// Issue ID (e.g. bork-1)
        issue_id: String,

        /// Linear issue identifier (e.g. VIL-123)
        linear_identifier: String,
    },

    /// Link a GitHub PR to an issue. The issue ID can be left out inside an
    /// agent session, where it defaults to `BORK_ISSUE_ID`.
    #[command(override_usage = "bork integration attach-pr [ISSUE_ID] <PR_NUMBER>")]
    AttachPr {
        /// Optional issue ID (e.g. bork-1), then the GitHub PR number
        #[arg(num_args = 1..=2, value_names = ["ISSUE_ID", "PR_NUMBER"], required = true)]
        args: Vec<String>,
    },

    /// Unlink a Linear ticket from an issue
    DetachLinear {
        /// Issue ID (e.g. bork-1)
        issue_id: String,

        /// Linear issue identifier (e.g. VIL-123)
        linear_identifier: String,
    },

    /// Unlink a GitHub PR from an issue
    DetachPr {
        /// Issue ID (e.g. bork-1)
        issue_id: String,

        /// GitHub PR number
        pr_number: u32,
    },

    /// Link a Linear project to an orchestrator issue
    AttachLinearProject {
        /// Issue ID (e.g. bork-1)
        issue_id: String,

        /// Linear project URL or slug (e.g. https://linear.app/acme/project/auth-1a2b3c4d5e6f)
        project: String,
    },

    /// Unlink a Linear project from an issue
    DetachLinearProject {
        /// Issue ID (e.g. bork-1)
        issue_id: String,

        /// Linear project URL or slug
        project: String,
    },

    /// Remove all Linear links from an issue
    ClearLinear {
        /// Issue ID (e.g. bork-1)
        issue_id: String,
    },

    /// Remove all PR links from an issue
    ClearPr {
        /// Issue ID (e.g. bork-1)
        issue_id: String,
    },

    /// Tie two bork issues together (symmetric link)
    Link {
        /// First issue ID (e.g. bork-1)
        issue_a: String,

        /// Second issue ID (e.g. bork-3)
        issue_b: String,
    },

    /// Remove a link between two bork issues
    Unlink {
        /// First issue ID (e.g. bork-1)
        issue_a: String,

        /// Second issue ID (e.g. bork-3)
        issue_b: String,
    },
}

fn main() -> anyhow::Result<()> {
    let command = apply_agents_help(Cli::command(), &agents_start_here());
    let matches = command.get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    match cli.command {
        Some(Command::Init {
            repo,
            directory,
            agent,
        }) => init::run_init(&repo, directory.as_deref(), agent, None),
        Some(Command::Install) => external::hooks::install(),
        Some(Command::Uninstall) => external::hooks::uninstall(),
        Some(Command::Worktree {
            issue_id,
            slug,
            title,
            base,
        }) => worktree::run_worktree(
            &issue_id,
            slug.as_deref(),
            title.as_deref(),
            base.as_deref(),
        ),
        Some(Command::Project { command }) => run_project_command(command),
        Some(Command::Issue { command }) => run_issue_command(command),
        Some(Command::Integration { command }) => run_integration_command(command),
        Some(Command::Config { command }) => run_config_command(command),
        Some(Command::Cloud { command }) => match command {
            CloudCommand::Login => cloud::login(),
            CloudCommand::Logout => cloud::logout(),
        },
        Some(Command::Update { check }) => {
            if check {
                update::run_check_command()
            } else {
                update::run_update()
            }
        }
        Some(Command::Backup {
            command: Some(BackupCommand::Status),
            ..
        }) => run_backup_status(),
        Some(Command::Backup {
            command: None,
            project,
            dry_run,
        }) => run_backup_command(project.as_deref(), dry_run),
        Some(Command::Import {
            file,
            project,
            root,
            force,
            dry_run,
        }) => run_import_command(file.as_deref(), project, root, force, dry_run),
        Some(Command::Prune {
            dry_run,
            yes,
            include,
            exclude,
            force,
        }) => run_prune_command(dry_run, yes, &include, &exclude, force),
        None => run_tui(),
    }
}

fn run_prune_command(
    dry_run: bool,
    yes: bool,
    include: &[String],
    exclude: &[String],
    force: bool,
) -> anyhow::Result<()> {
    use crate::prune::{
        apply_outcome_to_issues, discover_worktree_names, execute_removals, partition_selection,
        worktree_statuses, PruneAction, PruneCandidate, RemoveOutcome,
    };
    use std::collections::HashSet;
    use std::io::Write;

    let config = config::load_config();
    let state = config::load_state(&config.project_root);

    let names = discover_worktree_names(&config.project_root);
    let statuses = worktree_statuses(&config.project_root, &names);
    let sessions = external::mux::list_sessions();

    let mut candidates: Vec<PruneCandidate> = names
        .into_iter()
        .map(|name| {
            let issue = state
                .issues
                .iter()
                .find(|i| i.worktree.as_deref() == Some(name.as_str()));
            let session_alive =
                issue.is_some_and(|i| sessions.contains(&i.session_name(&config.project_name)));
            let status = statuses.get(&name).cloned();
            PruneCandidate::new(name, status, issue, session_alive)
        })
        .collect();

    if candidates.is_empty() {
        println!("No prunable worktrees found.");
        return Ok(());
    }

    let include_set: HashSet<&str> = include.iter().map(String::as_str).collect();
    let exclude_set: HashSet<&str> = exclude.iter().map(String::as_str).collect();
    for c in &mut candidates {
        if exclude_set.contains(c.worktree.as_str()) {
            c.action = PruneAction::Keep;
        } else if include_set.contains(c.worktree.as_str()) {
            c.action = PruneAction::Remove;
        }
    }

    println!("Worktrees:");
    for c in &candidates {
        let marker = match c.action {
            PruneAction::Remove => "[remove]",
            PruneAction::Keep => "[keep]  ",
        };
        let note = if c.is_dirty() {
            " (dirty)"
        } else if c.status.is_none() {
            " (git can't read it)"
        } else if c.session_alive {
            " (session running)"
        } else {
            ""
        };
        let issue = c.issue_id.as_deref().unwrap_or("(orphan)");
        println!("  {marker} {:<32}  {issue}{note}", c.worktree);
    }

    let (to_remove, dirty_names) = partition_selection(&candidates);
    if !dirty_names.is_empty() {
        eprintln!(
            "Skipping dirty worktrees (commit or stash first): {}",
            dirty_names.join(", ")
        );
    }

    if dry_run {
        println!(
            "\nDry run: {} worktree(s) would be removed",
            to_remove.len()
        );
        return Ok(());
    }

    if to_remove.is_empty() {
        println!("\nNothing to prune.");
        return Ok(());
    }

    if !yes {
        print!(
            "\nProceed and remove {} worktree(s)? [y/N] ",
            to_remove.len()
        );
        std::io::stdout().flush().ok();
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        let answer = input.trim().to_lowercase();
        if answer != "y" && answer != "yes" {
            println!("Aborted.");
            return Ok(());
        }
    }

    let outcome = execute_removals(&config.project_root, &to_remove, &dirty_names, force);

    for result in &outcome.results {
        match &result.outcome {
            RemoveOutcome::Removed => println!("Removed: {}", result.worktree),
            RemoveOutcome::Failed(msg) => println!("Failed: {} ({})", result.worktree, msg),
            RemoveOutcome::PlanNotSaved { error, .. } => println!(
                "Kept: {} (couldn't save its plan: {error})",
                result.worktree
            ),
        }
    }

    let now = app::unix_now();
    // On the state as it is now, not the copy loaded before the prompt and
    // the removals, so writes made meanwhile aren't lost.
    ops::with_state(&config.project_root, |state| {
        apply_outcome_to_issues(&mut state.issues, &outcome, now);
        state.last_prune_at = Some(now);
        Ok(())
    })?;

    println!("\nDone. Pruned {} worktree(s).", outcome.removed_count());
    worktree::empty_trash(&config.project_root);
    let plan_not_saved = outcome.plan_not_saved();
    if !plan_not_saved.is_empty() {
        anyhow::bail!(
            "kept {} worktree(s) whose plan couldn't be saved; fix it or re-run with --force to remove them and lose the plans",
            plan_not_saved.len()
        );
    }
    if outcome.failed_count() > 0 {
        anyhow::bail!(
            "{} worktree(s) failed, see .bork/errors.log",
            outcome.failed_count()
        );
    }
    Ok(())
}

const NOTHING_TO_BACK_UP: &str = "Nothing to back up. Opt a project in with `enabled = true` under [backup] in its .bork/config.toml.";

fn run_backup_command(project: Option<&str>, dry_run: bool) -> anyhow::Result<()> {
    let selection = match project {
        Some(name) => backup::Selection::Project(lookup_project_root(name)?),
        None => backup::Selection::All,
    };

    if dry_run {
        let Some(plan) = backup::plan(&selection)? else {
            println!("{NOTHING_TO_BACK_UP}");
            return Ok(());
        };
        println!("{}", plan.file.display());
        println!("  {}", backup::manifest::MANIFEST_FILE);
        for entry in &plan.entries {
            println!("  {}", entry.path);
        }
        warn_local_only_repos(&plan.local_only_repos);
        return Ok(());
    }

    let Some(outcome) = backup::run(&selection)? else {
        println!("{NOTHING_TO_BACK_UP}");
        return Ok(());
    };
    let what = if outcome.written {
        "wrote"
    } else {
        "unchanged"
    };
    println!(
        "{what} {} ({}, {})",
        outcome.file.display(),
        format_size(outcome.size),
        outcome.projects.join(", ")
    );
    warn_local_only_repos(&outcome.local_only_repos);
    if let Some(warning) = &outcome.status_warning {
        eprintln!("warning: {warning}");
    }
    Ok(())
}

fn run_import_command(
    file: Option<&Path>,
    project: Option<String>,
    root: Option<PathBuf>,
    force: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let opts = backup::import::Options {
        project,
        root: root.map(|r| cwd.join(r)),
        force,
        dry_run,
    };
    let file = match file {
        Some(file) => cwd.join(file),
        None => backup::full_backup_file().ok_or_else(|| {
            anyhow::anyhow!("no backup path configured; pass the backup file: bork import <file>")
        })?,
    };
    let report = backup::import::import(&file, &opts)?;
    println!("{}", report.render());
    if !dry_run && report.any_restored() {
        // Like `bork init`, a fresh machine needs the agent hooks. Project
        // skills came back with the restored files, so they're left alone.
        if let Err(err) = external::hooks::install_agent_hooks() {
            eprintln!("Warning: hook installation failed: {err}");
            eprintln!("You can run 'bork install' later to set up hooks.");
        }
    }
    if report.failed() {
        anyhow::bail!("some projects were not fully restored, see above");
    }
    Ok(())
}

/// Skipped nested repos aren't backed up; flag the ones with no remote,
/// since their content exists nowhere else.
fn warn_local_only_repos(repos: &[PathBuf]) {
    if repos.is_empty() {
        return;
    }
    eprintln!(
        "warning: these git repos are skipped and have no remote, so nothing else holds them:"
    );
    for repo in repos {
        eprintln!("  {}", repo.display());
    }
}

fn run_backup_status() -> anyhow::Result<()> {
    let settings = backup::config::load_settings();
    match &settings.path {
        Some(path) => println!(
            "path: {} (backed up daily, and on `bork backup`)",
            path.display()
        ),
        None => println!("path: not set (set `path` under [backup] in ~/.config/bork/config.toml)"),
    }
    println!("this machine: {}", backup::backup_file_name());

    println!("projects:");
    for entry in global_config::list_projects() {
        match backup::config::project_enabled(&entry.path) {
            Ok(true) => println!("  {}: on", entry.name),
            Ok(false) => println!("  {}: off", entry.name),
            Err(err) => println!("  {}: unknown ({err:#})", entry.name),
        }
    }

    let records = backup::status::read(&backup::status::status_path()).archives;
    if records.is_empty() {
        println!("no backups yet");
        return Ok(());
    }
    let now = app::unix_now();
    println!("files:");
    for (file, s) in records {
        let ago = ops::format_age(now.saturating_sub(s.last_run_at));
        let result = if s.ok {
            format!("ok {ago} ago")
        } else {
            let since = s
                .last_success_at
                .map(|t| {
                    format!(
                        ", last success {} ago",
                        ops::format_age(now.saturating_sub(t))
                    )
                })
                .unwrap_or_default();
            format!("FAILED {ago} ago: {}{since}", s.error.unwrap_or_default())
        };
        let size = if s.last_success_at.is_some() {
            format!(", {} ({})", format_size(s.size), s.projects.join(", "))
        } else {
            String::new()
        };
        println!("  {}: {result}{size}", file.display());
        if !s.local_only_repos.is_empty() {
            println!("    skipped repos with no remote (not backed up anywhere):");
            for repo in &s.local_only_repos {
                println!("      {}", repo.display());
            }
        }
    }
    Ok(())
}

fn format_size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

fn run_project_command(command: ProjectCommand) -> anyhow::Result<()> {
    match command {
        ProjectCommand::List { json } => {
            global_config::prune_stale_projects();
            let projects = global_config::list_projects();
            if json {
                println!("{}", serde_json::to_string_pretty(&projects)?);
            } else if projects.is_empty() {
                println!("No projects registered.");
                println!("Run 'bork init' or 'bork project add' to register a project.");
            } else {
                for entry in &projects {
                    match &entry.label {
                        Some(label) => {
                            println!("  {} [{}] ({})", label, entry.name, entry.path.display())
                        }
                        None => println!("  {} ({})", entry.name, entry.path.display()),
                    }
                }
            }
            Ok(())
        }
        ProjectCommand::Add { path } => {
            let target = match path {
                Some(p) => PathBuf::from(p),
                None => std::env::current_dir()?,
            };
            if !target.join(".bork").join("config.toml").exists() {
                anyhow::bail!(
                    "No bork project found in {}. Run 'bork init' first.",
                    target.display()
                );
            }
            let config = config::load_config_from(&target);
            global_config::register_project(&config.project_name, &target)?;
            println!(
                "Registered project '{}' at {}",
                config.project_name,
                target.display()
            );
            Ok(())
        }
        ProjectCommand::Remove { path } => {
            let target = match path {
                Some(p) => PathBuf::from(p),
                None => std::env::current_dir()?,
            };
            let removed = global_config::unregister_project(&target)?;
            if removed {
                println!("Unregistered project at {}", target.display());
            } else {
                println!("No project registered at {}", target.display());
            }
            Ok(())
        }
    }
}

/// `bork config`: every key comes from `config::CONFIG_KEYS`.
fn run_config_command(command: ConfigCommand) -> anyhow::Result<()> {
    let project_root = config::find_project_root();
    let config = config::load_config_from(&project_root);

    match command {
        ConfigCommand::List => {
            for key in config::CONFIG_KEYS {
                println!("{} = {}", key.name, key.display(&config));
            }
            Ok(())
        }
        ConfigCommand::Get { key } => {
            let key = require_config_key(&key)?;
            println!("{}", key.display(&config));
            Ok(())
        }
        ConfigCommand::Set { key, value, global } => {
            let key = require_config_key(&key)?;
            let (path, literal) = config::set_config_value(&project_root, global, key, &value)?;
            println!("Set {} = {} in {}", key.name, literal, path.display());
            Ok(())
        }
    }
}

fn require_config_key(name: &str) -> anyhow::Result<&'static config::ConfigKey> {
    config::find_config_key(name).ok_or_else(|| {
        let names: Vec<&str> = config::CONFIG_KEYS.iter().map(|key| key.name).collect();
        anyhow::anyhow!("unknown config key '{name}'. Keys: {}", names.join(", "))
    })
}

/// Purge deleted issues past `keep_deleted_days`. Best effort: a failure is a
/// warning, since the command the user ran already succeeded.
fn purge_expired_deleted(project_root: &Path) {
    match ops::purge_deleted(project_root, ops::PurgeTarget::Expired) {
        Ok(purged) => {
            for entry in purged {
                eprintln!(
                    "Purged {} (deleted over the keep_deleted_days limit)",
                    entry.issue.id
                );
            }
        }
        Err(e) => eprintln!("bork: warning: couldn't purge old deleted issues: {e:#}"),
    }
}

/// Load a project's state for the TUI, purging deleted issues past
/// `keep_deleted_days` first. The TUI can't print, so a failed purge goes to
/// `.bork/errors.log`.
fn load_state_for_tui(project_root: &Path) -> config::AppState {
    if let Err(e) = ops::purge_deleted(project_root, ops::PurgeTarget::Expired) {
        config::append_error_log(
            project_root,
            &[format!("Couldn't purge old deleted issues: {e:#}")],
        );
    }
    // Quitting can cut a removal's delete short.
    let root = project_root.to_path_buf();
    std::thread::spawn(move || worktree::empty_trash(&root));
    config::load_state(project_root)
}

fn run_issue_command(command: IssueCommand) -> anyhow::Result<()> {
    let project_root = config::find_project_root();

    match command {
        IssueCommand::List {
            json,
            column,
            linked,
            deleted,
        } => {
            if deleted {
                purge_expired_deleted(&project_root);
                println!("{}", ops::list_deleted(&project_root, json)?);
                return Ok(());
            }
            let output = ops::list_issues(
                &project_root,
                &ops::ListOptions {
                    column,
                    json,
                    linked,
                },
            )?;
            println!("{}", output);
            Ok(())
        }
        IssueCommand::Create {
            title,
            column,
            agent,
            mode,
            prompt,
            model,
            kind,
        } => {
            let issue = ops::create_issue(
                &project_root,
                ops::CreateOptions {
                    title,
                    column,
                    agent_kind: agent,
                    agent_mode: mode,
                    prompt,
                    model,
                    kind,
                },
            )?;
            println!("Created {}: \"{}\"", issue.id, issue.title);
            Ok(())
        }
        IssueCommand::Start {
            title,
            prompt,
            agent,
            mode,
            model,
            slug,
            no_worktree,
            base,
            project,
            link,
            linear,
        } => {
            let project_root = resolve_start_project_root(project.as_deref())?;
            let report = start_issue(
                &project_root,
                StartIssueOptions {
                    title,
                    prompt,
                    agent_kind: agent,
                    agent_mode: mode,
                    model,
                    slug,
                    no_worktree,
                    base_branch: base,
                    link,
                    linear,
                },
            )?;
            println!("Started {}: \"{}\"", report.issue_id, report.title);
            if let Some(worktree_dir) = report.worktree_dir {
                println!("Worktree: {}/", worktree_dir);
            }
            if let Some(linked) = report.linked_to {
                println!("Linked:   {}", linked);
            }
            println!("Session:  {}", report.session_name);
            println!("Attach:   tmux attach -t {}", report.session_name);
            Ok(())
        }
        IssueCommand::Update {
            id,
            title,
            column,
            agent,
            mode,
            prompt,
            model,
            kind,
            session,
        } => {
            let attaching = session.is_some();
            let issue = ops::update_issue(
                &project_root,
                &id,
                ops::UpdateOptions {
                    title,
                    column,
                    agent_kind: agent,
                    agent_mode: mode,
                    prompt,
                    model,
                    kind,
                    session,
                },
            )?;
            println!("Updated {}: \"{}\"", issue.id, issue.title);
            if let Some(sid) = issue.current_session_id().filter(|_| attaching) {
                println!(
                    "Attached {} session {sid}; the next launch resumes it",
                    issue.agent_kind
                );
            }
            Ok(())
        }
        IssueCommand::Archive { id, force } => {
            let report = ops::archive_issue(&project_root, &id, force)?;
            println!("Archived {}: \"{}\"", report.issue_id, report.title);
            if let Some(worktree_dir) = report.worktree_removed {
                println!("Removed worktree: {}/", worktree_dir);
            }
            if let Some(code) = report.teardown_failed {
                eprintln!(
                    "Warning: teardown_script failed (exit {code}); removed anyway (--force)"
                );
            }
            if report.session_killed {
                println!("Killed session: {}", report.session_name);
            }
            Ok(())
        }
        IssueCommand::Delete { id } => {
            let issue = ops::delete_issue(&project_root, &id)?;
            println!(
                "Deleted {}: \"{}\" (restore with `bork issue restore {}`)",
                issue.id, issue.title, issue.id
            );
            purge_expired_deleted(&project_root);
            Ok(())
        }
        IssueCommand::Restore { id } => {
            let issue = ops::restore_issue(&project_root, &id)?;
            println!("Restored {}: \"{}\"", issue.id, issue.title);
            if !issue.linked_issues.is_empty() {
                println!("Linked:   {}", issue.linked_issues.join(", "));
            }
            Ok(())
        }
        IssueCommand::Purge { id, all } => {
            let target = match id.as_deref() {
                Some(id) => ops::PurgeTarget::One(id),
                None if all => ops::PurgeTarget::All,
                None => anyhow::bail!("Pass an issue id or --all"),
            };
            let purged = ops::purge_deleted(&project_root, target)?;
            if purged.is_empty() {
                println!("No deleted issues to purge");
            }
            for entry in &purged {
                println!("Purged {}: \"{}\"", entry.issue.id, entry.issue.title);
            }
            Ok(())
        }
        IssueCommand::Launch { id } => external::agent::exec_launch(&project_root, &id),
        IssueCommand::ResetSession { id, agent } => {
            let reset = ops::reset_session(&project_root, &id, agent)?;
            if reset.removed {
                println!(
                    "Forgot {}'s {} session; the next launch starts a new one",
                    reset.issue_id, reset.agent
                );
            } else {
                println!("{} has no stored {} session", reset.issue_id, reset.agent);
            }
            Ok(())
        }
        IssueCommand::Show { id, json } => {
            let output = ops::show_issue(&project_root, &id, json)?;
            println!("{}", output);
            Ok(())
        }
        IssueCommand::Move {
            mut args,
            linked,
            to,
        } => {
            let to = match to {
                Some(column) => column,
                None => {
                    let Some(column) = args.pop() else {
                        anyhow::bail!("provide a target column or --to <column>");
                    };
                    types::parse_value_enum(&column)
                        .map_err(|err| anyhow::anyhow!("target column: {err}"))?
                }
            };
            let ids = args;
            if ids.is_empty() && linked.is_none() {
                anyhow::bail!("provide at least one issue id or --linked <id>");
            }

            let report = ops::move_issues(&project_root, &ids, linked.as_deref(), to)?;
            println!("Moved {} issues to {}", report.moved.len(), to);
            if !report.skipped.is_empty() {
                eprintln!("Skipped missing issues: {}", report.skipped.join(", "));
            }
            Ok(())
        }
    }
}

/// The issue the current agent session works on, from `BORK_ISSUE_ID`.
fn session_issue_id() -> Option<String> {
    std::env::var(external::process::BORK_ISSUE_ID_VAR)
        .ok()
        .filter(|id| !id.is_empty())
}

/// Split `attach-pr` args into (issue id, PR number). A lone PR number uses
/// the session's issue id.
fn resolve_attach_pr_args(
    args: &[impl AsRef<str>],
    session_issue_id: Option<String>,
) -> anyhow::Result<(String, u32)> {
    let (issue_id, pr_number) = match args {
        [pr] => {
            let Some(id) = session_issue_id else {
                anyhow::bail!(
                    "no issue id given and BORK_ISSUE_ID is not set; use `bork integration attach-pr <issue-id> <pr-number>`"
                );
            };
            (id, pr.as_ref())
        }
        [id, pr] => (id.as_ref().to_string(), pr.as_ref()),
        _ => anyhow::bail!("expected `[issue-id] <pr-number>`"),
    };
    let pr_number = pr_number
        .trim_start_matches('#')
        .parse::<u32>()
        .map_err(|_| anyhow::anyhow!("invalid PR number: {pr_number}"))?;
    Ok((issue_id, pr_number))
}

struct StartIssueOptions {
    title: String,
    prompt: Option<String>,
    agent_kind: Option<AgentKind>,
    agent_mode: Option<AgentMode>,
    model: Option<String>,
    slug: Option<String>,
    no_worktree: bool,
    base_branch: Option<String>,
    /// Explicit issue id to link the new issue to. Falls back to `BORK_ISSUE_ID`
    /// (the spawning agent's issue) when None.
    link: Option<String>,
    /// Linear ticket identifier to link before launch.
    linear: Option<String>,
}

struct StartIssueReport {
    issue_id: String,
    title: String,
    worktree_dir: Option<String>,
    session_name: String,
    linked_to: Option<String>,
}

fn resolve_start_project_root(project: Option<&str>) -> anyhow::Result<PathBuf> {
    let Some(project) = project else {
        return Ok(config::find_project_root());
    };

    global_config::prune_stale_projects();
    lookup_project_root(project)
}

/// Resolve a project path, name or label without touching the registry.
fn lookup_project_root(project: &str) -> anyhow::Result<PathBuf> {
    let project_path = Path::new(project);
    if project_path.exists() {
        if let Some(root) = find_project_root_from(project_path) {
            return Ok(root);
        }
    }

    global_config::list_projects()
        .into_iter()
        .filter(|entry| entry.path.exists())
        .find(|entry| entry.name == project || entry.label.as_deref() == Some(project))
        .map(|entry| entry.path)
        .ok_or_else(|| anyhow::anyhow!("Project '{}' not found", project))
}

fn find_project_root_from(path: &Path) -> Option<PathBuf> {
    let mut dir = if path.is_file() { path.parent()? } else { path };

    loop {
        if dir.join(".bork").is_dir() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

fn start_issue(project_root: &Path, opts: StartIssueOptions) -> anyhow::Result<StartIssueReport> {
    let config = config::load_config_from(project_root);
    let mut issue = ops::create_issue(
        project_root,
        ops::CreateOptions {
            title: opts.title.clone(),
            column: None,
            agent_kind: opts.agent_kind,
            agent_mode: opts.agent_mode,
            prompt: opts.prompt,
            model: opts.model,
            kind: Some(IssueKind::Agentic),
        },
    )?;
    // Linked before launch so the ticket lands in the agent's prompt.
    if let Some(identifier) = opts.linear.as_deref() {
        issue = ops::attach_linear(project_root, &issue.id, linear_link(identifier))?;
    }

    let worktree_dir = if opts.no_worktree {
        None
    } else {
        let slug = opts
            .slug
            .unwrap_or_else(|| worktree::slugify_title(&opts.title));
        let result = worktree::create_worktree_in(
            &config,
            &issue.id,
            Some(&slug),
            None,
            opts.base_branch.as_deref(),
        )?;
        issue.attach_worktree(result.worktree_dir.clone());
        Some(result.worktree_dir)
    };

    let outcome = external::agent::launch_session(&issue, &config)
        .map_err(|e| anyhow::anyhow!("Failed to launch agent: {e}"))?;

    // Resolve the link target: explicit --link wins, else the spawning agent's
    // issue from BORK_ISSUE_ID. Only link when the target exists in this same
    // project (cross-project spawns won't resolve and are skipped).
    let explicit_link = opts.link.is_some();
    let link_target = opts
        .link
        .or_else(session_issue_id)
        .filter(|id| !id.is_empty() && !ops::same_issue_id(id, &issue.id));

    let linked_to = ops::record_start(
        project_root,
        &issue,
        outcome.agent_session_id,
        outcome.setup_ran,
        link_target.as_deref(),
    )?;

    // An env-derived target missing here means a cross-project spawn: skip
    // quietly. An explicit --link miss is a user error worth noting.
    if let (None, Some(target), true) = (&linked_to, &link_target, explicit_link) {
        eprintln!(
            "Warning: --link target '{}' not found in this project; issue not linked",
            target
        );
    }

    Ok(StartIssueReport {
        issue_id: issue.id,
        title: issue.title,
        worktree_dir,
        session_name: outcome.session_name,
        linked_to,
    })
}

/// The link to store for a Linear identifier given on the command line, with
/// its URL when Linear can be asked. Linking works without Linear set up, so
/// a failed lookup only warns and stores the bare identifier.
fn linear_link(identifier: &str) -> types::LinkedLinear {
    let bare = types::LinkedLinear::bare(identifier);
    if !external::linear::check_available() {
        return bare;
    }
    match external::linear::fetch_issue_link(&bare.identifier) {
        Ok(found) => found,
        Err(error) => {
            eprintln!(
                "Warning: could not look up {} in Linear: {error}",
                bare.identifier
            );
            bare
        }
    }
}

fn run_integration_command(command: IntegrationCommand) -> anyhow::Result<()> {
    let project_root = config::find_project_root();

    match command {
        IntegrationCommand::AttachLinear {
            issue_id,
            linear_identifier,
        } => {
            let issue =
                ops::attach_linear(&project_root, &issue_id, linear_link(&linear_identifier))?;
            println!(
                "Linked {} to Linear {}",
                issue.id,
                linear_identifier.to_uppercase()
            );
            Ok(())
        }
        IntegrationCommand::AttachLinearProject { issue_id, project } => {
            let found = external::linear::fetch_project(&project)?;
            let issue = ops::attach_linear_project(&project_root, &issue_id, found.to_link(false))?;
            println!("Linked {} to Linear project {}", issue.id, found.name);
            Ok(())
        }
        IntegrationCommand::DetachLinearProject { issue_id, project } => {
            let slug = external::linear::project_slug(&project).ok_or_else(|| {
                anyhow::anyhow!("'{project}' is not a Linear project URL or slug")
            })?;
            let issue = ops::detach_linear_project(&project_root, &issue_id, &slug)?;
            println!("Unlinked Linear project {} from {}", slug, issue.id);
            Ok(())
        }
        IntegrationCommand::AttachPr { args } => {
            let (issue_id, pr_number) = resolve_attach_pr_args(&args, session_issue_id())?;
            let issue = ops::attach_pr(&project_root, &issue_id, pr_number)?;
            println!("Linked {} to PR #{}", issue.id, pr_number);
            Ok(())
        }
        IntegrationCommand::DetachLinear {
            issue_id,
            linear_identifier,
        } => {
            let issue = ops::detach_linear(&project_root, &issue_id, &linear_identifier)?;
            println!(
                "Unlinked Linear {} from {}",
                linear_identifier.to_uppercase(),
                issue.id
            );
            Ok(())
        }
        IntegrationCommand::DetachPr {
            issue_id,
            pr_number,
        } => {
            let issue = ops::detach_pr(&project_root, &issue_id, pr_number)?;
            println!("Unlinked PR #{} from {}", pr_number, issue.id);
            Ok(())
        }
        IntegrationCommand::ClearLinear { issue_id } => {
            let issue = ops::clear_linear(&project_root, &issue_id)?;
            println!("Removed all Linear links from {}", issue.id);
            Ok(())
        }
        IntegrationCommand::ClearPr { issue_id } => {
            let issue = ops::clear_pr(&project_root, &issue_id)?;
            println!("Removed all PR links from {}", issue.id);
            Ok(())
        }
        IntegrationCommand::Link { issue_a, issue_b } => {
            let (a, b) = ops::link_issues(&project_root, &issue_a, &issue_b)?;
            println!("Linked {} <-> {}", a, b);
            Ok(())
        }
        IntegrationCommand::Unlink { issue_a, issue_b } => {
            let (a, b) = ops::unlink_issues(&project_root, &issue_a, &issue_b)?;
            println!("Unlinked {} <-> {}", a, b);
            Ok(())
        }
    }
}

struct SharedWorkers {
    tmux_rx: mpsc::Receiver<HashSet<String>>,
    tmux_wake_tx: mpsc::Sender<()>,
    port_rx: mpsc::Receiver<PortPollResult>,
    port_sessions: Arc<Mutex<HashSet<String>>>,
    linear_rx: Option<mpsc::Receiver<LinearPollResult>>,
    linear_wake_tx: mpsc::Sender<()>,
    linear_wake_rx: Option<mpsc::Receiver<()>>,
    tuicr_rx: Option<mpsc::Receiver<external::tuicr::DraftComments>>,
    backup_rx: mpsc::Receiver<backup::schedule::Report>,
    backup_wake_tx: mpsc::Sender<()>,
    shutdown: Arc<AtomicBool>,
    /// While set, all pollers idle instead of spawning subprocesses. Used when
    /// the terminal is handed over to a tmux popup or external editor.
    poll_suspended: Arc<AtomicBool>,
}

struct ProjectWorkers {
    session_rx: mpsc::Receiver<HashMap<String, AgentStatusInfo>>,
    session_wake_tx: mpsc::Sender<()>,
    git_rx: mpsc::Receiver<GitPollResult>,
    git_wake_tx: mpsc::Sender<()>,
    git_classes: Arc<Mutex<HashMap<String, PollClass>>>,
    pr_rx: mpsc::Receiver<PrPollResult>,
    pr_wake_tx: mpsc::Sender<github_poll::Wake>,
    linked_prs: Arc<Mutex<github_poll::Targets>>,
}

fn spawn_shared_workers() -> SharedWorkers {
    let shutdown = Arc::new(AtomicBool::new(false));
    let poll_suspended = Arc::new(AtomicBool::new(false));

    let (tmux_wake_tx, tmux_wake_rx) = mpsc::channel::<()>();
    external::mux::watch_sessions(tmux_wake_tx.clone(), poll_suspended.clone());
    let tmux_rx = spawn_tmux_session_worker(poll_suspended.clone(), tmux_wake_rx);

    let port_sessions = Arc::new(Mutex::new(HashSet::<String>::new()));
    let port_rx = spawn_port_poll_worker(
        port_sessions.clone(),
        poll_suspended.clone(),
        shutdown.clone(),
    );

    let (linear_wake_tx, linear_wake_rx) = mpsc::channel::<()>();

    let (backup_wake_tx, backup_wake_rx) = mpsc::channel::<()>();
    let backup_rx = spawn_backup_worker(poll_suspended.clone(), backup_wake_rx);

    SharedWorkers {
        tmux_rx,
        tmux_wake_tx,
        port_rx,
        port_sessions,
        linear_rx: None,
        linear_wake_tx,
        linear_wake_rx: Some(linear_wake_rx),
        tuicr_rx: None,
        backup_rx,
        backup_wake_tx,
        shutdown,
        poll_suspended,
    }
}

/// PR poller for a project that is neither focused nor a swimlane, so its
/// sidebar dot reflects PR attention without full git or agent-status
/// workers. Worktree branches come from one cheap `git worktree list`, so
/// cards whose PR is only found by branch still count.
struct BackgroundPrWorker {
    pr_rx: mpsc::Receiver<PrPollResult>,
    pr_wake_tx: mpsc::Sender<github_poll::Wake>,
    targets: Arc<Mutex<github_poll::Targets>>,
    branch_rx: mpsc::Receiver<HashMap<String, String>>,
    /// Never sent on; dropping it stops the branch thread.
    _branch_stop_tx: mpsc::Sender<()>,
}

fn spawn_background_pr_worker(
    project: &app::Project,
    suspended: &Arc<AtomicBool>,
) -> BackgroundPrWorker {
    let targets = Arc::new(Mutex::new(github_poll::Targets::for_project(project)));
    let (pr_wake_tx, pr_wake_rx) = mpsc::channel();
    let pr_rx = spawn_pr_poll_worker(
        project.config.project_root.join("main"),
        targets.clone(),
        suspended.clone(),
        pr_wake_rx,
        BACKGROUND_PR_POLL_INTERVAL,
    );
    let (branch_tx, branch_rx) = mpsc::channel();
    let (branch_stop_tx, branch_stop_rx) = mpsc::channel::<()>();
    let project_root = project.config.project_root.clone();
    let suspended = suspended.clone();
    thread::spawn(move || loop {
        wait_while_suspended(&suspended);
        let branches = external::git::list_project_branches(&project_root);
        if branch_tx.send(branches).is_err() {
            break;
        }
        if !sleep_with_wake(&branch_stop_rx, BACKGROUND_BRANCH_POLL_INTERVAL) {
            break;
        }
    });
    BackgroundPrWorker {
        pr_rx,
        pr_wake_tx,
        targets,
        branch_rx,
        _branch_stop_tx: branch_stop_tx,
    }
}

/// Only stores the PR data: imports and title rewrites wait until the project
/// is shown and gets its full workers.
fn drain_background_pr_worker(project: &mut app::Project, worker: &BackgroundPrWorker) -> bool {
    let mut needs_redraw = false;
    while let Ok(branches) = worker.branch_rx.try_recv() {
        if project.live.background_branches.as_ref() != Some(&branches) {
            project.live.background_branches = Some(branches);
            needs_redraw = true;
        }
    }

    let requested = github_poll::Targets::for_project(project);
    let mut targets = worker
        .targets
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if *targets != requested {
        *targets = requested;
        let _ = worker.pr_wake_tx.send(github_poll::Wake::TargetsChanged);
    }
    drop(targets);

    while let Ok(pr_result) = worker.pr_rx.try_recv() {
        needs_redraw |= apply_pr_result(project, pr_result) != PrApplied::Unchanged;
    }
    needs_redraw
}

fn spawn_project_workers(
    project: &app::Project,
    suspended: &Arc<AtomicBool>,
    git_pool: &GitStatusPool,
) -> ProjectWorkers {
    let project_root = project.config.project_root.clone();

    let status_dir = config::agent_status_dir(&project_root);
    let (session_wake_tx, session_wake_rx) = mpsc::channel::<()>();
    let session_rx = spawn_agent_status_worker(status_dir, suspended.clone(), session_wake_rx);

    let git_classes = Arc::new(Mutex::new(project.worktree_poll_classes()));
    let (git_wake_tx, git_wake_rx) = mpsc::channel::<()>();
    let git_rx = spawn_git_status_worker(
        project_root.clone(),
        git_classes.clone(),
        git_pool.clone(),
        suspended.clone(),
        git_wake_rx,
    );

    let (pr_wake_tx, pr_wake_rx) = mpsc::channel::<github_poll::Wake>();
    let main_worktree = project_root.join("main");
    let linked_prs = Arc::new(Mutex::new(github_poll::Targets::for_project(project)));
    let pr_rx = spawn_pr_poll_worker(
        main_worktree,
        linked_prs.clone(),
        suspended.clone(),
        pr_wake_rx,
        PR_POLL_INTERVAL,
    );

    ProjectWorkers {
        session_rx,
        session_wake_tx,
        git_rx,
        git_wake_tx,
        git_classes,
        pr_rx,
        pr_wake_tx,
        linked_prs,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrApplied {
    Unchanged,
    /// Only loading state or the GitHub user changed.
    Redraw,
    /// PR data changed, so imports and title rewrites should run.
    DataChanged,
}

/// Store one PR poll result in the project's live state. Shared by the full
/// project workers and the PR-only background poller.
fn apply_pr_result(project: &mut app::Project, pr_result: PrPollResult) -> PrApplied {
    project.github_available = !pr_result.gh_missing;
    let live = &mut project.live;
    if pr_result.started {
        live.gh_missing = false;
        live.pr_refreshing = true;
        return PrApplied::Redraw;
    }
    let changed = !pr_result.refreshed_stacks.is_empty()
        || live.gh_missing != pr_result.gh_missing
        || live.stacks_unsupported != pr_result.stacks_unsupported
        || live.pr_refreshing
        || live.authored_prs_ready != Some(pr_result.authored_ready)
        || live.review_prs_ready != Some(pr_result.reviews_ready)
        || live.stack_errors != pr_result.stack_errors
        || !live.pr_poll_done
        || live.pr_loading_more != pr_result.loading_more
        || live.github_error != pr_result.error
        || live.stacks_available != pr_result.stacks.is_some()
        || live.pr_statuses != pr_result.prs
        || live.pr_statuses_by_number != pr_result.prs_by_number
        || pr_result
            .stacks
            .as_ref()
            .is_some_and(|stacks| live.github_stacks != *stacks)
        || live.user_prs != pr_result.user_prs
        || live.review_requested_prs != pr_result.review_requested_prs
        || live.review_stacks != pr_result.review_stacks
        || live.changes_requested_prs != pr_result.changes_requested_prs;
    let mut user_changed = false;
    if pr_result.github_user.is_some() && live.github_user != pr_result.github_user {
        live.github_user = pr_result.github_user;
        user_changed = true;
    }
    if !changed {
        if user_changed {
            return PrApplied::Redraw;
        }
        return PrApplied::Unchanged;
    }
    live.pr_refreshing = false;
    live.authored_prs_ready = Some(pr_result.authored_ready);
    live.review_prs_ready = Some(pr_result.reviews_ready);
    live.stack_errors = pr_result.stack_errors;
    live.gh_missing = pr_result.gh_missing;
    live.stacks_unsupported = pr_result.stacks_unsupported;
    live.github_error = pr_result.error;
    live.pr_loading_more = pr_result.loading_more;
    live.pr_statuses = pr_result.prs;
    live.pr_statuses_by_number = pr_result.prs_by_number;
    live.stacks_available = pr_result.stacks.is_some();
    if let Some(stacks) = pr_result.stacks {
        live.github_stacks = stacks;
    }
    live.user_prs = pr_result.user_prs;
    live.review_requested_prs = pr_result.review_requested_prs;
    live.review_stacks = pr_result.review_stacks;
    live.changes_requested_prs = pr_result.changes_requested_prs;
    live.pr_poll_done = true;
    PrApplied::DataChanged
}

/// Outcome of draining one project's worker channels for a single tick.
struct DrainOutcome {
    needs_redraw: bool,
    /// Status message produced by `sync_prs_as_issues`, surfaced by the caller
    /// (the helper owns only the `Project`, not the `App`).
    message: Option<String>,
    /// Error messages for Done-TTL sessions that hit the kill-attempt cap.
    give_up_messages: Vec<String>,
    /// Issue ids whose in-flight launch must be invalidated (their session was
    /// auto-killed mid-detection). The caller owns the `App` launch state.
    invalidate_issue_ids: Vec<String>,
}

/// Drains the per-project agent-status, git, and PR worker channels for one
/// tick and applies the resulting state to `project`.
///
/// Shared by the focused project and each swimlane so both paths stay in sync:
/// imported issue titles are rewritten from fresh PR titles, and a git wake is
/// sent after any worktree reassignment. Diff-before-assign gating is preserved
/// so an idle project never rebuilds its widget tree.
fn drain_project_workers(
    project: &mut app::Project,
    workers: &ProjectWorkers,
    action_tx: &mpsc::Sender<ActionResult>,
    now: u64,
    picker: bool,
    protected_imports: &HashSet<String>,
) -> DrainOutcome {
    let mut needs_redraw = false;
    let mut message = None;
    let mut requested = github_poll::Targets::for_project(project);
    requested.picker = picker;
    let mut linked_prs = workers
        .linked_prs
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if *linked_prs != requested {
        *linked_prs = requested;
        let _ = workers.pr_wake_tx.send(github_poll::Wake::TargetsChanged);
    }
    drop(linked_prs);

    // --- Auto-kill Done sessions past TTL ---
    // Runs for every worker-owning project (focused + swimlanes). Attempts are
    // capped in ephemeral LiveState so an undying session can't retry forever.
    let cleanup = project.drive_session_cleanup(now);
    needs_redraw |= cleanup.needs_redraw;
    let project_root = project.config.project_root.clone();
    for session_name in cleanup.kill_sessions {
        let tx = action_tx.clone();
        let root = project_root.clone();
        thread::spawn(move || {
            let _ = tx.send(handler::terminate_to_result(
                &root,
                &session_name,
                format!("Auto-killed session '{}' (done TTL)", session_name),
                format!("Session '{}' was already stopped", session_name),
            ));
        });
    }

    // --- Agent status ---
    while let Ok(statuses) = workers.session_rx.try_recv() {
        if project.live.agent_statuses != statuses {
            project.live.agent_statuses = statuses;
            needs_redraw = true;
        }
    }

    // --- Git status ---
    let mut git_data_changed = false;
    while let Ok(mut git_result) = workers.git_rx.try_recv() {
        // A poll that started before a prune or archive still lists the
        // worktrees it removed, and would hand them back to their issues.
        let project_root = &project.config.project_root;
        git_result
            .branches
            .retain(|worktree, _| project_root.join(worktree).is_dir());
        let live = &mut project.live;
        // The first poll must always register (sets git_poll_done) even
        // when the data matches the empty default.
        if !live.git_poll_done
            || live.worktree_statuses != git_result.statuses
            || live.worktree_branches != git_result.branches
        {
            live.worktree_statuses = git_result.statuses;
            live.worktree_branches = git_result.branches;
            live.git_poll_done = true;
            git_data_changed = true;
            needs_redraw = true;
        }
    }

    // --- PR status ---
    let mut pr_data_changed = false;
    let mut refreshed_stacks = HashSet::new();
    while let Ok(pr_result) = workers.pr_rx.try_recv() {
        refreshed_stacks.extend(&pr_result.refreshed_stacks);
        let applied = apply_pr_result(project, pr_result);
        needs_redraw |= applied != PrApplied::Unchanged;
        if applied != PrApplied::DataChanged {
            continue;
        }
        pr_data_changed = true;

        // Rewrite imported issue titles from the fresh PR titles.
        let pr_titles: Vec<(u32, String)> = project
            .live
            .pr_statuses
            .values()
            .chain(project.live.review_requested_prs.iter())
            .map(|pr| (pr.number, pr.title.clone()))
            .collect();
        for issue in &mut project.issues {
            if let Some(pr_num) = issue.pr_number {
                if issue.pr_imported {
                    if let Some((_, title)) = pr_titles.iter().find(|(n, _)| *n == pr_num) {
                        issue.title = title.clone();
                    }
                }
            }
        }
    }

    // --- Auto-import open PRs as issues (only when new PR data arrived) ---
    if pr_data_changed {
        let stack_changed = project.sync_stack_reviews(protected_imports);
        let reconciled = project.reconcile_stack_imports(&refreshed_stacks, protected_imports);
        let (changed, msg) = project.sync_prs_as_issues();
        message = msg;
        if reconciled > 0 {
            let cleanup = format!("Removed {reconciled} duplicate stack imports");
            message =
                Some(message.map_or_else(|| cleanup.clone(), |msg| format!("{msg}, {cleanup}")));
        }
        if changed || stack_changed || reconciled > 0 {
            project.mark_dirty();
        }
    }

    // --- Auto-assign worktrees ---
    // Runs when git data changed OR when issues changed (state_dirty):
    // a freshly created issue whose worktree already exists must be
    // assigned even if the git poll data is identical. Gated on
    // git_poll_done so an empty pre-poll branch map can't wipe worktrees.
    if git_data_changed || (project.state_dirty && project.live.git_poll_done) {
        let mut worktree_changed = project.auto_assign_worktrees();
        worktree_changed = project.clear_stale_worktrees() || worktree_changed;
        if worktree_changed {
            let _ = workers.git_wake_tx.send(());
            project.mark_dirty();
        }
    }

    // --- Update git poll classes when issues changed columns or git data arrived ---
    // Drives the worker's adaptive cadence: in-progress worktrees hot, done
    // skipped, the rest cold. When the classification actually changes (e.g. a
    // card moved columns), wake the worker so a newly-cold worktree's pending
    // edits show immediately instead of waiting out its slow cadence.
    if git_data_changed || project.state_dirty {
        let next = project.worktree_poll_classes();
        let mut classes = workers
            .git_classes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *classes != next {
            *classes = next;
            drop(classes);
            let _ = workers.git_wake_tx.send(());
        }
    }

    DrainOutcome {
        needs_redraw,
        message,
        give_up_messages: cleanup.give_up_messages,
        invalidate_issue_ids: cleanup.invalidate_issue_ids,
    }
}

/// Apply a `DrainOutcome` to the `App`: invalidate any auto-killed in-flight
/// launches and surface messages. Returns whether the UI needs a redraw. Kept
/// at the App level because the drain helper owns only a single `Project`.
fn apply_drain_outcome(app: &mut app::App, outcome: DrainOutcome) -> bool {
    for issue_id in &outcome.invalidate_issue_ids {
        app.invalidate_inflight_launch(issue_id);
    }
    // A give-up error takes precedence over the routine sync message.
    if let Some(err) = outcome.give_up_messages.into_iter().next() {
        app.set_error(err);
    } else if let Some(msg) = outcome.message {
        app.set_message(msg);
    }
    outcome.needs_redraw
}

const ACTIVITY_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Reads every registered project's agent status files so the sidebar's
/// needs-you dot stays current for projects without their own workers.
fn spawn_activity_poller(
    projects: Vec<(ProjectId, PathBuf)>,
    suspended: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) -> mpsc::Receiver<HashMap<ProjectId, HashMap<String, AgentStatusInfo>>> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let mut cache = AgentStatusCache::default();
        loop {
            if shutdown.load(Ordering::Relaxed) {
                break;
            }
            wait_while_suspended(&suspended);
            let statuses = projects
                .iter()
                .map(|(id, root)| {
                    let mut statuses = cache.read(&config::agent_status_dir(root));
                    // Same view as the focused project's status worker, so
                    // a project's sidebar dot matches its board.
                    external::mux::overlay_native_statuses(&mut statuses);
                    (id.clone(), statuses)
                })
                .collect();
            if tx.send(statuses).is_err() {
                break;
            }
            thread::sleep(ACTIVITY_POLL_INTERVAL);
        }
    });

    rx
}

/// Quitting while the Backup Worker runs a backup: wait up to
/// `schedule::QUIT_WAIT` with "Finishing backup…" and the spinner, then
/// stop `tar` and remove its temp file and staging dir. Otherwise `tar`
/// would outlive bork and leave both behind (the backup folder is often a
/// synced one, like iCloud Drive).
fn finish_backup_before_quit(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) {
    let mut shown = false;
    wait_for_backup_before_quit(|| {
        if !shown {
            shown = true;
            app.busy_count += 1;
            app.set_message(backup::schedule::FINISHING_BACKUP);
        }
        app.spinner_tick = app.spinner_tick.wrapping_add(1);
        // The terminal may already be gone (SIGHUP); keep waiting anyway.
        let _ = terminal.draw(|frame| ui::render(frame, app));
    });
}

fn wait_for_backup_before_quit(mut on_wait: impl FnMut()) {
    use backup::schedule::{quit_step, QuitStep};

    backup::stop_new_runs();
    let started = std::time::Instant::now();
    loop {
        match quit_step(backup::in_flight(), started.elapsed()) {
            QuitStep::Exit => return,
            QuitStep::Abort => {
                backup::abort_in_flight();
                return;
            }
            QuitStep::Wait => {}
        }
        on_wait();
        // A plain sleep, not `event::poll`: after a hangup (SIGHUP) crossterm
        // spins in its tty read and never gets back to the deadline.
        // Input is ignored while finishing anyway.
        thread::sleep(TICK_RATE);
    }
}

/// For `lock::spawn_signal_watchdog`. Skips the state flush: the event loop
/// owns the app and already flushes every tick.
fn exit_stuck_tui(lock_root: &Path) -> ! {
    wait_for_backup_before_quit(|| {});
    external::rex::forget_board_session(lock_root);
    std::process::exit(1);
}

struct TuiSession {
    lock_root: PathBuf,
    terminal_entered: bool,
}

impl TuiSession {
    fn new(lock_root: PathBuf) -> Self {
        TuiSession {
            lock_root,
            terminal_entered: false,
        }
    }

    fn enter_terminal(&mut self, title: &str) -> io::Result<()> {
        enable_raw_mode()?;
        self.terminal_entered = true;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, SetTitle(title))?;
        push_kitty_flags(&mut stdout);
        Ok(())
    }
}

impl Drop for TuiSession {
    fn drop(&mut self) {
        leave_tui(&self.lock_root, self.terminal_entered);
    }
}

/// Also run by the UI thread's panic hook, since `TuiSession` is never
/// dropped if the panic aborts. Safe to call twice.
fn leave_tui(lock_root: &Path, terminal_entered: bool) {
    lock::release_lock(lock_root);
    external::rex::forget_board_session(lock_root);
    if !terminal_entered {
        return;
    }
    let mut stdout = io::stdout();
    pop_kitty_flags(&mut stdout);
    let _ = disable_raw_mode();
    let _ = execute!(stdout, LeaveAlternateScreen, SetTitle(""));
}

static WORKER_PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync>;

/// A worker's panic leaves the board running, so tearing the terminal down
/// or printing would break the screen under it. Its message is kept for
/// `report_worker_panics` instead.
fn tui_panic_hook(
    ui_thread: thread::ThreadId,
    teardown: impl Fn() + Send + Sync + 'static,
    previous: PanicHook,
) -> PanicHook {
    Box::new(move |panic_info| {
        if thread::current().id() == ui_thread {
            teardown();
            previous(panic_info);
            return;
        }
        let message = panic_info.to_string().replace('\n', " ");
        WORKER_PANICS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(message);
    })
}

fn report_worker_panics(app: &mut App) -> bool {
    let panics = std::mem::take(
        &mut *WORKER_PANICS
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
    );
    if panics.is_empty() {
        return false;
    }
    let lines: Vec<String> = panics
        .iter()
        .map(|panic| format!("background task crashed: {panic}"))
        .collect();
    config::append_error_log(&app.project().config.project_root, &lines);
    app.set_error("A background task crashed, see .bork/errors.log");
    true
}

fn run_tui() -> anyhow::Result<()> {
    // --- Determine which project to focus ---
    global_config::prune_stale_projects();
    let local_root = config::find_project_root();
    let has_local_project = local_root.join(".bork").join("config.toml").exists();

    let config;
    let state;

    if has_local_project {
        config = config::load_config_from(&local_root);
        state = load_state_for_tui(&local_root);
        config::ensure_agent_status_dir(&config.project_root);
    } else {
        let registered = global_config::list_projects();
        if registered.is_empty() {
            anyhow::bail!(
                "No bork project found. Run 'bork init <repo>' to create one, \
                 or 'bork project add <path>' to register an existing project."
            );
        }
        let entry = &registered[0];
        config = config::load_config_from(&entry.path);
        state = load_state_for_tui(&entry.path);
        config::ensure_agent_status_dir(&config.project_root);
    }

    // Tmux auto-wrap: use a dedicated session name that can't collide with project names.
    // Rex hosts the board directly; only tmux needs the wrapper session.
    if external::mux::backend() == external::mux::Backend::Tmux {
        match external::tmux::ensure_bork_session(external::tmux::BORK_TUI_SESSION)? {
            external::tmux::EnsureResult::AlreadyInside => {}
            external::tmux::EnsureResult::Wrapped { exit_code } => {
                std::process::exit(exit_code);
            }
        }
    }

    // --- Single-instance lock (global, not per-project) ---
    let lock_root = global_config::global_config_dir();
    lock::acquire_lock(&lock_root)?;
    let mut session = TuiSession::new(lock_root.clone());
    if external::mux::backend() == external::mux::Backend::Rex {
        external::rex::record_board_session(&lock_root);
    }

    // --- Panic hook ---
    let panic_lock_root = lock_root.clone();
    std::panic::set_hook(tui_panic_hook(
        thread::current().id(),
        move || leave_tui(&panic_lock_root, true),
        std::panic::take_hook(),
    ));

    // --- Signal handlers (SIGTERM, SIGHUP) ---
    lock::install_signal_handlers();

    // --- Terminal setup ---
    session.enter_terminal(&format!("bork: {}", config.project_name))?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(config, state);

    // One-time warning if user still has the legacy agents.toml lying around.
    agent_config::warn_if_legacy_agents_file();

    // --- Register current project and load others for multi-project sidebar ---
    let current_root = app.project().config.project_root.clone();
    let _ = global_config::register_if_absent(&app.project().config.project_name, &current_root);
    let current_canonical =
        std::fs::canonicalize(&current_root).unwrap_or_else(|_| current_root.clone());
    let registry = global_config::list_projects();
    for entry in &registry {
        let canonical = std::fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone());
        if canonical == current_canonical || !entry.path.join(".bork").join("config.toml").exists()
        {
            continue;
        }
        let proj_config = config::load_config_from(&entry.path);
        let proj_state = load_state_for_tui(&entry.path);
        app.add_background_project(proj_config, proj_state);
    }
    app.sync_with_registry(&registry);
    app.enable_sidebar();
    let _ = execute!(
        terminal.backend_mut(),
        SetTitle(format!("bork: {}", app.project().display_name()))
    );

    // Clean up tmp files left behind by writers that crashed mid-save.
    for project in &app.projects {
        config::sweep_stale_tmp_files(&project.config.project_root);
    }

    // --- Workers ---
    let (action_tx, action_rx) = mpsc::channel::<ActionResult>();
    let (reload_tx, reload_rx) = mpsc::channel::<ReloadResult>();
    let mut shared = spawn_shared_workers();
    let watchdog_lock_root = lock_root.clone();
    lock::spawn_signal_watchdog(shared.shutdown.clone(), move || {
        exit_stuck_tui(&watchdog_lock_root)
    });
    // Global bound on concurrent `git status` subprocesses, shared across the
    // focused project and every swimlane worker.
    let git_pool = GitStatusPool::new(GIT_STATUS_CONCURRENCY);
    let mut workers = spawn_project_workers(app.project(), &shared.poll_suspended, &git_pool);
    let mut swimlane_workers: HashMap<ProjectId, ProjectWorkers> = HashMap::new();
    let mut background_pr_workers: HashMap<ProjectId, BackgroundPrWorker> = HashMap::new();

    // --- Agent status poller for the sidebar's needs-you dots ---
    let activity_rx = if app.sidebar.is_some() {
        let project_paths: Vec<(ProjectId, PathBuf)> = app
            .projects
            .iter()
            .map(|p| (p.id(), p.config.project_root.clone()))
            .collect();
        Some(spawn_activity_poller(
            project_paths,
            shared.poll_suspended.clone(),
            shared.shutdown.clone(),
        ))
    } else {
        None
    };

    let (linear_check_tx, linear_check_rx) = mpsc::channel::<bool>();
    thread::spawn(move || {
        let available = external::linear::check_available();
        let _ = linear_check_tx.send(available);
    });

    let (tuicr_check_tx, tuicr_check_rx) = mpsc::channel::<bool>();
    thread::spawn(move || {
        let available = external::tuicr::check_available();
        let _ = tuicr_check_tx.send(available);
    });

    let (update_check_tx, update_check_rx) = mpsc::channel::<bool>();
    let update_shutdown = shared.shutdown.clone();
    thread::spawn(move || {
        // Long-lived worker: re-checks every CHECK_INTERVAL_SECS so users who
        // keep bork open for days still see new-version banners. Sleeps in 1s
        // slices to stay responsive to shutdown.
        loop {
            if update_check_tx.send(update::check_for_update()).is_err() {
                return;
            }
            for _ in 0..update::CHECK_INTERVAL_SECS {
                if update_shutdown.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
    });

    // Cheap polling of the update cache file's mtime: when `bork update --check`
    // runs in a second terminal it rewrites the cache, and we pick up the new
    // result here within seconds without waiting for the 6h periodic worker.
    let mut last_update_cache_mtime = update::cache_mtime_secs();

    let mut pending_popup_session: Option<(String, String)> = None;
    // Launches in flight, keyed by issue ID so concurrent launches can't get
    // their results crossed: (project_id, popup_title, open_popup).
    let mut pending_popup_for_launch: HashMap<String, (ProjectId, String, bool)> = HashMap::new();
    let mut needs_redraw = true;
    // Last Linear failure surfaced. The poll runs every 45 seconds, so a key
    // that stays wrong would otherwise re-raise the same warning forever.
    let mut last_linear_error: Option<String> = None;
    let mut state_poll_counter: usize = 0;
    // Cleared if the backup worker thread dies (a panic), so a pending
    // "back up now" doesn't spin forever.
    let mut backup_worker_alive = true;
    let mut last_backup_status_mtime = fs::metadata(backup::status::status_path())
        .and_then(|meta| meta.modified())
        .ok();
    // The full backup's record as last seen by that poll, so writes for
    // other archives (`bork backup --project`) are ignored.
    let mut last_full_backup_record = backup::full_backup_record();
    // Only a board running inside Rex has a Rex sidebar and tab to sync.
    let mut rex_sync = (external::mux::backend() == external::mux::Backend::Rex
        && external::rex::current_block().is_some())
    .then(rex_sync::RexSync::default);

    // A terminal error leaves through the shutdown below the loop, like a quit.
    let mut fatal: Option<anyhow::Error> = None;

    // --- Main event loop ---
    loop {
        needs_redraw |= handler::show_queued_force_archive(&mut app);
        needs_redraw |= handler::show_queued_force_prune(&mut app);
        if needs_redraw {
            if let Err(error) = terminal.draw(|frame| ui::render(frame, &app)) {
                fatal = Some(error.into());
                break;
            }
            needs_redraw = false;
        }

        // After the draw, so the screen doesn't wait for the fsync.
        needs_redraw |= flush_dirty_projects(&mut app, Instant::now());

        match event::poll(TICK_RATE) {
            Ok(false) => {}
            Err(_) => break, // Terminal broken (e.g. tmux killed)
            Ok(true) => loop {
                let event = match event::read() {
                    Ok(e) => e,
                    Err(_) => {
                        app.should_quit = true;
                        break;
                    }
                };
                if let Event::Resize(..) = event {
                    needs_redraw = true;
                }
                if let Event::Key(key) = event {
                    if key.kind == KeyEventKind::Press {
                        needs_redraw = true;
                        let dialog_field = app.dialog.as_ref().map(|d| d.current_field());
                        let action = map_key_to_action(
                            key,
                            app.input_mode,
                            dialog_field,
                            app.visible_swimlane_count(),
                        );
                        let ctx = app.action_context();
                        // Route wakes to the active swimlane's workers, not the
                        // focused project's: refresh actions in a swimlane must
                        // wake that lane's pollers.
                        let active_workers =
                            swimlane_workers.get(&ctx.project_id).unwrap_or(&workers);
                        let ch = handler::ActionChannels {
                            action_tx: &action_tx,
                            pr_wake_tx: &active_workers.pr_wake_tx,
                            linear_wake_tx: &shared.linear_wake_tx,
                            backup_wake_tx: &shared.backup_wake_tx,
                            git_wake_tx: &active_workers.git_wake_tx,
                            reload_tx: &reload_tx,
                        };
                        let post_action = handler::handle_action(&mut app, action, &ctx, &ch);

                        match post_action {
                            PostAction::None => {}
                            PostAction::OpenTmuxPopup {
                                session_name,
                                popup_title,
                            } => {
                                // The popup can stay open for a long time.
                                flush_dirty_projects(&mut app, Instant::now());
                                fatal = show_agent_session(
                                    &mut terminal,
                                    &mut app,
                                    &session_name,
                                    &popup_title,
                                    &shared.poll_suspended,
                                    &action_tx,
                                )
                                .err();
                            }
                            PostAction::Launch {
                                launches,
                                open_popup,
                            } => {
                                for (issue_id, popup_title) in launches {
                                    pending_popup_for_launch.insert(
                                        issue_id,
                                        (app.active_project_id(), popup_title, open_popup),
                                    );
                                }
                            }
                            PostAction::OpenEditor { initial_content } => {
                                match open_external_editor(
                                    &mut terminal,
                                    &mut app,
                                    &initial_content,
                                    &shared.poll_suspended,
                                ) {
                                    Ok(Some(edited)) => {
                                        if let Some(dialog) = app.dialog.as_mut() {
                                            dialog.set_prompt_text(&edited);
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(error) => fatal = Some(error),
                                }
                            }
                            PostAction::SwitchProject { id } => {
                                if app.find_project(&id).is_some() && id != app.focused_project {
                                    app.dialog = None;
                                    app.linear_picker = None;
                                    app.stack_details = None;
                                    app.confirm_message = None;
                                    app.pending_confirm = None;
                                    app.debug_inspector_json = None;
                                    app.input_mode = InputMode::Normal;

                                    let old_focused = app.focused_project.clone();
                                    app.focused_project = id.clone();
                                    app.focused_swimlane = 0;

                                    let old_workers =
                                        if let Some(existing) = swimlane_workers.remove(&id) {
                                            std::mem::replace(&mut workers, existing)
                                        } else {
                                            std::mem::replace(
                                                &mut workers,
                                                spawn_project_workers(
                                                    app.project(),
                                                    &shared.poll_suspended,
                                                    &git_pool,
                                                ),
                                            )
                                        };

                                    let still_swimlane = app
                                        .sidebar
                                        .as_ref()
                                        .is_some_and(|s| s.swimlanes.contains(&old_focused));
                                    if still_swimlane {
                                        swimlane_workers.insert(old_focused, old_workers);
                                    }
                                    let _ = execute!(
                                        terminal.backend_mut(),
                                        SetTitle(format!("bork: {}", app.project().display_name()))
                                    );
                                    app.set_message(format!(
                                        "Switched to {}",
                                        app.project().display_name()
                                    ));
                                }
                            }
                        }
                    }
                }
                if fatal.is_some() {
                    break;
                }
                match event::poll(Duration::ZERO) {
                    Ok(true) => continue,
                    _ => break,
                }
            },
        }

        if app.close_window_requested {
            app.close_window_requested = false;
            if external::tmux::runs_in_wrapper_session() {
                external::tmux::detach_wrapper_clients();
            } else {
                app.should_quit = true;
            }
        }

        if app.should_quit || fatal.is_some() || lock::signal_received() {
            break;
        }

        needs_redraw |= report_worker_panics(&mut app);

        let mut action_results_arrived = false;
        while let Ok(result) = action_rx.try_recv() {
            needs_redraw = true;
            action_results_arrived = true;
            app.busy_count = app.busy_count.saturating_sub(1);

            if let Some((project_id, statuses)) = result.prune_statuses {
                let dialog = app.prune_dialog.as_mut();
                if let Some(dialog) = dialog.filter(|dialog| dialog.project_id == project_id) {
                    dialog.apply_statuses(statuses);
                }
                continue;
            }

            app.show_message(result.message, result.message_kind);

            if let Some((project_id, outcome)) = result.prune_outcome {
                if let Some(project) = app.find_project_mut(&project_id) {
                    project.apply_prune_outcome(&outcome, app::unix_now());
                    // Reset cooldown so we don't immediately re-prompt.
                    project.last_auto_prune_check = Some(std::time::Instant::now());
                }
                handler::queue_force_prune(&mut app, project_id, outcome.plan_not_saved());
            }

            handler::delete_issues_from_app(&mut app, result.issues_to_delete, result.message_kind);

            for (project_id, issue_id) in result.issues_to_archive {
                handler::archive_issue_in_app(&mut app, &project_id, &issue_id);
            }
            handler::queue_force_archive(&mut app, result.force_archive_offers);

            if let Some(launch_id) = result.launched_issue_id {
                // A kill during the detection window (x kill, done-TTL)
                // invalidated whatever this launch produced: the setup may
                // have been interrupted and any detected id belongs to a
                // dead pane.
                let invalidated = app.launches_invalidated.remove(&launch_id);
                for project in &mut app.projects {
                    let Some(issue) = project.issues.iter_mut().find(|i| i.id == launch_id) else {
                        continue;
                    };
                    let mut dirty = false;
                    // setup_ran is recorded independently of session
                    // detection: the setup script ran even when the id was
                    // never captured, and it must not run a second time.
                    if result.launched_setup_ran && !invalidated && !issue.setup_ran {
                        issue.setup_ran = true;
                        dirty = true;
                    }
                    if let Some(launched) = result.launched_session.filter(|_| !invalidated) {
                        if issue.accepts_launch_result(launched.kind, launched.agent) {
                            issue.sessions.insert(launched.agent, launched.session_id);
                            dirty = true;
                        }
                    }
                    if let Some(agent) = result.forget_lost_session.filter(|_| !invalidated) {
                        if issue.agent_kind == agent {
                            issue.forget_session(agent);
                            dirty = true;
                        }
                    }
                    if dirty {
                        project.mark_dirty();
                    }
                    break;
                }
                app.launches_in_flight.remove(&launch_id);
                let pending = pending_popup_for_launch.remove(&launch_id);
                // Only act on a successful launch; failures already surfaced
                // their error message above.
                if let Some(session_name) = result.session_to_open {
                    if let Some((proj_id, popup_title, open_popup)) = pending {
                        if let Some(project) = app.find_project_mut(&proj_id) {
                            if let Some(issue) =
                                project.issues.iter_mut().find(|i| i.id == launch_id)
                            {
                                if issue.column == types::Column::Todo {
                                    issue.column = types::Column::InProgress;
                                    project.mark_dirty();
                                }
                            }
                        }
                        if open_popup {
                            let popup_title = result.popup_title.unwrap_or(popup_title);
                            pending_popup_session = Some((session_name, popup_title));
                        }
                    }
                }
            } else if let Some(session_name) = result.session_to_open {
                if let Some(popup_title) = result.popup_title {
                    pending_popup_session = Some((session_name, popup_title));
                }
            }
        }

        // Completed actions usually changed tmux session state (launch, kill,
        // terminal). Wake the session pollers so cards update within ms, not
        // a full 2s poll interval.
        if action_results_arrived {
            let _ = shared.tmux_wake_tx.send(());
            let _ = workers.session_wake_tx.send(());
            for sw in swimlane_workers.values() {
                let _ = sw.session_wake_tx.send(());
            }
        }

        if let Some((session_name, popup_title)) = pending_popup_session.take() {
            // The popup can stay open for a long time.
            flush_dirty_projects(&mut app, Instant::now());
            if let Err(error) = show_agent_session(
                &mut terminal,
                &mut app,
                &session_name,
                &popup_title,
                &shared.poll_suspended,
                &action_tx,
            ) {
                fatal = Some(error);
                break;
            }
            needs_redraw = true;
        }

        // --- Sync swimlane workers ---
        if let Some(ref sidebar) = app.sidebar {
            let active_swimlanes: HashSet<ProjectId> = sidebar
                .swimlanes
                .iter()
                .filter(|id| **id != app.focused_project)
                .cloned()
                .collect();
            for id in &active_swimlanes {
                if !swimlane_workers.contains_key(id) {
                    if let Some(project) = app.find_project(id) {
                        swimlane_workers.insert(
                            id.clone(),
                            spawn_project_workers(project, &shared.poll_suspended, &git_pool),
                        );
                    }
                }
            }
            swimlane_workers.retain(|id, _| active_swimlanes.contains(id));
        } else {
            swimlane_workers.clear();
        }

        // --- Sync background PR workers (sidebar dots for hidden projects) ---
        if app.sidebar.is_some() {
            let hidden: HashSet<ProjectId> = app
                .projects
                .iter()
                .map(|project| project.id())
                .filter(|id| *id != app.focused_project && !swimlane_workers.contains_key(id))
                .collect();
            let shown: Vec<ProjectId> = background_pr_workers
                .keys()
                .filter(|id| !hidden.contains(*id))
                .cloned()
                .collect();
            for id in shown {
                background_pr_workers.remove(&id);
                if let Some(project) = app.find_project_mut(&id) {
                    project.live.background_branches = None;
                }
            }
            for project in &app.projects {
                let id = project.id();
                if hidden.contains(&id) && !background_pr_workers.contains_key(&id) {
                    background_pr_workers.insert(
                        id,
                        spawn_background_pr_worker(project, &shared.poll_suspended),
                    );
                }
            }
        } else if !background_pr_workers.is_empty() {
            background_pr_workers.clear();
            for project in &mut app.projects {
                project.live.background_branches = None;
            }
        }

        // Drain all queued poll results but only redraw when data changed:
        // workers send every interval regardless, and undiffed assignment
        // would rebuild the whole widget tree every 2s while idle.
        let mut sessions_changed = false;

        // Shared: tmux sessions are server-global, distribute to all projects.
        // A fresh poll also clears the done-TTL attempt counter for any session
        // it confirms is gone (see `apply_session_poll`).
        while let Ok(sessions) = shared.tmux_rx.try_recv() {
            for project in &mut app.projects {
                if project.apply_session_poll(&sessions) {
                    sessions_changed = true;
                    needs_redraw = true;
                }
            }
        }

        if let Some(rex_sync) = &mut rex_sync {
            rex_sync.tick(&app, terminal.backend_mut());
        }

        // --- Shared: port data (distributed to all projects) ---
        while let Ok(port_result) = shared.port_rx.try_recv() {
            for project in &mut app.projects {
                if project.live.listening_ports != port_result.ports {
                    project.live.listening_ports = port_result.ports.clone();
                    needs_redraw = true;
                }
            }
        }

        // --- Drain focused-project workers (session, git, pr, done-TTL cleanup) ---
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let picker_project = (app.input_mode == InputMode::LinearPicker
            && app.picker_tab == app::ImportSource::GitHub)
            .then(|| app.active_project_id());
        let picker = picker_project.as_ref() == Some(&app.focused_project);
        let mut protected_imports = app.launches_in_flight.clone();
        if let Some(id) = app
            .dialog
            .as_ref()
            .and_then(|dialog| dialog.editing_issue_id.as_ref())
        {
            protected_imports.insert(id.clone());
        }
        let query = app.search_query.clone();
        let outcome = app.project_mut().keep_selection(&query, |project| {
            drain_project_workers(
                project,
                &workers,
                &action_tx,
                now,
                picker,
                &protected_imports,
            )
        });
        needs_redraw |= apply_drain_outcome(&mut app, outcome);

        // --- Update check (periodic worker results) ---
        // The `bork update --check` cache-mtime poll lives in the 2s state
        // poll block below; no need to stat the file every 50ms tick.
        let mut new_update_available: Option<bool> = None;
        while let Ok(available) = update_check_rx.try_recv() {
            new_update_available = Some(available);
        }
        if let Some(available) = new_update_available {
            if app.update_available != available {
                app.update_available = available;
                needs_redraw = true;
            }
        }

        // --- Backup worker ---
        if backup_worker_alive {
            loop {
                match shared.backup_rx.try_recv() {
                    Ok(report) => needs_redraw |= app.apply_backup_report(report),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        backup_worker_alive = false;
                        app.backup_worker_stopped();
                        needs_redraw = true;
                        break;
                    }
                }
            }
        }

        // --- tuicr: check availability ---
        if let Ok(true) = tuicr_check_rx.try_recv() {
            for p in &mut app.projects {
                p.tuicr_available = true;
            }
            shared.tuicr_rx = Some(spawn_tuicr_draft_worker(
                shared.poll_suspended.clone(),
                shared.shutdown.clone(),
            ));
        }
        if let Some(rx) = &shared.tuicr_rx {
            while let Ok(drafts) = rx.try_recv() {
                for project in &mut app.projects {
                    if project.live.tuicr_drafts != drafts {
                        project.live.tuicr_drafts = drafts.clone();
                        needs_redraw = true;
                    }
                }
            }
        }

        // --- Linear: check availability then consume poll results (shared) ---
        if let Ok(true) = linear_check_rx.try_recv() {
            needs_redraw = true;
            for p in &mut app.projects {
                p.linear_available = true;
            }
            if let Some(wake_rx) = shared.linear_wake_rx.take() {
                shared.linear_rx =
                    Some(spawn_linear_worker(shared.poll_suspended.clone(), wake_rx));
            }
        }
        if let Some(ref rx) = shared.linear_rx {
            while let Ok(result) = rx.try_recv() {
                needs_redraw = true;
                // A failed poll carries no issues. Overwriting with that empties
                // the picker and blanks every imported card's title on a blip,
                // so the last good list stands until a poll succeeds.
                for project in &mut app.projects {
                    project.live.linear_error = result.error.clone();
                }
                if let Some(ref error) = result.error {
                    if last_linear_error.as_deref() != Some(error.as_str()) {
                        app.set_warning(format!("Linear: {error}"));
                        last_linear_error = Some(error.clone());
                    }
                    continue;
                }
                last_linear_error = None;
                for project in &mut app.projects {
                    project.live.linear_issues = result.issues.clone();
                    let linear_titles: Vec<(String, String)> = project
                        .live
                        .linear_issues
                        .iter()
                        .map(|i| (i.id.clone(), i.title.clone()))
                        .collect();
                    for issue in &mut project.issues {
                        if issue.is_any_linear_imported() {
                            if let Some(first_link) = issue.linear_links.first() {
                                if let Some((_, title)) =
                                    linear_titles.iter().find(|(id, _)| id == &first_link.id)
                                {
                                    issue.title = title.clone();
                                }
                            }
                        }
                        let imported_project = issue
                            .linear_projects
                            .iter()
                            .find(|p| p.imported)
                            .and_then(|link| result.projects.iter().find(|p| p.id == link.id));
                        if let Some(linear_project) = imported_project {
                            issue.title = linear_project.name.clone();
                        }
                    }
                    project.live.linear_projects = result.projects.clone();
                }
            }
        }

        // --- Drain swimlane workers (per-project: session, git, pr only) ---
        let sw_ids: Vec<ProjectId> = swimlane_workers.keys().cloned().collect();
        for proj_id in &sw_ids {
            let Some(sw) = swimlane_workers.get(proj_id) else {
                continue;
            };
            let Some(proj_pos) = app.projects.iter().position(|p| p.id() == *proj_id) else {
                continue;
            };
            let query = app.search_query.clone();
            let outcome = app.projects[proj_pos].keep_selection(&query, |project| {
                drain_project_workers(
                    project,
                    sw,
                    &action_tx,
                    now,
                    picker_project.as_ref() == Some(proj_id),
                    &protected_imports,
                )
            });
            needs_redraw |= apply_drain_outcome(&mut app, outcome);
        }

        // Rebuild shared port sessions, but only when session data actually
        // changed; no need to take the lock 20x/sec against the port worker.
        if sessions_changed {
            let mut port_sess = shared
                .port_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            port_sess.clear();
            for project in &app.projects {
                port_sess.extend(project.live.active_sessions.iter().cloned());
            }
        }

        for project in &mut app.projects {
            if let Some(worker) = background_pr_workers.get(&project.id()) {
                needs_redraw |= drain_background_pr_worker(project, worker);
            }
        }

        if let Some(ref rx) = activity_rx {
            // Focused and swimlane projects get fresher statuses from their own
            // workers, applied under `keep_selection`; only fill in the rest.
            while let Ok(mut statuses) = rx.try_recv() {
                for project in &mut app.projects {
                    let id = project.id();
                    if id == app.focused_project || swimlane_workers.contains_key(&id) {
                        continue;
                    }
                    let Some(project_statuses) = statuses.remove(&id) else {
                        continue;
                    };
                    if project.live.agent_statuses != project_statuses {
                        project.live.agent_statuses = project_statuses;
                        needs_redraw = true;
                    }
                }
            }
        }

        while let Ok(result) = reload_rx.try_recv() {
            if !result.is_empty() {
                app.apply_reload_result(result, &global_config::list_projects());
                needs_redraw = true;
            }
        }

        if app.is_busy_visible() || app.github_loading_visible() {
            app.spinner_tick = app.spinner_tick.wrapping_add(1);
            // The spinner advances one frame every 2 ticks; redraw only when
            // the visible frame actually changes.
            if app.spinner_tick.is_multiple_of(2) {
                needs_redraw = true;
            }
        }
        if app.tick_busy_visibility() {
            needs_redraw = true;
        }

        // --- Detect external state.json changes (every ~2s) ---
        state_poll_counter += 1;
        if state_poll_counter >= STATE_POLL_TICKS {
            state_poll_counter = 0;

            // The 48h backup warning depends on the clock, not on a worker
            // report (the worker may be blocked on the backup lock).
            needs_redraw |= app.refresh_backup_warning(app::unix_now());

            // Pick up `bork backup` runs from the CLI without waiting for
            // the hourly check.
            let status_mtime = fs::metadata(backup::status::status_path())
                .and_then(|meta| meta.modified())
                .ok();
            if status_mtime != last_backup_status_mtime {
                last_backup_status_mtime = status_mtime;
                let record = backup::full_backup_record();
                if let Some(indicator) = backup::schedule::on_status_change(
                    &app.backup,
                    last_full_backup_record.as_ref(),
                    record.as_ref(),
                ) {
                    needs_redraw |= app.apply_backup_report(backup::schedule::Report::new(
                        indicator,
                        None,
                        record.as_ref(),
                    ));
                }
                last_full_backup_record = record;
            }

            // Pick up `bork update --check` runs from other terminals.
            let mtime = update::cache_mtime_secs();
            if mtime != last_update_cache_mtime {
                last_update_cache_mtime = mtime;
                let available = update::cached_update_available();
                if app.update_available != available {
                    app.update_available = available;
                    needs_redraw = true;
                }
            }

            for project in &mut app.projects {
                let current_mtime = config::state_mtime(&project.config.project_root);
                if current_mtime != project.last_state_mtime {
                    // Skip the merge when the file is unreadable/corrupt:
                    // merging a defaulted empty state would wipe the board.
                    if let Some(new_state) = config::try_load_state(&project.config.project_root) {
                        project.merge_external_state(new_state);
                        // Issues created externally (e.g. `bork issue create`)
                        // may already have a matching worktree on disk.
                        if project.live.git_poll_done {
                            let changed = project.auto_assign_worktrees();
                            let stale = project.clear_stale_worktrees();
                            if changed || stale {
                                project.mark_dirty();
                            }
                        }
                    }
                    project.last_state_mtime = current_mtime;
                    needs_redraw = true;
                }

                let current_config_mtime = config::config_mtime(&project.config.project_root);
                if current_config_mtime != project.last_config_mtime {
                    project.reload_config();
                    needs_redraw = true;
                }
            }
        }

        // --- Auto-prune prompt: surface a toast when there are a lot of
        // worktrees on disk and we haven't prompted recently. ---
        if let Some(msg) = maybe_auto_prune_message(&mut app) {
            app.set_message(msg);
            needs_redraw = true;
        }

        if app.clear_expired_message() {
            needs_redraw = true;
        }
    }

    shared.shutdown.store(true, Ordering::Relaxed);
    finish_backup_before_quit(&mut terminal, &mut app);
    let saved = flush_before_exit(&mut app);
    external::rex::stop_watching_sessions();

    // Back to the normal screen before an error is printed.
    drop(session);
    match fatal {
        Some(error) => {
            if let Err(unsaved) = saved {
                eprintln!("bork: {unsaved:#}");
            }
            Err(error)
        }
        None => saved,
    }
}

/// Best-effort: ignored by terminals that don't support the kitty keyboard protocol.
fn push_kitty_flags<W: io::Write>(out: &mut W) {
    let _ = execute!(out, PushKeyboardEnhancementFlags(KITTY_KEYBOARD_FLAGS));
}

fn pop_kitty_flags<W: io::Write>(out: &mut W) {
    let _ = execute!(out, PopKeyboardEnhancementFlags);
}

/// Check every visible project for a worktree count above its prune threshold
/// and return a single toast string suggesting a prune (taking the first
/// project that qualifies). Runs every tick, so the cheap timestamp gates
/// come first; `last_auto_prune_check` is stamped on every real check, which
/// throttles both the counting work and the toast to once per gap.
fn maybe_auto_prune_message(app: &mut app::App) -> Option<String> {
    let now_inst = std::time::Instant::now();
    let now_secs = app::unix_now();

    for project in &mut app.projects {
        if project.config.prune_threshold == 0 {
            continue;
        }
        if let Some(prev) = project.last_auto_prune_check {
            if now_inst.duration_since(prev) < PRUNE_PROMPT_MIN_GAP {
                continue;
            }
        }
        // Honour the per-project interval since the last completed prune.
        if let Some(last) = project.last_prune_at {
            if now_secs.saturating_sub(last) < project.config.auto_prune_check_interval {
                continue;
            }
        }
        project.last_auto_prune_check = Some(now_inst);
        let count = prune::discover_worktree_names(&project.config.project_root).len();
        if (count as u64) < project.config.prune_threshold {
            continue;
        }
        return Some(format!(
            "{} ({} worktrees): press W to prune",
            project.config.project_name, count
        ));
    }
    None
}

/// RAII guard that pauses worker polling for its lifetime. Used while the
/// terminal is handed over to a tmux popup or external editor, so workers
/// don't keep spawning subprocesses and queueing results nobody consumes.
struct SuspendGuard<'a>(&'a AtomicBool);

impl<'a> SuspendGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Relaxed);
        SuspendGuard(flag)
    }
}

impl Drop for SuspendGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Show an agent session: a tmux popup over the board, or the session
/// itself in the Rex app. Rex switches on an action thread, so a slow or
/// stuck Rex server can't freeze the board; a failure comes back as an
/// action result.
fn show_agent_session(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    session_name: &str,
    title: &str,
    suspended: &AtomicBool,
    action_tx: &mpsc::Sender<ActionResult>,
) -> anyhow::Result<()> {
    app.message = None;
    // Rex shows the session full-window; the board keeps the terminal, so
    // there is nothing to hand over.
    if external::mux::backend() == external::mux::Backend::Rex {
        app.begin_busy();
        let session_name = session_name.to_string();
        let tx = action_tx.clone();
        thread::spawn(move || {
            let _ = tx.send(rex_open_result(
                &session_name,
                external::rex::open_session(&session_name),
            ));
        });
        return Ok(());
    }

    let display_name = app.project().display_name().to_string();
    let _guard = SuspendGuard::new(suspended);
    pop_kitty_flags(terminal.backend_mut());
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;

    let _ = external::tmux::open_popup(session_name, title);

    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        SetTitle(format!("bork: {}", display_name))
    )?;
    push_kitty_flags(terminal.backend_mut());
    terminal.clear()?;

    Ok(())
}

/// The status bar line for switching the Rex app to `session_name`.
fn rex_open_result(session_name: &str, outcome: Result<(), error::AppError>) -> ActionResult {
    let (message, message_kind) = match outcome {
        Ok(()) => (
            format!("Showing {session_name} in Rex"),
            app::MessageKind::Info,
        ),
        Err(e) => (
            format!("Couldn't show {session_name} in Rex: {e}"),
            app::MessageKind::Error,
        ),
    };
    ActionResult {
        message,
        message_kind,
        ..Default::default()
    }
}

fn open_external_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    initial_content: &str,
    suspended: &AtomicBool,
) -> anyhow::Result<Option<String>> {
    let _guard = SuspendGuard::new(suspended);
    let Some((editor_cmd, editor_args)) = resolve_editor() else {
        app.set_error("No editor found. Set $EDITOR or $VISUAL.");
        return Ok(None);
    };

    let temp_path = std::env::temp_dir().join(format!(".bork-edit-{}.md", std::process::id()));
    if let Err(error) = fs::write(&temp_path, initial_content) {
        app.set_error(format!("Couldn't write {}: {error}", temp_path.display()));
        return Ok(None);
    }
    let display_name = app.project().display_name().to_string();

    pop_kitty_flags(terminal.backend_mut());
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;

    let status = StdCommand::new(&editor_cmd)
        .args(&editor_args)
        .arg(&temp_path)
        .status();

    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        SetTitle(format!("bork: {}", display_name))
    )?;
    push_kitty_flags(terminal.backend_mut());
    terminal.clear()?;

    let result = match status {
        Ok(s) if s.success() => fs::read_to_string(&temp_path).ok(),
        _ => None,
    };
    let _ = fs::remove_file(&temp_path);

    Ok(result)
}

fn resolve_editor() -> Option<(String, Vec<String>)> {
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let mut parts = trimmed.split_whitespace();
                let cmd = parts.next().unwrap().to_string();
                let args: Vec<String> = parts.map(String::from).collect();
                return Some((cmd, args));
            }
        }
    }
    for name in ["vim", "nvim", "vi", "nano"] {
        if agent_config::command_exists(name) {
            return Some((name.to_string(), vec![]));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires an authenticated GitHub repository; set BORK_GITHUB_SMOKE_WORKTREE and BORK_GITHUB_SMOKE_PRS"]
    fn github_poll_smoke() {
        let worktree = std::env::var("BORK_GITHUB_SMOKE_WORKTREE").expect("set the worktree path");
        let numbers: Vec<u32> = std::env::var("BORK_GITHUB_SMOKE_PRS")
            .expect("set comma-separated PR numbers")
            .split(',')
            .map(|number| number.parse().unwrap())
            .collect();
        let (wake_tx, wake_rx) = mpsc::channel();
        let rx = spawn_pr_poll_worker(
            PathBuf::from(worktree),
            Arc::new(Mutex::new(github_poll::Targets {
                prs: numbers.iter().map(|n| (*n, 0)).collect(),
                ..Default::default()
            })),
            Arc::new(AtomicBool::new(false)),
            wake_rx,
            PR_POLL_INTERVAL,
        );
        let start = std::time::Instant::now();
        let mut updates = 0;
        loop {
            let result = rx
                .recv_timeout(Duration::from_secs(60))
                .expect("PR poll timed out");
            if result.started {
                continue;
            }
            updates += 1;
            eprintln!("GitHub update {updates}: {} PRs, {} stacks, loading={}, elapsed={:.1}s, error={:?}", result.prs_by_number.len(), result.stacks.as_ref().map_or(0, Vec::len), result.loading_more, start.elapsed().as_secs_f32(), result.error);
            assert!(result.error.is_none());
            if numbers
                .iter()
                .all(|number| result.prs_by_number.contains_key(number))
            {
                break;
            }
        }
        drop(wake_tx);
    }

    use super::*;

    #[test]
    fn project_flag_resolves_by_name_or_label() {
        global_config::tests::with_temp_config("resolve-label", || {
            let dir =
                std::env::temp_dir().join(format!("bork-resolve-label-{}", std::process::id()));
            std::fs::create_dir_all(dir.join(".bork")).unwrap();
            std::fs::write(dir.join(".bork/config.toml"), "project_name = \"api\"\n").unwrap();
            global_config::register_project("api", &dir).unwrap();
            global_config::set_project_label(&dir, Some("Backend")).unwrap();
            let root = std::fs::canonicalize(&dir).unwrap();

            assert_eq!(resolve_start_project_root(Some("api")).unwrap(), root);
            assert_eq!(resolve_start_project_root(Some("Backend")).unwrap(), root);
            assert!(resolve_start_project_root(Some("nope")).is_err());

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    fn parse_cli(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("bork").chain(args.iter().copied()))
    }

    #[test]
    fn issue_flags_take_enum_names_and_aliases_in_any_case() {
        let cli = parse_cli(&[
            "issue", "create", "Title", "--column", "Review", "--mode", "YOLO", "--kind", "orch",
        ])
        .unwrap();
        let Some(Command::Issue {
            command: IssueCommand::Create {
                column, mode, kind, ..
            },
        }) = cli.command
        else {
            panic!("expected `issue create`");
        };
        assert_eq!(column, Some(Column::CodeReview));
        assert_eq!(mode, Some(AgentMode::Yolo));
        assert_eq!(kind, Some(IssueKind::Orchestrator));
    }

    #[test]
    fn issue_flags_reject_unknown_and_cloud_values() {
        assert!(parse_cli(&["issue", "create", "T", "--column", "bogus"]).is_err());
        assert!(parse_cli(&["issue", "create", "T", "--mode", "fast"]).is_err());
        // Cloud issues are created by `bork cloud`, never by `--kind`.
        assert!(parse_cli(&["issue", "create", "T", "--kind", "cloud"]).is_err());
    }

    fn config_rooted_at(project_root: &Path) -> config::AppConfig {
        config::AppConfig {
            project_root: project_root.to_path_buf(),
            ..test_support::test_config()
        }
    }

    fn state_with(ids: &[&str]) -> config::AppState {
        config::AppState {
            issues: ids
                .iter()
                .map(|id| test_support::test_issue(id, Column::Todo))
                .collect(),
            ..Default::default()
        }
    }

    fn saved_issue_ids(project_root: &Path) -> Vec<String> {
        let state = config::load_state(project_root);
        state.issues.into_iter().map(|issue| issue.id).collect()
    }

    #[test]
    fn background_drain_keeps_branches_out_of_the_worktree_map() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = config_rooted_at(dir.path());
        let mut project = Project::new(config, config::AppState::default());
        project
            .live
            .worktree_branches
            .insert("bork-1-clone".into(), "bork-1/clone".into());

        let (pr_tx, pr_rx) = mpsc::channel();
        let (pr_wake_tx, _pr_wake_rx) = mpsc::channel();
        let (branch_tx, branch_rx) = mpsc::channel();
        let (branch_stop_tx, _branch_stop_rx) = mpsc::channel();
        let worker = BackgroundPrWorker {
            pr_rx,
            pr_wake_tx,
            targets: Arc::new(Mutex::new(github_poll::Targets::for_project(&project))),
            branch_rx,
            _branch_stop_tx: branch_stop_tx,
        };
        let branches = HashMap::from([("bork-2-task".to_string(), "bork-2/task".to_string())]);
        branch_tx.send(branches.clone()).unwrap();
        pr_tx.send(PrPollResult::default()).unwrap();

        assert!(drain_background_pr_worker(&mut project, &worker));
        assert_eq!(project.live.background_branches, Some(branches));
        assert_eq!(
            project.live.worktree_branches,
            HashMap::from([("bork-1-clone".to_string(), "bork-1/clone".to_string())])
        );
        assert!(project.live.pr_poll_done);
    }

    #[test]
    fn flush_project_state_merges_external_issue_before_save() {
        let dir = tempfile::TempDir::new().unwrap();
        config::save_state(&state_with(&["bork-1"]), dir.path()).unwrap();

        let mut project = Project::new(config_rooted_at(dir.path()), state_with(&["bork-1"]));
        project.mark_dirty();

        config::save_state(&state_with(&["bork-1", "bork-2"]), dir.path()).unwrap();
        project.last_state_mtime = Some(SystemTime::UNIX_EPOCH);

        flush_project_state(&mut project).unwrap();

        assert_eq!(saved_issue_ids(dir.path()), ["bork-1", "bork-2"]);
    }

    #[test]
    fn flush_leaves_a_cli_write_in_progress_alone_and_merges_it_afterwards() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        config::save_state(&state_with(&["bork-1"]), &root).unwrap();
        let mut app = App::new(config_rooted_at(&root), state_with(&["bork-1"]));
        app.project_mut()
            .add_issue(test_support::test_issue("bork-3", Column::Todo));

        let (locked_tx, locked_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel::<()>();
        let cli_root = root.clone();
        let cli = thread::spawn(move || {
            ops::with_state(&cli_root, |state| {
                locked_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                state
                    .issues
                    .push(test_support::test_issue("bork-2", Column::Todo));
                Ok(())
            })
            .unwrap();
        });
        locked_rx.recv().unwrap();

        assert!(!flush_dirty_projects(&mut app, Instant::now()));
        assert!(app.project().state_dirty);
        assert_eq!(app.message, None);

        finish_tx.send(()).unwrap();
        cli.join().unwrap();
        flush_dirty_projects(&mut app, Instant::now());

        assert!(!app.project().state_dirty);
        let mut saved = saved_issue_ids(&root);
        saved.sort();
        assert_eq!(saved, ["bork-1", "bork-2", "bork-3"]);
    }

    /// The project root sits under a regular file, so nothing can be written
    /// to its `.bork/` until `make_writable` runs.
    fn app_with_unwritable_board(dir: &Path) -> App {
        let root = dir.join("project");
        fs::write(&root, "not a directory").unwrap();
        let mut app = App::new(config_rooted_at(&root), config::AppState::default());
        app.project_mut()
            .add_issue(test_support::test_issue("bork-1", Column::Todo));
        app
    }

    fn make_writable(app: &App) {
        let root = &app.project().config.project_root;
        fs::remove_file(root).unwrap();
        fs::create_dir(root).unwrap();
    }

    #[test]
    fn failed_save_is_shown_and_keeps_the_changes_for_a_retry() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut app = app_with_unwritable_board(dir.path());
        let start = Instant::now();

        assert!(flush_dirty_projects(&mut app, start));

        let (message, kind) = app.message.clone().unwrap();
        assert_eq!(kind, app::MessageKind::Error);
        assert!(
            message.starts_with("Couldn't save the bork board: "),
            "{message}"
        );
        assert!(app.project().state_dirty);

        make_writable(&app);
        app.message = None;
        assert!(!flush_dirty_projects(
            &mut app,
            start + Duration::from_millis(50)
        ));
        assert!(app.project().state_dirty);

        assert!(flush_dirty_projects(&mut app, start + SAVE_RETRY_INTERVAL));
        assert_eq!(
            app.message.clone().unwrap(),
            ("Board saved".to_string(), app::MessageKind::Info)
        );
        assert!(!app.project().state_dirty);
        assert_eq!(
            saved_issue_ids(&app.project().config.project_root),
            ["bork-1"]
        );
    }

    #[test]
    fn clean_flush_says_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut app = App::new(config_rooted_at(dir.path()), config::AppState::default());
        app.project_mut()
            .add_issue(test_support::test_issue("bork-1", Column::Todo));

        assert!(!flush_dirty_projects(&mut app, Instant::now()));

        assert_eq!(app.message, None);
        assert_eq!(saved_issue_ids(dir.path()), ["bork-1"]);
    }

    #[test]
    fn exit_reports_a_board_it_could_not_save() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut app = app_with_unwritable_board(dir.path());
        assert!(flush_dirty_projects(&mut app, Instant::now()));

        let error = flush_before_exit(&mut app).unwrap_err().to_string();
        assert!(
            error.starts_with("Couldn't save the bork board: "),
            "{error}"
        );
        assert!(
            error.ends_with("Changes since the last save are lost."),
            "{error}"
        );

        make_writable(&app);
        flush_before_exit(&mut app).unwrap();
        assert_eq!(
            saved_issue_ids(&app.project().config.project_root),
            ["bork-1"]
        );
    }

    #[test]
    fn only_a_ui_thread_panic_tears_the_terminal_down() {
        let teardowns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = teardowns.clone();
        // Other tests' panics go to the harness's hook as before.
        let harness_hook: Arc<PanicHook> = Arc::new(std::panic::take_hook());
        let previous = harness_hook.clone();
        std::panic::set_hook(tui_panic_hook(
            thread::current().id(),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
            },
            Box::new(move |info| previous(info)),
        ));

        let worker = thread::spawn(|| panic!("worker went down in test"));
        assert!(worker.join().is_err());
        let after_worker = teardowns.load(Ordering::SeqCst);
        let ui = std::panic::catch_unwind(|| panic!("ui went down in test"));
        let after_ui = teardowns.load(Ordering::SeqCst);
        let _ = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| harness_hook(info)));

        assert!(ui.is_err());
        assert_eq!(after_worker, 0, "a worker panic left the terminal");
        assert_eq!(after_ui, 1);

        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir(dir.path().join(".bork")).unwrap();
        let mut app = App::new(config_rooted_at(dir.path()), config::AppState::default());
        assert!(report_worker_panics(&mut app));
        assert_eq!(
            app.message.clone().unwrap(),
            (
                "A background task crashed, see .bork/errors.log".to_string(),
                app::MessageKind::Error
            )
        );
        let log = fs::read_to_string(config::error_log_path(dir.path())).unwrap();
        assert!(log.contains("worker went down in test"), "{log}");
        assert!(!log.contains("ui went down in test"), "{log}");
    }

    // The wrapper tmux session name must never collide with agent session names.
    // Agent sessions follow the pattern "{project_name}-{issue_id}" where
    // issue_id is "{project_name}-{number}" (e.g. "bork-bork-1", "myapp-myapp-42").

    #[test]
    fn tui_session_name_does_not_match_any_project_agent_pattern() {
        let project_names = ["bork", "myapp", "tui", "bork-tui", "test"];
        for name in project_names {
            for n in 1..=100 {
                let agent_session = format!("{}-{}-{}", name, name, n);
                assert_ne!(
                    external::tmux::BORK_TUI_SESSION,
                    agent_session,
                    "wrapper session '{}' collides with agent session '{}'",
                    external::tmux::BORK_TUI_SESSION,
                    agent_session
                );
            }
        }
    }

    #[test]
    fn tui_session_name_does_not_equal_any_common_project_name() {
        let project_names = ["bork", "myapp", "test", "app", "project", "dev"];
        for name in project_names {
            assert_ne!(
                external::tmux::BORK_TUI_SESSION,
                name,
                "wrapper session '{}' collides with project name '{}'",
                external::tmux::BORK_TUI_SESSION,
                name
            );
        }
    }

    #[test]
    fn find_project_root_from_container_path() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".bork")).unwrap();

        assert_eq!(
            find_project_root_from(dir.path()),
            Some(dir.path().to_path_buf())
        );
    }

    #[test]
    fn find_project_root_from_nested_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let nested = dir.path().join("main").join("src");
        std::fs::create_dir_all(dir.path().join(".bork")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();

        assert_eq!(
            find_project_root_from(&nested),
            Some(dir.path().to_path_buf())
        );
    }

    #[test]
    fn agent_status_worker_exits_when_wake_channel_disconnects() {
        let dir = std::env::temp_dir().join(format!("bork-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let suspended = Arc::new(AtomicBool::new(false));
        let rx = spawn_agent_status_worker(dir.clone(), suspended, wake_rx);

        // First result arrives from the initial poll.
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "worker should deliver an initial poll result"
        );

        // Dropping the wake sender disconnects the channel; the worker must
        // notice during its sleep and exit, closing the result channel.
        drop(wake_tx);
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_secs(5)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ),
            "worker should exit once the wake channel disconnects"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_flag_stops_port_worker() {
        let shutdown = Arc::new(AtomicBool::new(true));
        let suspended = Arc::new(AtomicBool::new(false));
        let sessions = Arc::new(Mutex::new(HashSet::<String>::new()));

        let rx = spawn_port_poll_worker(sessions, suspended, shutdown);

        // Shutdown is pre-set, so the worker must exit before polling and
        // disconnect the channel instead of delivering a result.
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_secs(5)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ),
            "worker should exit without polling when shutdown is set"
        );
    }

    #[test]
    fn sleep_with_wake_drains_queued_wakes() {
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        // Queue several wakes (user mashing a refresh key).
        for _ in 0..5 {
            wake_tx.send(()).unwrap();
        }
        assert!(sleep_with_wake(&wake_rx, Duration::from_secs(5)));
        // All queued wakes were consumed by the single wake-up.
        assert!(wake_rx.try_recv().is_err());
    }

    #[test]
    fn sleep_with_wake_returns_false_on_disconnect() {
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        drop(wake_tx);
        assert!(!sleep_with_wake(&wake_rx, Duration::from_secs(5)));
    }

    #[test]
    fn attach_pr_uses_explicit_issue_id() {
        let (id, pr) = resolve_attach_pr_args(&["bork-1", "42"], Some("bork-9".into())).unwrap();
        assert_eq!((id.as_str(), pr), ("bork-1", 42));
    }

    #[test]
    fn attach_pr_falls_back_to_session_issue_id() {
        let (id, pr) = resolve_attach_pr_args(&["#42"], Some("bork-9".into())).unwrap();
        assert_eq!((id.as_str(), pr), ("bork-9", 42));
    }

    #[test]
    fn attach_pr_without_issue_id_or_session_errors() {
        assert!(resolve_attach_pr_args(&["42"], None).is_err());
    }

    #[test]
    fn attach_pr_rejects_bad_pr_number() {
        assert!(resolve_attach_pr_args(&["bork-1", "abc"], None).is_err());
    }
}
