//! User hooks: shell commands from the `[hooks]` config section, run when a
//! card on the focused board changes. Every 2s the TUI compares each card
//! with its last snapshot (like mission notes do) and queues one run per
//! change that has a command. A card seen for the first time only records
//! its snapshot, so starting the TUI or focusing a project runs nothing, and
//! changes made while bork was closed or the project was out of focus are
//! not replayed.
//!
//! Runs go to one background thread that runs them one after another, so a
//! burst of changes never starts many shells at once.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::app::{App, Project};
use crate::attention::Attention;
use crate::config::AppConfig;
use crate::types::{
    AgentStatus, Column, Issue, MergeBlocker, MergeQueueState, PrImportSource, PrState, PrStatus,
};

/// A hook still running after this long is killed with its process group.
const HOOK_TIMEOUT: Duration = Duration::from_secs(60);

/// What a hook is run for. The config key is `hooks.<name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum HookEvent {
    /// The card got its first PR.
    PrOpened,
    /// The card's PR is open and ready for review: opened as one, or a
    /// draft marked ready.
    PrReady,
    /// The card's PR merged.
    PrMerged,
    /// Checks on the user's own open PR started failing.
    ChecksFailed,
    /// A reviewer requested changes on the user's own open PR.
    ChangesRequested,
    /// The user's own open PR started conflicting with its base branch.
    PrConflicting,
    /// The card has a new reason to need the user (see `Attention`). Each
    /// reason runs once until the card changes column.
    NeedsYou,
    /// The card changed column, by any means.
    CardMoved,
    /// The card's agent went idle after a run.
    AgentFinished,
    /// A review card landed in Code Review: imported for a new review
    /// request, or brought back when you are asked again.
    ReviewRequested,
}

impl HookEvent {
    const ALL: [HookEvent; 10] = [
        HookEvent::PrOpened,
        HookEvent::PrReady,
        HookEvent::PrMerged,
        HookEvent::ChecksFailed,
        HookEvent::ChangesRequested,
        HookEvent::PrConflicting,
        HookEvent::NeedsYou,
        HookEvent::CardMoved,
        HookEvent::AgentFinished,
        HookEvent::ReviewRequested,
    ];

    pub fn name(self) -> &'static str {
        match self {
            HookEvent::PrOpened => "pr_opened",
            HookEvent::PrReady => "pr_ready",
            HookEvent::PrMerged => "pr_merged",
            HookEvent::ChecksFailed => "checks_failed",
            HookEvent::ChangesRequested => "changes_requested",
            HookEvent::PrConflicting => "pr_conflicting",
            HookEvent::NeedsYou => "needs_you",
            HookEvent::CardMoved => "card_moved",
            HookEvent::AgentFinished => "agent_finished",
            HookEvent::ReviewRequested => "review_requested",
        }
    }

    pub fn parse(name: &str) -> Option<HookEvent> {
        HookEvent::ALL
            .into_iter()
            .find(|event| event.name() == name)
    }
}

#[derive(Debug, Default)]
pub struct HookSnapshots {
    cards: HashMap<String, CardSnapshot>,
    /// Whether the board has been seen once, so a card appearing now is new
    /// rather than one that was there when bork started.
    primed: bool,
    /// The unknown `hooks.*` keys last written to the error log, so each
    /// config only logs them once.
    logged_unknown_keys: Vec<String>,
}

impl HookSnapshots {
    fn reset(&mut self) {
        self.cards.clear();
        self.primed = false;
    }
}

#[derive(Debug)]
struct CardSnapshot {
    column: Column,
    /// The card exists because someone asked for your review.
    review_card: bool,
    pr_number: Option<u32>,
    merged: bool,
    /// Open and not a draft.
    ready: bool,
    checks_failing: bool,
    changes_requested: bool,
    /// `None` while GitHub hasn't worked out the merge state, as right after
    /// a push; the snapshot then keeps its last known value.
    conflicting: Option<bool>,
    /// Needs-you reasons already run since the card last stopped needing
    /// you or changed column, so one flapping between two reasons runs once.
    reported: Vec<Attention>,
    /// Start of the agent's current run, in unix seconds.
    busy_since: Option<u64>,
}

/// One hook to run: the command, where, and the `BORK_*` variables it gets.
#[derive(Debug)]
pub struct HookRun {
    pub event: HookEvent,
    pub issue_id: String,
    pub command: String,
    pub cwd: PathBuf,
    pub env: Vec<(&'static str, String)>,
    pub project_root: PathBuf,
}

/// A change found on one card, before it is matched to a command.
struct Change {
    event: HookEvent,
    extra: Option<(&'static str, String)>,
}

impl Change {
    fn plain(event: HookEvent) -> Change {
        Change { event, extra: None }
    }
}

impl Project {
    /// Compare every card with its last snapshot and return a run per change
    /// that has a configured hook. Nothing is tracked while no hook is set.
    pub fn collect_hook_runs(&mut self, now: u64) -> Vec<HookRun> {
        self.log_unknown_hook_keys();
        if !self
            .config
            .hooks
            .values()
            .any(|command| !command.is_empty())
        {
            self.hook_snapshots.reset();
            return Vec::new();
        }
        // The first snapshot is what every later poll is compared with, so
        // it waits for fresh PRs and branches: the cached PRs from the last
        // session would make every change since then look new.
        if !self.live.pr_poll_fresh || !self.live.git_poll_done {
            return Vec::new();
        }

        let mut seen = HashSet::new();
        let mut runs = Vec::new();
        for issue in &self.issues {
            seen.insert(issue.id.clone());
            let pr = self.pr_for(issue);
            let pr_attention = self.pr_attention(issue);
            let attention = self.attention_for(issue).filter(|a| a.needs_you());
            let status = self.resolved_agent_status(issue);
            let current = CardSnapshot {
                column: issue.column,
                review_card: issue.primary_pr_import_source()
                    == Some(PrImportSource::ReviewRequested),
                pr_number: pr.map(|pr| pr.number),
                merged: pr.is_some_and(|pr| pr.state == PrState::Merged),
                ready: pr.is_some_and(|pr| pr.state == PrState::Open && !pr.is_draft),
                checks_failing: matches!(
                    pr_attention,
                    Some(Attention::ChecksFailing | Attention::ChecksAndChanges)
                ),
                changes_requested: matches!(
                    pr_attention,
                    Some(Attention::ChangesRequested | Attention::ChecksAndChanges)
                ),
                conflicting: self.pr_conflicting(issue),
                reported: attention.into_iter().collect(),
                busy_since: (status == AgentStatus::Busy).then_some(now),
            };
            let changes = match self.hook_snapshots.cards.get_mut(&issue.id) {
                Some(snapshot) => card_changes(snapshot, current, attention, status, now),
                None => {
                    let new_review = self.hook_snapshots.primed
                        && current.review_card
                        && current.column == Column::CodeReview;
                    self.hook_snapshots.cards.insert(issue.id.clone(), current);
                    if new_review {
                        vec![Change::plain(HookEvent::ReviewRequested)]
                    } else {
                        Vec::new()
                    }
                }
            };
            for change in changes {
                let Some(command) = self.config.hooks.get(&change.event) else {
                    continue;
                };
                if command.is_empty() {
                    continue;
                }
                let (pr, branch) = (self.pr_for(issue), self.branch_for(issue));
                runs.push(hook_run(&self.config, issue, pr, branch, change, command));
            }
        }
        self.hook_snapshots.cards.retain(|id, _| seen.contains(id));
        self.hook_snapshots.primed = true;
        runs
    }
}

impl Project {
    /// Note `hooks.*` keys that name no event in `.bork/errors.log`, since a
    /// typo would otherwise leave a hook silently never running.
    fn log_unknown_hook_keys(&mut self) {
        let unknown = &self.config.unknown_hook_keys;
        if *unknown == self.hook_snapshots.logged_unknown_keys {
            return;
        }
        let events: Vec<&str> = HookEvent::ALL.iter().map(|event| event.name()).collect();
        let lines: Vec<String> = unknown
            .iter()
            .map(|key| {
                format!(
                    "config: {key} names no hook event and is ignored (events: {})",
                    events.join(", ")
                )
            })
            .collect();
        crate::config::append_error_log(&self.config.project_root, &lines);
        self.hook_snapshots.logged_unknown_keys = unknown.clone();
    }

    /// Whether the user's own open PR conflicts with its base. Read from the
    /// merge state directly, since `pr_attention` ranks failing checks and
    /// requested changes above a conflict, and GitHub doesn't run checks on a
    /// conflicting PR. Drafts count: an agent can rebase those too.
    fn pr_conflicting(&self, issue: &Issue) -> Option<bool> {
        let pr = self.pr_for(issue)?;
        let mine = self.live.user_prs.iter().any(|own| own.number == pr.number);
        if pr.state != PrState::Open || !mine || pr.merge_queue.is_some() {
            return Some(false);
        }
        match pr.merge_blocker {
            Some(MergeBlocker::Conflicts) => Some(true),
            Some(MergeBlocker::Computing) => None,
            _ => Some(false),
        }
    }
}

/// The run of `command` for a change on `issue`, whose PR and branch the
/// caller looked up (the TUI from its polls, `bork hooks fire` from GitHub).
fn hook_run(
    config: &AppConfig,
    issue: &Issue,
    pr: Option<&PrStatus>,
    branch: Option<&str>,
    change: Change,
    command: &str,
) -> HookRun {
    let root = &config.project_root;
    let worktree = issue
        .worktree
        .as_ref()
        .map(|wt| root.join(wt))
        .filter(|path| path.is_dir());
    let mut env = vec![
        ("BORK_EVENT", change.event.name().to_string()),
        ("BORK_ISSUE_ID", issue.id.clone()),
        ("BORK_ISSUE_TITLE", issue.title.clone()),
        ("BORK_PROJECT", config.project_name.clone()),
        ("BORK_PROJECT_ROOT", root.to_string_lossy().into_owned()),
        (
            "BORK_AGENT_SESSION",
            issue.session_name(&config.project_name),
        ),
        ("BORK_COLUMN", issue.column.to_string()),
    ];
    let optional = [
        (
            "BORK_WORKTREE",
            worktree
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
        ),
        ("BORK_BRANCH", branch.map(str::to_string)),
        ("BORK_PR_NUMBER", pr.map(|pr| pr.number.to_string())),
        ("BORK_PR_URL", pr.map(|pr| pr.url.clone())),
    ];
    env.extend(
        optional
            .into_iter()
            .filter_map(|(key, value)| Some((key, value?))),
    );
    env.extend(change.extra);
    HookRun {
        event: change.event,
        issue_id: issue.id.clone(),
        command: command.to_string(),
        cwd: worktree.unwrap_or_else(|| root.clone()),
        env,
        project_root: root.clone(),
    }
}

/// What changed on one card since `snapshot`, which is updated to match.
/// Order matters: a column change clears the needs-you reasons already run,
/// so a reason arriving with the move still runs.
fn card_changes(
    snapshot: &mut CardSnapshot,
    current: CardSnapshot,
    attention: Option<Attention>,
    status: AgentStatus,
    now: u64,
) -> Vec<Change> {
    let mut changes = Vec::new();
    if current.column != snapshot.column {
        changes.push(Change {
            event: HookEvent::CardMoved,
            extra: Some(("BORK_FROM_COLUMN", snapshot.column.to_string())),
        });
        if current.column == Column::CodeReview && current.review_card {
            changes.push(Change::plain(HookEvent::ReviewRequested));
        }
        snapshot.column = current.column;
        snapshot.reported.clear();
    }
    if snapshot.pr_number.is_none() && current.pr_number.is_some() {
        changes.push(Change::plain(HookEvent::PrOpened));
    }
    // A PR missing from one poll keeps its last state, so it reappearing
    // isn't taken for a new change.
    if current.pr_number.is_some() {
        if current.merged && !snapshot.merged {
            changes.push(Change::plain(HookEvent::PrMerged));
        }
        if current.ready && !snapshot.ready {
            changes.push(Change::plain(HookEvent::PrReady));
        }
        if current.checks_failing && !snapshot.checks_failing {
            changes.push(Change::plain(HookEvent::ChecksFailed));
        }
        if current.changes_requested && !snapshot.changes_requested {
            changes.push(Change::plain(HookEvent::ChangesRequested));
        }
        if let Some(conflicting) = current.conflicting {
            if conflicting && snapshot.conflicting != Some(true) {
                changes.push(Change::plain(HookEvent::PrConflicting));
            }
            snapshot.conflicting = Some(conflicting);
        }
        snapshot.merged = current.merged;
        snapshot.ready = current.ready;
        snapshot.checks_failing = current.checks_failing;
        snapshot.changes_requested = current.changes_requested;
    }
    // Once nothing needs you, every reason runs again next time. A PR
    // missing from one poll doesn't count, since its reasons go with it.
    let pr_missed = current.pr_number.is_none() && snapshot.pr_number.is_some();
    if attention.is_none() && !pr_missed {
        snapshot.reported.clear();
    }
    snapshot.pr_number = current.pr_number.or(snapshot.pr_number);
    if let Some(attention) = attention.filter(|a| !snapshot.reported.contains(a)) {
        changes.push(Change {
            event: HookEvent::NeedsYou,
            extra: Some(("BORK_REASON", reason(attention).to_string())),
        });
        snapshot.reported.push(attention);
    }
    if let Some(secs) = finished_run(&mut snapshot.busy_since, status, now) {
        changes.push(Change {
            event: HookEvent::AgentFinished,
            extra: Some(("BORK_RUN_SECS", secs.to_string())),
        });
    }
    changes
}

/// Track a card's agent run in `busy_since` (unix seconds), returning its
/// length in seconds when a run just ended with the agent idle. Permission
/// prompts pause the run rather than end it.
fn finished_run(busy_since: &mut Option<u64>, status: AgentStatus, now: u64) -> Option<u64> {
    match status {
        AgentStatus::Busy => {
            busy_since.get_or_insert(now);
            None
        }
        AgentStatus::WaitingPermission | AgentStatus::WaitingApproval => None,
        AgentStatus::Idle | AgentStatus::WaitingInput => {
            Some(now.saturating_sub(busy_since.take()?))
        }
        AgentStatus::Stopped | AgentStatus::Error => {
            *busy_since = None;
            None
        }
    }
}

/// `BORK_REASON` for a `needs_you` run.
fn reason(attention: Attention) -> &'static str {
    match attention {
        Attention::ReadyToMerge => "PR ready to merge",
        Attention::ChecksFailing => "checks failing",
        Attention::ChangesRequested => "changes requested",
        Attention::ChecksAndChanges => "checks failing and changes requested",
        Attention::NeedsRebase => "PR needs a rebase",
        Attention::NeedsUpdate => "PR needs updating with its base",
        Attention::Blocked => "PR approved and green, but GitHub blocks the merge",
        Attention::Queue(MergeQueueState::Failed) => "merge queue failed",
        Attention::Queue(MergeQueueState::Cancelled) => "dequeued from the merge queue",
        // Not a needs-you state, so never run.
        Attention::Queue(MergeQueueState::Queued | MergeQueueState::Testing) => {
            "in the merge queue"
        }
        Attention::AgentBlocked => "agent waiting on an approval",
        Attention::AgentError => "agent reported an error",
    }
}

/// The thread that runs hooks one after another, and what quitting needs to
/// stop it.
pub struct HookRunner {
    tx: mpsc::Sender<HookRun>,
    /// Process group of the hook running now, 0 when none.
    running: Arc<AtomicI32>,
    stopped: Arc<AtomicBool>,
}

impl HookRunner {
    pub fn spawn() -> HookRunner {
        let (tx, rx) = mpsc::channel::<HookRun>();
        let running = Arc::new(AtomicI32::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        let (thread_running, thread_stopped) = (running.clone(), stopped.clone());
        thread::spawn(move || {
            for run in rx {
                if thread_stopped.load(Ordering::SeqCst) {
                    return;
                }
                let result = run_hook(&run, HOOK_TIMEOUT, &thread_running);
                // A hook killed by `stop` is not a failure.
                if thread_stopped.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(failure) = result {
                    crate::config::append_error_log(&run.project_root, &[failure]);
                }
            }
        });
        HookRunner {
            tx,
            running,
            stopped,
        }
    }

    pub fn queue(&self, run: HookRun) {
        let _ = self.tx.send(run);
    }

    /// Drop the queued hooks and kill the running one with its process
    /// group, so no hook outlives bork.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let group = self.running.swap(0, Ordering::SeqCst);
        if group > 0 {
            // SAFETY: plain syscall on the hook's own group. `run_hook`
            // clears it right after the reap; only a pid reused within those
            // few instructions could be hit.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
    }
}

/// The focused project's due hook runs. Other projects drop their
/// snapshots, so focusing one later starts from first sight.
pub fn due_runs(app: &mut App, now: u64) -> Vec<HookRun> {
    let focused = app.focused_project.clone();
    let mut runs = Vec::new();
    for project in &mut app.projects {
        if project.id() == focused {
            runs.extend(project.collect_hook_runs(now));
        } else {
            project.hook_snapshots.reset();
        }
    }
    runs
}

/// Run `event`'s hook for one card now (`bork hooks fire`), in the
/// foreground with its output shown, so a hook can be tried without waiting
/// for the change. The card's PR comes from GitHub, since the CLI has no
/// polls; `extra_env` (`KEY=VALUE`) stands in for the variables only the
/// change itself provides, like `BORK_RUN_SECS`.
pub fn fire_by_hand(
    project_root: &Path,
    event: &str,
    issue_id: &str,
    extra_env: &[String],
) -> anyhow::Result<()> {
    let names: Vec<&str> = HookEvent::ALL.iter().map(|event| event.name()).collect();
    let event = HookEvent::parse(event)
        .ok_or_else(|| anyhow::anyhow!("Unknown event '{event}'. Events: {}", names.join(", ")))?;
    let extra_env: Vec<(&str, &str)> = extra_env
        .iter()
        .map(|pair| {
            pair.split_once('=')
                .ok_or_else(|| anyhow::anyhow!("--env takes KEY=VALUE, got '{pair}'"))
        })
        .collect::<anyhow::Result<_>>()?;
    let config = crate::config::load_config_from(project_root);
    let command = config
        .hooks
        .get(&event)
        .filter(|command| !command.is_empty())
        .ok_or_else(|| anyhow::anyhow!("No hooks.{} command is configured", event.name()))?;
    let state = crate::config::load_state(project_root);
    let issue = state
        .issues
        .iter()
        .find(|issue| issue.id.eq_ignore_ascii_case(issue_id))
        .ok_or_else(|| anyhow::anyhow!("Issue '{issue_id}' not found"))?;

    let branch = issue
        .worktree
        .as_ref()
        .and_then(|wt| crate::external::git::get_branch_name(&project_root.join(wt)));
    let pr = match fetch_pr(&project_root.join("main"), issue, branch.as_deref()) {
        Ok(pr) => pr,
        Err(e) => {
            eprintln!("bork: warning: PR not looked up, so no BORK_PR_* variables: {e}");
            None
        }
    };
    let run = hook_run(
        &config,
        issue,
        pr.as_ref(),
        branch.as_deref(),
        Change::plain(event),
        command,
    );

    println!(
        "Running hooks.{} for {} in {}",
        event.name(),
        issue.id,
        run.cwd.display()
    );
    let env = run
        .env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .chain(extra_env.iter().copied());
    for (key, value) in env.clone() {
        println!("  {key}={value}");
    }
    let status = shell_command(&run).envs(env).status()?;
    if !status.success() {
        anyhow::bail!(
            "hooks.{} exited {}",
            event.name(),
            status.code().unwrap_or(-1)
        );
    }
    Ok(())
}

/// The card's PR: its first linked one, else the one for its branch.
fn fetch_pr(
    main_dir: &Path,
    issue: &Issue,
    branch: Option<&str>,
) -> Result<Option<PrStatus>, String> {
    if let Some(link) = issue.github_pr_links.first() {
        let mut prs = Vec::new();
        crate::external::github::fetch_missing_prs(main_dir, &[link.number], &mut prs)?;
        return Ok(prs.into_iter().next());
    }
    let Some(branch) = branch else {
        return Ok(None);
    };
    let prs = crate::external::github::fetch_branch_prs(main_dir, &[branch.to_string()])?;
    Ok(prs.into_iter().find(|pr| pr.head_branch == branch))
}

/// `sh -c <command>` in the hook's directory with its variables. The agent
/// status hooks write through `BORK_SESSION`/`BORK_STATUS_DIR`, so they are
/// removed even when bork itself was started with them.
fn shell_command(run: &HookRun) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", &run.command])
        .current_dir(&run.cwd)
        .env_remove("BORK_SESSION")
        .env_remove("BORK_STATUS_DIR")
        .envs(run.env.iter().map(|(key, value)| (*key, value)));
    command
}

/// Keep the last non-blank line of a hook's stderr, for its error log entry.
/// The returned channel closes once stderr does; a hook that left something
/// running with stderr open never closes it, so the caller waits only briefly.
fn last_stderr_line(
    stderr: impl std::io::Read + Send + 'static,
) -> (Arc<Mutex<String>>, mpsc::Receiver<()>) {
    let last = Arc::new(Mutex::new(String::new()));
    let (done_tx, done_rx) = mpsc::channel();
    let line = Arc::clone(&last);
    thread::spawn(move || {
        for text in BufReader::new(stderr).lines().map_while(Result::ok) {
            if !text.trim().is_empty() {
                *line.lock().unwrap_or_else(|e| e.into_inner()) = text;
            }
        }
        drop(done_tx);
    });
    (last, done_rx)
}

/// Run one hook through `sh -c`, killing its process group after `timeout`.
/// `running` holds the group while it runs, for `HookRunner::stop`. Stdout is
/// discarded; a failure comes back as an error log line ending in the last
/// line the hook wrote to stderr.
fn run_hook(run: &HookRun, timeout: Duration, running: &AtomicI32) -> Result<(), String> {
    let name = run.event.name();
    let issue_id = &run.issue_id;
    let mut child = shell_command(run)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("hook {name} for {issue_id} did not start: {e}"))?;
    let group = child.id() as i32;
    running.store(group, Ordering::SeqCst);
    let stderr = child.stderr.take().map(last_stderr_line);
    let with_stderr = |message: String| {
        let Some((last, done)) = &stderr else {
            return message;
        };
        let _ = done.recv_timeout(Duration::from_millis(500));
        let line = last.lock().unwrap_or_else(|e| e.into_inner());
        if line.is_empty() {
            message
        } else {
            format!("{message}: {}", crate::ui::styles::truncate(&line, 200))
        }
    };

    let started = Instant::now();
    loop {
        let waited = child.try_wait();
        if !matches!(waited, Ok(None)) {
            // Reaped (or lost): its pid may be reused, so `stop` must not
            // signal it any more.
            running.store(0, Ordering::SeqCst);
        }
        match waited {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(with_stderr(format!(
                    "hook {name} for {issue_id} exited {}",
                    status.code().unwrap_or(-1)
                )))
            }
            Ok(None) if started.elapsed() >= timeout => {
                // SAFETY: plain syscall on the hook's own group, not yet
                // reaped, so its pid can't have been reused. The hook leads
                // the group (`process_group(0)`), so this also stops anything
                // it started.
                unsafe { libc::kill(-group, libc::SIGKILL) };
                running.store(0, Ordering::SeqCst);
                let _ = child.wait();
                return Err(with_stderr(format!(
                    "hook {name} for {issue_id} killed after {}s",
                    timeout.as_secs()
                )));
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("hook {name} for {issue_id} not awaited: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_event_parses_back_from_its_name() {
        for event in HookEvent::ALL {
            assert_eq!(HookEvent::parse(event.name()), Some(event));
        }
        assert_eq!(HookEvent::parse("pr_closed"), None);
    }

    fn test_run(dir: &std::path::Path, command: &str) -> HookRun {
        HookRun {
            event: HookEvent::PrMerged,
            issue_id: "bork-7".to_string(),
            command: command.to_string(),
            cwd: dir.to_path_buf(),
            env: vec![("BORK_ISSUE_ID", "bork-7".to_string())],
            project_root: dir.to_path_buf(),
        }
    }

    #[test]
    fn a_hook_runs_in_its_cwd_with_its_variables() {
        let dir = tempfile::tempdir().unwrap();
        let run = test_run(
            dir.path(),
            r#"printf '%s %s' "$BORK_ISSUE_ID" "$(pwd -P)" > out"#,
        );

        run_hook(&run, HOOK_TIMEOUT, &AtomicI32::new(0)).unwrap();

        let out = std::fs::read_to_string(dir.path().join("out")).unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        assert_eq!(out, format!("bork-7 {}", cwd.display()));
    }

    #[test]
    fn a_failing_hook_reports_its_exit_code() {
        let dir = tempfile::tempdir().unwrap();

        let err = run_hook(
            &test_run(dir.path(), "exit 3"),
            HOOK_TIMEOUT,
            &AtomicI32::new(0),
        )
        .unwrap_err();

        assert_eq!(err, "hook pr_merged for bork-7 exited 3");
    }

    #[test]
    fn a_failing_hook_reports_its_last_stderr_line() {
        let dir = tempfile::tempdir().unwrap();
        let command = "echo first >&2; echo 'no token' >&2; echo >&2; exit 3";

        let err = run_hook(
            &test_run(dir.path(), command),
            HOOK_TIMEOUT,
            &AtomicI32::new(0),
        )
        .unwrap_err();

        assert_eq!(err, "hook pr_merged for bork-7 exited 3: no token");
    }

    #[test]
    fn a_hook_does_not_inherit_the_agent_status_variables() {
        let dir = tempfile::tempdir().unwrap();
        let command = shell_command(&test_run(dir.path(), "true"));

        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();

        assert_eq!(removed, vec!["BORK_SESSION", "BORK_STATUS_DIR"]);
    }

    #[test]
    fn a_hook_past_its_timeout_is_killed() {
        let dir = tempfile::tempdir().unwrap();

        let err = run_hook(
            &test_run(dir.path(), "sleep 30"),
            Duration::from_millis(200),
            &AtomicI32::new(0),
        )
        .unwrap_err();

        assert!(
            err.starts_with("hook pr_merged for bork-7 killed after"),
            "{err}"
        );
    }

    /// A project at `dir` with card `bork-1` (no worktree, no PR) and
    /// `hooks.card_moved` writing its variables to `out`.
    fn hand_fire_project(dir: &Path) {
        std::fs::create_dir_all(dir.join(".bork")).unwrap();
        std::fs::write(
            dir.join(".bork/config.toml"),
            "project_name = \"bork\"\n[hooks]\ncard_moved = 'printf \"%s %s %s\" \"$BORK_EVENT\" \"$BORK_ISSUE_ID\" \"$BORK_FROM_COLUMN\" > out'\n",
        )
        .unwrap();
        let state = crate::config::AppState {
            issues: vec![Issue::new(
                "bork-1",
                "Hooked",
                Column::Todo,
                crate::types::AgentKind::Claude,
            )],
            ..Default::default()
        };
        crate::config::save_state(&state, dir).unwrap();
    }

    #[test]
    fn a_hook_fired_by_hand_runs_with_the_cards_variables_and_extra_ones() {
        let dir = tempfile::tempdir().unwrap();
        hand_fire_project(dir.path());

        fire_by_hand(
            dir.path(),
            "card_moved",
            "BORK-1",
            &["BORK_FROM_COLUMN=To Do".to_string()],
        )
        .unwrap();

        let out = std::fs::read_to_string(dir.path().join("out")).unwrap();
        assert_eq!(out, "card_moved bork-1 To Do");
    }

    #[test]
    fn firing_an_unknown_or_unconfigured_event_by_hand_fails() {
        let dir = tempfile::tempdir().unwrap();
        hand_fire_project(dir.path());

        let unknown = fire_by_hand(dir.path(), "pr_closed", "bork-1", &[]).unwrap_err();
        let unset = fire_by_hand(dir.path(), "pr_merged", "bork-1", &[]).unwrap_err();

        assert!(
            unknown.to_string().starts_with("Unknown event 'pr_closed'"),
            "{unknown}"
        );
        assert_eq!(
            unset.to_string(),
            "No hooks.pr_merged command is configured"
        );
    }

    #[test]
    fn stop_kills_the_running_hook_with_what_it_started_and_drops_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::spawn();
        runner.queue(test_run(dir.path(), "sleep 30 & echo $! > child; wait"));
        runner.queue(test_run(dir.path(), "touch second"));
        let child_file = dir.path().join("child");
        let deadline = Instant::now() + Duration::from_secs(5);
        let child: i32 = loop {
            let pid = std::fs::read_to_string(&child_file).unwrap_or_default();
            if let Ok(pid) = pid.trim().parse() {
                break pid;
            }
            assert!(Instant::now() < deadline, "hook never started");
            thread::sleep(Duration::from_millis(20));
        };

        runner.stop();

        let alive = |pid: i32| unsafe { libc::kill(pid, 0) } == 0;
        while alive(child) {
            assert!(Instant::now() < deadline, "hook's child outlived stop");
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(300));
        assert!(!dir.path().join("second").exists());
    }
}
