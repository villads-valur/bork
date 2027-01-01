// First, so its `println!` and friends apply to every module below.
#[macro_use]
mod output;

mod agent_config;
mod agent_state;
mod agent_tell;
mod agent_wait;
mod app;
mod attention;
mod backup;
mod clock;
mod config;
mod dialog_state;
mod error;
mod event_hooks;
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
mod poller;
mod project_name;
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
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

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
use ratatui::{
    backend::{Backend, CrosstermBackend},
    Terminal,
};

use app::{App, Project, ProjectId};
use global_config::ReloadResult;
use handler::{ActionResult, PostAction};
use input::map_key_to_action;
use poller::{Stop, Trigger};
use types::{parse_agent_kind, AgentKind, AgentMode, AgentStatusInfo, Column, IssueKind};

use external::git::{GitPollResult, GitPoller, GitStatusPool, PollClass};
use external::linear::LinearPollResult;
use external::ports::PortPollResult;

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

const SAVE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const SESSION_RESET_QUIT_WAIT: Duration = Duration::from_secs(10);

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

const BOARD_BUSY: &str = "Another bork command is writing the board, try again";

/// Every key's action runs through here. A card created since the last save
/// is saved first: the save is where it gets its final id (another command
/// may have taken the one it has), and several keys are handled between
/// two saves, so the next one could launch, move or undo it under an id
/// that then names another card.
fn run_action(
    app: &mut App,
    action: input::action::Action,
    ctx: &app::ActionContext,
    ch: &handler::ActionChannels<'_>,
) -> PostAction {
    use input::action::Action;
    // Quitting must work while a stuck command holds the lock, and so must
    // answering its prompt.
    let quitting = matches!(action, Action::Quit)
        || matches!(app.pending_confirm(), Some(app::ConfirmAction::Quit));
    if !quitting && action != Action::Noop && !save_new_cards(app, ctx) {
        return PostAction::None;
    }
    handler::handle_action(app, action, ctx, ch)
}

/// False when the action has to wait: another bork command holds the state
/// lock, and what it writes may take a new card's id. The UI thread never
/// waits for the lock, so the key is dropped with a warning instead.
fn save_new_cards(app: &mut App, ctx: &app::ActionContext) -> bool {
    let project = app.context_project_mut(ctx);
    // A failing save is already shown and retried by the tick.
    if !project.has_unsaved_new_issue() || project.save_warning().is_some() {
        return true;
    }
    match try_flush_project_state(project) {
        Ok(true) => {
            app.report_renumbered_issue();
            true
        }
        Ok(false) => {
            app.set_warning(BOARD_BUSY);
            false
        }
        Err(error) => {
            let warning = format!("{}, retrying", save_failure(project, &error));
            project.mark_save_failed(warning, Instant::now() + SAVE_RETRY_INTERVAL);
            true
        }
    }
}

fn merge_and_save(project: &mut Project) -> anyhow::Result<()> {
    project.merge_external_state_if_changed();
    config::save_state(&project.to_state(), &project.config.project_root)?;
    project.mark_saved();
    project.update_base_snapshot();
    Ok(())
}

/// Returns whether the status bar changed. A failed save is kept on the
/// project (`SaveState::Failed`), which the status bar shows until a retry
/// works.
fn flush_dirty_projects(app: &mut App, now: Instant) -> bool {
    let mut failed = false;
    let mut recovered = false;
    for project in &mut app.projects {
        if !project.save_due(now) {
            continue;
        }
        let was_failing = project.save_warning().is_some();
        match try_flush_project_state(project) {
            Ok(true) => recovered |= was_failing,
            Ok(false) => {}
            Err(error) => {
                let warning = format!("{}, retrying", save_failure(project, &error));
                project.mark_save_failed(warning, now + SAVE_RETRY_INTERVAL);
                failed = true;
            }
        }
    }
    if recovered {
        app.set_message("Board saved");
    }
    let renumbered = app.report_renumbered_issue();
    failed || recovered || renumbered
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
        .filter(|project| project.is_dirty())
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
) -> mpsc::Receiver<external::mux::SessionPoll> {
    poller::spawn_every(
        external::mux::session_poll_interval(),
        suspended,
        Stop::Wake(wake_rx),
        |_| Some(external::mux::poll_sessions()),
    )
}

/// Per-project poller for the agent status files in `.bork/agent-status/`.
fn spawn_agent_status_worker(
    status_dir: PathBuf,
    suspended: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<()>,
) -> mpsc::Receiver<HashMap<String, AgentStatusInfo>> {
    let mut cache = AgentStatusCache::default();
    poller::spawn_every(
        AGENT_STATUS_POLL_INTERVAL,
        suspended,
        Stop::Wake(wake_rx),
        move |_| {
            let mut agent_statuses = cache.read(&status_dir);
            external::mux::overlay_native_statuses(&mut agent_statuses);
            Some(agent_statuses)
        },
    )
}

fn spawn_port_poll_worker(
    sessions: Arc<Mutex<HashSet<String>>>,
    suspended: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) -> mpsc::Receiver<PortPollResult> {
    poller::spawn_every(
        PORT_POLL_INTERVAL,
        suspended,
        Stop::flag(shutdown),
        move |_| {
            let sessions = sessions.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let ports = external::ports::poll_listening_ports(&sessions);
            Some(PortPollResult { ports })
        },
    )
}

fn spawn_tuicr_draft_worker(
    suspended: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) -> mpsc::Receiver<external::tuicr::DraftComments> {
    poller::spawn_every(TUICR_POLL_INTERVAL, suspended, Stop::flag(shutdown), |_| {
        external::tuicr::poll_drafts()
    })
}

/// Re-checks for a new version every `update::CHECK_INTERVAL_SECS`, so a
/// board left open for days still shows the banner.
fn spawn_update_check_worker(
    suspended: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) -> mpsc::Receiver<bool> {
    poller::spawn_every(
        Duration::from_secs(update::CHECK_INTERVAL_SECS),
        suspended,
        Stop::flag(shutdown),
        |_| Some(update::check_for_update()),
    )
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
    base_branch: String,
    base_fetch_interval: Duration,
) -> mpsc::Receiver<GitPollResult> {
    let mut git = GitPoller::with_base_branch(project_root, pool, base_branch, base_fetch_interval);
    poller::spawn_every(
        GIT_POLL_INTERVAL,
        suspended,
        Stop::Wake(wake_rx),
        move |trigger| {
            // The first poll and a wake refresh everything. A routine poll
            // keeps the adaptive cadence.
            let force_all = !matches!(trigger, Trigger::Timeout);
            let snapshot = classes.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let classify = |name: &str| snapshot.get(name).copied().unwrap_or(PollClass::Cold);
            Some(git.poll(&classify, force_all))
        },
    )
}

fn spawn_linear_worker(
    suspended: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<()>,
) -> mpsc::Receiver<LinearPollResult> {
    poller::spawn_every(LINEAR_POLL_INTERVAL, suspended, Stop::Wake(wake_rx), |_| {
        Some(match external::linear::fetch_poll() {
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
        })
    })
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
    // A failed attempt `backup::run` couldn't record (e.g. an unusable
    // backup.lock) still needs the hourly retry.
    let mut last_attempt_failed = false;

    poller::spawn(suspended, Stop::Wake(wake_rx), move |trigger, outbox| {
        let manual = match trigger {
            Trigger::Start => {
                if backup::full_backup_file().is_some() {
                    let record = backup::full_backup_record();
                    outbox.send(schedule::startup_report(
                        schedule::blocked(true, enabled()),
                        record.as_ref(),
                    ));
                }
                return schedule::STARTUP_DELAY;
            }
            Trigger::Woken(_) => true,
            Trigger::Timeout => false,
        };

        let mut status_warning = None;
        let check = schedule::decide(
            schedule::blocked(backup::full_backup_file().is_some(), enabled()),
            manual,
            || {
                let last = backup::full_backup_record();
                schedule::retry_or_due(
                    last.as_ref(),
                    backup::is_due(clock::unix_now()),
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
        outbox.send(Report {
            status_warning,
            ..Report::new(indicator, manual.then_some(check), record.as_ref())
        });
        schedule::CHECK_INTERVAL
    })
}

fn spawn_pr_poll_worker(
    main_worktree: PathBuf,
    targets: Arc<Mutex<github_poll::Targets>>,
    suspended: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<github_poll::Wake>,
    interval: Duration,
) -> mpsc::Receiver<github_poll::Snapshot> {
    let cache_path = main_worktree
        .parent()
        .unwrap_or(&main_worktree)
        .join(".bork/github-cache.json");
    // Loaded by the first poll, so the git call runs on the poller thread.
    let mut loaded: Option<github_poll::Cache> = None;

    poller::spawn(suspended, Stop::Wake(wake_rx), move |trigger, outbox| {
        let cycle_started = Instant::now();
        let cache = loaded.get_or_insert_with(|| {
            let remote =
                external::git_stdout(&main_worktree, &["config", "--get", "remote.origin.url"])
                    .unwrap_or_default();
            let mut cache = github_poll::Cache::load(&cache_path, &remote);
            cache.result.gh_missing = !agent_config::command_exists("gh");
            outbox.send(cache.result.clone());
            cache
        });
        let force = match trigger {
            Trigger::Woken(wakes) => wakes
                .iter()
                .any(|wake| matches!(wake, github_poll::Wake::Refresh)),
            Trigger::Start | Trigger::Timeout => false,
        };

        if !agent_config::command_exists("gh") {
            cache.result.gh_missing = true;
            cache.result.fresh = true;
            outbox.send(cache.result.clone());
        } else if !outbox.closed() {
            cache.result.gh_missing = false;
            let snapshot = targets
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            github_poll::poll(
                cache,
                &snapshot,
                clock::unix_now(),
                force,
                |request| {
                    if outbox.closed() {
                        let mut response = github_poll::Response::default();
                        response.cancelled = true;
                        response
                    } else {
                        github_poll::fetch(&main_worktree, request)
                    }
                },
                |cache, started| {
                    if outbox.closed() {
                        return;
                    }
                    if started {
                        outbox.send(github_poll::Snapshot {
                            started: true,
                            ..Default::default()
                        });
                        return;
                    }
                    outbox.send(cache.snapshot(&snapshot));
                    if !outbox.closed() {
                        cache.save(&cache_path);
                    }
                },
            );
            let failed = cache.result.error.is_some() || cache.cooling_down(clock::unix_now());
            if !cache.result.fresh && !failed && !outbox.closed() {
                cache.result.fresh = true;
                outbox.send(cache.snapshot(&snapshot));
            }
        }

        interval
            .saturating_sub(cycle_started.elapsed())
            .max(Duration::from_secs(1))
    })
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
  bork issue start \"<title>\"     Create issue + agent in one step. The agent
                                 creates its worktree when it has code to change
                                 (--worktree to create it up front, --base
                                  <branch> to also pick its base)
  bork worktree <id> <slug>      Create the git worktree for an issue and run
                                 its setup script (--base <branch> to pick its
                                 base branch)
  bork issue wait <id>...        Wait until an agent asks something, finishes its
                                 turn, fails or exits
  bork issue tell <id> \"<text>\"  Send a message to an issue's running agent
  bork issue move <id> done      Finish an issue, keeping its worktree
  bork issue archive <id>        Kill session + teardown + remove worktree,
                                 only when the user asks for that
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

    /// Install agent status hooks (OpenCode/Pi plugins + Claude Code/Codex hooks), the Rex Ctrl+q
    /// binding, and bork's skills in every registered project
    Install {
        /// Only update bork's skills in every registered project
        #[arg(long)]
        skills: bool,
    },

    /// Remove agent status hooks
    Uninstall,

    /// Record an agent's status from a hook payload on stdin (run by the
    /// installed Claude Code and Codex hooks)
    #[command(hide = true)]
    AgentHook {
        /// The agent whose hook is reporting: claude or codex
        agent: String,
    },

    /// Create a git worktree and register it with bork
    Worktree {
        /// Issue ID (e.g. bork-14)
        issue_id: String,

        /// Branch slug (e.g. add-search -> branch add-search, or
        /// VIL-123/add-search when that Linear ticket is linked). Without
        /// it the branch is named after the title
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

    /// Event hooks from the `[hooks]` config section
    Hooks {
        #[command(subcommand)]
        command: HooksCommand,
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

    /// Create an issue and start its agent session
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

        /// Create the issue's git worktree before launching the agent.
        /// Without it the agent starts with none and creates one with
        /// `bork worktree` when it has code to change.
        #[arg(long)]
        worktree: bool,

        /// Branch/worktree slug, generated from the title by default.
        /// Implies --worktree.
        #[arg(long)]
        slug: Option<String>,

        /// No longer needed: starting without a worktree is the default
        #[arg(long, hide = true, conflicts_with_all = ["worktree", "slug", "base"])]
        no_worktree: bool,

        /// Branch to base the worktree on (defaults to main/master).
        /// Implies --worktree.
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

    /// Send a message to an issue's running agent
    Tell {
        /// Issue ID (e.g. bork-1)
        id: String,

        /// The message, or `-` to read it from stdin
        message: String,
    },

    /// Wait until an agent asks something, finishes its turn, fails or exits
    Wait {
        /// Issue IDs to wait on. Returns when the first of them stops
        #[arg(required_unless_present = "linked")]
        ids: Vec<String>,

        /// Wait on the issues linked to this one that are in progress or in review
        #[arg(long)]
        linked: Option<String>,

        /// What the last wait printed, to skip the stops it already reported
        #[arg(long)]
        after: Option<String>,

        /// Give up after this long (e.g. 90s, 15m, 2h), with exit code 124
        #[arg(long, default_value = "30m", value_parser = agent_wait::parse_timeout)]
        timeout: Duration,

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
        Some(Command::Install { skills: true }) => {
            external::hooks::refresh_skills();
            Ok(())
        }
        Some(Command::Install { skills: false }) => external::hooks::install(),
        Some(Command::Uninstall) => external::hooks::uninstall(),
        Some(Command::AgentHook { agent }) => {
            external::agent_hook::run(&agent);
            Ok(())
        }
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
        Some(Command::Hooks {
            command: HooksCommand::Fire { event, id, env },
        }) => event_hooks::fire_by_hand(&config::find_project_root(), event, &id, &env),
        Some(Command::Integration { command }) => run_integration_command(command),
        Some(Command::Config { command }) => run_config_command(command),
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
            "\nDry run: {} would be removed",
            text::count_of(to_remove.len(), "worktree")
        );
        return Ok(());
    }

    if to_remove.is_empty() {
        println!("\nNothing to prune.");
        return Ok(());
    }

    if !yes {
        print!(
            "\nProceed and remove {}? [y/N] ",
            text::count_of(to_remove.len(), "worktree")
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

    let now = clock::unix_now();
    // On the state as it is now, not the copy loaded before the prompt and
    // the removals, so writes made meanwhile aren't lost.
    ops::with_state(&config.project_root, |state| {
        apply_outcome_to_issues(&mut state.issues, &outcome, now);
        state.last_prune_at = Some(now);
        Ok(())
    })?;

    println!(
        "\nDone. Pruned {}.",
        text::count_of(outcome.removed_count(), "worktree")
    );
    worktree::empty_trash(&config.project_root);
    let plan_not_saved = outcome.plan_not_saved();
    if !plan_not_saved.is_empty() {
        anyhow::bail!(
            "kept {} whose plan couldn't be saved; fix it or re-run with --force to remove them and lose the plans",
            text::count_of(plan_not_saved.len(), "worktree")
        );
    }
    if outcome.failed_count() > 0 {
        anyhow::bail!(
            "{} failed, see .bork/errors.log",
            text::count_of(outcome.failed_count(), "worktree")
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
    let now = clock::unix_now();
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
            project_name::validate_unregistered(&config.project_name, &target).map_err(
                |error| {
                    anyhow::anyhow!(
                        "{error} Set project_name in {} and try again.",
                        config::config_path(&target).display()
                    )
                },
            )?;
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

#[derive(Subcommand)]
enum HooksCommand {
    /// Run an event's hook for a card now, with the variables bork gives it
    Fire {
        /// Event to run the hook for
        #[arg(value_enum, ignore_case = true)]
        event: event_hooks::HookEvent,

        /// Card to run it for (e.g. bork-3)
        id: String,

        /// Extra variable for the hook, e.g. --env BORK_RUN_SECS=600 (repeatable)
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
    },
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
            worktree,
            slug,
            no_worktree: _,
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
                    with_worktree: wants_worktree(worktree, slug.as_deref(), base.as_deref()),
                    slug,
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
            let kind_given = kind.is_some();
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
            if kind_given && issue.kind_brief_pending {
                match ops::tell_agent_of_kind_change(&project_root, &issue) {
                    Ok(true) => println!("Told the running agent about its new role"),
                    Ok(false) => {
                        println!("The agent is told about its new role on its next launch")
                    }
                    Err(e) => eprintln!(
                        "warning: could not tell the running agent about its new role: {e}"
                    ),
                }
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
        IssueCommand::Tell { id, message } => {
            let message = if message == "-" {
                io::read_to_string(io::stdin())?
            } else {
                message
            };
            let sender = session_issue_id();
            let delivery = agent_tell::tell(&project_root, &id, &message, sender.as_deref())?;
            let outcome = match delivery {
                agent_tell::Delivery::Started => "and its agent started on it",
                agent_tell::Delivery::Queued => {
                    "whose agent is busy and reads it when it gets to it"
                }
                agent_tell::Delivery::Unconfirmed => {
                    "whose agent doesn't report its status, so check that it arrived"
                }
            };
            println!("Sent to {id}, {outcome}");
            Ok(())
        }
        IssueCommand::Wait {
            ids,
            linked,
            after,
            timeout,
            json,
        } => {
            let opts = agent_wait::WaitOptions {
                ids,
                linked,
                after,
                timeout,
            };
            let report = agent_wait::wait(&project_root, &opts)?;
            println!("{}", agent_wait::format_report(&report, &opts, json)?);
            if report.stopped.is_empty() {
                // As `timeout` does, so a script can tell it from a failure.
                std::process::exit(124);
            }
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
    /// Create the worktree before the launch, instead of leaving it to the
    /// agent.
    with_worktree: bool,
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

/// Whether `bork issue start` creates the worktree itself. By default it
/// doesn't: many issues only read code, and the checkout of a large repo
/// holds up whoever is starting the issue. Naming a slug or a base branch
/// only makes sense for a worktree, so either asks for one.
fn wants_worktree(worktree: bool, slug: Option<&str>, base: Option<&str>) -> bool {
    worktree || slug.is_some() || base.is_some()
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
    // Before the card and worktree exist: the launch would refuse it anyway.
    global_config::ensure_name_free(&config.project_name, project_root)?;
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

    let worktree_dir = if !opts.with_worktree {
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
    tmux_rx: mpsc::Receiver<external::mux::SessionPoll>,
    tmux_wake_tx: mpsc::Sender<()>,
    port_rx: mpsc::Receiver<PortPollResult>,
    port_sessions: Arc<Mutex<HashSet<String>>>,
    linear_rx: Option<mpsc::Receiver<LinearPollResult>>,
    linear_wake_tx: mpsc::Sender<()>,
    linear_wake_rx: Option<mpsc::Receiver<()>>,
    tuicr_rx: Option<mpsc::Receiver<external::tuicr::DraftComments>>,
    backup_rx: mpsc::Receiver<backup::schedule::Report>,
    backup_wake_tx: mpsc::Sender<()>,
    /// Agent statuses of every project, for the sidebar's needs-you dots.
    /// Only with a sidebar.
    activity_rx: Option<mpsc::Receiver<HashMap<ProjectId, HashMap<String, AgentStatusInfo>>>>,
    update_check_rx: mpsc::Receiver<bool>,
    /// One answer each: whether the tool is installed and set up. Their
    /// pollers start once the answer is yes.
    linear_check_rx: mpsc::Receiver<bool>,
    tuicr_check_rx: mpsc::Receiver<bool>,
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
    pr_rx: mpsc::Receiver<github_poll::Snapshot>,
    pr_wake_tx: mpsc::Sender<github_poll::Wake>,
    linked_prs: Arc<Mutex<github_poll::Targets>>,
}

/// Runs a one-off check on its own thread, so a slow tool can't hold up the
/// first frame.
fn check_in_background(check: fn() -> bool) -> mpsc::Receiver<bool> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(check());
    });
    rx
}

fn spawn_shared_workers(app: &App) -> SharedWorkers {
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

    let activity_rx = app.sidebar.is_some().then(|| {
        let project_paths: Vec<(ProjectId, PathBuf)> = app
            .projects
            .iter()
            .map(|p| (p.id(), p.config.project_root.clone()))
            .collect();
        spawn_activity_poller(project_paths, poll_suspended.clone(), shutdown.clone())
    });
    let update_check_rx = spawn_update_check_worker(poll_suspended.clone(), shutdown.clone());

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
        activity_rx,
        update_check_rx,
        linear_check_rx: check_in_background(external::linear::check_available),
        tuicr_check_rx: check_in_background(external::tuicr::check_available),
        shutdown,
        poll_suspended,
    }
}

/// PR poller for a project that is neither focused nor a swimlane, so its
/// sidebar dot reflects PR attention without full git or agent-status
/// workers. Worktree branches come from one cheap `git worktree list`, so
/// cards whose PR is only found by branch still count.
struct BackgroundPrWorker {
    pr_rx: mpsc::Receiver<github_poll::Snapshot>,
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
    let (branch_stop_tx, branch_stop_rx) = mpsc::channel::<()>();
    let project_root = project.config.project_root.clone();
    let branch_rx = poller::spawn_every(
        BACKGROUND_BRANCH_POLL_INTERVAL,
        suspended.clone(),
        Stop::Wake(branch_stop_rx),
        move |_| Some(external::git::list_project_branches(&project_root)),
    );
    BackgroundPrWorker {
        pr_rx,
        pr_wake_tx,
        targets,
        branch_rx,
        _branch_stop_tx: branch_stop_tx,
    }
}

/// Tells a PR poller what to fetch, waking it only when that changed.
fn request_pr_targets(
    targets: &Mutex<github_poll::Targets>,
    wake_tx: &mpsc::Sender<github_poll::Wake>,
    requested: github_poll::Targets,
) {
    let mut targets = targets.lock().unwrap_or_else(|error| error.into_inner());
    if *targets != requested {
        *targets = requested;
        let _ = wake_tx.send(github_poll::Wake::TargetsChanged);
    }
}

struct PrPolls {
    needs_redraw: bool,
    data_changed: bool,
    refreshed_stacks: HashSet<u32>,
}

/// Stores the PR polls waiting on `pr_rx` and retitles the cards imported
/// from a PR they found renamed. Hidden projects go through it too: a rename
/// is only seen by the poll that brings it.
fn drain_pr_polls(
    project: &mut app::Project,
    pr_rx: &mpsc::Receiver<github_poll::Snapshot>,
    protected_imports: &HashSet<String>,
) -> PrPolls {
    let mut polls = PrPolls {
        needs_redraw: false,
        data_changed: false,
        refreshed_stacks: HashSet::new(),
    };
    let mut titles_before = None;
    while let Ok(snapshot) = pr_rx.try_recv() {
        polls.refreshed_stacks.extend(&snapshot.refreshed_stacks);
        titles_before.get_or_insert_with(|| project.imported_pr_titles());
        let applied = snapshot.apply_to(project);
        polls.needs_redraw |= applied != github_poll::Applied::Unchanged;
        polls.data_changed |= applied == github_poll::Applied::DataChanged;
    }
    if polls.data_changed {
        project.refresh_imported_pr_titles(&titles_before.unwrap_or_default(), protected_imports);
    }
    polls
}

/// Only stores the PR data and retitles imported cards: imports wait until
/// the project is shown and gets its full workers.
fn drain_background_pr_worker(project: &mut app::Project, worker: &BackgroundPrWorker) -> bool {
    let mut needs_redraw = false;
    while let Ok(branches) = worker.branch_rx.try_recv() {
        if project.live.background_branches.as_ref() != Some(&branches) {
            project.live.background_branches = Some(branches);
            needs_redraw = true;
        }
    }

    request_pr_targets(
        &worker.targets,
        &worker.pr_wake_tx,
        github_poll::Targets::for_project(project),
    );

    needs_redraw |= drain_pr_polls(project, &worker.pr_rx, &HashSet::new()).needs_redraw;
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
        project.config.base_branch.clone(),
        Duration::from_secs(project.config.base_fetch_interval_secs),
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

/// The workers of every project shown as a board: the focused project and
/// each swimlane.
struct BoardWorkers {
    by_project: HashMap<ProjectId, ProjectWorkers>,
    suspended: Arc<AtomicBool>,
    git_pool: GitStatusPool,
}

impl BoardWorkers {
    fn new(suspended: Arc<AtomicBool>, git_pool: GitStatusPool) -> Self {
        BoardWorkers {
            by_project: HashMap::new(),
            suspended,
            git_pool,
        }
    }

    /// Starts workers for boards that have none and stops the workers of
    /// projects that are no longer shown.
    fn sync(&mut self, app: &App) {
        let shown = shown_boards(app);
        self.by_project.retain(|id, _| shown.contains(id));
        for id in &shown {
            if self.covers(id) {
                continue;
            }
            if let Some(project) = app.find_project(id) {
                self.for_project(project);
            }
        }
    }

    /// The project's workers, started now if it has none.
    fn for_project(&mut self, project: &Project) -> &ProjectWorkers {
        self.by_project
            .entry(project.id())
            .or_insert_with(|| spawn_project_workers(project, &self.suspended, &self.git_pool))
    }

    fn covers(&self, id: &ProjectId) -> bool {
        self.by_project.contains_key(id)
    }

    fn boards(&self) -> impl Iterator<Item = (&ProjectId, &ProjectWorkers)> {
        self.by_project.iter()
    }

    fn wake_session_pollers(&self) {
        for workers in self.by_project.values() {
            let _ = workers.session_wake_tx.send(());
        }
    }
}

fn shown_boards(app: &App) -> HashSet<ProjectId> {
    let mut shown = HashSet::from([app.focused_project.clone()]);
    if let Some(sidebar) = &app.sidebar {
        shown.extend(sidebar.swimlanes.iter().cloned());
    }
    shown
}

/// Which boards one drain step covers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Boards {
    Focused,
    Swimlanes,
}

/// Outcome of draining one project's worker channels for a single tick.
struct DrainOutcome {
    needs_redraw: bool,
    /// Status message produced by `sync_prs_as_issues`, surfaced by the caller
    /// (the helper owns only the `Project`, not the `App`).
    message: Option<String>,
    /// Applied by the caller, which owns the `App` launch state and busy count.
    cleanup: app::SessionCleanupPlan,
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
    now: u64,
    picker: bool,
    protected_imports: &HashSet<String>,
) -> DrainOutcome {
    let mut needs_redraw = false;
    let mut message = None;
    let mut requested = github_poll::Targets::for_project(project);
    requested.picker = picker;
    request_pr_targets(&workers.linked_prs, &workers.pr_wake_tx, requested);

    // --- Auto-kill Done sessions past TTL ---
    // Runs for every worker-owning project (focused + swimlanes). Attempts are
    // capped in ephemeral LiveState so an undying session can't retry forever.
    let cleanup = project.drive_session_cleanup(now);
    needs_redraw |= cleanup.needs_redraw;

    // --- Agent status ---
    while let Ok(statuses) = workers.session_rx.try_recv() {
        if project.live.agent_statuses != statuses {
            project.live.agent_statuses = statuses;
            needs_redraw = true;
        }
    }

    // --- Git status ---
    let mut git_data_changed = false;
    let git_was_polled = project.live.git_poll_done;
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
        if live.base_sync != git_result.base {
            live.base_sync = git_result.base;
            needs_redraw = true;
        }
    }

    // --- PR status ---
    let polls = drain_pr_polls(project, &workers.pr_rx, protected_imports);
    needs_redraw |= polls.needs_redraw;
    let refreshed_stacks = polls.refreshed_stacks;

    // --- Auto-import open PRs as issues ---
    // Only when new PR data arrived. PRs wait for the first git poll: until
    // the worktrees' branches are known, a card's own PR would get a second
    // card.
    let first_git_poll = !git_was_polled && project.live.git_poll_done;
    if polls.data_changed || first_git_poll {
        let stack_changed = project.sync_stack_reviews(protected_imports);
        let reconciled = project.reconcile_stack_imports(&refreshed_stacks, protected_imports);
        let mut changed = false;
        if project.live.git_poll_done {
            (changed, message) = project.sync_prs_as_issues();
        }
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
    // Runs when git data changed OR when issues changed (the board is dirty):
    // a freshly created issue whose worktree already exists must be
    // assigned even if the git poll data is identical. Gated on
    // git_poll_done so an empty pre-poll branch map can't wipe worktrees.
    if git_data_changed || (project.is_dirty() && project.live.git_poll_done) {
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
    if git_data_changed || project.is_dirty() {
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
        cleanup,
    }
}

/// Returns whether the UI needs a redraw.
fn apply_drain_outcome(
    app: &mut app::App,
    project_id: &ProjectId,
    outcome: DrainOutcome,
    action_tx: &mpsc::Sender<ActionResult>,
) -> bool {
    let cleanup = outcome.cleanup;
    for issue_id in &cleanup.invalidate_issue_ids {
        app.invalidate_launch(project_id, issue_id);
    }
    for session_name in cleanup.kill_sessions {
        let Some(project) = app.find_project(project_id) else {
            break;
        };
        let root = project.config.project_root.clone();
        // Its result ends one busy action like any other, so it has to
        // start one.
        app.begin_busy();
        let tx = action_tx.clone();
        thread::spawn(move || {
            let _ = tx.send(handler::terminate_to_result(
                &root,
                &session_name,
                format!("Auto-killed session '{}' (done TTL)", session_name),
                format!("Session '{}' was already stopped", session_name),
            ));
        });
    }
    // A give-up error takes precedence over the routine sync message.
    if let Some(err) = cleanup.give_up_messages.into_iter().next() {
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
    let mut cache = AgentStatusCache::default();
    poller::spawn_every(
        ACTIVITY_POLL_INTERVAL,
        suspended,
        Stop::flag(shutdown),
        move |_| {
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
            Some(statuses)
        },
    )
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
            app.begin_busy();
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
/// `report_worker_panics` instead. `teardown` gets the UI thread's panic
/// message to record it: inside the tmux wrapper the pane it is printed to
/// closes with the board.
fn tui_panic_hook(
    ui_thread: thread::ThreadId,
    teardown: impl Fn(&str) + Send + Sync + 'static,
    previous: PanicHook,
) -> PanicHook {
    Box::new(move |panic_info| {
        let message = panic_info.to_string().replace('\n', " ");
        if thread::current().id() == ui_thread {
            teardown(&message);
            previous(panic_info);
            return;
        }
        WORKER_PANICS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(message);
    })
}

/// Keeps a UI thread panic findable after the board is gone: in
/// `.bork/errors.log`, and inside the tmux wrapper also in the file the
/// `bork` that attached prints on its way out.
fn record_ui_panic(project_root: &Path, wrapper_error_path: Option<&Path>, message: &str) {
    let line = format!("bork crashed: {message}");
    if let Some(path) = wrapper_error_path {
        let _ = fs::write(path, format!("{line}\nAlso logged to .bork/errors.log"));
    }
    config::append_error_log(project_root, &[line]);
}

fn record_board_exit_error(project_root: &Path, error: &anyhow::Error) {
    let message = format!("{error:#}").replace('\n', " ");
    config::append_error_log(project_root, &[format!("bork exited: {message}")]);
}

/// Not `Terminal::clear`: that waits 2 seconds for the terminal to report
/// its cursor, and no reply is an error that ends the board.
fn repaint_from_scratch<B: Backend>(terminal: &mut Terminal<B>) -> Result<(), B::Error> {
    terminal.resize(terminal.size()?.into())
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

/// The project the board opens on: the one the cwd is in, else the first
/// registered one.
fn startup_project() -> anyhow::Result<(config::AppConfig, config::AppState)> {
    global_config::prune_stale_projects();
    let local_root = config::find_project_root();
    let root = if config::config_path(&local_root).exists() {
        local_root
    } else {
        let Some(entry) = global_config::list_projects().into_iter().next() else {
            anyhow::bail!(
                "No bork project found. Run 'bork init <repo>' to create one, \
                 or 'bork project add <path>' to register an existing project."
            );
        };
        entry.path
    };
    let config = config::load_config_from(&root);
    // Its board would show the other project's sessions as its own.
    global_config::ensure_name_free(&config.project_name, &config.project_root)?;
    let state = load_state_for_tui(&root);
    config::ensure_agent_status_dir(&config.project_root);
    Ok((config, state))
}

/// Registers the startup project and loads every other registered project
/// for the sidebar.
fn load_registered_projects(app: &mut App) {
    let current_root = app.project().config.project_root.clone();
    let name = app.project().config.project_name.clone();
    // The board still opens: the project exists and renaming it changes
    // its issue ids, so that stays the user's call.
    if let Err(error) = project_name::validate_unregistered(&name, &current_root) {
        let warning = format!(
            "{error} Worktrees and sessions won't work until project_name in .bork/config.toml is changed."
        );
        // Another startup message can replace the status bar's.
        config::append_error_log(&current_root, std::slice::from_ref(&warning));
        app.set_warning(warning);
    }
    let _ = global_config::register_if_absent(&name, &current_root);
    let current_canonical =
        std::fs::canonicalize(&current_root).unwrap_or_else(|_| current_root.clone());
    let registry = global_config::list_projects();
    for entry in &registry {
        let canonical = std::fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone());
        if canonical == current_canonical || !config::config_path(&entry.path).exists() {
            continue;
        }
        let proj_config = config::load_config_from(&entry.path);
        let proj_state = load_state_for_tui(&entry.path);
        app.add_background_project(proj_config, proj_state);
    }
    app.sync_with_registry(&registry);
    app.enable_sidebar();

    // Clean up tmp files left behind by writers that crashed mid-save.
    for project in &app.projects {
        config::sweep_stale_tmp_files(&project.config.project_root);
    }
}

fn run_tui() -> anyhow::Result<()> {
    let (config, state) = startup_project()?;

    // Tmux auto-wrap: use a dedicated session name that can't collide with project names.
    // Rex hosts the board directly; only tmux needs the wrapper session.
    let exit_error_path = wrapper_exit_error_path();
    let on_tmux = external::mux::backend() == external::mux::Backend::Tmux;
    if on_tmux {
        let attached = external::tmux::ensure_bork_session(external::tmux::BORK_TUI_SESSION);
        if let Some(exit_code) = wrapper_exit_code(&exit_error_path, attached)? {
            std::process::exit(exit_code);
        }
    }

    // An error left by an earlier wrapped board that nobody was attached to.
    let _ = fs::remove_file(&exit_error_path);
    let result = run_board(config, state);
    if let Err(error) = &result {
        if on_tmux && external::tmux::runs_in_wrapper_session() {
            record_wrapper_exit_error(&exit_error_path, error);
        }
    }
    result
}

fn run_board(config: config::AppConfig, state: config::AppState) -> anyhow::Result<()> {
    // --- Single-instance lock (global, not per-project) ---
    let lock_root = global_config::global_config_dir();
    lock::acquire_lock(&lock_root)?;
    let mut session = TuiSession::new(lock_root.clone());
    if external::mux::backend() == external::mux::Backend::Rex {
        external::rex::record_board_session(&lock_root);
    }

    // --- Panic hook ---
    let panic_lock_root = lock_root.clone();
    let startup_project_root = config.project_root.clone();
    let panic_project_root = startup_project_root.clone();
    let wrapper_error_path = (external::mux::backend() == external::mux::Backend::Tmux
        && external::tmux::runs_in_wrapper_session())
    .then(wrapper_exit_error_path);
    std::panic::set_hook(tui_panic_hook(
        thread::current().id(),
        move |message| {
            leave_tui(&panic_lock_root, true);
            record_ui_panic(&panic_project_root, wrapper_error_path.as_deref(), message);
        },
        std::panic::take_hook(),
    ));

    // --- Signal handlers (SIGTERM, SIGHUP) ---
    lock::install_signal_handlers();

    // --- Terminal setup ---
    session.enter_terminal(&format!("bork: {}", config.project_name))?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(config, state);
    // Unset or unknown means the default look, as with `multiplexer`.
    if let Some(theme) = config::theme_setting()
        .as_deref()
        .and_then(ui::theme::by_name)
    {
        app.theme = theme;
    }

    // One-time warning if user still has the legacy agents.toml lying around.
    agent_config::warn_if_legacy_agents_file();

    load_registered_projects(&mut app);
    let _ = execute!(
        terminal.backend_mut(),
        SetTitle(format!("bork: {}", app.project().display_name()))
    );

    let mut tui = Tui::start(app, terminal, &lock_root);
    tui.run();
    let result = tui.shut_down();
    if let Err(error) = &result {
        record_board_exit_error(&startup_project_root, error);
    }

    // Back to the normal screen before an error is printed.
    drop(session);
    result
}

/// Files other bork commands write, as the event loop last saw them. Checked
/// every `STATE_POLL_TICKS`, so a `bork backup` or `bork update --check` in
/// another terminal shows up within seconds.
struct WatchedFiles {
    update_cache_mtime: u64,
    backup_status_mtime: Option<SystemTime>,
    /// The full backup's record, so writes for other archives
    /// (`bork backup --project`) are ignored.
    full_backup_record: Option<backup::status::ArchiveStatus>,
}

impl WatchedFiles {
    fn read() -> Self {
        WatchedFiles {
            update_cache_mtime: update::cache_mtime_secs(),
            backup_status_mtime: backup_status_mtime(),
            full_backup_record: backup::full_backup_record(),
        }
    }
}

fn backup_status_mtime() -> Option<SystemTime> {
    fs::metadata(backup::status::status_path())
        .and_then(|meta| meta.modified())
        .ok()
}

/// The running board: the app, its terminal, the workers and what the event
/// loop remembers between iterations.
struct Tui {
    app: App,
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    shared: SharedWorkers,
    board_workers: BoardWorkers,
    background_pr_workers: HashMap<ProjectId, BackgroundPrWorker>,
    action_tx: mpsc::Sender<ActionResult>,
    action_rx: mpsc::Receiver<ActionResult>,
    reload_tx: mpsc::Sender<ReloadResult>,
    reload_rx: mpsc::Receiver<ReloadResult>,
    /// Worktree counts for the prune hint, from the threads `hint_at_prune`
    /// starts.
    prune_count_tx: mpsc::Sender<(ProjectId, usize)>,
    prune_count_rx: mpsc::Receiver<(ProjectId, usize)>,
    needs_redraw: bool,
    /// A session an action result asked to show, opened once all results of
    /// the iteration are applied.
    pending_popup_session: Option<(String, String)>,
    /// Last Linear failure surfaced. The poll runs every 45 seconds, so a key
    /// that stays wrong would otherwise re-raise the same warning forever.
    last_linear_error: Option<String>,
    state_poll_counter: usize,
    /// Cleared if the backup worker thread dies (a panic), so a pending
    /// "back up now" doesn't spin forever.
    backup_worker_alive: bool,
    watched: WatchedFiles,
    /// Only a board running inside Rex has a Rex sidebar and tab to sync.
    rex_sync: Option<rex_sync::RexSync>,
    /// Runs the `[hooks]` commands for card changes, one at a time.
    hook_runner: event_hooks::HookRunner,
    /// A terminal error. It leaves through `shut_down`, like a quit.
    fatal: Option<anyhow::Error>,
}

impl Tui {
    fn start(app: App, terminal: Terminal<CrosstermBackend<io::Stdout>>, lock_root: &Path) -> Self {
        let (action_tx, action_rx) = mpsc::channel::<ActionResult>();
        let (reload_tx, reload_rx) = mpsc::channel::<ReloadResult>();
        let (prune_count_tx, prune_count_rx) = mpsc::channel();
        let shared = spawn_shared_workers(&app);
        let watchdog_lock_root = lock_root.to_path_buf();
        lock::spawn_signal_watchdog(shared.shutdown.clone(), move || {
            exit_stuck_tui(&watchdog_lock_root)
        });
        // Global bound on concurrent `git status` subprocesses, shared across
        // every board's workers.
        let git_pool = GitStatusPool::new(GIT_STATUS_CONCURRENCY);
        let mut board_workers = BoardWorkers::new(shared.poll_suspended.clone(), git_pool);
        board_workers.for_project(app.project());

        Tui {
            app,
            terminal,
            shared,
            board_workers,
            background_pr_workers: HashMap::new(),
            action_tx,
            action_rx,
            reload_tx,
            reload_rx,
            prune_count_tx,
            prune_count_rx,
            needs_redraw: true,
            pending_popup_session: None,
            last_linear_error: None,
            state_poll_counter: 0,
            backup_worker_alive: true,
            watched: WatchedFiles::read(),
            rex_sync: (external::mux::backend() == external::mux::Backend::Rex
                && external::rex::current_block().is_some())
            .then(rex_sync::RexSync::default),
            hook_runner: event_hooks::HookRunner::spawn(),
            fatal: None,
        }
    }

    fn run(&mut self) {
        while self.iteration().is_continue() {}
    }

    /// One pass of the event loop. The order matters: the save runs after
    /// the draw so the screen never waits for an fsync, and input is read
    /// before worker results so a key acts on the board the user saw.
    fn iteration(&mut self) -> ControlFlow<()> {
        self.draw()?;
        self.needs_redraw |= flush_dirty_projects(&mut self.app, Instant::now());
        self.handle_input()?;
        self.close_window_if_requested();
        if self.app.should_quit || self.fatal.is_some() || lock::signal_received() {
            return ControlFlow::Break(());
        }
        self.needs_redraw |= report_worker_panics(&mut self.app);
        self.apply_action_results()?;
        self.sync_workers();
        self.drain_workers();
        self.tick();
        ControlFlow::Continue(())
    }

    fn draw(&mut self) -> ControlFlow<()> {
        self.needs_redraw |= handler::show_queued_force_archive(&mut self.app);
        self.needs_redraw |= handler::show_queued_force_prune(&mut self.app);
        if !self.needs_redraw {
            return ControlFlow::Continue(());
        }
        let app = &self.app;
        if let Err(error) = self.terminal.draw(|frame| ui::render(frame, app)) {
            self.fatal = Some(error.into());
            return ControlFlow::Break(());
        }
        self.needs_redraw = false;
        ControlFlow::Continue(())
    }

    /// Waits one tick for input, then handles everything that is queued.
    fn handle_input(&mut self) -> ControlFlow<()> {
        match event::poll(TICK_RATE) {
            Ok(false) => return ControlFlow::Continue(()),
            Err(_) => return ControlFlow::Break(()), // Terminal broken (e.g. tmux killed)
            Ok(true) => {}
        }
        loop {
            let Ok(event) = event::read() else {
                self.app.should_quit = true;
                break;
            };
            match event {
                Event::Resize(..) => self.needs_redraw = true,
                Event::Key(key) if key.kind == KeyEventKind::Press => self.handle_key(key),
                _ => {}
            }
            if self.fatal.is_some() || !matches!(event::poll(Duration::ZERO), Ok(true)) {
                break;
            }
        }
        ControlFlow::Continue(())
    }

    fn handle_key(&mut self, key: event::KeyEvent) {
        self.needs_redraw = true;
        let dialog_field = self.app.dialog().map(|d| d.current_field());
        let action = map_key_to_action(key, self.app.input_mode(), dialog_field);
        let ctx = self.app.action_context();
        // Route wakes to the active swimlane's workers, not the focused
        // project's: refresh actions in a swimlane must wake that lane's
        // pollers.
        let active_workers = self.board_workers.for_project(self.app.active_project());
        let ch = handler::ActionChannels {
            action_tx: &self.action_tx,
            pr_wake_tx: &active_workers.pr_wake_tx,
            linear_wake_tx: &self.shared.linear_wake_tx,
            backup_wake_tx: &self.shared.backup_wake_tx,
            git_wake_tx: &active_workers.git_wake_tx,
            reload_tx: &self.reload_tx,
        };

        match run_action(&mut self.app, action, &ctx, &ch) {
            PostAction::None => {}
            PostAction::OpenTmuxPopup {
                session_name,
                popup_title,
            } => self.fatal = self.show_session(&session_name, &popup_title).err(),
            PostAction::OpenEditor { initial_content } => self.edit_prompt(&initial_content),
            PostAction::SwitchProject { id } => self.switch_project(id),
        }
    }

    fn show_session(&mut self, session_name: &str, popup_title: &str) -> anyhow::Result<()> {
        show_agent_session(
            &mut self.terminal,
            &mut self.app,
            session_name,
            popup_title,
            &self.shared.poll_suspended,
            &self.action_tx,
        )
    }

    fn edit_prompt(&mut self, initial_content: &str) {
        match open_external_editor(
            &mut self.terminal,
            &mut self.app,
            initial_content,
            &self.shared.poll_suspended,
        ) {
            Ok(Some(edited)) => {
                if let Some(dialog) = self.app.dialog_mut() {
                    dialog.set_prompt_text(&edited);
                }
            }
            Ok(None) => {}
            Err(error) => self.fatal = Some(error),
        }
    }

    fn switch_project(&mut self, id: ProjectId) {
        let app = &mut self.app;
        if app.find_project(&id).is_none() || id == app.focused_project {
            return;
        }
        app.close_overlays();

        app.focused_project = id;
        app.focused_swimlane = 0;
        self.board_workers.sync(app);
        let _ = execute!(
            self.terminal.backend_mut(),
            SetTitle(format!("bork: {}", app.project().display_name()))
        );
        app.set_message(format!("Switched to {}", app.project().display_name()));
    }

    fn close_window_if_requested(&mut self) {
        if !self.app.close_window_requested {
            return;
        }
        self.app.close_window_requested = false;
        if external::tmux::runs_in_wrapper_session() {
            external::tmux::detach_wrapper_clients();
        } else {
            self.app.should_quit = true;
        }
    }

    /// Applies what the action threads finished since the last iteration,
    /// then shows the session one of them asked for.
    fn apply_action_results(&mut self) -> ControlFlow<()> {
        let mut arrived = false;
        while let Ok(result) = self.action_rx.try_recv() {
            arrived = true;
            self.apply_action_result(result);
        }

        // Completed actions usually changed tmux session state (launch, kill,
        // terminal). Wake the session pollers so cards update within ms, not
        // a full 2s poll interval.
        if arrived {
            self.needs_redraw = true;
            let _ = self.shared.tmux_wake_tx.send(());
            self.board_workers.wake_session_pollers();
        }

        if let Some((session_name, popup_title)) = self.pending_popup_session.take() {
            if let Err(error) = self.show_session(&session_name, &popup_title) {
                self.fatal = Some(error);
                return ControlFlow::Break(());
            }
            self.needs_redraw = true;
        }
        ControlFlow::Continue(())
    }

    fn apply_action_result(&mut self, result: ActionResult) {
        let app = &mut self.app;
        // A launch keeps the spinner up through `app.launches` instead.
        if result.launch.is_none() {
            app.end_busy();
        }

        if let Some((project_id, statuses)) = result.prune_statuses {
            let dialog = app.prune_dialog_mut();
            if let Some(dialog) = dialog.filter(|dialog| dialog.project_id == project_id) {
                dialog.apply_statuses(statuses);
            }
            return;
        }
        if let Some(lost) = result.lost_sessions {
            handler::apply_lost_sessions(app, lost);
            return;
        }

        app.show_message(result.message, result.message_kind);
        if let Some(reset) = result.session_reset {
            handler::finish_session_reset(app, reset);
        }
        if let Some(key) = &result.kind_brief_delivered {
            handler::finish_kind_brief(app, key);
        }

        if let Some((project_id, outcome)) = result.prune_outcome {
            if let Some(project) = app.find_project_mut(&project_id) {
                project.apply_prune_outcome(&outcome, clock::unix_now());
                // Reset cooldown so we don't immediately re-prompt.
                project.last_auto_prune_check = Some(Instant::now());
            }
            handler::queue_force_prune(app, project_id, outcome.plan_not_saved());
        }

        handler::delete_issues_from_app(app, result.issues_to_delete, result.message_kind);

        for (project_id, issue_id) in result.issues_to_archive {
            handler::archive_issue_in_app(app, &project_id, &issue_id);
        }
        handler::queue_force_archive(app, result.force_archive_offers);

        if let Some(report) = result.launch {
            // A failed launch already showed its error above.
            let started = result.session_to_open.is_some();
            let shown_title = handler::finish_launch(app, report, started);
            if let (Some(session_name), Some(title)) = (result.session_to_open, shown_title) {
                let popup_title = result.popup_title.unwrap_or(title);
                self.pending_popup_session = Some((session_name, popup_title));
            }
        } else if let Some(session_name) = result.session_to_open {
            if let Some(popup_title) = result.popup_title {
                self.pending_popup_session = Some((session_name, popup_title));
            }
        }
    }

    fn sync_workers(&mut self) {
        self.board_workers.sync(&self.app);
        self.sync_background_pr_workers();
    }

    /// PR-only pollers feed the sidebar dots of projects that have no board.
    fn sync_background_pr_workers(&mut self) {
        let app = &mut self.app;
        let background_pr_workers = &mut self.background_pr_workers;
        if app.sidebar.is_some() {
            let hidden: HashSet<ProjectId> = app
                .projects
                .iter()
                .map(|project| project.id())
                .filter(|id| !self.board_workers.covers(id))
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
                        spawn_background_pr_worker(project, &self.shared.poll_suspended),
                    );
                }
            }
        } else if !background_pr_workers.is_empty() {
            background_pr_workers.clear();
            for project in &mut app.projects {
                project.live.background_branches = None;
            }
        }
    }

    /// Applies what the pollers sent since the last iteration. Each result
    /// is diffed against the board before asking for a redraw: workers send
    /// every interval regardless, and undiffed assignment would rebuild the
    /// whole widget tree every 2s while idle.
    fn drain_workers(&mut self) {
        let sessions_changed = self.drain_sessions();
        if let Some(rex_sync) = &mut self.rex_sync {
            rex_sync.tick(&self.app, self.terminal.backend_mut());
        }
        self.drain_ports();
        self.drain_boards(Boards::Focused);
        self.drain_update_check();
        self.drain_backup();
        self.drain_tuicr();
        self.drain_linear();
        // After the shared results above: a swimlane's drain turns its
        // needs-you filter off when those left nothing needing attention.
        self.drain_boards(Boards::Swimlanes);
        // Only when session data changed: no need to take the lock 20x/sec
        // against the port worker.
        if sessions_changed {
            self.share_sessions_with_port_worker();
        }
        self.drain_background_prs();
        self.drain_activity();
        self.drain_reloads();
    }

    /// Tmux sessions are server-global, so one poll goes to every project.
    /// A fresh poll also clears the done-TTL attempt counter for any session
    /// it confirms is gone (see `apply_session_poll`). Returns whether any
    /// project's sessions changed.
    fn drain_sessions(&mut self) -> bool {
        let mut sessions_changed = false;
        while let Ok(poll) = self.shared.tmux_rx.try_recv() {
            for project in &mut self.app.projects {
                sessions_changed |= project.apply_session_poll(&poll.names);
                self.needs_redraw |= project.apply_sessions_seen(&poll.seen);
                self.needs_redraw |= project.apply_session_facts(&poll);
            }
        }
        self.needs_redraw |= sessions_changed;
        sessions_changed
    }

    fn drain_ports(&mut self) {
        while let Ok(port_result) = self.shared.port_rx.try_recv() {
            for project in &mut self.app.projects {
                if project.live.listening_ports != port_result.ports {
                    project.live.listening_ports = port_result.ports.clone();
                    self.needs_redraw = true;
                }
            }
        }
    }

    fn drain_boards(&mut self, part: Boards) {
        let app = &mut self.app;
        let now = clock::unix_now();
        let picker_project = (app.import_picker().is_some()
            && app.picker_tab == app::ImportSource::GitHub)
            .then(|| app.active_project_id());
        // Issue ids, not launch keys: the same set serves every project's
        // drain, and protecting a namesake in another project is harmless.
        let mut protected_imports: HashSet<String> = app
            .launches
            .keys()
            .map(|key| key.issue_id.clone())
            .collect();
        if let Some(id) = app
            .dialog()
            .and_then(|dialog| dialog.editing_issue_id.as_ref())
        {
            protected_imports.insert(id.clone());
        }
        let focused = app.focused_project.clone();
        for (project_id, workers) in self.board_workers.boards() {
            let is_focused = *project_id == focused;
            if is_focused != (part == Boards::Focused) {
                continue;
            }
            let Some(project) = app.find_project_mut(project_id) else {
                continue;
            };
            let picker = picker_project.as_ref() == Some(project_id);
            let outcome = project.keep_selection(|project| {
                drain_project_workers(project, workers, now, picker, &protected_imports)
            });
            self.needs_redraw |= apply_drain_outcome(app, project_id, outcome, &self.action_tx);
        }
    }

    /// The periodic check's results. `bork update --check` runs from other
    /// terminals are picked up by `poll_watched_files`.
    fn drain_update_check(&mut self) {
        let Some(available) = self.shared.update_check_rx.try_iter().last() else {
            return;
        };
        if self.app.update_available != available {
            self.app.update_available = available;
            self.needs_redraw = true;
        }
    }

    fn drain_backup(&mut self) {
        if !self.backup_worker_alive {
            return;
        }
        loop {
            match self.shared.backup_rx.try_recv() {
                Ok(report) => self.needs_redraw |= self.app.apply_backup_report(report),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.backup_worker_alive = false;
                    self.app.backup_worker_stopped();
                    self.needs_redraw = true;
                    break;
                }
            }
        }
    }

    /// Starts the draft poller once tuicr turns out to be installed, then
    /// hands its drafts to every project.
    fn drain_tuicr(&mut self) {
        let shared = &mut self.shared;
        if let Ok(true) = shared.tuicr_check_rx.try_recv() {
            self.app.tools.tuicr = true;
            shared.tuicr_rx = Some(spawn_tuicr_draft_worker(
                shared.poll_suspended.clone(),
                shared.shutdown.clone(),
            ));
        }
        let Some(rx) = &shared.tuicr_rx else {
            return;
        };
        while let Ok(drafts) = rx.try_recv() {
            for project in &mut self.app.projects {
                if project.live.tuicr_drafts != drafts {
                    project.live.tuicr_drafts = drafts.clone();
                    self.needs_redraw = true;
                }
            }
        }
    }

    /// Starts the Linear poller once Linear turns out to be set up, then
    /// hands its issues and projects to every project.
    fn drain_linear(&mut self) {
        let shared = &mut self.shared;
        let app = &mut self.app;
        if let Ok(true) = shared.linear_check_rx.try_recv() {
            self.needs_redraw = true;
            app.tools.linear = true;
            if let Some(wake_rx) = shared.linear_wake_rx.take() {
                shared.linear_rx =
                    Some(spawn_linear_worker(shared.poll_suspended.clone(), wake_rx));
            }
        }
        let Some(rx) = &shared.linear_rx else {
            return;
        };
        while let Ok(result) = rx.try_recv() {
            self.needs_redraw = true;
            // A failed poll carries no issues. Overwriting with that empties
            // the picker and blanks every imported card's title on a blip,
            // so the last good list stands until a poll succeeds.
            for project in &mut app.projects {
                project.live.linear_error = result.error.clone();
            }
            if let Some(ref error) = result.error {
                if self.last_linear_error.as_deref() != Some(error.as_str()) {
                    app.set_warning(format!("Linear: {error}"));
                    self.last_linear_error = Some(error.clone());
                }
                continue;
            }
            self.last_linear_error = None;
            let being_edited: HashSet<String> = app
                .dialog()
                .and_then(|dialog| dialog.editing_issue_id.clone())
                .into_iter()
                .collect();
            for project in &mut app.projects {
                project.apply_linear_poll(&result, &being_edited);
            }
        }
    }

    /// The port worker only looks at ports held by the live agent sessions.
    fn share_sessions_with_port_worker(&mut self) {
        let mut port_sessions = self
            .shared
            .port_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        port_sessions.clear();
        for project in &self.app.projects {
            port_sessions.extend(project.live.active_sessions.iter().cloned());
        }
    }

    fn drain_background_prs(&mut self) {
        for project in &mut self.app.projects {
            if let Some(worker) = self.background_pr_workers.get(&project.id()) {
                self.needs_redraw |= drain_background_pr_worker(project, worker);
            }
        }
    }

    /// Agent statuses for the sidebar dots. Boards get fresher statuses from
    /// their own workers, applied under `keep_selection`, so this only fills
    /// in the rest.
    fn drain_activity(&mut self) {
        let Some(rx) = &self.shared.activity_rx else {
            return;
        };
        while let Ok(mut statuses) = rx.try_recv() {
            for project in &mut self.app.projects {
                let id = project.id();
                if self.board_workers.covers(&id) {
                    continue;
                }
                let Some(project_statuses) = statuses.remove(&id) else {
                    continue;
                };
                if project.live.agent_statuses != project_statuses {
                    project.live.agent_statuses = project_statuses;
                    self.needs_redraw = true;
                }
            }
        }
    }

    fn drain_reloads(&mut self) {
        while let Ok(result) = self.reload_rx.try_recv() {
            if !result.is_empty() {
                self.app
                    .apply_reload_result(result, &global_config::list_projects());
                self.needs_redraw = true;
            }
        }
    }

    /// Work that follows the clock instead of a worker: the spinner, the
    /// files other bork commands write, the prune hint and message expiry.
    fn tick(&mut self) {
        let app = &mut self.app;
        if app.is_busy_visible() || app.github_loading_visible() {
            app.spinner_tick = app.spinner_tick.wrapping_add(1);
            // The spinner advances one frame every 2 ticks; redraw only when
            // the visible frame actually changes.
            self.needs_redraw |= app.spinner_tick.is_multiple_of(2);
        }
        self.needs_redraw |= app.tick_busy_visibility();

        self.state_poll_counter += 1;
        if self.state_poll_counter >= STATE_POLL_TICKS {
            self.state_poll_counter = 0;
            self.queue_due_hooks();
            self.poll_watched_files();
            self.poll_project_files();
        }

        self.hint_at_prune();

        self.needs_redraw |= self.app.clear_expired_message();
    }

    /// Hands the `[hooks]` runs the focused board's changes call for to the
    /// hook thread.
    fn queue_due_hooks(&mut self) {
        for run in event_hooks::due_runs(&mut self.app, clock::unix_now()) {
            self.hook_runner.queue(run);
        }
    }

    /// A hint when a project has a lot of worktrees on disk and hasn't been
    /// told recently. The count reads the project folder, so it runs on its
    /// own thread and the hint shows once the count is back.
    fn hint_at_prune(&mut self) {
        while let Ok((project_id, count)) = self.prune_count_rx.try_recv() {
            let Some(project) = self.app.find_project(&project_id) else {
                continue;
            };
            if let Some(hint) = auto_prune_hint(project, count) {
                self.app.set_message(hint);
                self.needs_redraw = true;
            }
        }

        let due = auto_prune_checks_due(&mut self.app, Instant::now(), clock::unix_now());
        if due.is_empty() {
            return;
        }
        let tx = self.prune_count_tx.clone();
        thread::spawn(move || {
            for (project_id, project_root) in due {
                let count = prune::discover_worktree_names(&project_root).len();
                let _ = tx.send((project_id, count));
            }
        });
    }

    /// Picks up what `bork backup` and `bork update --check` wrote from
    /// another terminal, without waiting for the hourly or 6h worker.
    fn poll_watched_files(&mut self) {
        let app = &mut self.app;
        let watched = &mut self.watched;
        // The 48h backup warning depends on the clock, not on a worker
        // report (the worker may be blocked on the backup lock).
        self.needs_redraw |= app.refresh_backup_warning(clock::unix_now());

        let status_mtime = backup_status_mtime();
        if status_mtime != watched.backup_status_mtime {
            watched.backup_status_mtime = status_mtime;
            let record = backup::full_backup_record();
            if let Some(indicator) = backup::schedule::on_status_change(
                &app.backup,
                watched.full_backup_record.as_ref(),
                record.as_ref(),
            ) {
                self.needs_redraw |= app.apply_backup_report(backup::schedule::Report::new(
                    indicator,
                    None,
                    record.as_ref(),
                ));
            }
            watched.full_backup_record = record;
        }

        let mtime = update::cache_mtime_secs();
        if mtime != watched.update_cache_mtime {
            watched.update_cache_mtime = mtime;
            let available = update::cached_update_available();
            if app.update_available != available {
                app.update_available = available;
                self.needs_redraw = true;
            }
        }
    }

    /// Merges a board another bork command saved and reloads a changed
    /// project config.
    fn poll_project_files(&mut self) {
        for project in &mut self.app.projects {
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
                self.needs_redraw = true;
            }

            let current_config_mtime = config::config_mtime(&project.config.project_root);
            if current_config_mtime != project.last_config_mtime {
                project.reload_config();
                self.needs_redraw = true;
            }
        }
    }

    /// Stops the workers, waits for what must not be cut off and saves the
    /// boards. The error says everything the user has to hear after the
    /// board is gone.
    fn shut_down(&mut self) -> anyhow::Result<()> {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        let dropped_edits = handler::finish_pending_session_resets(
            &mut self.app,
            &self.action_rx,
            SESSION_RESET_QUIT_WAIT,
        );
        finish_backup_before_quit(&mut self.terminal, &mut self.app);
        self.hook_runner.stop();
        let saved = flush_before_exit(&mut self.app);
        external::rex::stop_watching_sessions();
        exit_report(self.fatal.take(), dropped_edits, saved)
    }
}

/// One error for everything that went wrong on the way out: the terminal
/// error that ended the loop, edits a session reset dropped and boards that
/// couldn't be saved.
fn exit_report(
    fatal: Option<anyhow::Error>,
    dropped_edits: Vec<String>,
    saved: anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut lines: Vec<String> = fatal.iter().map(|error| format!("{error:#}")).collect();
    lines.extend(dropped_edits);
    if let Err(unsaved) = saved {
        lines.push(format!("{unsaved:#}"));
    }
    if lines.is_empty() {
        return Ok(());
    }
    anyhow::bail!(lines.join("\n"))
}

const WRAPPER_EXIT_ERROR_FILE: &str = "wrapper-exit-error";

/// Where the board inside the tmux wrapper leaves the error it exits with.
/// Its pane closes with it, so the `bork` that attached prints it instead.
fn wrapper_exit_error_path() -> PathBuf {
    global_config::global_config_dir().join(WRAPPER_EXIT_ERROR_FILE)
}

fn record_wrapper_exit_error(path: &Path, error: &anyhow::Error) {
    let _ = fs::write(path, format!("{error:#}"));
}

/// The file stays until the next board starts, so every terminal that was
/// attached reports the error.
fn read_wrapper_exit_error(path: &Path) -> Option<String> {
    let error = fs::read_to_string(path).ok()?;
    (!error.trim().is_empty()).then_some(error)
}

/// The exit code for the `bork` that attached to the wrapper, once tmux
/// returns: the error the board left, else tmux's own result. `None` when
/// this process is the board.
fn wrapper_exit_code(
    exit_error_path: &Path,
    attached: Result<external::tmux::EnsureResult, error::AppError>,
) -> anyhow::Result<Option<i32>> {
    if matches!(attached, Ok(external::tmux::EnsureResult::AlreadyInside)) {
        return Ok(None);
    }
    if let Some(error) = read_wrapper_exit_error(exit_error_path) {
        anyhow::bail!(error);
    }
    match attached? {
        external::tmux::EnsureResult::Wrapped { exit_code } => Ok(Some(exit_code)),
        external::tmux::EnsureResult::AlreadyInside => Ok(None),
    }
}

/// Best-effort: ignored by terminals that don't support the kitty keyboard protocol.
fn push_kitty_flags<W: io::Write>(out: &mut W) {
    let _ = execute!(out, PushKeyboardEnhancementFlags(KITTY_KEYBOARD_FLAGS));
}

fn pop_kitty_flags<W: io::Write>(out: &mut W) {
    let _ = execute!(out, PopKeyboardEnhancementFlags);
}

/// The projects whose worktrees should be counted against their prune
/// threshold now, with the root to count in. Runs every tick, so it only
/// compares timestamps. `last_auto_prune_check` is stamped on each project
/// returned, which throttles both the count and the hint to once per gap.
fn auto_prune_checks_due(app: &mut App, now: Instant, now_secs: u64) -> Vec<(ProjectId, PathBuf)> {
    let mut due = Vec::new();
    for project in &mut app.projects {
        if project.config.prune_threshold == 0 {
            continue;
        }
        if let Some(prev) = project.last_auto_prune_check {
            if now.duration_since(prev) < PRUNE_PROMPT_MIN_GAP {
                continue;
            }
        }
        // Honour the per-project interval since the last completed prune.
        if let Some(last) = project.last_prune_at {
            if now_secs.saturating_sub(last) < project.config.auto_prune_check_interval {
                continue;
            }
        }
        project.last_auto_prune_check = Some(now);
        due.push((project.id(), project.config.project_root.clone()));
    }
    due
}

/// The status bar hint for a project with `count` worktrees on disk, if
/// that reaches its prune threshold.
fn auto_prune_hint(project: &Project, count: usize) -> Option<String> {
    let threshold = project.config.prune_threshold;
    if threshold == 0 || (count as u64) < threshold {
        return None;
    }
    Some(format!(
        "{} ({} worktrees): press W to prune",
        project.config.project_name, count
    ))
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
    app.clear_message();
    // The popup can stay open for a long time.
    flush_dirty_projects(app, Instant::now());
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
    repaint_from_scratch(terminal)?;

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

    let edited = external::run::status(
        StdCommand::new(&editor_cmd)
            .args(&editor_args)
            .arg(&temp_path),
    );

    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        SetTitle(format!("bork: {}", display_name))
    )?;
    push_kitty_flags(terminal.backend_mut());
    repaint_from_scratch(terminal)?;

    let result = match edited {
        Ok(()) => fs::read_to_string(&temp_path).ok(),
        Err(_) => None,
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

    fn parse_start(args: &[&str]) -> Result<Cli, clap::Error> {
        parse_cli(&[&["issue", "start", "Title"], args].concat())
    }

    fn start_creates_worktree(args: &[&str]) -> bool {
        let Some(Command::Issue {
            command:
                IssueCommand::Start {
                    worktree,
                    slug,
                    base,
                    ..
                },
        }) = parse_start(args).unwrap().command
        else {
            panic!("expected `issue start`");
        };
        wants_worktree(worktree, slug.as_deref(), base.as_deref())
    }

    #[test]
    fn issue_start_leaves_the_worktree_to_the_agent_unless_asked() {
        assert!(!start_creates_worktree(&[]));
        assert!(!start_creates_worktree(&["--prompt", "Look into it"]));
        assert!(start_creates_worktree(&["--worktree"]));
        assert!(start_creates_worktree(&["--slug", "fix-bug"]));
        assert!(start_creates_worktree(&["--base", "origin/release"]));
    }

    #[test]
    fn issue_start_still_takes_the_old_no_worktree_flag() {
        assert!(!start_creates_worktree(&["--no-worktree"]));
        for asks in [&["--worktree"][..], &["--slug", "x"], &["--base", "main"]] {
            let args = [&["--no-worktree"], asks].concat();
            assert!(parse_start(&args).is_err(), "{asks:?} was accepted");
        }
    }

    #[test]
    fn hooks_fire_takes_any_event_by_name() {
        let cli = parse_cli(&["hooks", "fire", "PR_Conflicting", "bork-1"]).unwrap();
        let Some(Command::Hooks {
            command: HooksCommand::Fire { event, .. },
        }) = cli.command
        else {
            panic!("expected `hooks fire`");
        };
        assert_eq!(event, event_hooks::HookEvent::PrConflicting);
        assert!(parse_cli(&["hooks", "fire", "pr_closed", "bork-1"]).is_err());
    }

    #[test]
    fn issue_flags_reject_unknown_values() {
        assert!(parse_cli(&["issue", "create", "T", "--column", "bogus"]).is_err());
        assert!(parse_cli(&["issue", "create", "T", "--mode", "fast"]).is_err());
        assert!(parse_cli(&["issue", "create", "T", "--kind", "robot"]).is_err());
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

    /// A board's workers with no pollers behind them: the test sends the PR
    /// and git polls itself.
    fn workers_fed_by_test(
        project: &Project,
    ) -> (
        ProjectWorkers,
        mpsc::Sender<github_poll::Snapshot>,
        mpsc::Sender<GitPollResult>,
    ) {
        let (_, session_rx) = mpsc::channel();
        let (session_wake_tx, _) = mpsc::channel();
        let (git_tx, git_rx) = mpsc::channel();
        let (git_wake_tx, _) = mpsc::channel();
        let (pr_tx, pr_rx) = mpsc::channel();
        let (pr_wake_tx, _) = mpsc::channel();
        let workers = ProjectWorkers {
            session_rx,
            session_wake_tx,
            git_rx,
            git_wake_tx,
            git_classes: Arc::new(Mutex::new(project.worktree_poll_classes())),
            pr_rx,
            pr_wake_tx,
            linked_prs: Arc::new(Mutex::new(github_poll::Targets::for_project(project))),
        };
        (workers, pr_tx, git_tx)
    }

    #[test]
    fn pr_imports_wait_for_the_first_git_poll_to_find_their_card() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("bork-1-login")).unwrap();
        let mut project = test_support::test_project(vec![types::Issue {
            worktree: Some("bork-1-login".into()),
            ..test_support::test_issue("bork-1", Column::InProgress)
        }]);
        project.config.project_root = dir.path().to_path_buf();
        project.config.auto_import_authored_prs = true;
        let (workers, pr_tx, git_tx) = workers_fed_by_test(&project);
        let mut drain =
            || drain_project_workers(&mut project, &workers, 1_000, false, &HashSet::new());

        pr_tx
            .send(github_poll::Snapshot {
                authored_ready: true,
                user_prs: vec![
                    test_support::test_pr(7, "login"),
                    test_support::test_pr(8, "elsewhere"),
                ],
                ..Default::default()
            })
            .unwrap();
        drain();
        git_tx
            .send(GitPollResult {
                statuses: HashMap::new(),
                branches: HashMap::from([("bork-1-login".into(), "login".into())]),
                base: None,
            })
            .unwrap();
        drain();

        let imported: Vec<u32> = project
            .issues
            .iter()
            .flat_map(|issue| issue.github_pr_links.iter().map(|link| link.number))
            .collect();
        assert_eq!(imported, [8], "PR 7 belongs to the card on its branch");
    }

    /// A board whose only card was imported from PR 7 while the PR was
    /// titled "Old PR title".
    fn board_with_card_imported_from_pr_7() -> Project {
        let mut project = test_support::test_project(vec![types::Issue {
            github_pr_links: vec![types::LinkedGithubPr {
                number: 7,
                imported: true,
                import_source: Some(types::PrImportSource::Authored),
            }],
            ..test_support::test_issue_titled("bork-1", "Old PR title", Column::CodeReview)
        }]);
        let mut known = test_support::test_pr(7, "feature/login");
        known.title = "Old PR title".into();
        project.live.pr_statuses_by_number.insert(7, known);
        project
    }

    fn poll_finding_pr_7_renamed() -> github_poll::Snapshot {
        let mut renamed = test_support::test_pr(7, "feature/login");
        renamed.title = "New PR title".into();
        github_poll::Snapshot {
            prs_by_number: HashMap::from([(7, renamed)]),
            ..Default::default()
        }
    }

    #[test]
    fn a_pr_poll_retitles_the_card_imported_from_a_renamed_pr() {
        let mut project = board_with_card_imported_from_pr_7();
        let (workers, pr_tx, _git_tx) = workers_fed_by_test(&project);
        pr_tx.send(poll_finding_pr_7_renamed()).unwrap();

        let outcome = drain_project_workers(&mut project, &workers, 1_000, false, &HashSet::new());

        assert_eq!(project.issues[0].title, "New PR title");
        assert!(project.is_dirty(), "the new title must be saved");
        assert!(outcome.needs_redraw);
    }

    #[test]
    fn a_hidden_project_retitles_its_imported_card_too() {
        let mut project = board_with_card_imported_from_pr_7();
        let (pr_tx, pr_rx) = mpsc::channel();
        let (pr_wake_tx, _pr_wake_rx) = mpsc::channel();
        let (_branch_tx, branch_rx) = mpsc::channel();
        let (branch_stop_tx, _branch_stop_rx) = mpsc::channel();
        let worker = BackgroundPrWorker {
            pr_rx,
            pr_wake_tx,
            targets: Arc::new(Mutex::new(github_poll::Targets::for_project(&project))),
            branch_rx,
            _branch_stop_tx: branch_stop_tx,
        };
        pr_tx.send(poll_finding_pr_7_renamed()).unwrap();

        assert!(drain_background_pr_worker(&mut project, &worker));

        assert_eq!(project.issues[0].title, "New PR title");
        assert!(project.is_dirty(), "the new title must be saved");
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
        pr_tx.send(github_poll::Snapshot::default()).unwrap();

        assert!(drain_background_pr_worker(&mut project, &worker));
        assert_eq!(project.live.background_branches, Some(branches));
        assert_eq!(
            project.live.worktree_branches,
            HashMap::from([("bork-1-clone".to_string(), "bork-1/clone".to_string())])
        );
        assert!(project.live.pr_poll_done);
    }

    #[test]
    fn the_focused_project_and_every_swimlane_are_shown_boards() {
        let mut app = App::new(test_support::test_config(), config::AppState::default());
        for name in ["api", "web"] {
            app.add_background_project(
                test_support::test_config_named(name),
                config::AppState::default(),
            );
        }
        let [bork, api, web] = [0, 1, 2].map(|index| app.projects[index].id());
        assert_eq!(shown_boards(&app), HashSet::from([bork.clone()]));

        app.enable_sidebar();
        app.sidebar.as_mut().unwrap().swimlanes = vec![bork.clone(), api.clone()];
        assert_eq!(shown_boards(&app), HashSet::from([bork, api.clone()]));

        // Focusing a hidden project keeps the lanes and adds its board.
        app.focused_project = web.clone();
        assert!(shown_boards(&app).contains(&web));
        assert!(shown_boards(&app).contains(&api));
    }

    #[test]
    fn a_project_is_due_for_a_worktree_count_once_per_gap() {
        let mut app = App::new(test_support::test_config(), config::AppState::default());
        let id = app.focused_project.clone();
        let root = app.project().config.project_root.clone();
        let start = Instant::now();

        assert_eq!(
            auto_prune_checks_due(&mut app, start, 1_000),
            [(id.clone(), root.clone())]
        );
        let soon = start + PRUNE_PROMPT_MIN_GAP - Duration::from_secs(1);
        assert_eq!(auto_prune_checks_due(&mut app, soon, 1_000), []);
        assert_eq!(
            auto_prune_checks_due(&mut app, start + PRUNE_PROMPT_MIN_GAP, 1_000),
            [(id, root)]
        );
    }

    #[test]
    fn no_worktree_count_right_after_a_prune_or_with_the_hint_turned_off() {
        let mut app = App::new(test_support::test_config(), config::AppState::default());
        let interval = app.project().config.auto_prune_check_interval;
        app.project_mut().last_prune_at = Some(1_000);
        let now = Instant::now();

        assert_eq!(
            auto_prune_checks_due(&mut app, now, 1_000 + interval - 1),
            []
        );
        assert_eq!(
            auto_prune_checks_due(&mut app, now, 1_000 + interval).len(),
            1
        );

        app.project_mut().last_auto_prune_check = None;
        app.project_mut().config.prune_threshold = 0;
        assert_eq!(auto_prune_checks_due(&mut app, now, 1_000 + interval), []);
    }

    #[test]
    fn the_prune_hint_shows_from_the_threshold_up() {
        let mut project = test_support::test_project(vec![]);
        project.config.prune_threshold = 5;

        assert_eq!(auto_prune_hint(&project, 4), None);
        assert_eq!(
            auto_prune_hint(&project, 5).as_deref(),
            Some("bork (5 worktrees): press W to prune")
        );
    }

    #[test]
    fn done_ttl_kill_is_a_busy_action_until_its_result_arrives() {
        let mut app = App::new(test_support::test_config(), config::AppState::default());
        let project_id = app.focused_project.clone();
        let (action_tx, action_rx) = mpsc::channel();
        let outcome = DrainOutcome {
            needs_redraw: false,
            message: None,
            cleanup: app::SessionCleanupPlan {
                kill_sessions: vec!["bork-bork-1".to_string()],
                ..Default::default()
            },
        };

        apply_drain_outcome(&mut app, &project_id, outcome, &action_tx);

        assert_eq!(app.busy_count, 1);
        let result = action_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(result.launch.is_none());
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
        assert!(app.project().is_dirty());
        assert_eq!(app.message(), None);

        finish_tx.send(()).unwrap();
        cli.join().unwrap();
        flush_when_free(&mut app);

        assert!(!app.project().is_dirty());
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

        let warning = app.save_warning().unwrap();
        assert!(
            warning.starts_with("Couldn't save the bork board: "),
            "{warning}"
        );
        assert!(warning.ends_with(", retrying"), "{warning}");
        assert!(app.project().is_dirty());

        make_writable(&app);
        assert!(!flush_dirty_projects(
            &mut app,
            start + Duration::from_millis(50)
        ));
        assert!(app.project().is_dirty());

        assert!(flush_dirty_projects(&mut app, start + SAVE_RETRY_INTERVAL));
        assert_eq!(
            app.message().unwrap(),
            ("Board saved", app::MessageKind::Info)
        );
        assert!(!app.project().is_dirty());
        assert_eq!(
            saved_issue_ids(&app.project().config.project_root),
            ["bork-1"]
        );
    }

    fn status_row(app: &App) -> String {
        ui::test_screen(200, 30, |frame| ui::render(frame, app))
            .pop()
            .unwrap()
    }

    #[test]
    fn a_failed_save_stays_in_the_status_bar_until_the_board_is_saved() {
        const WARNING: &str = "Couldn't save the bork board: ";
        let dir = tempfile::TempDir::new().unwrap();
        let mut app = app_with_unwritable_board(dir.path());
        let start = Instant::now();
        assert!(flush_dirty_projects(&mut app, start));
        assert!(status_row(&app).contains(WARNING));

        // Opening a session popup clears the message.
        app.clear_message();
        assert!(status_row(&app).contains(WARNING));

        app.tools.linear = true;
        app.project_mut().live.linear_issues = vec![test_support::test_linear_issue(
            "uuid-1",
            "TEST-1",
            "First issue",
        )];
        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        assert!(app.import_picker().is_some());
        assert!(status_row(&app).contains(WARNING));
        app.close_overlay();
        assert!(status_row(&app).contains(WARNING));

        // Neither a newer message nor a save that isn't due yet hides it.
        app.set_message("Moved bork-1 to Done");
        assert!(!flush_dirty_projects(
            &mut app,
            start + Duration::from_millis(50)
        ));
        assert!(status_row(&app).contains(WARNING));

        make_writable(&app);
        assert!(flush_dirty_projects(&mut app, start + SAVE_RETRY_INTERVAL));
        assert_eq!(app.save_warning(), None);
        let row = status_row(&app);
        assert!(row.contains("Board saved"), "{row}");
    }

    #[test]
    fn a_board_changed_while_its_save_is_failing_keeps_the_warning() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut app = app_with_unwritable_board(dir.path());
        assert!(flush_dirty_projects(&mut app, Instant::now()));

        app.project_mut().mark_dirty();

        assert!(app.save_warning().is_some());
    }

    #[test]
    fn the_exit_report_lists_everything_that_went_wrong() {
        assert!(exit_report(None, Vec::new(), Ok(())).is_ok());

        let report = exit_report(
            Some(anyhow::anyhow!("terminal gone")),
            vec!["The edit of bork-1 was dropped. Failed to reset session: boom".into()],
            Err(anyhow::anyhow!("Couldn't save the bork board: read-only")),
        );

        assert_eq!(
            report.unwrap_err().to_string(),
            "terminal gone\n\
             The edit of bork-1 was dropped. Failed to reset session: boom\n\
             Couldn't save the bork board: read-only"
        );
    }

    #[test]
    fn the_wrapper_fails_with_the_error_its_board_left() {
        use external::tmux::EnsureResult;
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(WRAPPER_EXIT_ERROR_FILE);
        record_wrapper_exit_error(&path, &anyhow::anyhow!("Couldn't save the bork board"));

        let result = wrapper_exit_code(&path, Ok(EnsureResult::Wrapped { exit_code: 0 }));

        let error = result.unwrap_err().to_string();
        assert_eq!(error, "Couldn't save the bork board");
        // A second terminal attached to the same board reports it too.
        let result = wrapper_exit_code(&path, Ok(EnsureResult::Wrapped { exit_code: 0 }));
        assert_eq!(
            result.unwrap_err().to_string(),
            "Couldn't save the bork board"
        );

        // The next board removes the file when it starts.
        fs::remove_file(&path).unwrap();
        let result = wrapper_exit_code(&path, Ok(EnsureResult::Wrapped { exit_code: 0 }));
        assert_eq!(result.unwrap(), Some(0));
    }

    #[test]
    fn the_wrapper_prefers_the_boards_error_over_a_failed_attach() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(WRAPPER_EXIT_ERROR_FILE);
        record_wrapper_exit_error(&path, &anyhow::anyhow!("another bork is running"));

        let attach_failed = Err(error::AppError::Tmux("session is gone".into()));
        let result = wrapper_exit_code(&path, attach_failed);

        assert_eq!(result.unwrap_err().to_string(), "another bork is running");
    }

    #[test]
    fn a_board_outside_the_wrapper_never_reads_the_wrappers_error() {
        use external::tmux::EnsureResult;
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(WRAPPER_EXIT_ERROR_FILE);
        record_wrapper_exit_error(&path, &anyhow::anyhow!("from another board"));

        let result = wrapper_exit_code(&path, Ok(EnsureResult::AlreadyInside));

        assert_eq!(result.unwrap(), None);
        assert!(path.exists());
    }

    #[test]
    fn a_card_created_in_the_tui_survives_the_cli_taking_its_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".bork")).unwrap();
        std::fs::write(root.join(".bork/config.toml"), "project_name = \"bork\"\n").unwrap();
        config::save_state(&state_with(&["bork-1"]), &root).unwrap();
        let mut app = App::new(config_rooted_at(&root), state_with(&["bork-1"]));

        // The CLI creates a card after the TUI last read the board.
        let from_cli = ops::create_issue(
            &root,
            ops::CreateOptions {
                title: "From the CLI".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(from_cli.id, "bork-2");

        // The TUI creates one before it reloads, so it picks the same id.
        let id = app.project().next_issue_id();
        assert_eq!(id, "bork-2");
        app.project_mut().add_issue(test_support::test_issue_titled(
            &id,
            "From the TUI",
            Column::Todo,
        ));
        let status_changed = flush_when_free(&mut app);

        let mut saved: Vec<(String, String)> = config::load_state(&root)
            .issues
            .into_iter()
            .map(|issue| (issue.id, issue.title))
            .collect();
        saved.sort();
        assert_eq!(
            saved,
            [
                ("bork-1".to_string(), "Test issue bork-1".to_string()),
                ("bork-2".to_string(), "From the CLI".to_string()),
                ("bork-3".to_string(), "From the TUI".to_string()),
            ]
        );
        assert!(status_changed);
        assert_eq!(
            app.message().unwrap(),
            (
                "bork-2 was taken by another command, so the new issue is bork-3",
                app::MessageKind::Warning
            )
        );
    }

    fn press_once(app: &mut App, action: input::action::Action) {
        let (action_tx, _action_rx) = mpsc::channel();
        let (pr_wake_tx, _pr_rx) = mpsc::channel();
        let (linear_wake_tx, _linear_rx) = mpsc::channel();
        let (backup_wake_tx, _backup_rx) = mpsc::channel();
        let (git_wake_tx, _git_rx) = mpsc::channel();
        let (reload_tx, _reload_rx) = mpsc::channel();
        let ch = handler::ActionChannels {
            action_tx: &action_tx,
            pr_wake_tx: &pr_wake_tx,
            linear_wake_tx: &linear_wake_tx,
            backup_wake_tx: &backup_wake_tx,
            git_wake_tx: &git_wake_tx,
            reload_tx: &reload_tx,
        };
        let ctx = app.action_context();
        run_action(app, action, &ctx, &ch);
    }

    // A child another test just spawned can hold a copy of the released
    // state lock until it execs, so a save right after a command's write
    // may find the lock taken for a moment.
    const LOCK_RETRIES: usize = 400;

    fn press(app: &mut App, action: input::action::Action) {
        for _ in 0..LOCK_RETRIES {
            press_once(app, action.clone());
            if !app.message().is_some_and(|message| message.0 == BOARD_BUSY) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn flush_when_free(app: &mut App) -> bool {
        let mut status_changed = false;
        for _ in 0..LOCK_RETRIES {
            status_changed |= flush_dirty_projects(app, Instant::now());
            if !app.project().is_dirty() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        status_changed
    }

    fn cards(project_root: &Path) -> Vec<(String, String, Column)> {
        let mut cards: Vec<_> = config::load_state(project_root)
            .issues
            .into_iter()
            .map(|issue| (issue.id, issue.title, issue.column))
            .collect();
        cards.sort_by(|a, b| a.0.cmp(&b.0));
        cards
    }

    /// A board on disk with bork-1 and the TUI on it, with a card the TUI
    /// just created as bork-2 and a card the CLI then created as bork-2 in
    /// In Progress.
    fn app_with_a_new_card_whose_id_the_cli_took(root: &Path) -> App {
        use input::action::Action;
        std::fs::create_dir_all(root.join(".bork")).unwrap();
        std::fs::write(root.join(".bork/config.toml"), "project_name = \"bork\"\n").unwrap();
        config::save_state(&state_with(&["bork-1"]), root).unwrap();
        let mut app = App::new(config_rooted_at(root), state_with(&["bork-1"]));

        press(&mut app, Action::CreateIssue);
        press(&mut app, Action::DialogChar('x'));
        press(&mut app, Action::DialogSubmit);
        assert_eq!(app.message().unwrap().0, "Created bork-2");

        let from_cli = ops::create_issue(
            root,
            ops::CreateOptions {
                title: "From the CLI".to_string(),
                column: Some(Column::InProgress),
                kind: Some(IssueKind::NonAgentic),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(from_cli.id, "bork-2");
        app
    }

    #[test]
    fn keys_queued_behind_a_create_act_on_the_new_card_not_the_one_that_took_its_id() {
        use input::action::Action;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let mut app = app_with_a_new_card_whose_id_the_cli_took(root);

        // Still in the same pass of the event loop, so nothing was saved.
        press(&mut app, Action::MoveIssueRight);
        press(&mut app, Action::Undo);
        flush_when_free(&mut app);

        assert_eq!(
            cards(root),
            [
                ("bork-1".into(), "Test issue bork-1".into(), Column::Todo),
                ("bork-2".into(), "From the CLI".into(), Column::InProgress),
                ("bork-3".into(), "x".into(), Column::Todo),
            ]
        );
    }

    #[test]
    fn a_key_queued_behind_a_create_stays_on_the_new_card_when_one_lands_above_it() {
        use input::action::Action;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let mut on_disk = state_with(&["bork-1", "bork-2"]);
        on_disk.issues[1].column = Column::InProgress;
        config::save_state(&on_disk, root).unwrap();
        let mut app = App::new(config_rooted_at(root), on_disk);
        press(&mut app, Action::CreateIssue);
        press(&mut app, Action::DialogChar('x'));
        press(&mut app, Action::DialogSubmit);

        // Lands in To Do above the new card, where the cursor is.
        ops::move_issue(root, "bork-2", Column::Todo).unwrap();
        press(&mut app, Action::MoveIssueRight);
        flush_when_free(&mut app);

        assert_eq!(
            cards(root),
            [
                ("bork-1".into(), "Test issue bork-1".into(), Column::Todo),
                ("bork-2".into(), "Test issue bork-2".into(), Column::Todo),
                ("bork-3".into(), "x".into(), Column::InProgress),
            ]
        );
    }

    #[test]
    fn a_key_still_works_and_the_failure_shows_when_a_new_card_cant_be_saved() {
        use input::action::Action;
        let dir = tempfile::TempDir::new().unwrap();
        let mut app = app_with_unwritable_board(dir.path());

        press(&mut app, Action::MoveIssueRight);

        assert_eq!(app.project().issues[0].column, Column::InProgress);
        assert!(status_row(&app).contains("Couldn't save the bork board: "));
    }

    #[test]
    fn a_key_waits_while_another_command_is_writing_the_board_a_new_card_is_on() {
        use input::action::Action;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".bork")).unwrap();
        config::save_state(&state_with(&["bork-1"]), &root).unwrap();
        let mut app = App::new(config_rooted_at(&root), state_with(&["bork-1"]));
        press(&mut app, Action::CreateIssue);
        press(&mut app, Action::DialogChar('x'));
        press(&mut app, Action::DialogSubmit);

        config::with_state_lock(&root, || {
            press_once(&mut app, Action::MoveIssueRight);
            Ok(())
        })
        .unwrap();
        assert_eq!(app.project().issues[1].column, Column::Todo);
        assert_eq!(app.message().unwrap().0, BOARD_BUSY);

        press(&mut app, Action::MoveIssueRight);
        assert_eq!(app.project().issues[1].column, Column::InProgress);
        assert_eq!(saved_issue_ids(&root), ["bork-1", "bork-2"]);
    }

    #[test]
    fn clean_flush_says_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut app = App::new(config_rooted_at(dir.path()), config::AppState::default());
        app.project_mut()
            .add_issue(test_support::test_issue("bork-1", Column::Todo));

        assert!(!flush_dirty_projects(&mut app, Instant::now()));

        assert_eq!(app.message(), None);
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
    fn a_ui_panic_is_logged_and_left_for_the_wrapper_to_print() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir(dir.path().join(".bork")).unwrap();
        let wrapper_error = dir.path().join("wrapper-exit-error");

        record_ui_panic(
            dir.path(),
            Some(&wrapper_error),
            "panicked at src/ui/card.rs:1:1",
        );

        let log = fs::read_to_string(config::error_log_path(dir.path())).unwrap();
        assert!(
            log.contains("bork crashed: panicked at src/ui/card.rs:1:1"),
            "{log}"
        );
        let attached = Ok(external::tmux::EnsureResult::Wrapped { exit_code: 0 });
        let result = wrapper_exit_code(&wrapper_error, attached);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("bork crashed: panicked at src/ui/card.rs:1:1"),
            "{error}"
        );
    }

    #[test]
    fn the_error_a_board_exits_with_is_logged() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir(dir.path().join(".bork")).unwrap();

        record_board_exit_error(
            dir.path(),
            &anyhow::anyhow!("The cursor position could not be read\nCouldn't save the board"),
        );

        let log = fs::read_to_string(config::error_log_path(dir.path())).unwrap();
        assert!(
            log.contains(
                "bork exited: The cursor position could not be read Couldn't save the board\n"
            ),
            "{log}"
        );
    }

    use ratatui::{
        backend::{ClearType, TestBackend, WindowSize},
        buffer::Cell,
        layout::{Position, Size},
    };

    struct NoCursorReply(TestBackend);

    fn infallible<T>(result: Result<T, std::convert::Infallible>) -> io::Result<T> {
        result.map_err(|never| match never {})
    }

    impl Backend for NoCursorReply {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            infallible(self.0.draw(content))
        }

        fn hide_cursor(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn show_cursor(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn get_cursor_position(&mut self) -> io::Result<Position> {
            Err(io::Error::other(
                "The cursor position could not be read within a normal duration",
            ))
        }

        fn set_cursor_position<P: Into<Position>>(&mut self, _position: P) -> io::Result<()> {
            Ok(())
        }

        fn clear(&mut self) -> io::Result<()> {
            infallible(self.0.clear())
        }

        fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
            infallible(self.0.clear_region(clear_type))
        }

        fn size(&self) -> io::Result<Size> {
            infallible(self.0.size())
        }

        fn window_size(&mut self) -> io::Result<WindowSize> {
            infallible(self.0.window_size())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn repainting_works_on_a_terminal_that_never_reports_its_cursor() {
        let mut terminal = Terminal::new(NoCursorReply(TestBackend::new(12, 1))).unwrap();
        let draw_board = |terminal: &mut Terminal<NoCursorReply>| {
            terminal
                .draw(|frame| frame.render_widget("board", frame.area()))
                .unwrap();
        };
        draw_board(&mut terminal);
        let popup_draws_over_the_board = |terminal: &mut Terminal<NoCursorReply>| {
            terminal.backend_mut().0.clear().unwrap();
        };
        popup_draws_over_the_board(&mut terminal);

        repaint_from_scratch(&mut terminal).unwrap();
        draw_board(&mut terminal);

        terminal.backend().0.assert_buffer_lines(["board       "]);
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
            move |message| {
                assert!(message.contains("ui went down in test"), "{message}");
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
            app.message().unwrap(),
            (
                "A background task crashed, see .bork/errors.log",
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
